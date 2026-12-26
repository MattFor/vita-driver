//! The operations a program uses, and their data.

use std::io::{Read, Write};
use std::sync::Arc;

use crate::command::Command;
use crate::error::Result;
use crate::path::VitaPath;

/// A check that ends a running operation early once it returns `true`.
pub type Cancel = Arc<dyn Fn() -> bool + Send + Sync>;

/// How the console is reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Link {
	/// The USB cable.
	Usb,
	/// Wi-Fi.
	Net,
}

/// What is known about a connected console.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Info {
	/// How it is reached.
	pub link: Link,
	/// The serial device (`/dev/ttyACM0`) or the network address.
	pub address: String,
	/// VitaCompanion's version, e.g. `1.13`.
	pub companion: String,
	/// The commands it lists in `help`. Forks reuse version numbers, so this decides what it can do.
	pub commands: Vec<String>,
	/// The partitions that answered, e.g. `ux0`.
	pub partitions: Vec<String>,
}

/// A file or folder.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Entry {
	/// The last path component; the partition name for a partition's root.
	pub name: String,
	/// Whether it is a folder.
	pub is_dir: bool,
	/// Bytes; 0 for a folder.
	pub size: u64,
	/// Seconds since 1970, by the console's clock. USB does not tell it.
	pub modified: Option<i64>,
}

/// Bytes done, of a known total.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Progress {
	/// Bytes so far.
	pub done: u64,
	/// All bytes.
	pub total: u64,
}

/// How an upload is checked before it replaces the old file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Verify {
	/// Read it back and compare the contents.
	#[default]
	Contents,
	/// Compare the size only. System files are always read back.
	Size,
}

/// Options of [`Vita::write`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct WriteOptions {
	/// Replace an existing file. Without it an existing file is [`crate::Error::AlreadyExists`].
	pub overwrite: bool,
	/// How the upload is checked.
	pub verify: Verify,
}

/// What a connection may change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Access {
	/// System files ([`crate::path::protected`]) are read-only.
	#[default]
	Normal,
	/// System files too. Only for a user's own explicit request, never for an agent.
	System,
}

/// A console. One operation at a time; every wait is bounded.
pub trait Vita: Send {
	/// Describe the console.
	fn info(&mut self) -> Result<Info>;

	/// List a folder, in the console's order, without `.` and `..`.
	fn list(&mut self, dir: &VitaPath) -> Result<Vec<Entry>>;

	/// Describe one file or folder.
	fn stat(&mut self, path: &VitaPath) -> Result<Entry>;

	/// Copy up to `len` bytes from `offset` into `sink`, and return how many there were. Fewer means the file ended.
	fn read(&mut self, path: &VitaPath, offset: u64, len: u64, sink: &mut dyn Write) -> Result<u64>;

	/// Create or replace a file with exactly `size` bytes of `source`. The parent folder must exist. The upload goes
	/// to a temporary name and is checked first, so a failure leaves the old file. `source` must not be slow: the
	/// console gives up after 5 s without data.
	fn write(
		&mut self,
		path: &VitaPath,
		size: u64,
		source: &mut dyn Read,
		options: WriteOptions,
		progress: &mut dyn FnMut(Progress),
	) -> Result<()>;

	/// Create a folder. The parent must exist.
	fn mkdir(&mut self, path: &VitaPath) -> Result<()>;

	/// Delete a file or an empty folder.
	fn remove(&mut self, path: &VitaPath) -> Result<()>;

	/// Move within a partition. An existing target is [`crate::Error::AlreadyExists`].
	fn rename(&mut self, from: &VitaPath, to: &VitaPath) -> Result<()>;

	/// Move a file within a partition, in the place of a file at `to` if there is one. One operation, so that no other
	/// program gets the console in the middle; a failure leaves the old file, or names its place. The old file of a
	/// system file stays beside it as `NAME.vita-old`, unless that is the one that moves back.
	fn replace(&mut self, from: &VitaPath, to: &VitaPath) -> Result<()>;

	/// Run commands as one chain and return the console's text. An `Error:` line becomes [`crate::Error::Refused`].
	fn run(&mut self, commands: &[Command]) -> Result<String>;

	/// Set what this connection may change. It starts as [`Access::Normal`].
	fn set_access(&mut self, access: Access);

	/// Let later operations stop early with [`crate::Error::Cancelled`]. `None` removes the check.
	fn set_cancel(&mut self, cancel: Option<Cancel>);
}
