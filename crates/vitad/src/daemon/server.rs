//! The socket: one thread for each client.

use std::collections::BTreeMap;
use std::io::{self, ErrorKind, Read};
use std::net::Shutdown;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use log::{debug, info, warn};
use serde::Serialize;
use serde_json::{Value, json};
use vita_link::{Access, Cancel, Error, Progress, Result, Vita};

use super::console::{Handle, lock};
use super::{END, Shared, remove_file};
use crate::proto::{self, Fault, MAX_DATA, MAX_REQUEST, PROTO, Reply, Request, TICK, within};
use crate::socket;

/// Clients at once.
const MAX_CLIENTS: usize = 64;
/// How long a new client may take to say hello.
const HELLO_TIME: Duration = Duration::from_secs(5);
/// How long a client may take for a result; the console is free meanwhile.
const TAKE_TIME: Duration = Duration::from_secs(30);
/// How long a client may take for a sign of life; the console waits for it.
const NOTE_TIME: Duration = Duration::from_secs(2);
/// How long an upload waits for the client's next data. VitaCompanion gives up after 5 s without any.
const DATA_TIME: Duration = Duration::from_secs(4);
/// The time between two progress messages.
const PROGRESS: Duration = Duration::from_millis(100);
/// The silence after which a client hears that its operation still runs.
const ALIVE: Duration = Duration::from_secs(1);

type Clients = Arc<Mutex<BTreeMap<u64, Arc<UnixStream>>>>;

pub(super) struct Server {
	path: PathBuf,
	/// The socket that was made at `path`.
	identity: Option<(u64, u64)>,
	shared: Arc<Shared>,
	clients: Clients,
	accept: Option<JoinHandle<()>>,
}

impl Server {
	/// Listen at `path`. The caller holds the daemon's lock, so a socket that is there belongs to a dead daemon.
	pub(super) fn start(path: &Path, shared: Arc<Shared>) -> io::Result<Self> {
		remove_file(path)?;
		let listener = UnixListener::bind(path)
			.map_err(|e| io::Error::new(e.kind(), format!("cannot listen at {}: {e}", path.display())))?;
		std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
		let identity = socket::identity(path);
		let clients = Clients::default();
		let (its_shared, its_clients) = (Arc::clone(&shared), Arc::clone(&clients));
		let accept = thread::Builder::new()
			.name("accept".into())
			.spawn(move || accept(&listener, &its_shared, &its_clients))?;
		info!("listening at {}", path.display());
		Ok(Self {
			path: path.to_owned(),
			identity,
			shared,
			clients,
			accept: Some(accept),
		})
	}

	/// Tells whether the socket is still where programs look for it.
	pub(super) fn reachable(&self) -> impl Fn() -> bool + Send + use<> {
		let (path, identity) = (self.path.clone(), self.identity);
		move || identity.is_some() && socket::identity(&path) == identity
	}

	/// Close every connection and remove the socket.
	pub(super) fn stop(&mut self) {
		debug_assert!(self.shared.stopping());
		// Another socket at this path belongs to another daemon.
		if self.reachable()() {
			// `accept` has no timeout; a connection wakes it, and it sees that the daemon stops.
			if let Some(accept) = self.accept.take()
				&& UnixStream::connect(&self.path).is_ok()
			{
				let _ = accept.join();
			}
			let _ = remove_file(&self.path);
		}
		for stream in lock(&self.clients).values() {
			let _ = stream.shutdown(Shutdown::Both);
		}
		let since = Instant::now();
		while !lock(&self.clients).is_empty() && since.elapsed() < END {
			thread::sleep(Duration::from_millis(5));
		}
	}
}

fn accept(listener: &UnixListener, shared: &Arc<Shared>, clients: &Clients) {
	for id in 0.. {
		let started = listener.accept().and_then(|(stream, _)| {
			if shared.stopping() {
				return Ok(());
			}
			let (me, uid) = (nix::unistd::getuid().as_raw(), socket::peer_uid(&stream)?);
			if uid != me {
				warn!("refused a connection of user {uid}");
				return Ok(());
			}
			let stream = Arc::new(stream);
			let mut open = lock(clients);
			let full = open.len() >= MAX_CLIENTS;
			open.insert(id, Arc::clone(&stream));
			let (shared, its_clients) = (Arc::clone(shared), Arc::clone(clients));
			let client = move || {
				serve(stream, &shared, full);
				lock(&its_clients).remove(&id);
			};
			thread::Builder::new()
				.name("client".into())
				.spawn(client)
				.inspect_err(|_| drop(open.remove(&id)))
				.map(drop)
		});
		if shared.stopping() {
			return;
		}
		if let Err(e) = started {
			warn!("cannot serve a client: {e}");
			// Out of file descriptors or threads: this would fail again at once.
			thread::sleep(Duration::from_millis(200));
		}
	}
}

/// The other end of a connection.
struct Peer {
	stream: Arc<UnixStream>,
	/// When it last got a message; `None` once it did not take one.
	heard: Mutex<Option<Instant>>,
}

impl Peer {
	fn send(&self, frame: &[u8], limit: Duration) -> Result<()> {
		self.send_after(Duration::ZERO, frame, limit)
	}

	/// Send, unless it got a message within `quiet`.
	fn send_after(&self, quiet: Duration, frame: &[u8], limit: Duration) -> Result<()> {
		let mut heard = lock(&self.heard);
		let last = heard.ok_or_else(|| Error::Disconnected("the client takes no messages".into()))?;
		if last.elapsed() < quiet {
			return Ok(());
		}
		let mut check = within(limit, "the client did not take a message");
		// Half a message is no message: whatever fails here ends the connection.
		*heard = None;
		proto::write_frame(&mut &*self.stream, frame, &mut check)?;
		*heard = Some(Instant::now());
		Ok(())
	}

	fn reply(&self, reply: &Reply) -> Result<()> {
		self.send(&proto::encode(reply)?, TAKE_TIME)
	}

	fn answer(&self, result: Result<Value>) -> Result<()> {
		self.reply(&match result {
			Ok(value) => Reply::Ok(value),
			Err(e) => Reply::Error(Fault::from(&e)),
		})
	}

	/// Tell the client something during an operation.
	fn note(&self, quiet: Duration, reply: &Reply) -> Result<()> {
		self.send_after(quiet, &proto::encode(reply)?, NOTE_TIME)
	}

	/// The next request; `None` when the client is done.
	fn request(&self, limit: Duration) -> Result<Option<Request>> {
		let mut check = within(limit, "no request came");
		proto::read_frame(&mut &*self.stream, MAX_REQUEST, &mut check)?
			.map(|frame| {
				serde_json::from_slice(&frame)
					.map_err(|e| Error::Protocol(format!("vitad does not understand the request: {e}")))
			})
			.transpose()
	}
}

fn serve(stream: Arc<UnixStream>, shared: &Arc<Shared>, full: bool) {
	let peer = Arc::new(Peer {
		stream,
		heard: Mutex::new(Some(Instant::now())),
	});
	if let Err(e) = Session::start(&peer, shared, full).and_then(|mut s| s.run()) {
		debug!("a connection ended: {e}");
		let _ = peer.answer(Err(e));
	}
	// The server holds the stream too, until this thread has ended.
	let _ = peer.stream.shutdown(Shutdown::Both);
}

/// One connection after its hello.
struct Session<'a> {
	peer: &'a Arc<Peer>,
	shared: &'a Arc<Shared>,
	target: Option<String>,
	access: Access,
	handle: Option<Handle>,
}

impl<'a> Session<'a> {
	fn start(peer: &'a Arc<Peer>, shared: &'a Arc<Shared>, full: bool) -> Result<Self> {
		peer.stream.set_read_timeout(Some(TICK))?;
		peer.stream.set_write_timeout(Some(TICK))?;
		let mine = env!("CARGO_PKG_VERSION");
		match peer.request(HELLO_TIME)? {
			Some(Request::Hello { proto: PROTO, .. }) if full => {
				return Err(Error::Busy(format!("vitad serves {MAX_CLIENTS} programs already")));
			}
			Some(Request::Hello { proto: PROTO, .. }) => {}
			Some(Request::Hello { proto, version }) => {
				let old = if proto < PROTO { "this program" } else { "vitad" };
				return Err(Error::Unsupported(format!(
					"vitad {mine} speaks protocol {PROTO} and this program ({version}) protocol {proto}; update {old} \
					 and start it again"
				)));
			}
			_ => return Err(Error::Protocol("the first message must be a hello".into())),
		}
		peer.answer(Ok(json!({"proto": PROTO, "version": mine})))?;
		Ok(Self {
			peer,
			shared,
			target: None,
			access: Access::Normal,
			handle: None,
		})
	}

	fn run(&mut self) -> Result<()> {
		loop {
			socket::wait_readable(&self.peer.stream);
			let Some(request) = self.peer.request(proto::FRAME_TIME)? else {
				return Ok(());
			};
			if !self.obey(request)? {
				return Ok(());
			}
		}
	}

	/// Ends an operation when its client is gone, and tells a client that waits long that it goes on.
	fn cancel(&self) -> Cancel {
		let peer = Arc::clone(self.peer);
		Arc::new(move || socket::hung_up(&peer.stream) || peer.note(ALIVE, &Reply::Alive {}).is_err())
	}

	/// The console of this connection. After a replug it is a new one.
	fn vita(&mut self) -> Result<&mut Handle> {
		if self.handle.as_ref().is_none_or(Handle::closed) {
			let cancel = self.cancel();
			let mut handle = self.shared.find(self.target.as_deref(), &cancel)?;
			handle.set_access(self.access);
			handle.set_cancel(Some(cancel));
			self.handle = Some(handle);
		}
		self.handle
			.as_mut()
			.ok_or_else(|| Error::Disconnected("no console".into()))
	}

	/// Do one request. `false`: it has its answer, but the connection cannot go on.
	fn obey(&mut self, request: Request) -> Result<bool> {
		let result = match request {
			Request::Hello { .. } => return Err(Error::Protocol("a second hello".into())),
			Request::Status => value(&self.shared.status()),
			Request::Use { target } => {
				(self.target, self.handle) = (target, None);
				self.vita().and_then(|_| value(&()))
			}
			Request::Access { system } => {
				self.access = if system { Access::System } else { Access::Normal };
				info!("a program may change system files: {system}");
				if let Some(handle) = &mut self.handle {
					handle.set_access(self.access);
				}
				value(&())
			}
			Request::Info => self.vita().and_then(|v| value(&v.info()?)),
			Request::List { path } => self.vita().and_then(|v| value(&v.list(&path)?)),
			Request::Stat { path } => self.vita().and_then(|v| value(&v.stat(&path)?)),
			Request::Mkdir { path } => self.vita().and_then(|v| value(&v.mkdir(&path)?)),
			Request::Remove { path } => self.vita().and_then(|v| value(&v.remove(&path)?)),
			Request::Rename { from, to } => self.vita().and_then(|v| value(&v.rename(&from, &to)?)),
			Request::Replace { from, to } => self.vita().and_then(|v| value(&v.replace(&from, &to)?)),
			Request::Run { commands } => self.vita().and_then(|v| value(&v.run(&commands)?)),
			Request::Read { len, .. } if len > MAX_DATA as u64 => Err(Error::Protocol(format!(
				"a read of {len} bytes; the limit is {MAX_DATA}"
			))),
			Request::Read { path, offset, len } => {
				let mut data = Vec::new();
				match self.vita().and_then(|v| v.read(&path, offset, len, &mut data)) {
					Ok(_) => {
						self.peer.answer(Ok(Value::Null))?;
						for part in data.chunks(MAX_DATA).chain([&[][..]]) {
							self.peer.send(part, TAKE_TIME)?;
						}
						return Ok(true);
					}
					Err(e) => Err(e),
				}
			}
			Request::Write { path, size, options } => {
				let peer = Arc::clone(self.peer);
				let mut upload = Upload::new(&peer.stream, size);
				let mut progress = |p: Progress| {
					let quiet = if p.done < p.total { PROGRESS } else { Duration::ZERO };
					// A client that takes no messages ends the operation through its cancel check.
					let _ = peer.note(quiet, &Reply::Progress(p));
				};
				let result = self
					.vita()
					.and_then(|v| value(&v.write(&path, size, &mut upload, options, &mut progress)?));
				peer.answer(result)?;
				return Ok(upload.skip_rest());
			}
		};
		self.peer.answer(result)?;
		Ok(true)
	}
}

fn value(result: &impl Serialize) -> Result<Value> {
	serde_json::to_value(result).map_err(|e| Error::Protocol(format!("cannot write a reply: {e}")))
}

/// The contents of a file on their way from a client to the console.
struct Upload<'a> {
	stream: &'a UnixStream,
	frame: Vec<u8>,
	/// How much of `frame` the console has.
	at: usize,
	/// Bytes that no frame has brought yet.
	left: u64,
	/// The empty frame came.
	ended: bool,
	/// The stream is out of step.
	broken: bool,
	/// How long the console has waited for the next [`Upload::STEP`] bytes, and how many of them came.
	waited: Duration,
	came: usize,
}

impl<'a> Upload<'a> {
	fn new(stream: &'a UnixStream, size: u64) -> Self {
		Self {
			stream,
			frame: Vec::new(),
			at: 0,
			left: size,
			ended: false,
			broken: false,
			waited: Duration::ZERO,
			came: 0,
		}
	}

	/// This much must come within [`DATA_TIME`]: the console takes an upload in chunks of this size.
	const STEP: usize = 64 << 10;

	fn next(&mut self) -> Result<()> {
		// Any error here leaves the stream out of step.
		self.broken = true;
		let (since, left) = (Instant::now(), DATA_TIME.saturating_sub(self.waited));
		let mut check = within(left, "the program sent no data");
		let frame = proto::read_frame_within(&mut self.stream, MAX_DATA, &mut check, left)?
			.ok_or_else(|| Error::Disconnected("the program ended during its upload".into()))?;
		(self.waited, self.came) = (self.waited + since.elapsed(), self.came + frame.len());
		if self.came >= Self::STEP {
			(self.waited, self.came) = (Duration::ZERO, 0);
		}
		self.left = self
			.left
			.checked_sub(frame.len() as u64)
			.ok_or_else(|| Error::Protocol("more data than the size of the file".into()))?;
		(self.ended, self.broken) = (frame.is_empty(), false);
		(self.frame, self.at) = (frame, 0);
		Ok(())
	}

	/// Read what the client still sends after the end of the operation; it stops as soon as it sees the reply. `false`:
	/// the stream is out of step.
	fn skip_rest(&mut self) -> bool {
		while !self.ended && !self.broken {
			let _ = self.next();
		}
		!self.broken
	}
}

impl Read for Upload<'_> {
	fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
		if self.at == self.frame.len() && !self.ended && !self.broken && self.left > 0 {
			self.next().map_err(io::Error::other)?;
			if self.ended {
				return Err(io::Error::new(
					ErrorKind::UnexpectedEof,
					"the program gave up its upload",
				));
			}
		}
		let n = (&self.frame[self.at..]).read(buf)?;
		self.at += n;
		Ok(n)
	}
}
