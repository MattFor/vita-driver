//! The simulated console behind the USB protocol, over memory or a pseudo-terminal. It does what `src/usb.c` of
//! VitaCompanion 1.13 does, its defects too, and writes down every rule the host breaks.
//!
//! In memory it also keeps the borders of USB transfers, as the real console sees them; a pseudo-terminal has none.

use std::collections::VecDeque;
use std::io::{Error, ErrorKind, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::State;
use super::state::code;
use crate::usb::Pipe;

const BLOCK: usize = 512;
const PIECE: usize = 5120;
const CHUNK: usize = 65536;
/// The driver's own limit for the text of a command.
const TEXT: usize = 8000;
const DATA: Duration = Duration::from_secs(5);
const WRITE: Duration = Duration::from_secs(15);

const GONE: i32 = 0x80AA_0001_u32 as i32;
const TIMEOUT: i32 = 0x80AA_0002_u32 as i32;

type Outcome<T = ()> = Result<T, i32>;

/// What goes wrong on the console or the cable.
#[derive(Debug, Clone, Default)]
pub struct Faults {
	/// The cable is pulled after this many more bytes, both ways counted.
	pub pull_after: Option<u64>,
	/// This many of the next requests get lost, as in VitaCompanion's issue #34.
	pub lose: u32,
	/// Once, the console stops for this time before it sends another byte past this many.
	pub stall: Option<(u64, Duration)>,
	/// Data arrives in pieces of random size up to this; 0: as it was sent.
	pub fragment: usize,
	/// The time one disk access takes.
	pub disk: Duration,
	/// Files cannot be read past this offset. The console sends zeros instead and says nothing.
	pub unreadable_from: Option<usize>,
}

#[derive(Default)]
struct Shared {
	faults: Mutex<Faults>,
	broken: Mutex<Vec<String>>,
	stop: AtomicBool,
}

impl Shared {
	fn stopped(&self) -> bool {
		self.stop.load(Ordering::Relaxed)
	}
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
	mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A running simulated console. Dropping it pulls the cable, and panics when the host broke a rule that
/// [`Sim::broken`] did not hand out.
pub struct Sim {
	shared: Arc<Shared>,
	thread: Option<JoinHandle<()>>,
}

impl Sim {
	fn start(shared: Arc<Shared>, wire: impl Wire + 'static, state: &State, haste: u32) -> Self {
		let mut console = Console {
			wire,
			state: state.clone(),
			shared: shared.clone(),
			haste: haste.max(1),
			in_flight: 0,
			excused: false,
			random: 0x9E37_79B9,
		};
		Self {
			shared,
			thread: Some(thread::spawn(move || console.run())),
		}
	}

	/// Change what goes wrong from now on.
	pub fn faults(&self) -> MutexGuard<'_, Faults> {
		lock(&self.shared.faults)
	}

	/// Pull the cable. The simulation ends.
	pub fn pull(&self) {
		self.shared.stop.store(true, Ordering::Relaxed);
	}

	/// Take the rules that the host broke.
	pub fn broken(&self) -> Vec<String> {
		std::mem::take(&mut lock(&self.shared.broken))
	}
}

impl Drop for Sim {
	fn drop(&mut self) {
		self.pull();
		let ended = self.thread.take().map(JoinHandle::join);
		if !thread::panicking() {
			assert!(!matches!(ended, Some(Err(_))), "the simulated console crashed");
			let broken = self.broken();
			assert!(broken.is_empty(), "the host broke rules: {broken:#?}");
		}
	}
}

/// The console's end of a cable, with the semantics of VitaCompanion's kernel module.
trait Wire: Send {
	/// Up to `size` bytes; less after a transfer that ended early, none when the time is over.
	fn read(&mut self, size: usize, end: Instant) -> Outcome<Vec<u8>>;
	fn write(&mut self, data: &[u8], end: Instant) -> Outcome;
	/// Whether data of the host is already here, and whether the host has data left to read. A pseudo-terminal cannot
	/// tell.
	fn waiting(&self) -> (bool, bool) {
		(false, false)
	}
}

/// How long a wait goes before it looks for a stop.
const TICK: Duration = Duration::from_millis(20);

#[derive(Default)]
struct Wires {
	/// USB packets to the console.
	out: VecDeque<Vec<u8>>,
	back: VecDeque<Vec<u8>>,
	pulled: bool,
}

/// A cable in memory. Clones are the same cable.
#[derive(Clone, Default)]
pub struct Cable(Arc<(Mutex<Wires>, Condvar)>);

impl Cable {
	/// Wait until `ready` gives something, at most until `end`.
	fn wait<T>(&self, end: Instant, mut ready: impl FnMut(&mut Wires) -> Option<T>) -> Option<T> {
		let (wires, changed) = &*self.0;
		let mut wires = lock(wires);
		loop {
			if let Some(result) = ready(&mut wires) {
				changed.notify_all();
				return Some(result);
			}
			let left = end.saturating_duration_since(Instant::now());
			if left.is_zero() {
				return None;
			}
			wires = changed
				.wait_timeout(wires, left.min(TICK))
				.unwrap_or_else(PoisonError::into_inner)
				.0;
		}
	}

	/// The host's end, for [`crate::usb::Usb::over`]. Another one after it is another program that opens the port.
	pub fn host(&self) -> Box<dyn Pipe> {
		Box::new(Host {
			cable: self.clone(),
			limit: Duration::from_secs(1),
		})
	}
}

struct Host {
	cable: Cable,
	limit: Duration,
}

impl Read for Host {
	fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
		self.cable
			.wait(Instant::now() + self.limit, |w| {
				let Some(mut data) = w.back.pop_front() else {
					return w.pulled.then_some(0);
				};
				let n = data.len().min(buf.len());
				buf[..n].copy_from_slice(&data[..n]);
				if n < data.len() {
					w.back.push_front(data.split_off(n));
				}
				Some(n)
			})
			.ok_or_else(|| ErrorKind::TimedOut.into())
	}
}

impl Write for Host {
	fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
		self.cable
			.wait(Instant::now() + self.limit, |w| {
				if w.pulled {
					return Some(Err(Error::from(ErrorKind::BrokenPipe)));
				}
				// Like cdc_acm in Linux: some room, and a call may take only a part.
				let room = 160 * 1024 / BLOCK - w.out.len().min(160 * 1024 / BLOCK);
				let n = data.len().min(room * BLOCK);
				w.out.extend(data[..n].chunks(BLOCK).map(<[u8]>::to_vec));
				(n > 0).then_some(Ok(n))
			})
			.unwrap_or_else(|| Err(ErrorKind::TimedOut.into()))
	}

	fn flush(&mut self) -> std::io::Result<()> {
		Ok(())
	}
}

impl Pipe for Host {
	fn set_timeout(&mut self, limit: Duration) -> std::io::Result<()> {
		self.limit = limit;
		Ok(())
	}
}

/// The console's end of a [`Cable`]; without it the cable is pulled.
struct Plug(Cable, Arc<Shared>);

impl Drop for Plug {
	fn drop(&mut self) {
		self.0.wait(Instant::now(), |w| {
			w.pulled = true;
			Some(())
		});
	}
}

impl Wire for Plug {
	fn read(&mut self, size: usize, end: Instant) -> Outcome<Vec<u8>> {
		let mut got = Vec::new();
		self.0
			.wait(end, |w| {
				while got.len() < size {
					if self.1.stopped() {
						return Some(Err(GONE));
					}
					let packet = w.out.pop_front()?;
					got.extend_from_slice(&packet);
					if packet.len() < BLOCK {
						break;
					}
				}
				Some(Ok(()))
			})
			.unwrap_or(Ok(()))?;
		// A request that times out half-way is cancelled, and what it received is lost.
		if got.len() < size && got.len() % BLOCK == 0 {
			got.clear();
		}
		Ok(got)
	}

	fn write(&mut self, data: &[u8], end: Instant) -> Outcome {
		self.0
			.wait(end, |w| {
				if self.1.stopped() {
					return Some(Err(GONE));
				}
				// What a host that does not read still takes.
				(w.back.iter().map(Vec::len).sum::<usize>() < 4096).then(|| {
					w.back.push_back(data.to_vec());
					Ok(())
				})
			})
			.unwrap_or(Err(TIMEOUT))
	}

	fn waiting(&self) -> (bool, bool) {
		let wires = lock(&self.0.0.0);
		(!wires.out.is_empty(), !wires.back.is_empty())
	}
}

#[cfg(unix)]
struct Pty(serial2::SerialPort, Arc<Shared>);

#[cfg(unix)]
impl Wire for Pty {
	fn read(&mut self, size: usize, end: Instant) -> Outcome<Vec<u8>> {
		let mut got = vec![0; size];
		let mut n = 0;
		while n < size {
			if self.1.stopped() {
				return Err(GONE);
			}
			// One write of the host can arrive in parts.
			let end = if n > 0 { end + 10 * TICK } else { end };
			let left = end.saturating_duration_since(Instant::now());
			if left.is_zero() {
				break;
			}
			let _ = self.0.set_read_timeout(left.min(TICK));
			match self.0.read(&mut got[n..]) {
				Ok(m) if m > 0 => n += m,
				Err(e) if e.kind() == ErrorKind::TimedOut => {}
				// No program has the port open.
				_ => thread::sleep(TICK / 4),
			}
		}
		got.truncate(if n < size { 0 } else { n });
		Ok(got)
	}

	fn write(&mut self, mut data: &[u8], end: Instant) -> Outcome {
		while !data.is_empty() {
			let left = end.saturating_duration_since(Instant::now());
			if self.1.stopped() || left.is_zero() {
				return Err(if left.is_zero() { TIMEOUT } else { GONE });
			}
			let _ = self.0.set_write_timeout(left.min(TICK));
			match self.0.write(data) {
				Ok(n) => data = &data[n..],
				Err(e) if e.kind() == ErrorKind::TimedOut => {}
				Err(_) => thread::sleep(TICK / 20),
			}
		}
		Ok(())
	}
}

/// Connect a simulated console to a cable in memory. `haste` divides its time limits; give the host the same.
pub fn memory(state: &State, haste: u32) -> (Cable, Sim) {
	let (cable, shared) = (Cable::default(), Arc::new(Shared::default()));
	let plug = Plug(cable.clone(), shared.clone());
	(cable, Sim::start(shared, plug, state, haste))
}

/// Connect a simulated console to a new pseudo-terminal, and return the path of the host's end.
#[cfg(unix)]
pub fn pty(state: &State, haste: u32) -> std::io::Result<(String, Sim)> {
	use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
	let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY)?;
	grantpt(&master)?;
	unlockpt(&master)?;
	let path = ptsname(&master, Vec::new())?.to_string_lossy().into_owned();
	rustix::io::ioctl_fionbio(&master, true)?;
	let shared = Arc::new(Shared::default());
	let pty = Pty(master.into(), shared.clone());
	Ok((path, Sim::start(shared, pty, state, haste)))
}

struct Console<W> {
	wire: W,
	state: State,
	shared: Arc<Shared>,
	haste: u32,
	in_flight: u32,
	/// An upload failed here, and the host sends on until it sees the reply.
	excused: bool,
	random: u32,
}

impl<W: Wire> Console<W> {
	fn broken(&self, what: String) {
		lock(&self.shared.broken).push(what);
	}

	/// How many of `n` bytes still pass before the cable is pulled.
	fn pass(&self, n: usize) -> usize {
		let mut faults = lock(&self.shared.faults);
		let Some(left) = &mut faults.pull_after else {
			return n;
		};
		let pass = (*left).min(n as u64);
		*left -= pass;
		pass as usize
	}

	fn pull(&self) -> i32 {
		self.shared.stop.store(true, Ordering::Relaxed);
		GONE
	}

	fn sleep(&self, time: Duration) {
		let end = Instant::now() + time;
		while !self.shared.stopped() && Instant::now() < end {
			thread::sleep(TICK.min(end.saturating_duration_since(Instant::now())));
		}
	}

	fn disk(&self) {
		let time = lock(&self.shared.faults).disk;
		self.sleep(time);
	}

	fn read(&mut self, size: usize, limit: Duration) -> Outcome<Vec<u8>> {
		let data = self.wire.read(size, Instant::now() + limit / self.haste)?;
		if self.pass(data.len()) < data.len() {
			return Err(self.pull());
		}
		Ok(data)
	}

	fn write(&mut self, mut data: &[u8]) -> Outcome {
		let end = Instant::now() + WRITE / self.haste;
		while !data.is_empty() {
			let mut n = data.len();
			let mut pause = None;
			{
				let mut faults = lock(&self.shared.faults);
				if faults.fragment > 0 {
					self.random ^= self.random << 13;
					self.random ^= self.random >> 17;
					self.random ^= self.random << 5;
					n = n.min(1 + self.random as usize % faults.fragment);
				}
				match &mut faults.stall {
					Some((0, time)) => {
						pause = Some(*time);
						faults.stall = None;
					}
					Some((left, _)) => {
						n = n.min(*left as usize);
						*left -= n as u64;
					}
					None => {}
				}
			}
			if let Some(time) = pause {
				self.sleep(time);
				continue;
			}
			let pass = self.pass(n);
			self.wire.write(&data[..pass], end)?;
			if pass < n {
				return Err(self.pull());
			}
			data = &data[n..];
		}
		Ok(())
	}

	fn run(&mut self) {
		while !self.shared.stopped() {
			let Ok(block) = self.read(BLOCK, Duration::from_secs(1)) else {
				continue;
			};
			if block.len() == BLOCK && block.starts_with(b"VCU1") {
				let mut faults = lock(&self.shared.faults);
				if faults.lose > 0 {
					faults.lose -= 1;
					continue;
				}
				drop(faults);
				self.excused = false;
				let _ = self.handle(&block);
			} else if !block.is_empty() && !self.excused && block != [0; BLOCK] {
				// The real console ignores it.
				self.broken(format!(
					"{} bytes that are no request: {:?}",
					block.len(),
					&block[..4.min(block.len())]
				));
			}
		}
	}

	fn handle(&mut self, block: &[u8]) -> Outcome {
		let number = |at: usize| u64::from_le_bytes(std::array::from_fn(|i| block[at + i]));
		let sequence = [block[4], block[5], block[6], block[7]];
		let (op, size, offset) = (number(8), number(16), number(24));
		// The last byte is overwritten with a NUL.
		let mut texts = block[32..BLOCK - 1].split(|b| *b == 0);
		let mut text = || String::from_utf8_lossy(texts.next().unwrap_or_default()).into_owned();
		let path = text();
		// A ping may come at any time, to find out what the console does.
		if op != 0 && self.wire.waiting().1 {
			self.broken(format!("operation {op} before the last reply was read to its end"));
		}
		let state = self.state.clone();
		let code = |result: Result<(), i32>| result.err().unwrap_or(0);
		match op {
			0 => self.reply(sequence, 0, 0),
			1 => {
				let out = state.lock().exec(&path);
				if out.len() > TEXT {
					self.broken(format!("the reply to {path:?} is longer than the driver allows"));
				}
				let last = |c: &str| matches!(c.trim(), "usb off" | "usb video" | "reboot");
				if path.split(';').any(last) {
					return Err(self.pull());
				}
				self.data(sequence, out.as_bytes())
			}
			2 => self.get(sequence, &path, size, offset),
			3 => self.put(sequence, &path, size),
			4 => {
				let list = state.lock().list(&path).map(|nodes| {
					let line = |n: &&super::Node| {
						let name = n.path.rsplit(['/', ':']).next().unwrap_or_default();
						match &n.data {
							Some(d) => format!("f\t{}\t{name}\n", d.len()),
							None => format!("d\t32768\t{name}\n"),
						}
					};
					nodes.iter().map(line).filter(|l| l.len() < 320).collect::<String>()
				});
				match list {
					Ok(list) => self.data(sequence, list.as_bytes()),
					Err(e) => self.reply(sequence, e, 0),
				}
			}
			5 => {
				let found = state.lock().get(&path).map(|n| n.data.as_ref().map(Vec::len));
				match found {
					Ok(Some(len)) => self.reply(sequence, 0, len as u64),
					Ok(None) => self.reply(sequence, 1, 0),
					Err(e) => self.reply(sequence, e, 0),
				}
			}
			6 => self.reply(sequence, code(state.lock().mkdir(&path)), 0),
			7 => self.reply(sequence, code(state.lock().remove(&path)), 0),
			8 => self.reply(sequence, code(state.lock().rename(&path, &text())), 0),
			_ => {
				self.broken(format!("operation {op}"));
				self.reply(sequence, -1, 0)
			}
		}
	}

	fn reply(&mut self, sequence: [u8; 4], result: i32, size: u64) -> Outcome {
		let mut reply = [0; 32];
		reply[..4].copy_from_slice(b"VCR1");
		reply[4..8].copy_from_slice(&sequence);
		reply[8..12].copy_from_slice(&result.to_le_bytes());
		reply[16..24].copy_from_slice(&size.to_le_bytes());
		self.in_flight = 0;
		self.write(&reply)
	}

	/// Any error ends the stream, and the host is not told.
	fn acknowledged(&mut self) -> Outcome {
		let block = self.read(BLOCK, DATA)?;
		if block.is_empty() {
			self.broken("no acknowledgement within 5 s".into());
			return Err(TIMEOUT);
		}
		if block.len() == BLOCK && block.starts_with(b"VCA1") {
			self.in_flight -= 1;
			return Ok(());
		}
		if block != [0; BLOCK] {
			let start = String::from_utf8_lossy(&block[..4.min(block.len())]).into_owned();
			self.broken(format!("{} bytes {start:?} instead of an acknowledgement", block.len()));
		}
		Err(-1)
	}

	fn stream(&mut self, data: &[u8]) -> Outcome {
		for piece in data.chunks(PIECE) {
			if self.in_flight == 2 {
				self.acknowledged()?;
			}
			self.write(piece)?;
			self.in_flight += 1;
		}
		Ok(())
	}

	fn stream_end(&mut self, size: usize) -> Outcome {
		if size > 0 && size.is_multiple_of(BLOCK) {
			self.write(&[0])?;
		}
		while self.in_flight > 0 {
			self.acknowledged()?;
		}
		Ok(())
	}

	fn data(&mut self, sequence: [u8; 4], data: &[u8]) -> Outcome {
		self.reply(sequence, 0, data.len() as u64)?;
		self.stream(data)?;
		self.stream_end(data.len())
	}

	fn get(&mut self, sequence: [u8; 4], path: &str, size: u64, offset: u64) -> Outcome {
		let read = self.state.lock().read(path).map(<[u8]>::to_vec);
		let mut data = match read {
			Ok(data) => data,
			Err(e) => return self.reply(sequence, e, 0),
		};
		if let Some(from) = lock(&self.shared.faults).unreadable_from {
			data.iter_mut().skip(from).for_each(|b| *b = 0);
		}
		data.drain(..data.len().min(offset as usize));
		if size != 0 {
			data.truncate(size as usize);
		}
		self.reply(sequence, 0, data.len() as u64)?;
		for part in data.chunks(12 * PIECE) {
			self.disk();
			self.stream(part)?;
		}
		self.stream_end(data.len())
	}

	fn put(&mut self, sequence: [u8; 4], path: &str, size: u64) -> Outcome {
		let part = format!("{path}.part");
		self.disk();
		let opened = self.state.lock().write(&part, Vec::new());
		// Gives a host that does not wait the time to show it.
		thread::sleep(Duration::from_millis(1));
		if self.wire.waiting().0 {
			self.broken("upload data before the console was ready".into());
		}
		self.reply(sequence, opened.err().unwrap_or(0), 0)?;
		if opened.is_err() {
			return Ok(());
		}
		let result = self.receive(size).and_then(|data| {
			let mut c = self.state.lock();
			c.write(&part, data)?;
			if c.read(path).is_ok() {
				c.remove(path)?;
			}
			Ok(c.rename(&part, path))
		});
		let result = result.unwrap_or_else(|e| {
			let _ = self.state.lock().remove(&part);
			Err(e)
		});
		if result == Err(GONE) {
			return result;
		}
		// After its own silence the host has nothing more to send.
		self.excused = result.is_err() && result != Err(TIMEOUT);
		self.reply(sequence, result.err().unwrap_or(0), 0)
	}

	fn receive(&mut self, size: u64) -> Outcome<Vec<u8>> {
		let mut data = Vec::new();
		while (data.len() as u64) < size {
			let part = (size - data.len() as u64).min(CHUNK as u64) as usize;
			let mut chunk = Vec::new();
			while chunk.len() < part.next_multiple_of(BLOCK) {
				let got = self.read(part.next_multiple_of(BLOCK) - chunk.len(), DATA)?;
				if got.is_empty() {
					return Err(TIMEOUT);
				}
				chunk.extend(got);
			}
			if chunk[part..].iter().any(|b| *b != 0) {
				self.broken("padding that is not zero".into());
			}
			self.disk();
			data.extend_from_slice(&chunk[..part]);
			if data.len() as u64 > self.state.lock().free {
				return Err(code::ENOSPC);
			}
		}
		Ok(data)
	}
}
