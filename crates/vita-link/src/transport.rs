//! The raw operations VitaCompanion offers, on USB or on the network.

use std::io::{Read, Write};

use crate::error::Result;
use crate::types::{Cancel, Entry, Link};

/// One connection to VitaCompanion. No safety rules here: [`crate::Device`] adds them. Paths are `ux0:dir/file`.
pub trait Transport: Send {
	/// Which transport it is.
	fn link(&self) -> Link;

	/// The serial device or network address.
	fn address(&self) -> String;

	/// The longest command chain in bytes that is safe to send.
	fn max_command(&self) -> usize;

	/// The raw listing; may hold `.` and `..`.
	fn list(&mut self, path: &str) -> Result<Vec<Entry>>;

	/// Describe a file or folder. `ux0:` is a partition's root.
	fn stat(&mut self, path: &str) -> Result<Entry>;

	/// Copy up to `len` (not 0) bytes from `offset`.
	fn get(&mut self, path: &str, offset: u64, len: u64, sink: &mut dyn Write) -> Result<u64>;

	/// Upload `size` bytes to a path that nothing else uses. May leave a partial file when it fails.
	fn put(&mut self, path: &str, size: u64, source: &mut dyn Read, sent: &mut dyn FnMut(u64)) -> Result<()>;

	/// Create a folder.
	fn mkdir(&mut self, path: &str) -> Result<()>;

	/// Delete a file or an empty folder.
	fn remove(&mut self, path: &str) -> Result<()>;

	/// Rename; whether an existing target is replaced is not defined.
	fn rename(&mut self, from: &str, to: &str) -> Result<()>;

	/// Send one line of commands and return the text of the reply. `wait` is the time the chain itself may take, on top
	/// of the transport's normal answer time.
	fn command(&mut self, line: &str, wait: std::time::Duration) -> Result<String>;

	/// See [`crate::Vita::set_cancel`].
	fn set_cancel(&mut self, cancel: Option<Cancel>);
}
