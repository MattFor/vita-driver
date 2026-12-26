//! The simulated console on the network: the command port and FTP of VitaCompanion 1.13 on free ports of this machine.
//!
//! It knows only the FTP verbs that [`crate::net`] sends, and answers 502 to the others.

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use super::{Node, State, code};
use crate::net::Settings;

/// The console's own limit on a silent connection.
const PATIENCE: Duration = Duration::from_secs(15);
const MAX_CLIENTS: usize = 8;
const MAX_TRANSFERS: usize = 4;
const CHUNK: usize = 64 * 1024;

/// What goes wrong.
#[derive(Debug, Clone, Default)]
pub struct Faults {
	/// The data connection of a transfer ends after this many bytes. For an upload the console takes that as the end of
	/// the file.
	pub cut: Option<usize>,
	/// A transfer stops after this many bytes, and its connection stays open.
	pub stall: Option<usize>,
	/// Answers to give in place of the right ones: a verb and the line. Each is used once.
	pub replies: Vec<(&'static str, &'static str)>,
	/// The command port sends half of its reply and resets the connection.
	pub reset: bool,
	/// Be VitaCompanion 1.04: no `version`, `MLSD` or `MLST`, and the banner that VitaShell has too.
	pub old: bool,
}

#[derive(Default)]
struct Shared {
	faults: Mutex<Faults>,
	/// Every FTP line received.
	log: Mutex<Vec<String>>,
	clients: Mutex<HashMap<SocketAddr, TcpStream>>,
	/// Paths in transfer, and whether each is an upload.
	transfers: Mutex<Vec<(String, bool)>>,
	stop: AtomicBool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
	mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The running servers; they end when this is dropped.
pub struct Server {
	shared: Arc<Shared>,
	command_port: u16,
	ftp_port: u16,
}

impl Server {
	/// Serve `state`.
	pub fn start(state: State) -> io::Result<Self> {
		let commands = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
		let ftp = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
		let server = Self {
			shared: Arc::default(),
			command_port: commands.local_addr()?.port(),
			ftp_port: ftp.local_addr()?.port(),
		};
		let (shared, files) = (server.shared.clone(), state.clone());
		thread::spawn(move || {
			// One at a time, as on the console.
			for stream in connections(&commands, &shared) {
				let _ = run_line(&shared, &state, stream);
			}
		});
		let shared = server.shared.clone();
		thread::spawn(move || {
			for mut stream in connections(&ftp, &shared) {
				let (Ok(peer), Ok(copy)) = (stream.peer_addr(), stream.try_clone()) else {
					continue;
				};
				if lock(&shared.clients).len() >= MAX_CLIENTS {
					let _ = stream.write_all(b"421 Too many FTP clients.\r\n");
					continue;
				}
				lock(&shared.clients).insert(peer, copy);
				let (shared, files) = (shared.clone(), files.clone());
				thread::spawn(move || {
					let _ = Client::new(&shared, &files, stream).serve();
					lock(&shared.clients).remove(&peer);
				});
			}
		});
		Ok(server)
	}

	/// How to reach it at `127.0.0.1`.
	pub fn settings(&self) -> Settings {
		Settings {
			command_port: self.command_port,
			ftp_port: self.ftp_port,
			..Settings::default()
		}
	}

	/// Look at or change the faults.
	pub fn faults(&self) -> MutexGuard<'_, Faults> {
		lock(&self.shared.faults)
	}

	/// Take the FTP lines received so far.
	pub fn ftp_log(&self) -> Vec<String> {
		std::mem::take(&mut lock(&self.shared.log))
	}

	/// FTP clients connected now.
	pub fn clients(&self) -> usize {
		lock(&self.shared.clients).len()
	}

	/// End every FTP connection, as when Wi-Fi drops for a moment.
	pub fn disconnect(&self) {
		// Forgotten here, because on Windows this does not wake the thread that reads from it.
		for (_, stream) in lock(&self.shared.clients).drain() {
			let _ = stream.shutdown(Shutdown::Both);
		}
	}
}

impl Drop for Server {
	fn drop(&mut self) {
		self.shared.stop.store(true, Ordering::Relaxed);
		self.disconnect();
		// Wake the threads that wait for a connection.
		for port in [self.command_port, self.ftp_port] {
			let _ = TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, port).into(), Duration::from_secs(1));
		}
	}
}

fn connections(listener: &TcpListener, shared: &Shared) -> impl Iterator<Item = TcpStream> {
	listener
		.incoming()
		.take_while(|_| !shared.stop.load(Ordering::Relaxed))
		.flatten()
}

fn run_line(shared: &Shared, state: &State, mut stream: TcpStream) -> io::Result<()> {
	stream.set_read_timeout(Some(PATIENCE))?;
	if lock(&shared.faults).reset {
		// Closing with unread data resets the connection.
		stream.read_exact(&mut [0])?;
		return stream.write_all(b"vitacomp");
	}
	let mut line = Vec::new();
	let mut byte = [0];
	while stream.read(&mut byte)? == 1 && !b"\r\n".contains(&byte[0]) {
		line.push(byte[0]);
	}
	let line = String::from_utf8_lossy(&line);
	let reply = if lock(&shared.faults).old && line.contains("version") {
		"Error: Unknown command.\n".to_owned()
	} else {
		state.lock().exec(&line)
	};
	stream.write_all(reply.as_bytes())
}

struct Client<'a> {
	shared: &'a Shared,
	state: &'a State,
	control: TcpStream,
	passive: Option<TcpListener>,
	ascii: bool,
	offset: usize,
	rename: Option<String>,
}

impl<'a> Client<'a> {
	fn new(shared: &'a Shared, state: &'a State, control: TcpStream) -> Self {
		Self {
			shared,
			state,
			control,
			passive: None,
			ascii: true,
			offset: 0,
			rename: None,
		}
	}

	fn say(&mut self, line: &str) -> io::Result<()> {
		self.control.write_all(format!("{line}\r\n").as_bytes())
	}

	fn faults(&self) -> Faults {
		lock(&self.shared.faults).clone()
	}

	/// The answer a test wants for this verb.
	fn planned(&self, verb: &str) -> Option<&'static str> {
		let mut faults = lock(&self.shared.faults);
		let at = faults.replies.iter().position(|(v, _)| *v == verb)?;
		Some(faults.replies.remove(at).1)
	}

	fn serve(&mut self) -> io::Result<()> {
		self.say(if self.faults().old {
			"220 FTPVita Server ready."
		} else {
			"220 VitaCompanion Server ready."
		})?;
		let mut lines = BufReader::new(self.control.try_clone()?);
		let mut line = String::new();
		while lines.read_line(&mut line)? > 0 {
			let text = line.trim_end_matches(['\r', '\n']).to_owned();
			line.clear();
			lock(&self.shared.log).push(text.clone());
			let (verb, arg) = text.split_once(' ').unwrap_or((&text, ""));
			let verb = verb.to_uppercase();
			let reply = match self.planned(&verb) {
				Some(reply) => reply.to_owned(),
				None => self.answer(&verb, arg.trim())?,
			};
			self.say(&reply)?;
			if verb == "QUIT" {
				break;
			}
		}
		Ok(())
	}

	/// Do a verb and return the last line of its answer.
	fn answer(&mut self, verb: &str, arg: &str) -> io::Result<String> {
		// Without the first slash a path is relative to a folder that this client never sets: it matches nothing.
		let path = arg.strip_prefix('/').unwrap_or("?:").to_owned();
		let ok = |done: Result<(), i32>, yes: &str, no: &str| if done.is_ok() { yes } else { no }.to_owned();
		Ok(match verb {
			"NOOP" => "200 No operation ;)".into(),
			"QUIT" => "221 Goodbye senpai :'(".into(),
			"TYPE" if arg == "A" || arg == "I" => {
				self.ascii = arg == "A";
				format!("200 Type set to {arg}.")
			}
			"TYPE" => "504 Unsupported TYPE parameters.".into(),
			"PASV" => {
				let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
				let [high, low] = listener.local_addr()?.port().to_be_bytes();
				self.passive = Some(listener);
				// Not reachable: the right address is the one the client already uses.
				format!("227 Entering Passive Mode (192,0,2,1,{high},{low})")
			}
			"REST" => match arg.parse::<i32>() {
				Ok(n) if n >= 0 => {
					self.offset = n as usize;
					format!("350 Resuming at {n}")
				}
				_ => "501 Invalid restart offset.".into(),
			},
			"MLST" | "MLSD" if self.faults().old => "502 Sorry, command not implemented. :(".into(),
			"MLST" => {
				let facts = self.state.lock().get(&path).map(facts);
				match facts {
					Ok(facts) => {
						self.say("250-Listing follows.")?;
						self.say(&format!(" {facts} {arg}"))?;
						"250 End.".into()
					}
					Err(_) => "550 Path not found.".into(),
				}
			}
			"MLSD" => self.listing(&path)?,
			"RETR" | "STOR" => self.transfer(&path, verb == "STOR")?,
			"SIZE" => match self.state.lock().get(&path) {
				Err(_) => "550 The file doesn't exist.".into(),
				Ok(Node { data: None, .. }) => "550 SIZE requires a regular file.".into(),
				Ok(Node { data: Some(d), .. }) if self.ascii => format!("213 {}", encode(d).len()),
				Ok(Node { data: Some(d), .. }) => format!("213 {}", d.len()),
			},
			"DELE" => {
				let mut c = self.state.lock();
				let done = c.read(&path).map(drop).and_then(|()| c.remove(&path));
				ok(done, "250 File deleted.", "550 Could not delete the file.")
			}
			"RMD" => {
				let mut c = self.state.lock();
				match c.list(&path).map(drop).and_then(|()| c.remove(&path)) {
					Err(code::ENOTEMPTY) => "550 Directory is not empty.".into(),
					done => ok(done, "250 Directory deleted.", "550 Could not delete the directory."),
				}
			}
			"MKD" => ok(
				self.state.lock().mkdir(&path),
				&format!("257 \"{arg}\" created."),
				"550 Could not create the directory.",
			),
			"RNFR" => {
				let found = self.state.lock().get(&path).map(drop);
				self.rename = found.is_ok().then_some(path);
				ok(
					found,
					"350 I need the destination name b0ss.",
					"550 The file doesn't exist.",
				)
			}
			"RNTO" => match self.rename.take() {
				Some(from) => ok(
					self.state.lock().rename(&from, &path),
					"250 Rename completed.",
					"550 Error renaming the file.",
				),
				None => "503 RNFR required before RNTO.".into(),
			},
			_ => "502 Sorry, command not implemented. :(".into(),
		})
	}

	/// Take the data connection that the client must have opened by now.
	fn accept(&mut self) -> io::Result<Option<TcpStream>> {
		let Some(listener) = self.passive.take() else {
			return Ok(None);
		};
		listener.set_nonblocking(true)?;
		let start = Instant::now();
		while start.elapsed() < PATIENCE && !self.shared.stop.load(Ordering::Relaxed) {
			if let Ok((stream, _)) = listener.accept() {
				stream.set_nonblocking(false)?;
				stream.set_read_timeout(Some(PATIENCE))?;
				stream.set_write_timeout(Some(PATIENCE))?;
				return Ok(Some(stream));
			}
			thread::sleep(Duration::from_millis(1));
		}
		Ok(None)
	}

	/// Send `bytes` with the faults that are set; `false` when they did not all go out.
	fn send(&self, data: &mut TcpStream, bytes: &[u8]) -> bool {
		let faults = self.faults();
		let limit = faults.cut.or(faults.stall).unwrap_or(usize::MAX);
		let sent = data.write_all(&bytes[..bytes.len().min(limit)]).is_ok();
		if faults.stall.is_some() {
			// Until the client gives up.
			let _ = data.read(&mut [0]);
			return false;
		}
		sent && bytes.len() <= limit
	}

	/// `MLSD`. Unlike a file transfer it answers 150 before it takes the data connection.
	fn listing(&mut self, path: &str) -> io::Result<String> {
		let listing = self.state.lock().list(path).map(|nodes| {
			nodes
				.iter()
				.map(|n| {
					let name = n.path.rsplit(['/', ':']).next().unwrap_or_default();
					format!("{} {name}\r\n", facts(n))
				})
				.collect::<String>()
		});
		let Ok(listing) = listing else {
			return Ok("550 Invalid directory.".into());
		};
		self.say("150 Opening data connection for MLSD.")?;
		let Some(mut data) = self.accept()? else {
			return Ok("425 Cannot open data connection.".into());
		};
		Ok(if self.send(&mut data, listing.as_bytes()) {
			"226 MLSD completed."
		} else {
			"426 Connection closed; transfer aborted."
		}
		.into())
	}

	/// `RETR` or `STOR`, in one of the slots that binary transfers share.
	fn transfer(&mut self, path: &str, upload: bool) -> io::Result<String> {
		let offset = std::mem::take(&mut self.offset);
		let entry = (path.to_lowercase(), upload);
		if !self.ascii {
			let mut transfers = lock(&self.shared.transfers);
			let refusal = if transfers.iter().any(|(p, writes)| *p == entry.0 && (upload || *writes)) {
				Some("450 File busy.")
			} else if transfers.len() >= MAX_TRANSFERS {
				Some("450 Transfer slot unavailable; retry later.")
			} else {
				None
			};
			if let Some(refusal) = refusal {
				self.passive = None;
				return Ok(refusal.into());
			}
			transfers.push(entry.clone());
		}
		let result = if upload {
			self.store(path)
		} else {
			self.retrieve(path, offset)
		};
		let mut transfers = lock(&self.shared.transfers);
		if let Some(at) = transfers.iter().position(|t| *t == entry) {
			transfers.remove(at);
		}
		result.map(str::to_owned)
	}

	fn retrieve(&mut self, path: &str, offset: usize) -> io::Result<&'static str> {
		let Ok(file) = self.state.lock().read(path).map(<[u8]>::to_vec) else {
			return Ok("550 File not found.");
		};
		let part = file.get(offset..).unwrap_or_default();
		let bytes = if self.ascii { encode(part) } else { part.to_vec() };
		let Some(mut data) = self.accept()? else {
			return Ok("425 Cannot open data connection.");
		};
		self.say("150 Opening Image mode data transfer.")?;
		Ok(if self.send(&mut data, &bytes) {
			"226 Transfer completed."
		} else {
			"426 Connection closed; transfer aborted."
		})
	}

	fn store(&mut self, path: &str) -> io::Result<&'static str> {
		// Opening empties the file.
		if self.state.lock().write(path, Vec::new()).is_err() {
			return Ok("550 File not found.");
		}
		let Some(mut data) = self.accept()? else {
			let _ = self.state.lock().remove(path);
			return Ok("425 Cannot open data connection.");
		};
		self.say("150 Opening Image mode data transfer.")?;
		let faults = self.faults();
		let limit = faults.cut.or(faults.stall).unwrap_or(usize::MAX);
		let mut bytes = Vec::new();
		let mut buf = vec![0; CHUNK];
		// A clean end of the connection is the end of the file, however many bytes came.
		let ended = loop {
			if faults.stall == Some(bytes.len()) {
				// Until the client gives up, which shows on the control connection.
				let _ = self.control.set_read_timeout(Some(PATIENCE));
				let _ = self.control.peek(&mut [0]);
				let _ = self.control.set_read_timeout(None);
				break false;
			}
			match data.read(&mut buf[..CHUNK.min(limit - bytes.len())]) {
				Ok(0) => break true,
				Ok(n) => bytes.extend_from_slice(&buf[..n]),
				Err(_) => break false,
			}
			if bytes.len() as u64 > self.state.lock().free {
				break false;
			}
		};
		if self.ascii {
			bytes = decode(&bytes);
		}
		let mut c = self.state.lock();
		if ended && c.write(path, bytes).is_ok() {
			return Ok("226 Transfer completed.");
		}
		let _ = c.remove(path);
		Ok("426 Connection closed; transfer aborted.")
	}
}

/// The facts of `MLSD` and `MLST`; the name follows after a space.
fn facts(node: &Node) -> String {
	let (days, time) = (node.modified.div_euclid(86_400), node.modified.rem_euclid(86_400));
	// The date, by whole years and then whole months from 1970.
	let (mut year, mut day) = (1970, days);
	let leap = |y: i64| y % 4 == 0 && y % 100 != 0 || y % 400 == 0;
	while day >= 365 + i64::from(leap(year)) {
		day -= 365 + i64::from(leap(year));
		year += 1;
	}
	let mut month = 1;
	for length in [31, 28 + i64::from(leap(year)), 31, 30, 31, 30, 31, 31, 30, 31, 30] {
		if day < length {
			break;
		}
		day -= length;
		month += 1;
	}
	let kind = match &node.data {
		None => "dir".to_owned(),
		Some(d) => format!("file;size={}", d.len()),
	};
	format!(
		"type={kind};modify={year:04}{month:02}{:02}{:02}{:02}{:02};",
		day + 1,
		time / 3600,
		time / 60 % 60,
		time % 60
	)
}

/// ASCII mode on the way out: a line end becomes CR LF, and a lone CR gets a NUL.
fn encode(bytes: &[u8]) -> Vec<u8> {
	let mut out = Vec::with_capacity(bytes.len());
	for (i, b) in bytes.iter().enumerate() {
		match b {
			b'\n' if i == 0 || bytes[i - 1] != b'\r' => out.extend(b"\r\n"),
			b'\r' if bytes.get(i + 1) != Some(&b'\n') => out.extend(b"\r\0"),
			b => out.push(*b),
		}
	}
	out
}

/// ASCII mode on the way in.
fn decode(bytes: &[u8]) -> Vec<u8> {
	let mut out = Vec::with_capacity(bytes.len());
	for (i, b) in bytes.iter().enumerate() {
		match b {
			b'\r' if bytes.get(i + 1) == Some(&b'\n') => {}
			b'\0' if i > 0 && bytes[i - 1] == b'\r' => {}
			b => out.push(*b),
		}
	}
	out
}
