//! VitaCompanion over its USB serial port. `docs/protocol.md` describes the protocol.

mod port;

use std::hash::{BuildHasher, RandomState};
use std::io::{ErrorKind, Read, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use port::serial;
pub use port::{Mode, Port, Watch, ports, watch};

use crate::error::{Error, Result};
use crate::path::MAX_PATH;
use crate::transport::Transport;
use crate::types::{Cancel, Entry, Link};

/// A request, an acknowledgement, and the unit of upload data.
const BLOCK: usize = 512;
/// The console sends data in pieces of this size and wants an acknowledgement for each.
const PIECE: usize = 10 * BLOCK;
/// The console receives an upload in chunks of this size.
const CHUNK: usize = 64 * 1024;
const REPLY: usize = 32;

/// The console first builds a listing or a command's text in its heap, which is 1 MiB.
const MAX_TEXT: u64 = 1 << 20;

/// The longest single wait, so that the cancel check runs often.
const SLICE: Duration = Duration::from_millis(100);

/// Until the console answers; its own longest step is a 15 s write.
const ANSWER: Duration = Duration::from_secs(20);
/// Until it answers a `stat`, which may be asked again without harm.
const STAT: Duration = Duration::from_secs(5);
/// Until the next piece of data.
const DATA: Duration = Duration::from_secs(10);
/// Until an upload is in place; deleting a large old file takes long.
const PLACED: Duration = Duration::from_secs(60);
/// The console ends an upload after 5 s without data.
const PUT_ENDS: Duration = Duration::from_secs(6);
/// The longest pause in an upload that still leaves the next chunk time to arrive.
const PUT_PAUSE: Duration = Duration::from_secs(4);
const PING: Duration = Duration::from_millis(1500);
const QUIET: Duration = Duration::from_millis(200);
/// Until the last ping; with its reply, 25 s.
const RESYNC: Duration = Duration::from_secs(23);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
	Ping,
	Command,
	Get,
	Put,
	List,
	Stat,
	Mkdir,
	Delete,
	Rename,
}

/// A stream of bytes to a console and back. A read or write that takes too long is [`ErrorKind::TimedOut`]; a read of
/// 0 bytes means that the console is gone.
pub trait Pipe: Read + Write + Send {
	/// Set the longest time of one read and of one write.
	fn set_timeout(&mut self, limit: Duration) -> std::io::Result<()>;

	/// Throw away what was written and not sent yet. Linux waits up to 30 s for it when a port is closed, also at the end
	/// of the process.
	fn discard_output(&mut self) {}
}

/// What the console may still be doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
	/// It waits for a request.
	Ready,
	/// An operation did not end cleanly.
	Lost,
	/// An upload stopped at this time; until the console gives up, everything sent becomes part of the file.
	Cut(Instant),
}

/// The folder for what the running programs of this user share: the mark of an upload, and the socket of `vitad`. `None`
/// on Linux without a login session.
#[doc(hidden)]
pub fn runtime_folder() -> Option<PathBuf> {
	#[cfg(windows)]
	return Some(std::env::temp_dir());
	#[cfg(not(windows))]
	{
		use std::os::unix::fs::MetadataExt;
		let set = |name| std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute());
		// It belongs to the user of this process.
		let session = || {
			let uid = std::fs::metadata("/proc/self").ok()?.uid();
			Some(PathBuf::from(format!("/run/user/{uid}"))).filter(|p| p.is_dir())
		};
		set("XDG_RUNTIME_DIR").or_else(|| {
			// macOS has no `XDG_RUNTIME_DIR`; its `TMPDIR` belongs to the user alone.
			if cfg!(target_os = "macos") {
				set("TMPDIR")
			} else {
				session()
			}
		})
	}
}

/// A console on the USB cable. After an error other than [`Error::Disconnected`] it can be used again: the next
/// operation first makes sure that the console listens, which can take 25 s.
pub struct Usb {
	pipe: Box<dyn Pipe>,
	address: String,
	haste: u32,
	/// Exists while an upload runs, so that the next program knows when this one died in it.
	note: PathBuf,
	phase: Phase,
	sequence: u32,
	/// Received and not used yet.
	input: Vec<u8>,
	cancel: Option<Cancel>,
	/// Whether the running operation may be left before the console answered.
	stoppable: bool,
}

impl Usb {
	/// Open a console from [`ports`]. Takes up to 25 s when an earlier program left it in the middle of something, and
	/// 6 s more when that was an upload.
	pub fn open(port: &Port) -> Result<Self> {
		Self::open_with(port, None)
	}

	/// The same, and [`Error::Cancelled`] soon after `cancel` says so.
	pub fn open_with(port: &Port, cancel: Option<Cancel>) -> Result<Self> {
		let path = match (&port.path, port.mode) {
			(Some(path), _) => path,
			(None, Mode::ContentManager) => {
				return Err(Error::Disconnected(
					"it is in USB mode for Content Manager; send it `usb on` over Wi-Fi, or `usb auto` for every start"
						.into(),
				));
			}
			(None, Mode::VitastreamOnly) => {
				return Err(Error::Disconnected(
					"its vitastream has no serial port; that needs vitastream 2.4 without `serial=off`".into(),
				));
			}
			(None, _) => {
				return Err(Error::Disconnected(
					"its serial port is not ready yet; try again".into(),
				));
			}
		};
		Self::start(serial(path)?, path, 1, cancel)
	}

	/// Use a pipe to a console. `haste` divides every time limit: 1 for a real console, more for a simulated one.
	pub fn over(pipe: Box<dyn Pipe>, address: &str, haste: u32) -> Result<Self> {
		Self::start(pipe, address, haste, None)
	}

	fn start(pipe: Box<dyn Pipe>, address: &str, haste: u32, cancel: Option<Cancel>) -> Result<Self> {
		let folder = runtime_folder().unwrap_or_else(std::env::temp_dir);
		let note = folder.join(format!("vita-put-{}", address.replace(['/', '\\', ':'], "_")));
		let mut usb = Self {
			pipe,
			address: address.to_owned(),
			haste: haste.max(1),
			phase: if note.exists() {
				Phase::Cut(Instant::now())
			} else {
				Phase::Lost
			},
			note,
			// Replies to an earlier program must not fit.
			sequence: RandomState::new().hash_one(address) as u32,
			input: Vec::new(),
			cancel,
			stoppable: true,
		};
		usb.ready()?;
		usb.cancel = None;
		Ok(usb)
	}

	fn after(&self, limit: Duration) -> Instant {
		Instant::now() + limit / self.haste
	}

	fn gone(&self, why: impl std::fmt::Display) -> Error {
		Error::Disconnected(format!("{}: {why}", self.address))
	}

	fn cancelled(&self) -> bool {
		self.cancel.as_ref().is_some_and(|c| c())
	}

	/// Send bytes. The console sees where a call ends, so a request or an acknowledgement is one call.
	fn send(&mut self, data: &[u8]) -> Result<()> {
		self.send_within(data, ANSWER)
	}

	/// The same, with another limit for the time in which the console takes nothing.
	fn send_within(&mut self, mut data: &[u8], limit: Duration) -> Result<()> {
		let whole = data.len();
		let mut end = self.after(limit);
		while !data.is_empty() {
			self.pipe.set_timeout(SLICE).map_err(|e| self.gone(e))?;
			match self.pipe.write(data) {
				Ok(0) => return Err(self.gone("the cable or the console went away")),
				Ok(n) => {
					data = &data[n..];
					end = self.after(limit);
				}
				Err(e) if waited(&e) => {
					// Asked always, to show that the operation lives. A half-sent block helps nobody.
					if self.cancelled() && self.stoppable && data.len() == whole {
						return Err(Error::Cancelled);
					}
					if Instant::now() >= end {
						return Err(Error::Timeout(format!("{} takes no data", self.address)));
					}
				}
				Err(e) => return Err(self.gone(e)),
			}
		}
		Ok(())
	}

	/// Read once, for a moment at most and never past `end`. Tells whether anything came.
	fn receive(&mut self, end: Instant) -> Result<bool> {
		let limit = end.saturating_duration_since(Instant::now()).min(SLICE);
		self.pipe.set_timeout(limit).map_err(|e| self.gone(e))?;
		let mut buffer = [0; 16 * 1024];
		match self.pipe.read(&mut buffer) {
			Ok(0) => Err(self.gone("the cable or the console went away")),
			Ok(n) => {
				self.input.extend_from_slice(&buffer[..n]);
				Ok(true)
			}
			Err(e) if waited(&e) => Ok(false),
			Err(e) => Err(self.gone(e)),
		}
	}

	/// Wait until `input` holds `n` bytes.
	fn need(&mut self, n: usize, end: Instant) -> Result<()> {
		while self.input.len() < n {
			if !self.receive(end)? {
				if self.cancelled() && self.stoppable {
					return Err(self.stop(Error::Cancelled));
				}
				if Instant::now() >= end {
					return Err(Error::Timeout(self.address.clone()));
				}
			}
		}
		Ok(())
	}

	/// End a stream from the console early: a block that is no acknowledgement stops it at once, and an idle console
	/// ignores it.
	fn stop(&mut self, why: Error) -> Error {
		let _ = self.send(&[0; BLOCK]);
		why
	}

	/// Send a request and wait for its reply. The text is NUL-separated in the request.
	fn ask(&mut self, op: Op, text: &[&str], size: u64, offset: u64, limit: Duration) -> Result<(i32, u64)> {
		let name = text.first().copied().unwrap_or_default();
		let joined = text.join("\0");
		if joined.len() > MAX_PATH || text.iter().any(|t| t.contains('\0')) {
			return Err(Error::InvalidPath(format!(
				"{name:?} is too long for USB, or has a NUL"
			)));
		}
		self.sequence = self.sequence.wrapping_add(1);
		let mut block = [0; BLOCK];
		block[..4].copy_from_slice(b"VCU1");
		block[4..8].copy_from_slice(&self.sequence.to_le_bytes());
		block[8..12].copy_from_slice(&(op as u32).to_le_bytes());
		block[16..24].copy_from_slice(&size.to_le_bytes());
		block[24..32].copy_from_slice(&offset.to_le_bytes());
		block[32..32 + joined.len()].copy_from_slice(joined.as_bytes());
		self.phase = Phase::Lost;
		self.send_within(&block, if op == Op::Ping { limit } else { ANSWER })?;
		let end = self.after(limit);
		let (result, size) = self.reply(end).map_err(|e| match e {
			Error::Timeout(_) if op == Op::Ping => e,
			Error::Timeout(at) => Error::Timeout(format!("{op:?} {name:?} on {at}")),
			e => e,
		})?;
		if result < 0 {
			self.phase = Phase::Ready;
			return Err(Error::from_sce(result, name));
		}
		Ok((result, size))
	}

	/// The reply to the last request. Everything before it is left over from an earlier one.
	fn reply(&mut self, end: Instant) -> Result<(i32, u64)> {
		let mut start = *b"VCR1\0\0\0\0";
		start[4..].copy_from_slice(&self.sequence.to_le_bytes());
		loop {
			self.need(REPLY, end)?;
			if let Some(at) = self.input.windows(start.len()).position(|w| w == start) {
				self.input.drain(..at);
				self.need(REPLY, end)?;
				let mut result = [0; 4];
				let mut size = [0; 8];
				result.copy_from_slice(&self.input[8..12]);
				size.copy_from_slice(&self.input[16..24]);
				self.input.drain(..REPLY);
				return Ok((i32::from_le_bytes(result), u64::from_le_bytes(size)));
			}
			self.input.drain(..=self.input.len() - start.len());
			if Instant::now() >= end {
				return Err(Error::Timeout(self.address.clone()));
			}
		}
	}

	/// Throw away what comes until nothing came for `quiet`, at most until `end`.
	fn discard(&mut self, quiet: Duration, end: Instant) -> Result<()> {
		let mut until = Instant::now() + quiet;
		while Instant::now() < until.min(end) {
			if self.receive(until.min(end))? {
				until = Instant::now() + quiet;
			} else if self.cancelled() {
				return Err(Error::Cancelled);
			}
			self.input.clear();
		}
		self.input.clear();
		Ok(())
	}

	/// Before each operation: make sure that the console waits for a request.
	fn ready(&mut self) -> Result<()> {
		if self.cancelled() {
			return Err(Error::Cancelled);
		}
		self.stoppable = true;
		if let Phase::Cut(since) = self.phase {
			let end = since + PUT_ENDS / self.haste;
			self.discard(end.saturating_duration_since(Instant::now()), end)?;
			let _ = std::fs::remove_file(&self.note);
		}
		let end = self.after(RESYNC);
		while self.phase != Phase::Ready {
			self.discard(QUIET / self.haste, end)?;
			// The first ping can get lost: a console that still waits for an acknowledgement takes it for a wrong one.
			match self.ask(Op::Ping, &[], 0, 0, PING) {
				Ok(_) => self.phase = Phase::Ready,
				// On Linux a port with one ping that nobody took counts as full.
				Err(Error::Timeout(_)) if Instant::now() < end => self.pipe.discard_output(),
				Err(Error::Timeout(_)) => {
					return Err(Error::Disconnected(format!(
						"VitaCompanion on {} does not answer; check that the console is awake and runs version 1.13 or newer",
						self.address
					)));
				}
				Err(e) => return Err(e),
			}
		}
		Ok(())
	}

	/// Run something that may safely run twice, again when there was no answer: VitaCompanion 1.13 sometimes loses a
	/// request (its issue #34).
	fn retry<T>(&mut self, mut run: impl FnMut(&mut Self) -> Result<T>) -> Result<T> {
		let mut left = 2;
		loop {
			self.ready()?;
			match run(self) {
				Err(Error::Timeout(_)) if left > 0 => left -= 1,
				result => return result,
			}
		}
	}

	/// Run a change once: after a lost reply nobody knows whether it happened.
	fn change(&mut self, op: Op, text: &[&str]) -> Result<()> {
		self.ready()?;
		self.stoppable = false;
		self.ask(op, text, 0, 0, ANSWER)?;
		self.phase = Phase::Ready;
		Ok(())
	}

	/// Receive the `size` bytes that follow a reply.
	fn stream(&mut self, size: u64, sink: &mut dyn Write, done: &mut u64) -> Result<()> {
		let mut left = size;
		while left > 0 {
			let piece = left.min(PIECE as u64) as usize;
			self.need(piece, self.after(DATA))?;
			let mut ack = [0; BLOCK];
			ack[..4].copy_from_slice(b"VCA1");
			self.send(&ack)?;
			if let Err(e) = sink.write_all(&self.input[..piece]) {
				return Err(self.stop(e.into()));
			}
			self.input.drain(..piece);
			left -= piece as u64;
			*done += piece as u64;
			if left > 0 && self.cancelled() && self.stoppable {
				return Err(self.stop(Error::Cancelled));
			}
		}
		// A byte more, so that the last USB packet is a short one.
		if size > 0 && size.is_multiple_of(BLOCK as u64) {
			self.need(1, self.after(DATA))?;
			self.input.drain(..1);
		}
		self.phase = Phase::Ready;
		Ok(())
	}

	/// A listing or the text of a command.
	fn text(&mut self, op: Op, text: &str, limit: Duration) -> Result<Vec<u8>> {
		let (_, size) = self.ask(op, &[text], 0, 0, limit)?;
		if size > MAX_TEXT {
			return Err(Error::Protocol(format!("{size} bytes in answer to {op:?} {text:?}")));
		}
		let mut out = Vec::new();
		self.stream(size, &mut out, &mut 0)?;
		Ok(out)
	}

	/// Send upload data, in whole blocks. Only a request is one transfer of 512 bytes that starts with `VCU1`: a block of
	/// the file that starts the same goes as two transfers, which the upload joins.
	fn send_file(&mut self, data: &[u8]) -> Result<()> {
		// Leaves a short packet at both USB speeds, 512 and 64 bytes.
		const SPLIT: usize = 100;
		let mut from = 0;
		for at in (0..data.len()).step_by(BLOCK) {
			if data[at..].starts_with(b"VCU1") {
				self.send(&data[from..at])?;
				self.send(&data[at..at + SPLIT])?;
				self.send(&data[at + SPLIT..at + BLOCK])?;
				from = at + BLOCK;
			}
		}
		self.send(&data[from..])
	}

	fn upload(&mut self, path: &str, size: u64, source: &mut dyn Read, sent: &mut dyn FnMut(u64)) -> Result<()> {
		// One chunk is always read ahead, while the console stores the one before it.
		let mut chunk = vec![0; CHUNK];
		let mut len = next(source, &mut chunk, size)?;
		let _ = std::fs::File::create_new(&self.note);
		// Nothing before this reply: it would be part of the file.
		self.ask(Op::Put, &[path], size, 0, ANSWER)?;
		let mut done = 0;
		while done < size {
			// A reply before the end is an error: stop sending.
			if self.receive(Instant::now())? {
				break;
			}
			self.send_file(&chunk[..len.next_multiple_of(BLOCK)])?;
			let pause = Instant::now();
			done += len as u64;
			sent(done);
			if done < size {
				if self.cancelled() {
					return Err(self.give_up(Error::Cancelled));
				}
				len = match next(source, &mut chunk, size - done) {
					Ok(len) => len,
					Err(e) => return Err(self.give_up(e)),
				};
				if pause.elapsed() > PUT_PAUSE / self.haste {
					return Err(self.give_up(Error::Timeout(format!(
						"the source of the upload to {path} paused too long, and the console waits only 5 s"
					))));
				}
			}
		}
		let end = self.after(PLACED);
		let (result, _) = self.reply(end)?;
		self.phase = Phase::Ready;
		if result < 0 {
			Err(Error::from_sce(result, path))
		} else if done < size {
			Err(Error::Protocol(format!("the console ended the upload to {path} early")))
		} else {
			Ok(())
		}
	}

	/// End an upload early. Silence is the only way: the console waits 5 s, deletes its part and replies.
	fn give_up(&mut self, why: Error) -> Error {
		let end = self.after(PUT_ENDS + PUT_ENDS / 2);
		if self.reply(end).is_ok() {
			self.phase = Phase::Ready;
		}
		why
	}
}

impl Drop for Usb {
	fn drop(&mut self) {
		if self.phase != Phase::Ready {
			// A console that listens takes the last block in this time: it can be the one that stops a download.
			std::thread::sleep(SLICE);
			self.pipe.discard_output();
		}
	}
}

/// Fill `chunk` with the next of `left` bytes and zeros after them.
fn next(source: &mut dyn Read, chunk: &mut [u8], left: u64) -> Result<usize> {
	let len = left.min(CHUNK as u64) as usize;
	source.read_exact(&mut chunk[..len]).map_err(|e| match e.kind() {
		ErrorKind::UnexpectedEof => std::io::Error::new(e.kind(), "the source of the upload is shorter than announced"),
		_ => e,
	})?;
	chunk[len..].fill(0);
	Ok(len)
}

/// Whether an error only means that nothing happened yet.
fn waited(e: &std::io::Error) -> bool {
	matches!(
		e.kind(),
		ErrorKind::TimedOut | ErrorKind::WouldBlock | ErrorKind::Interrupted
	)
}

/// One line of a listing: `d` or `f`, the size and the name, with tabs between them.
fn entry(line: &[u8]) -> Option<Entry> {
	let line = String::from_utf8_lossy(line);
	let mut parts = line.splitn(3, '\t');
	let is_dir = match parts.next()? {
		"d" => true,
		"f" => false,
		_ => return None,
	};
	let size = parts.next()?.parse().ok()?;
	Some(Entry {
		name: parts.next()?.to_owned(),
		is_dir,
		size: if is_dir { 0 } else { size },
		modified: None,
	})
}

impl Transport for Usb {
	fn link(&self) -> Link {
		Link::Usb
	}

	fn address(&self) -> String {
		self.address.clone()
	}

	fn max_command(&self) -> usize {
		MAX_PATH
	}

	fn list(&mut self, path: &str) -> Result<Vec<Entry>> {
		let text = self.retry(|usb| usb.text(Op::List, path, ANSWER))?;
		text.split(|b| *b == b'\n')
			.filter(|l| !l.is_empty())
			.map(|l| entry(l).ok_or_else(|| Error::Protocol(format!("a broken listing of {path}"))))
			.collect()
	}

	fn stat(&mut self, path: &str) -> Result<Entry> {
		let (kind, size) = self.retry(|usb| {
			let answer = usb.ask(Op::Stat, &[path], 0, 0, STAT)?;
			usb.phase = Phase::Ready;
			Ok(answer)
		})?;
		Ok(Entry {
			name: path.rsplit(['/', ':']).next().unwrap_or_default().to_owned(),
			is_dir: kind == 1,
			size,
			modified: None,
		})
	}

	fn get(&mut self, path: &str, offset: u64, len: u64, sink: &mut dyn Write) -> Result<u64> {
		let mut done = 0;
		let mut total = None;
		self.retry(|usb| {
			// Only the end of the stream got lost. Asking for 0 bytes would mean all of them.
			if total == Some(done) {
				return Ok(());
			}
			let (_, size) = usb.ask(Op::Get, &[path], len - done, offset + done, ANSWER)?;
			if size > len - done || total.is_some_and(|t| t != done + size) {
				return Err(Error::Protocol(format!("{path} changed while it was read")));
			}
			total = Some(done + size);
			usb.stream(size, sink, &mut done)
		})?;
		Ok(done)
	}

	fn put(&mut self, path: &str, size: u64, source: &mut dyn Read, sent: &mut dyn FnMut(u64)) -> Result<()> {
		self.ready()?;
		self.stoppable = false;
		let result = self.upload(path, size, source, sent);
		if self.phase != Phase::Ready {
			self.phase = Phase::Cut(Instant::now());
		}
		// Without a cable the console ends the upload at once.
		if self.phase == Phase::Ready || matches!(result, Err(Error::Disconnected(_))) {
			let _ = std::fs::remove_file(&self.note);
		}
		result
	}

	fn mkdir(&mut self, path: &str) -> Result<()> {
		self.change(Op::Mkdir, &[path])
	}

	fn remove(&mut self, path: &str) -> Result<()> {
		self.change(Op::Delete, &[path])
	}

	fn rename(&mut self, from: &str, to: &str) -> Result<()> {
		self.change(Op::Rename, &[from, to]).map_err(|e| match e {
			Error::AlreadyExists(_) => Error::AlreadyExists(to.to_owned()),
			e => e,
		})
	}

	fn command(&mut self, line: &str, wait: Duration) -> Result<String> {
		self.ready()?;
		self.stoppable = false;
		// These take the link down, and their reply with it.
		let last = line
			.split(';')
			.any(|c| matches!(c.trim(), "usb off" | "usb video" | "reboot"));
		let limit = wait * self.haste + if last { STAT } else { ANSWER };
		match self.text(Op::Command, line, limit) {
			Err(Error::Timeout(_) | Error::Disconnected(_)) if last => Ok(String::new()),
			text => Ok(String::from_utf8_lossy(&text?).into_owned()),
		}
	}

	fn set_cancel(&mut self, cancel: Option<Cancel>) {
		self.cancel = cancel;
	}
}
