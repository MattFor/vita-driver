//! The socket protocol, shared by the daemon and its client.
//!
//! A frame is a big-endian `u32` and that many bytes. Requests and replies are one JSON object in a frame. The contents
//! of a file follow as frames of at most [`MAX_DATA`] bytes, and an empty frame ends them.
//!
//! A connection starts with `hello`. Then the client sends one request at a time and waits for its `ok` or `error`;
//! `progress` and `alive` may come before it. `use` picks the console, and `access` holds until the connection ends. A
//! client that wants to cancel closes the connection.

use std::io::{self, ErrorKind, Read, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use vita_link::{Command, Error, Info, Progress, Result, VitaPath, WriteOptions};

/// The version of the protocol. It changes only when an older side cannot ignore the difference.
pub const PROTO: u32 = 1;
/// The longest data frame, and the longest range of one `read`.
pub const MAX_DATA: usize = 1 << 20;
/// The longest request.
pub const MAX_REQUEST: usize = 1 << 20;
/// The longest reply: a listing of about 300,000 files.
pub const MAX_REPLY: usize = 32 << 20;
/// Once a frame has started, all of it must arrive within this.
pub const FRAME_TIME: Duration = Duration::from_secs(10);
/// The read and write timeout of a stream, and so the time between two checks.
pub const TICK: Duration = Duration::from_millis(50);

/// What a client asks for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
	/// The first message of a connection.
	Hello {
		/// [`PROTO`] of the client.
		proto: u32,
		/// The client's version, for the error text.
		version: String,
	},
	/// Describe the daemon: [`Status`].
	Status,
	/// Choose the console of this connection; a Wi-Fi console is connected first.
	Use {
		/// The serial device or network address; none is the only console.
		target: Option<String>,
	},
	/// Set what this connection may change.
	Access {
		/// System files too.
		system: bool,
	},
	/// [`vita_link::Vita::info`].
	Info,
	/// [`vita_link::Vita::list`].
	List {
		/// The folder.
		path: VitaPath,
	},
	/// [`vita_link::Vita::stat`].
	Stat {
		/// The file or folder.
		path: VitaPath,
	},
	/// [`vita_link::Vita::read`] of at most [`MAX_DATA`] bytes; the data follows `ok`.
	Read {
		/// The file.
		path: VitaPath,
		/// The first byte.
		offset: u64,
		/// How many bytes.
		len: u64,
	},
	/// [`vita_link::Vita::write`]; the data follows the request. An empty frame before `size` bytes gives up.
	Write {
		/// The file.
		path: VitaPath,
		/// Its size.
		size: u64,
		/// How to replace and check it.
		options: WriteOptions,
	},
	/// [`vita_link::Vita::mkdir`].
	Mkdir {
		/// The folder.
		path: VitaPath,
	},
	/// [`vita_link::Vita::remove`].
	Remove {
		/// The file or empty folder.
		path: VitaPath,
	},
	/// [`vita_link::Vita::rename`].
	Rename {
		/// The old path.
		from: VitaPath,
		/// The new path.
		to: VitaPath,
	},
	/// [`vita_link::Vita::replace`].
	Replace {
		/// The old path.
		from: VitaPath,
		/// The new path.
		to: VitaPath,
	},
	/// [`vita_link::Vita::run`]. When the connection ends, the daemon releases what it still holds down.
	Run {
		/// The chain.
		commands: Vec<Command>,
	},
}

/// What the daemon answers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
	/// An upload goes on.
	Progress(Progress),
	/// The operation still runs; sent when nothing else was for a second.
	Alive {},
	/// Done, with the result.
	Ok(Value),
	/// Failed.
	Error(Fault),
}

/// An [`Error`] on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fault {
	/// The name of the variant.
	pub kind: String,
	/// The text it holds.
	pub detail: String,
}

macro_rules! faults {
	($($name:ident)*) => {
		impl From<&Error> for Fault {
			fn from(e: &Error) -> Self {
				let (kind, detail) = match e {
					$(Error::$name(text) => (stringify!($name), text.clone()),)*
					Error::Cancelled => ("Cancelled", String::new()),
					Error::Io(e) => ("Io", e.to_string()),
					other => ("Protocol", other.to_string()),
				};
				Self { kind: kind.into(), detail }
			}
		}

		impl From<Fault> for Error {
			fn from(f: Fault) -> Self {
				match f.kind.as_str() {
					$(stringify!($name) => Error::$name(f.detail),)*
					"Cancelled" => Error::Cancelled,
					"Io" => Error::Io(io::Error::other(f.detail)),
					kind => Error::Protocol(format!("{kind}: {}", f.detail)),
				}
			}
		}
	};
}

faults! {
	NotFound AlreadyExists NotEmpty IsDirectory NotDirectory InvalidPath CrossPartition StorageFull NotAllowed Refused
	Unsupported Busy Damaged Protocol Timeout Disconnected PermissionDenied
}

/// The daemon and its consoles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
	/// The daemon's version.
	pub version: String,
	/// Every console it knows, by address.
	pub consoles: Vec<ConsoleStatus>,
	/// Files that were saved to a drive but never reached the console.
	pub failed_uploads: Vec<FailedUpload>,
}

/// One console of the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsoleStatus {
	/// The serial device or network address.
	pub address: String,
	/// What it told when it was connected; none until then, and while it does not answer.
	pub info: Option<Info>,
	/// Why it cannot be used at the moment.
	pub problem: Option<String>,
	/// The operation that runs, e.g. `read ux0:data/a`.
	pub running: Option<String>,
	/// How many operations wait for it.
	pub waiting: usize,
	/// Where it is mounted.
	pub mount: Option<PathBuf>,
}

/// A file of the drive that never reached the console.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedUpload {
	/// Where it belongs, e.g. `ux0:data/a`.
	pub path: String,
	/// The copy that was kept on this computer.
	pub file: PathBuf,
}

/// Called again and again during a wait; an error ends it.
pub type Check<'a> = &'a mut dyn FnMut() -> Result<()>;

/// A check that ends the wait after `limit`.
pub fn within(limit: Duration, what: &str) -> impl FnMut() -> Result<()> {
	let end = Instant::now() + limit;
	move || {
		if Instant::now() < end {
			Ok(())
		} else {
			Err(Error::Timeout(format!("{what} within {} s", limit.as_secs())))
		}
	}
}

/// `None` when the call only ran into the stream's timeout, which is the moment to look at the check again.
fn step(result: io::Result<usize>) -> Result<Option<usize>> {
	match result {
		Ok(n) => Ok(Some(n)),
		Err(e)
			if matches!(
				e.kind(),
				ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
			) =>
		{
			Ok(None)
		}
		Err(e) => Err(Error::Disconnected(format!("the socket failed: {e}"))),
	}
}

/// Fill `buf`; fewer bytes mean that the stream ended.
fn fill(r: &mut impl Read, buf: &mut [u8], check: Check<'_>) -> Result<usize> {
	let mut n = 0;
	while n < buf.len() {
		check()?;
		match step(r.read(&mut buf[n..]))? {
			Some(0) => break,
			Some(k) => n += k,
			None => {}
		}
	}
	Ok(n)
}

/// Read one frame of at most `max` bytes. `start` ends the wait for its first byte. `None`: the stream ended before it.
/// After an error the stream is out of step and must be closed.
pub fn read_frame(r: &mut impl Read, max: usize, start: Check<'_>) -> Result<Option<Vec<u8>>> {
	read_frame_within(r, max, start, FRAME_TIME)
}

/// [`read_frame`] with another limit for what follows the first byte.
pub fn read_frame_within(r: &mut impl Read, max: usize, start: Check<'_>, rest: Duration) -> Result<Option<Vec<u8>>> {
	let mut len = [0; 4];
	if fill(r, &mut len[..1], start)? == 0 {
		return Ok(None);
	}
	let cut = || Error::Disconnected("the socket was closed inside a message".into());
	let mut rest = within(rest, "the message did not arrive");
	if fill(r, &mut len[1..], &mut rest)? < 3 {
		return Err(cut());
	}
	let len = u32::from_be_bytes(len) as usize;
	if len > max {
		return Err(Error::Protocol(format!("a message of {len} bytes; the limit is {max}")));
	}
	let mut data = vec![0; len];
	if fill(r, &mut data, &mut rest)? < len {
		return Err(cut());
	}
	Ok(Some(data))
}

/// Write one frame. After an error the stream is out of step and must be closed.
pub fn write_frame(w: &mut impl Write, data: &[u8], check: Check<'_>) -> Result<()> {
	let len = u32::try_from(data.len()).map_err(|_| Error::Protocol("a message of more than 4 GiB".into()))?;
	for mut part in [&len.to_be_bytes()[..], data] {
		while !part.is_empty() {
			check()?;
			if let Some(n) = step(w.write(part))? {
				part = &part[n..];
			}
		}
	}
	Ok(())
}

/// A request or reply as the contents of a frame.
pub fn encode(message: &impl Serialize) -> Result<Vec<u8>> {
	serde_json::to_vec(message).map_err(|e| Error::Protocol(format!("cannot write a message: {e}")))
}

#[cfg(test)]
mod tests {
	use std::io::Cursor;

	use vita_link::command::{Button, Input};

	use super::*;

	/// Gives one byte and then a timeout, for ever.
	struct Trickle(bool);

	impl Read for Trickle {
		fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
			self.0 = !self.0;
			if self.0 {
				buf[0] = 0;
				Ok(1)
			} else {
				Err(ErrorKind::WouldBlock.into())
			}
		}
	}

	fn no_limit() -> impl FnMut() -> Result<()> {
		|| Ok(())
	}

	#[test]
	fn frames() {
		let mut wire = Vec::new();
		for data in [&b"abc"[..], b""] {
			write_frame(&mut wire, data, &mut no_limit()).unwrap();
		}
		assert_eq!(wire, b"\0\0\0\x03abc\0\0\0\0");
		let mut r = Cursor::new(&wire);
		assert_eq!(read_frame(&mut r, 3, &mut no_limit()).unwrap().unwrap(), b"abc");
		assert_eq!(read_frame(&mut r, 3, &mut no_limit()).unwrap().unwrap(), b"");
		assert!(read_frame(&mut r, 3, &mut no_limit()).unwrap().is_none());
		assert!(matches!(
			read_frame(&mut Cursor::new(&wire), 2, &mut no_limit()),
			Err(Error::Protocol(_))
		));
		for cut in 1..7 {
			let part = read_frame(&mut Cursor::new(&wire[..cut]), 3, &mut no_limit());
			assert!(matches!(part, Err(Error::Disconnected(_))), "{cut}");
		}
	}

	#[test]
	fn a_wait_ends_although_bytes_trickle_in() {
		let mut buf = vec![0; 1 << 30];
		let result = fill(
			&mut Trickle(false),
			&mut buf,
			&mut within(Duration::from_millis(5), "nothing came"),
		);
		assert!(matches!(result, Err(Error::Timeout(_))));
	}

	#[test]
	fn every_error_survives() {
		let text = || "x".to_owned();
		let all = [
			Error::NotFound(text()),
			Error::AlreadyExists(text()),
			Error::NotEmpty(text()),
			Error::IsDirectory(text()),
			Error::NotDirectory(text()),
			Error::InvalidPath(text()),
			Error::CrossPartition(text()),
			Error::StorageFull(text()),
			Error::NotAllowed(text()),
			Error::Refused(text()),
			Error::Unsupported(text()),
			Error::Busy(text()),
			Error::Damaged(text()),
			Error::Cancelled,
			Error::Protocol(text()),
			Error::Timeout(text()),
			Error::Disconnected(text()),
			Error::PermissionDenied(text()),
			Error::Io(io::Error::other(text())),
		];
		for e in all {
			let wire = encode(&Reply::Error(Fault::from(&e))).unwrap();
			let Reply::Error(fault) = serde_json::from_slice(&wire).unwrap() else {
				panic!("{e}")
			};
			let back = Error::from(fault);
			assert_eq!(std::mem::discriminant(&back), std::mem::discriminant(&e));
			assert_eq!(back.to_string(), e.to_string());
		}
		let newer = Fault {
			kind: "TooHot".into(),
			detail: text(),
		};
		assert_eq!(Error::from(newer).to_string(), "protocol error: TooHot: x");
	}

	#[test]
	fn messages_keep_their_form() {
		let path: VitaPath = "ux0:data/a".parse().unwrap();
		let cases = [
			(
				encode(&Request::Hello {
					proto: 1,
					version: "1.0.0".into(),
				}),
				r#"{"op":"hello","proto":1,"version":"1.0.0"}"#,
			),
			(
				encode(&Request::Read {
					path,
					offset: 0,
					len: 5,
				}),
				r#"{"op":"read","path":"ux0:data/a","offset":0,"len":5}"#,
			),
			(
				encode(&Request::Run {
					commands: vec![Command::Press(Input::Button(Button::Cross)), Command::Screenshot],
				}),
				r#"{"op":"run","commands":[{"Press":{"Button":"Cross"}},"Screenshot"]}"#,
			),
			(encode(&Reply::Ok(Value::Null)), r#"{"ok":null}"#),
			(encode(&Reply::Alive {}), r#"{"alive":{}}"#),
			(
				encode(&Reply::Progress(Progress { done: 1, total: 2 })),
				r#"{"progress":{"done":1,"total":2}}"#,
			),
		];
		for (message, text) in cases {
			assert_eq!(String::from_utf8(message.unwrap()).unwrap(), text);
		}
		// A path from the socket passes the same checks as any other.
		for bad in ["os0:kernel", "ux0:../ur0:tai"] {
			let text = format!(r#"{{"op":"remove","path":"{bad}"}}"#);
			assert!(serde_json::from_str::<Request>(&text).is_err(), "{bad}");
		}
	}
}
