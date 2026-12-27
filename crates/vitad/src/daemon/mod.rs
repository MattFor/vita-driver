//! The daemon: one owner thread for each console, one thread that follows the cable, and one for each client.
//!
//! An owner thread connects its console, mounts it, and connects it again after a loss. The operations themselves run in
//! the threads of those who ask for them, one at a time, in the order of the console's queue.

mod console;
mod drive;
mod server;

use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use console::lock;
pub use console::{Console, Handle};
pub use drive::{Drive, Drives};
use log::{info, warn};
use nix::errno::Errno;
use nix::fcntl::{Flock, FlockArg};
use vita_link::{Cancel, Command, Error, Info, Result, Vita};

use crate::bus;
pub use crate::bus::{Bus, simulated, system};
use crate::proto::{Status, TICK};
use crate::socket;
pub use crate::socket::folder;

/// How long a request waits for a console that is being connected; over USB that can take half a minute.
const CONNECT: Duration = Duration::from_secs(40);
/// How long a drive outlives its console, for a loss that the next connection repairs.
const LOST: Duration = Duration::from_secs(10);
/// The longest pause between two tries to connect.
const LONGEST_PAUSE: Duration = Duration::from_secs(30);
/// How long the end of the daemon waits for its threads.
const END: Duration = Duration::from_secs(3);

/// The settings of a daemon.
pub struct Config {
	/// The private folder of the socket and the lock.
	pub folder: PathBuf,
	/// Mounts consoles; `None` mounts nothing.
	pub drives: Option<Drives>,
	/// Consoles on Wi-Fi to stay connected to.
	pub wifi: Vec<String>,
	/// How long a request waits for its turn.
	pub wait: Duration,
	/// The time between two looks at the USB ports.
	pub poll: Duration,
	/// The first pause before another try to connect.
	pub pause: Duration,
}

impl Config {
	/// The usual times, without drives and Wi-Fi.
	pub fn new(folder: PathBuf) -> Self {
		Self {
			folder,
			drives: None,
			wifi: Vec::new(),
			wait: Duration::from_secs(3),
			poll: Duration::from_secs(1),
			pause: Duration::from_millis(500),
		}
	}
}

/// What all threads of the daemon share.
struct Shared {
	config: Config,
	bus: Box<dyn Bus>,
	consoles: Mutex<BTreeMap<String, Arc<Console>>>,
	stopping: AtomicBool,
}

impl Shared {
	fn stopping(&self) -> bool {
		self.stopping.load(Ordering::SeqCst)
	}

	/// Start the owner thread of a console, if it has none. `keep` holds on to it while it does not answer.
	fn own(self: &Arc<Self>, address: &str, keep: bool) -> Result<Arc<Console>> {
		let mut consoles = lock(&self.consoles);
		if let Some(console) = consoles.get(address) {
			return Ok(Arc::clone(console));
		}
		let console = Arc::new(Console::new(address, self.config.wait));
		let (shared, owned) = (Arc::clone(self), Arc::clone(&console));
		thread::Builder::new().name("console".into()).spawn(move || {
			shared.look_after(&owned, keep);
			*lock(&owned.drive) = None;
			owned.close();
			lock(&shared.consoles).remove(owned.address());
		})?;
		consoles.insert(address.to_owned(), Arc::clone(&console));
		Ok(console)
	}

	/// The life of an owner thread.
	fn look_after(&self, console: &Arc<Console>, keep: bool) {
		let address = console.address();
		let (mut pause, mut seen, mut problem) = (self.config.pause, None::<Instant>, String::new());
		while !console.closed() {
			match self.connect(console) {
				Ok((vita, info)) => {
					info!("{address}: connected; VitaCompanion {}", info.companion);
					console.ready(vita, info);
					(pause, problem) = (self.config.pause, String::new());
					self.mount(console);
					console.wait_lost();
					seen = Some(Instant::now());
					info!("{address}: the connection ended");
				}
				Err(e) => {
					if problem != e.to_string() && !console.closed() {
						problem = e.to_string();
						warn!("{address}: {problem}");
					}
					console.failed(&e);
					if seen.is_none_or(|t| t.elapsed() > LOST) {
						if !keep {
							return;
						}
						console.set_mount(None);
						*lock(&console.drive) = None;
					}
					console.pause(pause);
					pause = (pause * 2).min(LONGEST_PAUSE);
				}
			}
		}
	}

	fn connect(&self, console: &Arc<Console>) -> Result<(Box<dyn Vita>, Info)> {
		let owned = Arc::clone(console);
		let mut vita = self
			.bus
			.open(console.address(), Some(Arc::new(move || owned.closed())))?;
		let info = vita.info()?;
		// The console keeps an input down when a Wi-Fi connection or a daemon ends, and nobody else lets go of it.
		let _ = vita.run(&[Command::ReleaseAll]);
		Ok((vita, info))
	}

	fn mount(&self, console: &Arc<Console>) {
		let Some(drives) = &self.config.drives else {
			return;
		};
		// `Daemon::stop` takes the drive out under this lock, so none can appear behind its back.
		let mut drive = lock(&console.drive);
		while drive.is_none() && !self.stopping() && !console.closed() {
			match drives.mount(console) {
				Ok(new) => {
					console.set_mount(Some(new.dir().to_owned()));
					*drive = Some(new);
				}
				// A client was faster, and its upload may take a while.
				Err(Error::Busy(_)) if matches!(console.usable(), Some(Ok(()))) => console.pause(self.config.pause),
				// The connection is lost, and only this thread opens it again.
				Err(Error::Busy(_)) => return,
				// The daemon serves its other programs all the same.
				Err(e) => {
					warn!("cannot mount {}: {e}", console.address());
					return;
				}
			}
		}
	}

	/// Follow the cable: start and end owner threads.
	fn look(self: &Arc<Self>) -> Result<()> {
		let ports = self.bus.ports()?;
		for (address, console) in lock(&self.consoles).iter() {
			if bus::is_serial(address) && !ports.contains(address) && !console.closed() {
				info!("{address}: unplugged");
				console.close();
			}
		}
		// A port whose old owner thread has not ended yet is taken at a later look.
		ports.iter().try_for_each(|p| self.own(p, true).map(drop))
	}

	/// The console a client means. A Wi-Fi console that is not known yet is connected.
	fn pick(self: &Arc<Self>, target: Option<&str>) -> Result<Arc<Console>> {
		match target {
			Some(address) if !bus::is_serial(address) => self.own(address, false),
			Some(address) => {
				let known = lock(&self.consoles).get(address).cloned();
				known.ok_or_else(|| bus::not_there(address))
			}
			None => self.only(),
		}
	}

	/// [`Shared::pick`], and wait while it is being connected; `cancel` ends the wait.
	fn find(self: &Arc<Self>, target: Option<&str>, cancel: &Cancel) -> Result<Handle> {
		let since = Instant::now();
		let mut console = self.pick(target)?;
		loop {
			match console.usable() {
				Some(Err(e)) => return Err(e),
				Some(Ok(())) if !console.closed() => return Ok(Handle::new(console)),
				// It was unplugged a moment ago, and may be back.
				_ if console.closed() => console = self.pick(target)?,
				_ => {}
			}
			if cancel() {
				return Err(Error::Cancelled);
			}
			if since.elapsed() > CONNECT {
				return Err(Error::Timeout(format!(
					"{} is still being connected",
					console.address()
				)));
			}
			thread::sleep(TICK);
		}
	}

	/// The only console: on the cable, else on Wi-Fi.
	fn only(&self) -> Result<Arc<Console>> {
		let consoles = lock(&self.consoles);
		let (usb, wifi): (Vec<String>, Vec<String>) = consoles
			.iter()
			.filter(|(_, c)| !c.closed())
			.map(|(address, _)| address.clone())
			.partition(|a| bus::is_serial(a));
		let address = match bus::only(&usb)? {
			Some(address) => address,
			None => match bus::only(&wifi)? {
				Some(address) => address,
				None => {
					drop(consoles);
					return Err(self.bus.missing());
				}
			},
		};
		consoles.get(address).cloned().ok_or_else(|| bus::not_there(address))
	}

	fn status(&self) -> Status {
		let consoles: Vec<_> = lock(&self.consoles).values().cloned().collect();
		Status {
			version: env!("CARGO_PKG_VERSION").into(),
			consoles: consoles
				.iter()
				.filter(|c| !c.closed())
				.map(|c| {
					let mut status = c.status();
					status.mount = status.mount.filter(|dir| drive::mounted(dir));
					status
				})
				.collect(),
			failed_uploads: self.config.drives.as_ref().map(Drives::unsaved).unwrap_or_default(),
		}
	}
}

/// A running daemon.
pub struct Daemon {
	shared: Arc<Shared>,
	server: server::Server,
	cable: Option<JoinHandle<()>>,
	_lock: Flock<File>,
}

impl Daemon {
	/// Take the lock, look for consoles and listen. The error is `AddrInUse` when another daemon runs.
	pub fn start(config: Config, bus: Box<dyn Bus>) -> io::Result<Self> {
		DirBuilder::new().recursive(true).mode(0o700).create(&config.folder)?;
		socket::check_private(&config.folder)?;
		let lock = lock_file(&config)?;
		if let Some(drives) = &config.drives {
			drives.clean();
		}
		let path = socket::socket(&config.folder);
		let shared = Arc::new(Shared {
			config,
			bus,
			consoles: Mutex::default(),
			stopping: AtomicBool::new(false),
		});
		// Before the socket, so that the first client finds a console that was there all the time.
		let mut problem = follow(&shared, String::new());
		for address in &shared.config.wifi {
			if let Err(e) = shared.own(&bus::spelling(address), true) {
				warn!("{address}: {e}");
			}
		}
		let server = server::Server::start(&path, Arc::clone(&shared))?;
		let look = Arc::clone(&shared);
		let cable = thread::Builder::new().name("cable".into()).spawn(move || {
			while !look.stopping() {
				thread::park_timeout(look.config.poll);
				problem = follow(&look, std::mem::take(&mut problem));
			}
		})?;
		Ok(Self {
			shared,
			server,
			cable: Some(cable),
			_lock: lock,
		})
	}

	/// The daemon's socket.
	pub fn socket(&self) -> PathBuf {
		socket::socket(&self.shared.config.folder)
	}

	/// Tells whether programs can still find this daemon. The folder goes at the end of the login session, and a daemon
	/// that a service manager started lives on.
	pub fn reachable(&self) -> impl Fn() -> bool + Send + use<> {
		self.server.reachable()
	}
}

/// One look at the cable. A problem is logged once, not at every look.
fn follow(shared: &Arc<Shared>, before: String) -> String {
	if shared.stopping() {
		return before;
	}
	let problem = shared.look().err().map(|e| e.to_string()).unwrap_or_default();
	if !problem.is_empty() && problem != before {
		warn!("cannot look for consoles on USB: {problem}");
	}
	problem
}

impl Drop for Daemon {
	/// End the clients first, which cancels their operations. Then unmount while the consoles still answer.
	fn drop(&mut self) {
		self.shared.stopping.store(true, Ordering::SeqCst);
		if let Some(cable) = self.cable.take() {
			cable.thread().unpark();
			let _ = cable.join();
		}
		self.server.stop();
		let consoles: Vec<_> = lock(&self.shared.consoles).values().cloned().collect();
		for console in consoles {
			*lock(&console.drive) = None;
			console.close();
		}
		let since = Instant::now();
		while !lock(&self.shared.consoles).is_empty() && since.elapsed() < END {
			thread::sleep(Duration::from_millis(5));
		}
	}
}

/// Take the lock that makes this the only daemon of the user, and leave the process ID in it.
fn lock_file(config: &Config) -> io::Result<Flock<File>> {
	let file = OpenOptions::new()
		.read(true)
		.write(true)
		.create(true)
		.truncate(false)
		.mode(0o600)
		.open(config.folder.join("vitad.lock"))?;
	match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
		Ok(mut file) => {
			file.set_len(0)?;
			file.rewind()?;
			writeln!(file, "{}", std::process::id())?;
			Ok(file)
		}
		Err((mut file, Errno::EWOULDBLOCK)) => {
			let mut pid = String::new();
			let _ = file.read_to_string(&mut pid);
			Err(io::Error::new(
				io::ErrorKind::AddrInUse,
				format!("vitad runs already (process {})", pid.trim()),
			))
		}
		Err((_, e)) => Err(e.into()),
	}
}

/// Remove a file that may be missing.
fn remove_file(path: &std::path::Path) -> io::Result<()> {
	match fs::remove_file(path) {
		Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
		_ => Ok(()),
	}
}
