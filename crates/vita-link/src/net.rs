//! VitaCompanion over Wi-Fi: commands on port 1338, files over FTP on port 1337. `docs/network.md` has the details.
//!
//! VitaCompanion has no login and no encryption: use it only on a trusted network.

mod find;
mod ftp;

use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::thread;
use std::time::{Duration, Instant};

pub use find::{Found, find};
use ftp::{Ftp, wire};

use crate::error::{Error, Result};
use crate::transport::Transport;
use crate::types::{Cancel, Entry, Link};

/// Longest wait for what a console in reach does at once: a connection, an answer without work.
const SOON: Duration = Duration::from_secs(5);
/// The console cuts a reply at 65535 bytes.
const MAX_REPLY: usize = 1 << 16;
/// Bytes moved at once; the console uses the same.
const CHUNK: usize = 64 * 1024;
/// `REST` takes no more.
const MAX_OFFSET: u64 = i32::MAX as u64;

/// Where VitaCompanion listens and how long to wait for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
	/// The port for commands.
	pub command_port: u16,
	/// The port for files.
	pub ftp_port: u16,
	/// Longest silence of the console before an operation fails.
	pub timeout: Duration,
}

impl Default for Settings {
	/// VitaCompanion's own ports, and more than the 15 s after which the console itself gives up and says why.
	fn default() -> Self {
		Self {
			command_port: 1338,
			ftp_port: 1337,
			timeout: Duration::from_secs(20),
		}
	}
}

/// VitaCompanion on the network. A lost FTP connection is opened again by the next operation.
pub struct Net {
	ip: IpAddr,
	settings: Settings,
	version: (u32, u32),
	wait: Wait,
	ftp: Option<Ftp>,
}

impl Net {
	/// Connect to a console by its address, e.g. `192.168.1.20`, or its name in the network.
	pub fn connect(address: &str) -> Result<Self> {
		Self::connect_with(address, Settings::default())
	}

	/// Connect to other ports, or with another patience.
	pub fn connect_with(address: &str, settings: Settings) -> Result<Self> {
		let ip = resolve(address)?;
		let wait = Wait {
			limit: settings.timeout,
			cancel: None,
		};
		let reply = match exchange((ip, settings.command_port).into(), "version", &wait.brief()) {
			Err(Error::Timeout(_)) => {
				return Err(Error::Busy(format!(
					"VitaCompanion at {ip} does not answer; a long command may still run, so try again"
				)));
			}
			Err(Error::Disconnected(why)) => return Err(no_commands(ip, &settings, &wait.brief(), &why)),
			reply => reply?,
		};
		let version = match reply.trim().strip_prefix("vitacompanion ") {
			Some(v) => v,
			None if reply.starts_with("Error: Unknown command") => {
				return Err(Error::Unsupported(format!(
					"VitaCompanion at {ip} is older than 1.06; install the newest one"
				)));
			}
			None => {
				let start: String = reply.chars().take(60).collect();
				return Err(Error::Protocol(format!("{ip} is not VitaCompanion; it says {start:?}")));
			}
		};
		let number = |s: Option<&str>| s.and_then(|n| n.parse().ok()).unwrap_or(0);
		let mut parts = version.split('.');
		Ok(Self {
			ip,
			settings,
			version: (number(parts.next()), number(parts.next())),
			wait,
			ftp: None,
		})
	}

	/// Work in the FTP session. It is opened when there is none, and closed once an answer is missing: a late one would
	/// be taken for the answer to the next command.
	fn ftp<T>(&mut self, work: impl FnOnce(&mut Ftp, &Wait) -> Result<T>) -> Result<T> {
		let wait = &self.wait;
		self.ftp.take_if(|s| !s.alive(wait));
		let mut session = match self.ftp.take() {
			Some(session) => session,
			None => Ftp::open((self.ip, self.settings.ftp_port).into(), wait)?,
		};
		let result = work(&mut session, wait);
		if !session.broken {
			self.ftp = Some(session);
		}
		result
	}

	/// FTP has one text for every reason, so look at the console for the right one.
	fn explain(&mut self, error: Error, path: &str, wanted: Wanted) -> Error {
		let Error::Refused(text) = error else {
			return error;
		};
		match self.stat(path) {
			Ok(_) if wanted == Wanted::Nothing => Error::AlreadyExists(path.into()),
			Ok(e) if e.is_dir && wanted != Wanted::Folder => Error::IsDirectory(path.into()),
			Ok(e) if !e.is_dir && wanted == Wanted::Folder => Error::NotDirectory(path.into()),
			Err(Error::NotFound(_)) if matches!(wanted, Wanted::Nothing | Wanted::Target) => {
				let end = path.rfind('/').or_else(|| path.find(':').map(|i| i + 1));
				let parent = &path[..end.unwrap_or(path.len())];
				match self.stat(parent) {
					Ok(e) if !e.is_dir => Error::NotDirectory(parent.into()),
					Err(e @ Error::NotFound(_)) => e,
					_ => Error::Refused(format!("{path}: {text}")),
				}
			}
			Err(e @ Error::NotFound(_)) => e,
			_ => Error::Refused(format!("{path}: {text}")),
		}
	}
}

/// What an operation needed at its path.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Wanted {
	File,
	Folder,
	/// A file, or a name that is free.
	Target,
	/// A name that is free.
	Nothing,
}

impl Transport for Net {
	fn link(&self) -> Link {
		Link::Net
	}

	fn address(&self) -> String {
		self.ip.to_string()
	}

	/// 1.13 takes 2304 commands in a line and older ones 32. Both limits hold for the shortest command, `help`.
	fn max_command(&self) -> usize {
		if self.version >= (1, 13) { 13_000 } else { 190 }
	}

	fn list(&mut self, path: &str) -> Result<Vec<Entry>> {
		let verb = format!("MLSD {}", wire(path)?);
		self.ftp(|ftp, wait| ftp.listing(&verb, wait))
			.map_err(|e| self.explain(e, path, Wanted::Folder))
	}

	fn stat(&mut self, path: &str) -> Result<Entry> {
		// The console itself names a partition's root without the slash.
		let verb = format!("MLST {}", wire(path)?.trim_end_matches('/'));
		let reply = self.ftp(|ftp, wait| ftp.ask(&verb, 2, wait)).map_err(|e| match e {
			Error::Refused(_) => Error::NotFound(path.into()),
			e => e,
		})?;
		let mut entry = reply
			.lines()
			.nth(1)
			.and_then(|l| ftp::entry(l.trim_start()))
			.ok_or_else(|| Error::Protocol(format!("{path} is described as {reply:?}")))?;
		let name = path.trim_end_matches(['/', ':']);
		entry.name = name.rsplit(['/', ':']).next().unwrap_or(name).to_owned();
		Ok(entry)
	}

	fn get(&mut self, path: &str, offset: u64, len: u64, sink: &mut dyn Write) -> Result<u64> {
		if offset > MAX_OFFSET {
			return Err(Error::Unsupported(format!(
				"reading {path} from beyond 2 GiB over Wi-Fi; use USB"
			)));
		}
		let verb = format!("RETR {}", wire(path)?);
		self.ftp(|ftp, wait| ftp.download(&verb, offset, len, sink, wait))
			.map_err(|e| self.explain(e, path, Wanted::File))
	}

	fn put(&mut self, path: &str, size: u64, source: &mut dyn Read, sent: &mut dyn FnMut(u64)) -> Result<()> {
		let target = wire(path)?;
		self.ftp(|ftp, wait| ftp.upload(&target, size, source, sent, wait))
			.map_err(|e| match e {
				Error::Damaged(_) => Error::Damaged(path.into()),
				Error::StorageFull(_) => Error::StorageFull(format!("{path} (the console stopped the upload)")),
				e => self.explain(e, path, Wanted::Target),
			})
	}

	fn mkdir(&mut self, path: &str) -> Result<()> {
		let verb = format!("MKD {}", wire(path)?);
		self.ftp(|ftp, wait| ftp.change(&verb, wait))
			.map_err(|e| self.explain(e, path, Wanted::Nothing))
	}

	fn remove(&mut self, path: &str) -> Result<()> {
		let is_dir = self.stat(path)?.is_dir;
		let verb = format!("{} {}", if is_dir { "RMD" } else { "DELE" }, wire(path)?);
		self.ftp(|ftp, wait| ftp.change(&verb, wait)).map_err(|e| match e {
			Error::Refused(text) if text.contains("not empty") => Error::NotEmpty(path.into()),
			Error::Refused(text) => Error::Refused(format!("{path}: {text}")),
			e => e,
		})
	}

	fn rename(&mut self, from: &str, to: &str) -> Result<()> {
		if from.split(':').next() != to.split(':').next() {
			return Err(Error::CrossPartition(format!("{from} to {to}")));
		}
		let (source, target) = (format!("RNFR {}", wire(from)?), format!("RNTO {}", wire(to)?));
		self.ftp(|ftp, wait| ftp.ask(&source, 3, wait)).map_err(|e| match e {
			Error::Refused(_) => Error::NotFound(from.into()),
			e => e,
		})?;
		self.ftp(|ftp, wait| ftp.change(&target, wait))
			.map_err(|e| self.explain(e, to, Wanted::Nothing))
	}

	fn command(&mut self, line: &str, wait: Duration) -> Result<String> {
		let wait = Wait {
			limit: self.wait.limit + wait,
			cancel: self.wait.cancel.clone(),
		};
		exchange((self.ip, self.settings.command_port).into(), line, &wait)
	}

	fn set_cancel(&mut self, cancel: Option<Cancel>) {
		self.wait.cancel = cancel;
	}
}

/// The console has IPv4 only.
fn resolve(address: &str) -> Result<IpAddr> {
	(address.trim(), 0)
		.to_socket_addrs()
		.map_err(|e| Error::Disconnected(format!("{address:?} is not an address in this network: {e}")))?
		.map(|a| a.ip())
		.find(IpAddr::is_ipv4)
		.ok_or_else(|| Error::Disconnected(format!("{address:?} has no IPv4 address")))
}

/// Why nothing takes commands at `ip`: another FTP server there tells more.
fn no_commands(ip: IpAddr, settings: &Settings, wait: &Wait, why: &str) -> Error {
	// Only a hint: a console in reach answers at once, and the user has waited already.
	let hint = wait.until(Instant::now() + Duration::from_secs(1));
	match Ftp::banner((ip, settings.ftp_port).into(), &hint) {
		Ok(b) if b.contains("FTPVita") => Error::Unsupported(format!(
			"{ip} runs only VitaShell's FTP server; install VitaCompanion \
			 (https://github.com/devnoname120/vitacompanion) and restart the console"
		)),
		Ok(b) if b.contains("VitaCompanion") => Error::Disconnected(format!(
			"VitaCompanion at {ip} takes files but no commands; restart the console"
		)),
		_ => Error::Disconnected(format!(
			"no VitaCompanion at {ip} ({why}); is the console on, awake and in this network?"
		)),
	}
}

/// One request of the command port: one connection, one line, one reply. Only a clean end makes the reply whole.
fn exchange(address: SocketAddr, line: &str, wait: &Wait) -> Result<String> {
	let mut socket = Socket::open(address, wait)?;
	socket.write_all(format!("{line}\n").as_bytes(), wait)?;
	let end = Instant::now() + wait.limit;
	let mut reply = Vec::new();
	let mut buf = [0; 4096];
	loop {
		match socket.read(&mut buf, &wait.until(end))? {
			0 if reply.is_empty() => {
				return Err(Error::Disconnected(format!("{address} closed without an answer")));
			}
			0 => return Ok(String::from_utf8_lossy(&reply).into_owned()),
			n => reply.extend_from_slice(&buf[..n]),
		}
		if reply.len() > MAX_REPLY {
			return Err(Error::Protocol(format!("{address} sends more than a reply can hold")));
		}
	}
}

/// How long to wait for the console, and the caller's way out.
#[derive(Clone)]
struct Wait {
	limit: Duration,
	cancel: Option<Cancel>,
}

impl Wait {
	/// For an answer that comes at once.
	fn brief(&self) -> Self {
		Self {
			limit: self.limit.min(SOON),
			cancel: self.cancel.clone(),
		}
	}

	/// For what must be finished after a cancel too.
	fn firm(&self) -> Self {
		Self {
			limit: self.limit,
			cancel: None,
		}
	}

	/// For one more step of something that must be over at `end`.
	fn until(&self, end: Instant) -> Self {
		Self {
			limit: self.limit.min(end.saturating_duration_since(Instant::now())),
			cancel: self.cancel.clone(),
		}
	}

	fn check(&self) -> Result<()> {
		if self.cancel.as_ref().is_some_and(|c| c()) {
			return Err(Error::Cancelled);
		}
		Ok(())
	}

	/// Repeat `io` until it does something.
	fn on<T>(&self, mut io: impl FnMut() -> io::Result<T>) -> Result<T> {
		let start = Instant::now();
		loop {
			if self.cancel.as_ref().is_some_and(|c| c()) {
				return Err(Error::Cancelled);
			}
			match io() {
				Ok(done) => return Ok(done),
				Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
				Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
					let waited = start.elapsed();
					if waited >= self.limit {
						return Err(Error::Timeout(format!("nothing for {} s", self.limit.as_secs_f32())));
					}
					// An eighth of the time so far: quick answers stay quick, long waits cost nothing.
					thread::sleep((waited / 8).clamp(Duration::from_micros(100), Duration::from_millis(20)));
				}
				Err(e) => return Err(Error::Disconnected(e.to_string())),
			}
		}
	}
}

/// A non-blocking connection: a blocking send that times out on Windows does not tell how much it sent.
struct Socket(TcpStream);

impl Socket {
	fn open(address: SocketAddr, wait: &Wait) -> Result<Self> {
		if wait.cancel.as_ref().is_some_and(|c| c()) {
			return Err(Error::Cancelled);
		}
		TcpStream::connect_timeout(&address, wait.limit.min(SOON))
			.and_then(|s| s.set_nonblocking(true).map(|()| Self(s)))
			.map_err(|e| Error::Disconnected(format!("{address}: {e}")))
	}

	/// 0 is the end.
	fn read(&mut self, buf: &mut [u8], wait: &Wait) -> Result<usize> {
		wait.on(|| self.0.read(buf))
	}

	fn write_all(&mut self, mut data: &[u8], wait: &Wait) -> Result<()> {
		while !data.is_empty() {
			let n = wait.on(|| self.0.write(data))?;
			data = &data[n..];
		}
		Ok(())
	}
}
