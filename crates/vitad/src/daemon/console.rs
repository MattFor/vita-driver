//! One console that several programs use by turns.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use log::warn;
use vita_link::command::Input;
use vita_link::{Access, Cancel, Command, Entry, Error, Info, Progress, Result, Vita, VitaPath, WriteOptions};

use super::drive::Drive;
use crate::proto::{ConsoleStatus, Fault, TICK};

/// A transfer that has waited this long no longer lets small requests go first, so that they cannot starve it.
const FAIR: Duration = Duration::from_secs(1);

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
	mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What an operation is to the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
	/// Short; goes before a waiting transfer.
	Small,
	/// Input from a user's hands: small, but useless when it comes late.
	Live,
	/// A range of a file.
	Read,
	/// A whole file; nothing can interrupt it.
	Upload,
}

enum Phase {
	/// The owner thread connects.
	Opening,
	Ready,
	/// It does not answer. The owner thread tries again, or gives up when the console is closed.
	Failed(Fault),
}

struct Waiter {
	ticket: u64,
	transfer: bool,
	since: Instant,
}

struct State {
	phase: Phase,
	/// Here between operations; the running one holds it.
	vita: Option<Box<dyn Vita>>,
	info: Option<Info>,
	running: Option<(String, Kind)>,
	waiting: Vec<Waiter>,
	tickets: u64,
	/// The inputs that are held down, and the handle that did it. The console keeps them when a program ends.
	held: Vec<(u64, Input)>,
	mount: Option<PathBuf>,
}

impl State {
	/// The ticket whose turn is next.
	fn next(&self) -> Option<u64> {
		self.waiting
			.iter()
			.min_by_key(|w| (w.transfer && w.since.elapsed() < FAIR, w.ticket))
			.map(|w| w.ticket)
	}
}

/// A console, its connection and the queue for it.
pub struct Console {
	address: String,
	/// How long an operation waits for its turn before it gets `Busy`.
	wait: Duration,
	closed: AtomicBool,
	state: Mutex<State>,
	moved: Condvar,
	pub(super) drive: Mutex<Option<Drive>>,
}

impl Console {
	pub(super) fn new(address: &str, wait: Duration) -> Self {
		Self {
			address: address.to_owned(),
			wait,
			closed: AtomicBool::new(false),
			state: Mutex::new(State {
				phase: Phase::Opening,
				vita: None,
				info: None,
				running: None,
				waiting: Vec::new(),
				tickets: 0,
				held: Vec::new(),
				mount: None,
			}),
			moved: Condvar::new(),
			drive: Mutex::new(None),
		}
	}

	pub(super) fn address(&self) -> &str {
		&self.address
	}

	/// The console is gone: every operation ends at once.
	pub(super) fn close(&self) {
		self.closed.store(true, Ordering::SeqCst);
		let vita = lock(&self.state).vita.take();
		drop(vita);
		self.moved.notify_all();
	}

	pub(super) fn closed(&self) -> bool {
		self.closed.load(Ordering::SeqCst)
	}

	pub(super) fn ready(&self, vita: Box<dyn Vita>, info: Info) {
		let mut s = lock(&self.state);
		(s.phase, s.vita, s.info) = (Phase::Ready, Some(vita), Some(info));
		drop(s);
		self.moved.notify_all();
	}

	pub(super) fn failed(&self, e: &Error) {
		let mut s = lock(&self.state);
		(s.phase, s.info) = (Phase::Failed(Fault::from(e)), None);
		drop(s);
		self.moved.notify_all();
	}

	/// `None` while the owner thread connects, then whether it worked.
	pub(super) fn usable(&self) -> Option<Result<()>> {
		match &lock(&self.state).phase {
			Phase::Opening => None,
			Phase::Ready => Some(Ok(())),
			Phase::Failed(fault) => Some(Err(fault.clone().into())),
		}
	}

	/// Wait until the connection breaks or the console is closed.
	pub(super) fn wait_lost(&self) {
		let s = lock(&self.state);
		drop(
			self.moved
				.wait_while(s, |s| matches!(s.phase, Phase::Ready) && !self.closed()),
		);
	}

	/// Wait before another try; [`Console::close`] ends it.
	pub(super) fn pause(&self, time: Duration) {
		let s = lock(&self.state);
		drop(self.moved.wait_timeout_while(s, time, |_| !self.closed()));
	}

	pub(super) fn set_mount(&self, dir: Option<PathBuf>) {
		lock(&self.state).mount = dir;
	}

	pub(super) fn status(&self) -> ConsoleStatus {
		let s = lock(&self.state);
		ConsoleStatus {
			address: self.address.clone(),
			info: s.info.clone(),
			problem: match &s.phase {
				Phase::Opening => Some("vitad is connecting to it".into()),
				Phase::Ready => None,
				Phase::Failed(fault) => Some(Error::from(fault.clone()).to_string()),
			},
			running: s.running.as_ref().map(|(name, _)| name.clone()),
			waiting: s.waiting.len(),
			mount: s.mount.clone(),
		}
	}

	/// Wait for the console. `limit: None` waits as long as another operation runs or the console connects.
	fn turn(&self, name: &str, kind: Kind, limit: Option<Duration>, cancel: Option<&Cancel>) -> Result<Turn<'_>> {
		let since = Instant::now();
		let mut s = lock(&self.state);
		let ticket = s.tickets;
		s.tickets += 1;
		s.waiting.push(Waiter {
			ticket,
			transfer: matches!(kind, Kind::Read | Kind::Upload),
			since,
		});
		let result = loop {
			if self.closed() {
				break Err(Error::Disconnected(format!("{} was unplugged", self.address)));
			}
			if let Phase::Failed(fault) = &s.phase {
				break Err(fault.clone().into());
			}
			if s.next() == Some(ticket)
				&& let Some(vita) = s.vita.take()
			{
				break Ok(vita);
			}
			let upload = matches!(s.running, Some((_, Kind::Upload)));
			if kind == Kind::Live && upload || limit.is_some_and(|l| since.elapsed() >= l) {
				break Err(Error::Busy(match &s.running {
					Some((name, _)) => format!("another program runs \"{name}\""),
					None => "vitad is connecting to it".into(),
				}));
			}
			s = self
				.moved
				.wait_timeout(s, TICK)
				.unwrap_or_else(PoisonError::into_inner)
				.0;
			// The check may talk to a client, so nobody else must have to wait for it.
			drop(s);
			let cancelled = cancel.is_some_and(|c| c());
			s = lock(&self.state);
			if cancelled {
				break Err(Error::Cancelled);
			}
		};
		s.waiting.retain(|w| w.ticket != ticket);
		let result = result.map(|vita| {
			s.running = Some((name.to_owned(), kind));
			Turn {
				console: self,
				vita: Some(vita),
				lost: false,
			}
		});
		drop(s);
		self.moved.notify_all();
		result
	}

	/// Remember what a chain holds down. Of a chain that failed, nothing is sure to be released.
	fn note(&self, handle: u64, commands: &[Command], done: bool) {
		let held = &mut lock(&self.state).held;
		for command in commands {
			match command {
				Command::Press(i) if !held.iter().any(|(h, other)| *h == handle && same(i, other)) => {
					held.push((handle, *i));
				}
				Command::Release(i) if done => held.retain(|(_, other)| !same(i, other)),
				Command::ReleaseAll if done => held.clear(),
				_ => {}
			}
		}
	}

	/// What to send when `handle` ends: nothing, or the release of what only it holds.
	fn release(&self, handle: u64) -> Vec<Command> {
		let held = &mut lock(&self.state).held;
		let (mine, others): (Vec<_>, Vec<_>) = held.drain(..).partition(|(h, _)| *h == handle);
		*held = others;
		match (mine.is_empty(), held.is_empty()) {
			(true, _) => Vec::new(),
			(false, true) => vec![Command::ReleaseAll],
			(false, false) => mine
				.into_iter()
				.filter(|(_, i)| !held.iter().any(|(_, other)| same(i, other)))
				.map(|(_, i)| Command::Release(i))
				.collect(),
		}
	}
}

/// Whether two inputs are the same button, stick or finger; the text has no positions.
fn same(a: &Input, b: &Input) -> bool {
	a.to_string() == b.to_string()
}

/// The right to use the console, for one operation.
struct Turn<'a> {
	console: &'a Console,
	vita: Option<Box<dyn Vita>>,
	lost: bool,
}

impl Drop for Turn<'_> {
	fn drop(&mut self) {
		let lost = self.lost || std::thread::panicking();
		if lost {
			// The port must be free before the owner thread opens it again.
			self.vita = None;
		}
		let mut s = lock(&self.console.state);
		s.running = None;
		// `Console::close` sets this before it takes the lock, so it finds each connection that is put back here.
		if lost || self.console.closed() {
			// The next connection starts with the release of everything.
			s.held.clear();
			(s.phase, s.info) = (Phase::Opening, None);
		} else {
			s.vita = self.vita.take();
		}
		drop(s);
		self.console.moved.notify_all();
	}
}

/// One user of a console: a connection of a client, or the drive.
pub struct Handle {
	console: Arc<Console>,
	id: u64,
	access: Access,
	cancel: Option<Cancel>,
}

impl Handle {
	pub(super) fn new(console: Arc<Console>) -> Self {
		static IDS: AtomicU64 = AtomicU64::new(0);
		Self {
			console,
			id: IDS.fetch_add(1, Ordering::Relaxed),
			access: Access::Normal,
			cancel: None,
		}
	}

	/// Whether the console went away for good, so that only a new handle can work.
	pub(super) fn closed(&self) -> bool {
		self.console.closed()
	}

	fn turn<R>(
		&self,
		name: &str,
		kind: Kind,
		limit: Option<Duration>,
		op: impl FnOnce(&mut dyn Vita) -> Result<R>,
	) -> Result<R> {
		let mut turn = self.console.turn(name, kind, limit, self.cancel.as_ref())?;
		let Some(vita) = turn.vita.as_deref_mut() else {
			return Err(Error::Disconnected(self.console.address.clone()));
		};
		let (console, cancel) = (Arc::clone(&self.console), self.cancel.clone());
		vita.set_access(self.access);
		vita.set_cancel(Some(Arc::new(move || {
			console.closed() || cancel.as_ref().is_some_and(|c| c())
		})));
		let result = op(vita);
		vita.set_cancel(None);
		turn.lost = matches!(result, Err(Error::Disconnected(_)));
		match result {
			Err(Error::Cancelled) if self.closed() => {
				Err(Error::Disconnected(format!("{} was unplugged", self.console.address)))
			}
			result => result,
		}
	}

	fn small<R>(&self, name: &str, op: impl FnOnce(&mut dyn Vita) -> Result<R>) -> Result<R> {
		self.turn(name, Kind::Small, Some(self.console.wait), op)
	}
}

impl Drop for Handle {
	fn drop(&mut self) {
		if !lock(&self.console.state).held.iter().any(|(h, _)| *h == self.id) {
			return;
		}
		// The client is gone, so its check must not end this. It waits even for a long upload: a button that stays down
		// is worse than a thread that waits.
		self.cancel = None;
		let released = self.turn("release the input of a closed connection", Kind::Small, None, |v| {
			v.run(&self.console.release(self.id)).map(drop)
		});
		if let Err(e) = released
			&& !self.closed()
		{
			warn!("{}: an input may still be held down: {e}", self.console.address);
		}
	}
}

impl Vita for Handle {
	fn info(&mut self) -> Result<Info> {
		self.small("info", |v| v.info())
	}

	fn list(&mut self, dir: &VitaPath) -> Result<Vec<Entry>> {
		self.small(&format!("list {dir}"), |v| v.list(dir))
	}

	fn stat(&mut self, path: &VitaPath) -> Result<Entry> {
		self.small(&format!("stat {path}"), |v| v.stat(path))
	}

	fn read(&mut self, path: &VitaPath, offset: u64, len: u64, sink: &mut dyn Write) -> Result<u64> {
		self.turn(&format!("read {path}"), Kind::Read, Some(self.console.wait), |v| {
			v.read(path, offset, len, sink)
		})
	}

	fn write(
		&mut self,
		path: &VitaPath,
		size: u64,
		source: &mut dyn Read,
		options: WriteOptions,
		progress: &mut dyn FnMut(Progress),
	) -> Result<()> {
		self.turn(&format!("write {path}"), Kind::Upload, Some(self.console.wait), |v| {
			// Nobody can let go of an input while the upload runs.
			if !lock(&self.console.state).held.is_empty() {
				v.run(&[Command::ReleaseAll])?;
				lock(&self.console.state).held.clear();
			}
			v.write(path, size, source, options, progress)
		})
	}

	fn mkdir(&mut self, path: &VitaPath) -> Result<()> {
		self.small(&format!("mkdir {path}"), |v| v.mkdir(path))
	}

	fn remove(&mut self, path: &VitaPath) -> Result<()> {
		self.small(&format!("remove {path}"), |v| v.remove(path))
	}

	fn rename(&mut self, from: &VitaPath, to: &VitaPath) -> Result<()> {
		self.small(&format!("rename {from} to {to}"), |v| v.rename(from, to))
	}

	fn replace(&mut self, from: &VitaPath, to: &VitaPath) -> Result<()> {
		self.small(&format!("replace {to} by {from}"), |v| v.replace(from, to))
	}

	fn run(&mut self, commands: &[Command]) -> Result<String> {
		let input = |c: &Command| matches!(c, Command::Press(_) | Command::Release(_) | Command::ReleaseAll);
		let kind = if commands.iter().all(input) {
			Kind::Live
		} else {
			Kind::Small
		};
		let name = commands.first().map_or_else(|| "run".into(), |c| format!("run {c}"));
		self.turn(&name, kind, Some(self.console.wait), |v| {
			let result = v.run(commands);
			self.console.note(self.id, commands, result.is_ok());
			result
		})
	}

	fn set_access(&mut self, access: Access) {
		self.access = access;
	}

	fn set_cancel(&mut self, cancel: Option<Cancel>) {
		self.cancel = cancel;
	}
}

#[cfg(all(test, feature = "sim"))]
mod tests {
	use vita_link::Device;
	use vita_link::sim::{Memory, State};

	use super::*;

	/// An unplug can come at any moment of the end of an operation. The port must be free after it in any case.
	#[test]
	fn a_closed_console_takes_no_connection_back() {
		let console = Console::new("test", Duration::from_secs(1));
		let mut vita: Box<dyn Vita> = Box::new(Device::new(Memory::new(State::new())));
		let info = vita.info().unwrap();
		console.ready(vita, info);
		let turn = console.turn("test", Kind::Small, None, None).unwrap();
		let state = lock(&console.state);
		std::thread::scope(|s| {
			s.spawn(|| drop(turn));
			// It waits for the lock now, and `close` has just had it.
			std::thread::sleep(Duration::from_millis(50));
			console.closed.store(true, Ordering::SeqCst);
			drop(state);
		});
		assert!(lock(&console.state).vita.is_none());
	}
}
