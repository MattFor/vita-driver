//! A transport straight into a simulated console, with faults, for tests that are not about a protocol.

use std::io::{Read, Write};
use std::time::Duration;

use super::State;
use crate::error::{Error, Result};
use crate::path::MAX_PATH;
use crate::transport::Transport;
use crate::types::{Cancel, Entry, Link};

/// The transport.
pub struct Memory {
	state: State,
	cancel: Option<Cancel>,
	/// Which transport it stands in for.
	pub link: Link,
	/// The operation after this many more fails as if the cable was pulled; it stays set at 0.
	pub fail_after: Option<u32>,
	/// Uploads arrive with a wrong byte.
	pub damage: bool,
}

impl Memory {
	/// A USB-like transport to `state`.
	pub fn new(state: State) -> Self {
		Self {
			state,
			cancel: None,
			link: Link::Usb,
			fail_after: None,
			damage: false,
		}
	}

	fn step(&mut self) -> Result<()> {
		if self.cancel.as_ref().is_some_and(|c| c()) {
			return Err(Error::Cancelled);
		}
		match &mut self.fail_after {
			Some(0) => Err(Error::Disconnected("the cable was pulled".into())),
			Some(n) => {
				*n -= 1;
				Ok(())
			}
			None => Ok(()),
		}
	}
}

fn entry(node: &super::Node) -> Entry {
	Entry {
		name: node.path.rsplit(['/', ':']).next().unwrap_or_default().to_owned(),
		is_dir: node.data.is_none(),
		size: node.data.as_ref().map_or(0, |d| d.len() as u64),
		modified: Some(node.modified),
	}
}

impl Transport for Memory {
	fn link(&self) -> Link {
		self.link
	}

	fn address(&self) -> String {
		"simulated".into()
	}

	fn max_command(&self) -> usize {
		MAX_PATH
	}

	fn list(&mut self, path: &str) -> Result<Vec<Entry>> {
		self.step()?;
		let c = self.state.lock();
		c.list(path)
			.map(|l| l.into_iter().map(entry).collect())
			.map_err(|e| Error::from_sce(e, path))
	}

	fn stat(&mut self, path: &str) -> Result<Entry> {
		self.step()?;
		self.state
			.lock()
			.get(path)
			.map(entry)
			.map_err(|e| Error::from_sce(e, path))
	}

	fn get(&mut self, path: &str, offset: u64, len: u64, sink: &mut dyn Write) -> Result<u64> {
		self.step()?;
		let data = self
			.state
			.lock()
			.read(path)
			.map(<[u8]>::to_vec)
			.map_err(|e| Error::from_sce(e, path))?;
		let start = (offset as usize).min(data.len());
		let part = &data[start..data.len().min(start.saturating_add(len as usize))];
		sink.write_all(part)?;
		Ok(part.len() as u64)
	}

	fn put(&mut self, path: &str, size: u64, source: &mut dyn Read, sent: &mut dyn FnMut(u64)) -> Result<()> {
		self.step()?;
		let mut data = Vec::new();
		source.take(size).read_to_end(&mut data)?;
		sent(data.len() as u64);
		if let (true, Some(b)) = (self.damage, data.first_mut()) {
			*b ^= 1;
		}
		self.state
			.lock()
			.write(path, data)
			.map_err(|e| Error::from_sce(e, path))
	}

	fn mkdir(&mut self, path: &str) -> Result<()> {
		self.step()?;
		self.state.lock().mkdir(path).map_err(|e| Error::from_sce(e, path))
	}

	fn remove(&mut self, path: &str) -> Result<()> {
		self.step()?;
		self.state.lock().remove(path).map_err(|e| Error::from_sce(e, path))
	}

	fn rename(&mut self, from: &str, to: &str) -> Result<()> {
		self.step()?;
		self.state.lock().rename(from, to).map_err(|e| Error::from_sce(e, from))
	}

	fn command(&mut self, line: &str, _wait: Duration) -> Result<String> {
		self.step()?;
		Ok(self.state.lock().exec(line))
	}

	fn set_cancel(&mut self, cancel: Option<Cancel>) {
		self.cancel = cancel;
	}
}
