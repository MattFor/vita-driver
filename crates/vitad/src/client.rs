//! A console through the daemon.

use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde_json::Value;
use vita_link::{Access, Cancel, Command, Entry, Error, Info, Progress, Result, Vita, VitaPath, WriteOptions};

use crate::proto::{self, Fault, MAX_DATA, MAX_REPLY, PROTO, Reply, Request, Status, TICK, within};
use crate::socket;

/// How long the daemon may take for its first answer.
const HELLO_TIME: Duration = Duration::from_secs(5);
/// How long the daemon may be silent during an operation. It says every second that it is alive, except in the few
/// steps of an upload that nothing may interrupt.
const SILENCE: Duration = Duration::from_secs(300);
/// How much of an upload goes out at once: small enough for a cancel to be seen soon.
const CHUNK: usize = 64 << 10;
/// How long a read that has begun waits for another program's upload.
const PATIENCE: Duration = Duration::from_secs(600);

/// A console that the daemon shares. When a connection breaks or an operation is cancelled, the next operation connects
/// again.
pub struct Client {
	socket: PathBuf,
	wire: Option<Wire>,
	target: Option<String>,
	access: Access,
	cancel: Option<Cancel>,
}

/// One connection. Dropping it cancels what the daemon does for it.
struct Wire {
	stream: UnixStream,
	cancel: Option<Cancel>,
}

/// What the daemon says an operation came to. The connection is good for the next one in both cases.
type Outcome = std::result::Result<Value, Fault>;

impl Wire {
	/// `None` when no daemon listens.
	fn open(socket: &Path, cancel: Option<Cancel>) -> Result<Option<Self>> {
		let stream = match UnixStream::connect(socket) {
			Ok(stream) => stream,
			Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => return Ok(None),
			Err(e) => {
				return Err(Error::Disconnected(format!(
					"cannot reach vitad at {}: {e}",
					socket.display()
				)));
			}
		};
		stream.set_read_timeout(Some(TICK))?;
		stream.set_write_timeout(Some(TICK))?;
		let wire = Self { stream, cancel };
		wire.request(&Request::Hello {
			proto: PROTO,
			version: env!("CARGO_PKG_VERSION").into(),
		})?;
		wire.outcome(HELLO_TIME, &mut |_| {})??;
		Ok(Some(wire))
	}

	/// The check of a wait: the caller's cancel, and a limit.
	fn check(&self, limit: Duration) -> impl FnMut() -> Result<()> {
		let mut limit = within(limit, "vitad did not answer");
		move || {
			if self.cancel.as_ref().is_some_and(|c| c()) {
				return Err(Error::Cancelled);
			}
			limit()
		}
	}

	fn send(&self, data: &[u8]) -> Result<()> {
		proto::write_frame(&mut &self.stream, data, &mut self.check(SILENCE))
	}

	fn request(&self, request: &Request) -> Result<()> {
		self.send(&proto::encode(request)?)
	}

	fn frame(&self, max: usize, limit: Duration) -> Result<Vec<u8>> {
		proto::read_frame(&mut &self.stream, max, &mut self.check(limit))?
			.ok_or_else(|| Error::Disconnected("vitad closed the connection".into()))
	}

	/// The next message, if it ends the operation.
	fn next(&self, limit: Duration, progress: &mut dyn FnMut(Progress)) -> Result<Option<Outcome>> {
		match serde_json::from_slice(&self.frame(MAX_REPLY, limit)?) {
			Ok(Reply::Ok(value)) => Ok(Some(Ok(value))),
			Ok(Reply::Error(fault)) => Ok(Some(Err(fault))),
			Ok(Reply::Progress(p)) => {
				progress(p);
				Ok(None)
			}
			Ok(Reply::Alive {}) => Ok(None),
			Err(e) => Err(unreadable(&e)),
		}
	}

	fn outcome(&self, limit: Duration, progress: &mut dyn FnMut(Progress)) -> Result<Outcome> {
		loop {
			if let Some(outcome) = self.next(limit, progress)? {
				return Ok(outcome);
			}
		}
	}
}

fn unreadable(e: &serde_json::Error) -> Error {
	Error::Protocol(format!("vitad sent something this program does not understand: {e}"))
}

fn decode<T: DeserializeOwned>(value: Value) -> Result<T> {
	serde_json::from_value(value).map_err(|e| unreadable(&e))
}

/// Fill `buf` from the caller's file; fewer bytes mean that it ended.
fn fill(source: &mut dyn Read, buf: &mut [u8]) -> io::Result<usize> {
	let mut n = 0;
	while n < buf.len() {
		match source.read(&mut buf[n..]) {
			Ok(0) => break,
			Ok(k) => n += k,
			Err(e) if e.kind() == ErrorKind::Interrupted => {}
			Err(e) => return Err(e),
		}
	}
	Ok(n)
}

impl Client {
	/// Use a console of the daemon at `socket`; `None` when no daemon listens there.
	#[doc(hidden)]
	pub fn open(socket: &Path, target: Option<&str>) -> Result<Option<Self>> {
		Self::open_with(socket, target, None)
	}

	/// The same; `cancel` ends the wait for the console.
	#[doc(hidden)]
	pub fn open_with(socket: &Path, target: Option<&str>, cancel: Option<Cancel>) -> Result<Option<Self>> {
		let mut client = Self {
			socket: socket.to_owned(),
			wire: None,
			target: target.map(str::to_owned),
			access: Access::Normal,
			cancel,
		};
		let found = client.dial()?;
		client.set_cancel(None);
		Ok(found.then_some(client))
	}

	/// [`Client::open_with`] at the socket of this user's daemon.
	pub(crate) fn find(target: Option<&str>, cancel: Option<Cancel>) -> Result<Option<Self>> {
		match own_socket()? {
			Some(socket) => Self::open_with(&socket, target, cancel),
			None => Ok(None),
		}
	}

	/// See [`crate::status`].
	pub(crate) fn status() -> Result<Option<Status>> {
		match own_socket()? {
			Some(socket) => Self::status_at(&socket),
			None => Ok(None),
		}
	}

	/// The status of the daemon at `socket`; `None` when no daemon listens there.
	#[doc(hidden)]
	pub fn status_at(socket: &Path) -> Result<Option<Status>> {
		let Some(wire) = Wire::open(socket, None)? else {
			return Ok(None);
		};
		wire.request(&Request::Status)?;
		decode(wire.outcome(HELLO_TIME, &mut |_| {})??).map(Some)
	}

	/// Make sure that there is a connection with the console and access of this client; `false` without a daemon.
	fn dial(&mut self) -> Result<bool> {
		if self.wire.as_ref().is_some_and(|w| !socket::hung_up(&w.stream)) {
			return Ok(true);
		}
		self.wire = None;
		let Some(wire) = Wire::open(&self.socket, self.cancel.clone())? else {
			return Ok(false);
		};
		wire.request(&Request::Use {
			target: self.target.clone(),
		})?;
		wire.outcome(SILENCE, &mut |_| {})??;
		if self.access == Access::System {
			wire.request(&Request::Access { system: true })?;
			wire.outcome(HELLO_TIME, &mut |_| {})??;
		}
		self.wire = Some(wire);
		Ok(true)
	}

	/// Run one operation. When `talk` fails the connection is out of step or its operation is cancelled: it is closed.
	fn exchange(&mut self, request: &Request, talk: impl FnOnce(&Wire) -> Result<Outcome>) -> Result<Value> {
		self.dial()?;
		let Some(wire) = self.wire.take() else {
			return Err(Error::Disconnected("vitad has stopped; start it again".into()));
		};
		wire.request(request)?;
		let outcome = talk(&wire)?;
		self.wire = Some(wire);
		outcome.map_err(Error::from)
	}

	fn ask<T: DeserializeOwned>(&mut self, request: &Request) -> Result<T> {
		decode(self.exchange(request, |wire| wire.outcome(SILENCE, &mut |_| {}))?)
	}

	/// Read one range.
	fn range(&mut self, path: &VitaPath, offset: u64, len: u64) -> Result<Vec<u8>> {
		let mut data = Vec::new();
		let request = Request::Read {
			path: path.clone(),
			offset,
			len,
		};
		self.exchange(&request, |wire| {
			let outcome = wire.outcome(SILENCE, &mut |_| {})?;
			while outcome.is_ok() {
				let part = wire.frame(MAX_DATA, SILENCE)?;
				if part.is_empty() {
					break;
				}
				data.extend_from_slice(&part);
				if data.len() as u64 > len {
					return Err(Error::Protocol("vitad sent more than was asked for".into()));
				}
			}
			Ok(outcome)
		})?;
		Ok(data)
	}
}

/// The socket of this user's daemon, if there is one.
fn own_socket() -> Result<Option<PathBuf>> {
	let Some(folder) = socket::folder() else {
		return Ok(None);
	};
	let path = socket::socket(&folder);
	if !path.exists() {
		return Ok(None);
	}
	socket::check_private(&folder).map_err(|e| Error::Disconnected(format!("vitad's socket is not safe: {e}")))?;
	Ok(Some(path))
}

impl Vita for Client {
	fn info(&mut self) -> Result<Info> {
		self.ask(&Request::Info)
	}

	fn list(&mut self, dir: &VitaPath) -> Result<Vec<Entry>> {
		self.ask(&Request::List { path: dir.clone() })
	}

	fn stat(&mut self, path: &VitaPath) -> Result<Entry> {
		self.ask(&Request::Stat { path: path.clone() })
	}

	fn read(&mut self, path: &VitaPath, offset: u64, len: u64, sink: &mut dyn Write) -> Result<u64> {
		let mut done = 0;
		let mut since = Instant::now();
		while done < len {
			let want = (len - done).min(MAX_DATA as u64);
			let data = match self.range(path, offset.saturating_add(done), want) {
				// Other programs get their turn between two ranges. A read that has begun outlasts a long one.
				Err(Error::Busy(_)) if done > 0 && since.elapsed() < PATIENCE => {
					thread::sleep(TICK);
					continue;
				}
				range => range?,
			};
			sink.write_all(&data)?;
			done += data.len() as u64;
			since = Instant::now();
			if (data.len() as u64) < want {
				break;
			}
		}
		Ok(done)
	}

	fn write(
		&mut self,
		path: &VitaPath,
		size: u64,
		source: &mut dyn Read,
		options: WriteOptions,
		progress: &mut dyn FnMut(Progress),
	) -> Result<()> {
		let mut failed = None;
		let request = Request::Write {
			path: path.clone(),
			size,
			options,
		};
		let result = self.exchange(&request, |wire| {
			let mut buf = vec![0; CHUNK];
			let mut left = size;
			while left > 0 {
				let part = &mut buf[..left.min(CHUNK as u64) as usize];
				let short = || io::Error::new(ErrorKind::UnexpectedEof, format!("the source of {path} ended early"));
				failed = match fill(source, part) {
					Ok(n) if n == part.len() => None,
					Ok(_) => Some(short()),
					Err(e) => Some(e),
				};
				if failed.is_some() {
					break;
				}
				while socket::readable(&wire.stream) {
					if let Some(outcome) = wire.next(SILENCE, progress)? {
						// It failed early. The empty frame says that no more data comes; the daemon may be gone already.
						let _ = wire.send(&[]);
						return Ok(outcome);
					}
				}
				wire.send(part)?;
				left -= part.len() as u64;
			}
			wire.send(&[])?;
			wire.outcome(SILENCE, progress)
		});
		match failed {
			Some(e) => Err(e.into()),
			None => result.map(drop),
		}
	}

	fn mkdir(&mut self, path: &VitaPath) -> Result<()> {
		self.ask(&Request::Mkdir { path: path.clone() })
	}

	fn remove(&mut self, path: &VitaPath) -> Result<()> {
		self.ask(&Request::Remove { path: path.clone() })
	}

	fn rename(&mut self, from: &VitaPath, to: &VitaPath) -> Result<()> {
		self.ask(&Request::Rename {
			from: from.clone(),
			to: to.clone(),
		})
	}

	fn replace(&mut self, from: &VitaPath, to: &VitaPath) -> Result<()> {
		self.ask(&Request::Replace {
			from: from.clone(),
			to: to.clone(),
		})
	}

	fn run(&mut self, commands: &[Command]) -> Result<String> {
		self.ask(&Request::Run {
			commands: commands.to_vec(),
		})
	}

	fn set_access(&mut self, access: Access) {
		// The next operation asks for it on a new connection.
		if access != self.access {
			self.access = access;
			self.wire = None;
		}
	}

	fn set_cancel(&mut self, cancel: Option<Cancel>) {
		if let Some(wire) = &mut self.wire {
			wire.cancel.clone_from(&cancel);
		}
		self.cancel = cancel;
	}
}
