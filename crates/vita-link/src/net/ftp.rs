//! The part of FTP that VitaCompanion needs: passive binary transfers, one at a time.

use std::io::{Read, Write};
use std::net::SocketAddr;
use std::thread;
use std::time::{Duration, Instant};

use super::{CHUNK, MAX_REPLY, Socket, Wait};
use crate::error::{Error, Result};
use crate::types::Entry;

/// A folder with more text than this is no real one.
const MAX_LISTING: usize = 16 << 20;
/// A connection that was quiet for longer is tried before use: a console that fell asleep does not say so.
const IDLE: Duration = Duration::from_secs(5);
/// The console gives up a transfer after 15 s without data.
const SILENCE: Duration = Duration::from_secs(14);
/// Pauses before a transfer that found its file or every transfer slot in use is tried again.
const RETRIES: [Duration; 3] = [
	Duration::from_millis(100),
	Duration::from_millis(300),
	Duration::from_millis(600),
];

/// A control connection in binary mode. The console takes 8 of them, and a lost one keeps its place there, so there is
/// only one and it says goodbye.
pub(super) struct Ftp {
	control: Socket,
	address: SocketAddr,
	/// Received after the last whole line.
	rest: Vec<u8>,
	used: Instant,
	/// An answer is missing.
	pub(super) broken: bool,
}

impl Ftp {
	pub(super) fn open(address: SocketAddr, wait: &Wait) -> Result<Self> {
		let (mut ftp, banner) = Self::greet(address, wait)?;
		if banner.contains("FTPVita") {
			return Err(Error::Unsupported(format!(
				"{address} is VitaShell's FTP server, or a VitaCompanion before 1.09; close FTP in VitaShell, or install \
				 the newest VitaCompanion"
			)));
		}
		// The console starts in ASCII mode, which changes line ends.
		ftp.ask("TYPE I", 2, wait)?;
		Ok(ftp)
	}

	/// The first line of the FTP server.
	pub(super) fn banner(address: SocketAddr, wait: &Wait) -> Result<String> {
		Self::greet(address, wait).map(|(_, banner)| banner)
	}

	fn greet(address: SocketAddr, wait: &Wait) -> Result<(Self, String)> {
		let mut ftp = Self {
			control: Socket::open(address, wait)?,
			address,
			rest: Vec::new(),
			used: Instant::now(),
			broken: false,
		};
		let (code, text) = ftp.reply(&wait.brief()).map_err(|e| match e {
			// Seen on a console with 12 plugins in its home screen: the server had no memory for a client.
			Error::Disconnected(_) => Error::Disconnected(format!(
				"its file server at {address} closes at once, probably out of memory; remove plugins under *main in \
				 ur0:tai/config.txt, and restart the console"
			)),
			e => e,
		})?;
		check(code, text, 2).map(|banner| (ftp, banner))
	}

	/// Whether the console still listens.
	pub(super) fn alive(&mut self, wait: &Wait) -> bool {
		// Nothing is due here, so anything but "no data yet" means the connection is over.
		let quiet = matches!(self.control.0.peek(&mut [0]), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock);
		quiet && (self.used.elapsed() < IDLE || self.ask("NOOP", 2, &wait.brief().firm()).is_ok())
	}

	/// Send a command and return the text of a reply of the wanted class (its first digit).
	pub(super) fn ask(&mut self, line: &str, class: u16, wait: &Wait) -> Result<String> {
		if !self.rest.is_empty() {
			self.broken = true;
			return Err(Error::Protocol("the FTP server sent an answer too many".into()));
		}
		if let Err(e) = self.control.write_all(format!("{line}\r\n").as_bytes(), wait) {
			self.broken = true;
			return Err(e);
		}
		let (code, text) = self.reply(wait)?;
		check(code, text, class)
	}

	/// Like [`Ftp::ask`] for a command that changes something: once it is sent, a cancel cannot take it back.
	pub(super) fn change(&mut self, line: &str, wait: &Wait) -> Result<()> {
		wait.check()?;
		self.ask(line, 2, &wait.firm()).map(drop)
	}

	fn reply(&mut self, wait: &Wait) -> Result<(u16, String)> {
		let reply = self.read_reply(wait);
		self.broken |= reply.is_err();
		self.used = Instant::now();
		reply
	}

	/// `226 text`, or `250-text`, any lines and `250 text`.
	fn read_reply(&mut self, wait: &Wait) -> Result<(u16, String)> {
		let end = Instant::now() + wait.limit;
		let first = self.line(&wait.until(end))?;
		let (code, mut text) = first
			.get(..3)
			.and_then(|c| c.parse().ok())
			.zip(first.get(4..).map(str::to_owned))
			.ok_or_else(|| Error::Protocol(format!("the FTP server says {first:?}")))?;
		if first.as_bytes().get(3) == Some(&b'-') {
			let last = format!("{code:03} ");
			loop {
				let line = self.line(&wait.until(end))?;
				text = text + "\n" + &line;
				if line.starts_with(&last) {
					break;
				}
				if text.len() > MAX_REPLY {
					return Err(Error::Protocol("an FTP reply without an end".into()));
				}
			}
		}
		Ok((code, text))
	}

	fn line(&mut self, wait: &Wait) -> Result<String> {
		let end = Instant::now() + wait.limit;
		loop {
			if let Some(end) = self.rest.iter().position(|b| *b == b'\n') {
				let line: Vec<u8> = self.rest.drain(..=end).collect();
				return Ok(String::from_utf8_lossy(&line).trim_end_matches(['\r', '\n']).to_owned());
			}
			if self.rest.len() > MAX_REPLY {
				return Err(Error::Protocol("an FTP line without an end".into()));
			}
			let mut buf = [0; 1024];
			match self.control.read(&mut buf, &wait.until(end))? {
				0 => return Err(Error::Disconnected("the console closed the FTP connection".into())),
				n => self.rest.extend_from_slice(&buf[..n]),
			}
		}
	}

	/// Start a transfer from `offset`. The console accepts the data connection before it answers the verb, so the
	/// connection comes first.
	fn start(&mut self, verb: &str, offset: u64, wait: &Wait) -> Result<Socket> {
		let mut pauses = RETRIES.iter();
		loop {
			let text = self.ask("PASV", 2, wait)?;
			let port = port(&text).ok_or_else(|| Error::Protocol(format!("PASV gives {text:?}")))?;
			// The address in the reply may be stale; this one works.
			let data = Socket::open((self.address.ip(), port).into(), wait)?;
			if offset > 0 {
				self.ask(&format!("REST {offset}"), 3, wait)?;
			}
			match (self.ask(verb, 1, wait), pauses.next()) {
				(Err(Error::Busy(_)), Some(pause)) => thread::sleep(*pause),
				(started, _) => return started.map(|_| data),
			}
		}
	}

	/// The end of a transfer, which must be waited for after a cancel too.
	fn end(&mut self, wait: &Wait) -> Result<()> {
		let (code, text) = self.reply(&wait.brief().firm())?;
		check(code, text, 2).map(drop)
	}

	pub(super) fn listing(&mut self, verb: &str, wait: &Wait) -> Result<Vec<Entry>> {
		let mut data = self.start(verb, 0, wait)?;
		let mut text = Vec::new();
		let received = copy(&mut data, MAX_LISTING as u64, &mut text, wait);
		drop(data);
		let end = self.end(wait);
		received?;
		end?;
		String::from_utf8_lossy(&text)
			.lines()
			.map(|l| entry(l).ok_or_else(|| Error::Protocol(format!("a folder holds {l:?}"))))
			.collect()
	}

	/// The console sends up to the end of the file, so a shorter read closes early and then takes any answer.
	pub(super) fn download(
		&mut self,
		verb: &str,
		offset: u64,
		len: u64,
		sink: &mut dyn Write,
		wait: &Wait,
	) -> Result<u64> {
		let mut data = self.start(verb, offset, wait)?;
		let received = copy(&mut data, len, sink, wait);
		drop(data);
		let end = self.end(wait);
		let received = received?;
		if received < len {
			end?;
		}
		Ok(received)
	}

	/// The console takes the end of the connection for the end of the file, so only `SIZE` tells a cut upload.
	pub(super) fn upload(
		&mut self,
		target: &str,
		size: u64,
		source: &mut dyn Read,
		sent: &mut dyn FnMut(u64),
		wait: &Wait,
	) -> Result<()> {
		let mut data = self.start(&format!("STOR {target}"), 0, wait)?;
		let (mut last, mut pause) = (Instant::now(), Duration::ZERO);
		let mut sent = |done| {
			pause = pause.max(last.elapsed());
			last = Instant::now();
			sent(done);
		};
		let fed = feed(&mut data, size, source, &mut sent, wait);
		drop(data);
		let mut patient = wait.firm();
		if matches!(fed, Err(Error::Timeout(_))) {
			// Silent already.
			patient = patient.brief();
		} else if fed.is_ok() {
			// The system may still hold megabytes that it took from us but did not send: give them 64 KiB/s.
			patient.limit += Duration::from_secs(size.min(4 << 20) >> 16);
		}
		let result = match (fed, self.reply(&patient)) {
			// It did not lose the data, so it could not write them.
			(Ok(()) | Err(Error::Disconnected(_)), Ok((426, _))) if pause.max(last.elapsed()) >= SILENCE => Err(
				Error::Timeout("the console got no data for 15 s and stopped the upload".into()),
			),
			(Ok(()) | Err(Error::Disconnected(_)), Ok((426, text))) => Err(Error::StorageFull(format!(
				"{text} (a failing card gives the same answer)"
			))),
			(Err(e), _) | (Ok(()), Err(e)) => Err(e),
			(Ok(()), Ok((code, text))) => check(code, text, 2)
				.and_then(|_| self.ask(&format!("SIZE {target}"), 2, &wait.firm()))
				.and_then(|stored| match stored.trim().parse() {
					Ok(n) if size == n => Ok(()),
					_ => Err(Error::Damaged(target.into())),
				}),
		};
		if result.is_err() && !self.broken {
			let _ = self.ask(&format!("DELE {target}"), 2, &wait.firm());
		}
		result
	}
}

impl Drop for Ftp {
	fn drop(&mut self) {
		// Nobody waits for the answer.
		let _ = self.control.0.write(b"QUIT\r\n");
	}
}

/// Copy up to `len` bytes and return how many came.
fn copy(data: &mut Socket, len: u64, sink: &mut dyn Write, wait: &Wait) -> Result<u64> {
	let mut buf = vec![0; CHUNK];
	let mut done = 0;
	while done < len {
		let want = usize::try_from(len - done).unwrap_or(CHUNK).min(CHUNK);
		match data.read(&mut buf[..want], wait)? {
			0 => break,
			n => {
				sink.write_all(&buf[..n])?;
				done += n as u64;
			}
		}
	}
	Ok(done)
}

fn feed(data: &mut Socket, size: u64, source: &mut dyn Read, sent: &mut dyn FnMut(u64), wait: &Wait) -> Result<()> {
	let mut buf = vec![0; CHUNK];
	let mut done = 0;
	while done < size {
		let want = usize::try_from(size - done).unwrap_or(CHUNK).min(CHUNK);
		let n = source.read(&mut buf[..want])?;
		if n == 0 {
			return Err(std::io::Error::new(
				std::io::ErrorKind::UnexpectedEof,
				format!("the file ended after {done} of {size} bytes"),
			)
			.into());
		}
		data.write_all(&buf[..n], wait)?;
		done += n as u64;
		sent(done);
	}
	Ok(())
}

/// The text of a reply of the wanted class, or the error its code stands for.
fn check(code: u16, text: String, class: u16) -> Result<String> {
	match code {
		_ if code / 100 == class => Ok(text),
		421 => Err(Error::Busy(
			"every FTP place of the console is taken; close other FTP programs, or turn its Wi-Fi off and on".into(),
		)),
		450 => Err(Error::Busy(format!("another transfer runs: {text}"))),
		500 | 502 | 504 => Err(Error::Unsupported(format!(
			"an FTP command this VitaCompanion does not know ({text}); install the newest one"
		))),
		400.. => Err(Error::Refused(text)),
		_ => Err(Error::Protocol(format!(
			"FTP answers {code} {text:?} instead of {class}xx"
		))),
	}
}

/// `Entering Passive Mode (192,168,1,20,4,210)`
fn port(text: &str) -> Option<u16> {
	let numbers = text.split_once('(')?.1.split_once(')')?.0;
	let numbers: Vec<u8> = numbers
		.split(',')
		.map(|n| n.trim().parse().ok())
		.collect::<Option<_>>()?;
	match numbers[..] {
		[_, _, _, _, high, low] => Some(u16::from_be_bytes([high, low])),
		_ => None,
	}
}

/// `ux0:data/x` as the server takes it: `/ux0:/data/x`. It ends a path at a control character and trims spaces, so such
/// a path would mean another file.
pub(super) fn wire(path: &str) -> Result<String> {
	match path.split_once(':') {
		Some((partition, rest)) if !path.contains(char::is_control) && !path.ends_with(' ') => {
			Ok(format!("/{partition}:/{}", rest.trim_start_matches('/')))
		}
		_ => Err(Error::InvalidPath(format!("{path:?} cannot be sent to the console"))),
	}
}

/// `type=file;size=1234;modify=20261226140300; a b.txt`
pub(super) fn entry(line: &str) -> Option<Entry> {
	let (facts, name) = line.split_once(' ')?;
	let fact = |key: &str| facts.split(';').find_map(|f| f.strip_prefix(key)?.strip_prefix('='));
	let is_dir = fact("type")?.ends_with("dir");
	Some(Entry {
		name: name.to_owned(),
		is_dir,
		size: if is_dir { 0 } else { fact("size")?.parse().ok()? },
		modified: fact("modify").and_then(seconds),
	})
}

/// `YYYYMMDDHHMMSS`, taken as UTC, in seconds since 1970. The console gives zeros when it does not know.
fn seconds(text: &str) -> Option<i64> {
	if text.len() < 14 || !text.bytes().all(|b| b.is_ascii_digit()) {
		return None;
	}
	let part = |from: usize, to: usize| text[from..to].parse::<i64>().ok();
	let (year, month, day) = (part(0, 4)?, part(4, 6)?, part(6, 8)?);
	if year < 1970 || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
		return None;
	}
	// Count years from March, so that the leap day is a year's last.
	let (y, m) = if month > 2 {
		(year, month - 3)
	} else {
		(year - 1, month + 9)
	};
	let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * m + 2) / 5 + day - 1 - 719_468;
	Some(days * 86_400 + part(8, 10)? * 3600 + part(10, 12)? * 60 + part(12, 14)?)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn reads_entries() {
		let e = entry("type=file;size=5000000000;modify=20261226140300;  a b; c.txt").unwrap();
		assert_eq!(
			(e.name.as_str(), e.is_dir, e.size, e.modified),
			(" a b; c.txt", false, 5_000_000_000, Some(1_798_293_780))
		);
		let e = entry("type=dir;modify=00000000000000; /").unwrap();
		assert_eq!((e.is_dir, e.size, e.modified), (true, 0, None));
		for bad in ["", "x", "type=file; a", "type=file;size=-1; a", "size=1; a"] {
			assert!(entry(bad).is_none(), "{bad:?}");
		}
	}

	#[test]
	fn reads_times() {
		assert_eq!(seconds("19700101000000"), Some(0));
		assert_eq!(seconds("20000229235959"), Some(951_868_799));
		assert_eq!(seconds("20240301000000"), Some(1_709_251_200));
		for bad in ["20261326000000", "2026", "2026-12-26T00:0", "１９７０0101000000"] {
			assert_eq!(seconds(bad), None, "{bad}");
		}
	}

	#[test]
	fn reads_ports_and_codes() {
		assert_eq!(port("Entering Passive Mode (192,168,1,20,4,210)"), Some(1234));
		for bad in ["", "(1,2,3,4,5)", "(1,2,3,4,5,256)", ")("] {
			assert_eq!(port(bad), None, "{bad:?}");
		}
		assert!(matches!(check(450, String::new(), 1), Err(Error::Busy(_))));
		assert!(matches!(check(502, String::new(), 2), Err(Error::Unsupported(_))));
		assert!(matches!(check(550, String::new(), 2), Err(Error::Refused(_))));
		assert!(matches!(check(226, String::new(), 1), Err(Error::Protocol(_))));
	}

	#[test]
	fn sends_no_path_that_means_another() {
		assert_eq!(wire("ux0:data/a b").unwrap(), "/ux0:/data/a b");
		assert_eq!(wire("ux0:").unwrap(), "/ux0:/");
		for bad in ["data/x", "ux0:a\r\nDELE /ux0:/b", "ux0:a\tb", "ux0:a "] {
			assert!(wire(bad).is_err(), "{bad:?}");
		}
	}
}
