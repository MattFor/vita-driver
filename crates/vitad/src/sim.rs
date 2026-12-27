//! Simulated consoles that can be plugged in and pulled out, for tests.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread;
use std::time::Duration;

use vita_link::sim::{Memory, State};
use vita_link::{Cancel, Device, Entry, Error, Link, Result, Transport, Vita};

use crate::bus::{Bus, is_serial, not_there};

/// How much is copied between two looks at the cable.
const CHUNK: usize = 64 << 10;

/// Consoles by address: a serial device is on USB, another address on Wi-Fi. Clones share them.
#[derive(Clone, Default)]
pub struct Sim(Arc<Mutex<BTreeMap<String, Port>>>);

#[derive(Clone)]
struct Port {
	state: State,
	pace: Duration,
	plugged: Arc<AtomicBool>,
}

impl Sim {
	/// What `VITAD_SIM` serves: one new console on USB, the same one for the whole process.
	pub(crate) fn of_process() -> Self {
		static SIM: OnceLock<Sim> = OnceLock::new();
		SIM.get_or_init(|| {
			let sim = Self::default();
			sim.plug("/dev/ttySIM0", &State::new(), Duration::ZERO);
			sim
		})
		.clone()
	}

	/// Connect a console. `pace` is the time for each 64 KiB of a file; with a pace, `wait` commands take their time too.
	pub fn plug(&self, address: &str, state: &State, pace: Duration) {
		let port = Port {
			state: state.clone(),
			pace,
			plugged: Arc::new(AtomicBool::new(true)),
		};
		if let Some(old) = self.ports().insert(address.to_owned(), port) {
			old.plugged.store(false, Ordering::SeqCst);
		}
	}

	/// Pull the cable, also in the middle of a transfer.
	pub fn unplug(&self, address: &str) {
		if let Some(port) = self.ports().remove(address) {
			port.plugged.store(false, Ordering::SeqCst);
		}
	}

	fn ports(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Port>> {
		self.0.lock().unwrap_or_else(PoisonError::into_inner)
	}
}

impl Bus for Sim {
	fn ports(&self) -> Result<Vec<String>> {
		Ok(self.ports().keys().filter(|a| is_serial(a)).cloned().collect())
	}

	fn open(&self, address: &str, _: Option<Cancel>) -> Result<Box<dyn Vita>> {
		let port = self.ports().get(address).cloned().ok_or_else(|| not_there(address))?;
		let mut memory = Memory::new(port.state.clone());
		memory.link = if is_serial(address) { Link::Usb } else { Link::Net };
		Ok(Box::new(Device::new(Cable {
			memory,
			port,
			address: address.to_owned(),
			cancel: None,
		})))
	}
}

/// A transport to a console in memory that takes time and can be cut.
struct Cable {
	memory: Memory,
	port: Port,
	address: String,
	cancel: Option<Cancel>,
}

impl Cable {
	fn plugged(&self) -> Result<()> {
		if self.port.plugged.load(Ordering::SeqCst) {
			Ok(())
		} else {
			Err(Error::Disconnected("the cable was pulled".into()))
		}
	}

	/// One step of a transfer.
	fn step(&self) -> Result<()> {
		thread::sleep(self.port.pace);
		self.plugged()?;
		if self.cancel.as_ref().is_some_and(|c| c()) {
			return Err(Error::Cancelled);
		}
		Ok(())
	}
}

impl Transport for Cable {
	fn link(&self) -> Link {
		self.memory.link
	}

	fn address(&self) -> String {
		self.address.clone()
	}

	fn max_command(&self) -> usize {
		self.memory.max_command()
	}

	fn list(&mut self, path: &str) -> Result<Vec<Entry>> {
		self.plugged()?;
		self.memory.list(path)
	}

	fn stat(&mut self, path: &str) -> Result<Entry> {
		self.plugged()?;
		self.memory.stat(path)
	}

	fn get(&mut self, path: &str, offset: u64, len: u64, sink: &mut dyn Write) -> Result<u64> {
		let mut done = 0;
		while done < len {
			self.step()?;
			let want = (len - done).min(CHUNK as u64);
			let n = self.memory.get(path, offset.saturating_add(done), want, sink)?;
			done += n;
			if n < want {
				break;
			}
		}
		Ok(done)
	}

	fn put(&mut self, path: &str, size: u64, source: &mut dyn Read, sent: &mut dyn FnMut(u64)) -> Result<()> {
		let mut data = Vec::new();
		while (data.len() as u64) < size {
			self.step()?;
			let want = (size - data.len() as u64).min(CHUNK as u64);
			if source.take(want).read_to_end(&mut data)? == 0 {
				return Err(Error::Timeout(format!("the end of {path}")));
			}
			sent(data.len() as u64);
		}
		self.memory.put(path, size, &mut &data[..], &mut |_| {})
	}

	fn mkdir(&mut self, path: &str) -> Result<()> {
		self.plugged()?;
		self.memory.mkdir(path)
	}

	fn remove(&mut self, path: &str) -> Result<()> {
		self.plugged()?;
		self.memory.remove(path)
	}

	fn rename(&mut self, from: &str, to: &str) -> Result<()> {
		self.plugged()?;
		self.memory.rename(from, to)
	}

	fn command(&mut self, line: &str, wait: Duration) -> Result<String> {
		self.plugged()?;
		if !self.port.pace.is_zero() {
			thread::sleep(wait);
			self.plugged()?;
		}
		self.memory.command(line, wait)
	}

	fn set_cancel(&mut self, cancel: Option<Cancel>) {
		self.cancel = cancel;
	}
}
