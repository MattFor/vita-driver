//! PlayStation Vita file formats: read them, check them, explain them.
//!
//! - [`sfo`]: `PARAM.SFO`, the description of an application
//! - [`vpk`]: homebrew packages, and what is wrong or dangerous about one
//! - [`dump`]: crash dumps (`psp2core-*.psp2dmp`), with functions and lines from an unstripped ELF
//! - [`tai`]: taiHEN's `config.txt`
//! - [`error`](mod@error): what a `0x80xxxxxx` code means
//!
//! Nothing here trusts its input: a damaged or hostile file is an [`Error`], never a panic, and no size field of a file
//! decides how much memory is taken.
//!
//! The feature `install` adds what needs a console: `install` for a package, and `tai::check_on`.

pub mod dump;
pub mod error;
#[cfg(feature = "install")]
mod install;
mod module;
pub mod sfo;
pub mod tai;
pub mod vpk;

#[cfg(feature = "install")]
pub use install::install;
pub use sfo::Sfo;
pub use vpk::{Vpk, check_module};

use std::fmt;

/// Result alias of this crate.
pub type Result<T> = std::result::Result<T, Error>;

/// Everything that can go wrong with a file.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// The file is not of the expected kind, or damaged. The text says where.
	#[error("{0}")]
	Invalid(String),
	/// The package cannot be installed; the text lists why.
	#[error("this package cannot be installed: {0}")]
	NotInstallable(String),
	/// The package can brick a console, and the caller did not allow that; the text says how.
	#[error("not installed, because this package can brick the console: {0}")]
	Dangerous(String),
	/// Reading the file failed.
	#[error(transparent)]
	Io(#[from] std::io::Error),
	/// The console failed or refused.
	#[cfg(feature = "install")]
	#[error(transparent)]
	Vita(#[from] vita_link::Error),
}

/// How serious a [`Finding`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
	/// Worth knowing before going on.
	Warning,
	/// It does not work like this.
	Error,
	/// It can brick the console.
	Danger,
}

impl fmt::Display for Level {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(match self {
			Self::Warning => "warning",
			Self::Error => "error",
			Self::Danger => "danger",
		})
	}
}

/// Something a check noticed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
	/// How serious it is.
	pub level: Level,
	/// The line it is about, from 1, in a text file.
	pub line: Option<usize>,
	/// What is wrong and what to do.
	pub text: String,
}

impl fmt::Display for Finding {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self.line {
			Some(line) => write!(f, "{}: line {line}: {}", self.level, self.text),
			None => write!(f, "{}: {}", self.level, self.text),
		}
	}
}

/// A little-endian `u32` at `at`, if the data is long enough.
fn u32_at(data: &[u8], at: usize) -> Option<u32> {
	let bytes = data.get(at..at.checked_add(4)?)?;
	Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

/// A little-endian `u16` at `at`, if the data is long enough.
fn u16_at(data: &[u8], at: usize) -> Option<u16> {
	let bytes = data.get(at..at.checked_add(2)?)?;
	Some(u16::from_le_bytes(bytes.try_into().ok()?))
}

/// The bytes before the first NUL as text, or all of them.
fn c_str(data: &[u8]) -> String {
	let end = data.iter().position(|b| *b == 0).unwrap_or(data.len());
	String::from_utf8_lossy(&data[..end]).into_owned()
}

/// Text of a file for one line of a terminal: no control characters.
fn one_line(text: &str) -> String {
	text.replace(char::is_control, " ").trim().to_owned()
}
