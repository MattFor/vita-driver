//! Errors as exit codes, with the next step for the user.

use std::io;
use std::path::Path;

use serde_json::json;
use vita_link::Error as Link;

use crate::output::clean;

/// Exit codes; `vita --help` has the table.
pub mod code {
	pub const FAILURE: u8 = 1;
	pub const USAGE: u8 = 2;
	pub const NO_CONSOLE: u8 = 3;
	pub const PERMISSION: u8 = 4;
	pub const BUSY: u8 = 5;
	pub const NOT_FOUND: u8 = 6;
	pub const EXISTS: u8 = 7;
	pub const FULL: u8 = 8;
	pub const LOST: u8 = 9;
	pub const CANCELLED: u8 = 10;
}

/// A failed command.
#[derive(Debug)]
pub struct CliError {
	/// The exit code.
	pub code: u8,
	/// A name for scripts, e.g. `not_found`.
	pub kind: &'static str,
	/// What happened; empty when the output already says it.
	pub message: String,
	/// What to do.
	pub hint: Option<String>,
}

pub type Result<T, E = CliError> = std::result::Result<T, E>;

impl CliError {
	pub fn new(code: u8, kind: &'static str, message: impl Into<String>) -> Self {
		Self {
			code,
			kind,
			message: message.into(),
			hint: None,
		}
	}

	pub fn usage(message: impl Into<String>) -> Self {
		Self::new(code::USAGE, "usage", message)
	}

	/// A command that worked and found something wrong.
	pub fn found() -> Self {
		Self::new(code::FAILURE, "found", "")
	}

	/// Add the next step, unless there is a better one already.
	pub fn hint(mut self, hint: impl Into<String>) -> Self {
		self.hint.get_or_insert(hint.into());
		self
	}

	/// Add the next step to one kind of error.
	pub fn hint_for(self, kind: &str, hint: &str) -> Self {
		if self.kind == kind { self.hint(hint) } else { self }
	}

	/// A failure with a local file.
	pub fn local(path: &Path) -> impl Fn(io::Error) -> Self {
		move |e| io::Error::new(e.kind(), format!("{}: {e}", path.display())).into()
	}

	pub fn report(&self, json: bool) {
		if self.message.is_empty() {
			return;
		}
		if json {
			let (kind, code, message, hint) = (self.kind, self.code, &self.message, &self.hint);
			let error = json!({ "error": { "kind": kind, "code": code, "message": message, "hint": hint } });
			eprint!("{}", crate::output::json_text(&error));
			return;
		}
		eprintln!("vita: {}", clean(&self.message));
		for line in self.hint.iter().flat_map(|h| h.lines()) {
			eprintln!("  {}", clean(line));
		}
	}
}

impl From<io::Error> for CliError {
	fn from(e: io::Error) -> Self {
		let (code, kind) = match e.kind() {
			// `vita ls | head`: the reader has enough.
			io::ErrorKind::BrokenPipe => return Self::new(0, "broken_pipe", ""),
			io::ErrorKind::NotFound => (code::NOT_FOUND, "not_found"),
			io::ErrorKind::AlreadyExists => (code::EXISTS, "already_exists"),
			_ => (code::FAILURE, "io"),
		};
		Self::new(code, kind, e.to_string())
	}
}

impl From<Link> for CliError {
	fn from(e: Link) -> Self {
		let e = match e {
			Link::Io(e) => return e.into(),
			e => e,
		};
		let doctor = Some("vita doctor finds out why");
		let (code, kind, hint) = match &e {
			Link::NotFound(_) => (code::NOT_FOUND, "not_found", None),
			Link::AlreadyExists(_) => (code::EXISTS, "already_exists", None),
			Link::NotEmpty(_) => (code::FAILURE, "not_empty", None),
			Link::IsDirectory(_) => (code::FAILURE, "is_directory", None),
			Link::NotDirectory(_) => (code::FAILURE, "not_directory", None),
			Link::InvalidPath(_) => (code::USAGE, "invalid_path", None),
			Link::CrossPartition(_) => (
				code::FAILURE,
				"cross_partition",
				Some("copy it with vita get and vita put, then delete the old one"),
			),
			Link::StorageFull(_) => (code::FULL, "storage_full", None),
			Link::NotAllowed(_) => (code::FAILURE, "not_allowed", None),
			Link::Unsupported(_) => (code::FAILURE, "unsupported", None),
			Link::Busy(_) => (
				code::BUSY,
				"busy",
				Some("try again when it is done; vita status shows what runs"),
			),
			Link::Damaged(_) => (code::FAILURE, "damaged", Some("try again")),
			Link::Cancelled => (code::CANCELLED, "cancelled", None),
			Link::Protocol(_) => (code::FAILURE, "protocol", None),
			Link::Timeout(_) => (code::LOST, "timeout", doctor),
			Link::Disconnected(_) => (code::LOST, "disconnected", doctor),
			Link::PermissionDenied(_) => (
				code::PERMISSION,
				"permission_denied",
				Some("vita doctor shows the commands that allow it"),
			),
			Link::Refused(text) => {
				let meaning = explain(text);
				let error = Self::new(code::FAILURE, "refused", e.to_string());
				return Self { hint: meaning, ..error };
			}
			_ => (code::FAILURE, "error", None),
		};
		let error = Self::new(code, kind, e.to_string());
		match hint {
			Some(hint) => error.hint(hint),
			None => error,
		}
	}
}

/// The meaning of the first error code in a text.
fn explain(text: &str) -> Option<String> {
	let code = text.get(text.find("0x8")?..)?.get(..10)?;
	vita_formats::error::describe(vita_formats::error::parse(code)?).map(|c| c.to_string())
}

impl From<vita_formats::Error> for CliError {
	fn from(e: vita_formats::Error) -> Self {
		use vita_formats::Error as F;
		match e {
			F::Vita(e) => e.into(),
			F::Io(e) => e.into(),
			F::NotInstallable(_) => Self::new(code::FAILURE, "not_installable", e.to_string()),
			F::Dangerous(_) => Self::new(code::FAILURE, "dangerous", e.to_string())
				.hint("--allow-dangerous installs it; only for a package from a trusted author"),
			_ => Self::new(code::FAILURE, "invalid_file", e.to_string()),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn explains_a_code_of_the_console() {
		let e = CliError::from(Link::Refused("Could not promote (0x8001001C)".into()));
		assert!(e.hint.unwrap().contains("ENOSPC"));
		for text in ["no code", "0x8", "0x8é0000000", "at 0x8zzzzzzz"] {
			assert_eq!(explain(text), None, "{text}");
		}
	}
}
