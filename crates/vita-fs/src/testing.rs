//! The simulated console for this crate's tests, with faults that a test sets while the drive runs.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use vita_link::sim::{Memory, State};
use vita_link::{Cancel, Device, Entry, Error, Link, Result, Transport, Vita};

/// What goes wrong with an operation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Fault {
	#[default]
	None,
	/// Another program uses the console.
	Busy,
	/// The console does not answer.
	Silent,
	/// The cable is out.
	Gone,
}

#[derive(Default)]
struct Shared {
	fault: Fault,
	/// Operations (`get`, `put`, ...) of this name wait until the test lets them go.
	hold: Option<&'static str>,
	/// An operation is waiting there.
	held: bool,
	/// The cable is pulled in the middle of the next operation of this name.
	pull_in: Option<&'static str>,
	/// The operation after this many more fails as if the cable was pulled.
	pull_after: Option<u32>,
	/// The console does the next operation of this name, but its reply gets lost.
	lose_reply: Option<&'static str>,
	/// Listings have no times, as over USB.
	no_times: bool,
	log: Vec<String>,
}

/// The test's hand on the console.
#[derive(Clone)]
pub(crate) struct Console {
	pub(crate) state: State,
	shared: Arc<(Mutex<Shared>, Condvar)>,
}

impl Console {
	pub(crate) fn new() -> Self {
		Self {
			state: State::new(),
			shared: Arc::default(),
		}
	}

	pub(crate) fn vita(&self) -> Box<dyn Vita> {
		Box::new(Device::new(Wire {
			memory: Memory::new(self.state.clone()),
			console: self.clone(),
			cancel: None,
		}))
	}

	/// Put a file on the console, with its folders.
	pub(crate) fn add(&self, path: &str, data: &[u8]) {
		let mut c = self.state.lock();
		for (i, _) in path.match_indices('/') {
			let _ = c.mkdir(&path[..i]);
		}
		c.write(path, data.to_vec()).unwrap();
	}

	pub(crate) fn file(&self, path: &str) -> Option<Vec<u8>> {
		self.state.lock().read(path).ok().map(<[u8]>::to_vec)
	}

	/// The names in a folder.
	pub(crate) fn names(&self, dir: &str) -> Vec<String> {
		let c = self.state.lock();
		let nodes = c.list(dir).unwrap();
		nodes
			.iter()
			.map(|n| n.path.rsplit(['/', ':']).next().unwrap().to_owned())
			.collect()
	}

	fn change(&self, f: impl FnOnce(&mut Shared)) {
		f(&mut self.shared.0.lock().unwrap());
		self.shared.1.notify_all();
	}

	pub(crate) fn fault(&self, fault: Fault) {
		self.change(|s| s.fault = fault);
	}

	pub(crate) fn pull_in(&self, op: &'static str) {
		self.change(|s| s.pull_in = Some(op));
	}

	pub(crate) fn pull_after(&self, operations: Option<u32>) {
		self.change(|s| s.pull_after = operations);
	}

	pub(crate) fn lose_reply(&self, op: &'static str) {
		self.change(|s| s.lose_reply = Some(op));
	}

	pub(crate) fn no_times(&self) {
		self.change(|s| s.no_times = true);
	}

	pub(crate) fn hold(&self, op: &'static str) {
		self.change(|s| s.hold = Some(op));
	}

	pub(crate) fn go(&self) {
		self.change(|s| s.hold = None);
	}

	/// Wait until an operation is held.
	pub(crate) fn wait_held(&self) {
		assert!(eventually(|| self.shared.0.lock().unwrap().held), "nothing is held");
	}

	/// The operations since the last call.
	pub(crate) fn log(&self) -> Vec<String> {
		std::mem::take(&mut self.shared.0.lock().unwrap().log)
	}
}

/// Whether `cond` holds within five seconds.
pub(crate) fn eventually(cond: impl Fn() -> bool) -> bool {
	let end = Instant::now() + Duration::from_secs(5);
	while !cond() {
		if Instant::now() > end {
			return false;
		}
		std::thread::sleep(Duration::from_millis(5));
	}
	true
}

/// Bytes that differ from place to place and from `seed` to `seed`.
pub(crate) fn data(len: usize, seed: usize) -> Vec<u8> {
	(0..len).map(|i| ((i ^ (i >> 8)) * 31 + seed) as u8).collect()
}

/// A new empty folder for one test. The caller deletes it when nothing is mounted in it.
pub(crate) fn folder(name: &str) -> PathBuf {
	static NEXT: AtomicU64 = AtomicU64::new(0);
	let number = NEXT.fetch_add(1, Ordering::Relaxed);
	let dir = std::env::temp_dir().join(format!("vita-fs-{name}-{}-{number}", std::process::id()));
	std::fs::create_dir_all(&dir).unwrap();
	dir
}

struct Wire {
	memory: Memory,
	console: Console,
	cancel: Option<Cancel>,
}

impl Wire {
	/// Whether the cable goes in the middle of this operation.
	fn step(&mut self, op: &'static str, detail: &str) -> Result<bool> {
		let gone = || Error::Disconnected("the cable was pulled".into());
		let (shared, changed) = &*self.console.shared;
		let mut s = shared.lock().unwrap();
		s.log.push(format!("{op} {detail}"));
		let end = Instant::now() + Duration::from_secs(20);
		while s.hold == Some(op) && Instant::now() < end {
			s.held = true;
			s = changed.wait_timeout(s, Duration::from_millis(10)).unwrap().0;
			if self.cancel.as_ref().is_some_and(|c| c()) {
				s.held = false;
				return Err(Error::Cancelled);
			}
		}
		s.held = false;
		match &mut s.pull_after {
			Some(0) => return Err(gone()),
			Some(n) => *n -= 1,
			None => {}
		}
		if s.pull_in == Some(op) {
			s.pull_in = None;
			s.fault = Fault::Gone;
			return Ok(true);
		}
		match s.fault {
			Fault::None => Ok(false),
			Fault::Busy => Err(Error::Busy("another program copies a file".into())),
			Fault::Silent => {
				drop(s);
				std::thread::sleep(Duration::from_millis(300));
				Err(Error::Timeout("no reply".into()))
			}
			Fault::Gone => Err(gone()),
		}
	}
}

impl Transport for Wire {
	fn link(&self) -> Link {
		self.memory.link()
	}

	fn address(&self) -> String {
		self.memory.address()
	}

	fn max_command(&self) -> usize {
		self.memory.max_command()
	}

	fn list(&mut self, path: &str) -> Result<Vec<Entry>> {
		self.step("list", path)?;
		let mut entries = self.memory.list(path)?;
		if self.console.shared.0.lock().unwrap().no_times {
			entries.iter_mut().for_each(|e| e.modified = None);
		}
		Ok(entries)
	}

	fn stat(&mut self, path: &str) -> Result<Entry> {
		self.step("stat", path)?;
		self.memory.stat(path)
	}

	fn get(&mut self, path: &str, offset: u64, len: u64, sink: &mut dyn Write) -> Result<u64> {
		if self.step("get", &format!("{path} {offset}+{len}"))? {
			self.memory.get(path, offset, len / 2, sink)?;
			return Err(Error::Disconnected("the cable was pulled".into()));
		}
		self.memory.get(path, offset, len, sink)
	}

	fn put(&mut self, path: &str, size: u64, source: &mut dyn Read, sent: &mut dyn FnMut(u64)) -> Result<()> {
		if self.step("put", &format!("{path} {size}"))? {
			self.memory.put(path, size / 2, source, sent)?;
			return Err(Error::Disconnected("the cable was pulled".into()));
		}
		self.memory.put(path, size, source, sent)
	}

	fn mkdir(&mut self, path: &str) -> Result<()> {
		self.step("mkdir", path)?;
		self.memory.mkdir(path)
	}

	fn remove(&mut self, path: &str) -> Result<()> {
		self.step("remove", path)?;
		self.memory.remove(path)
	}

	fn rename(&mut self, from: &str, to: &str) -> Result<()> {
		self.step("rename", &format!("{from} {to}"))?;
		self.memory.rename(from, to)?;
		let mut s = self.console.shared.0.lock().unwrap();
		if s.lose_reply.take_if(|op| *op == "rename").is_some() {
			return Err(Error::Timeout("the reply got lost".into()));
		}
		Ok(())
	}

	fn command(&mut self, line: &str, wait: Duration) -> Result<String> {
		self.step("command", line)?;
		self.memory.command(line, wait)
	}

	fn set_cancel(&mut self, cancel: Option<Cancel>) {
		self.cancel = cancel;
	}
}
