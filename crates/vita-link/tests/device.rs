//! What `Device` makes of a console's text.
#![allow(clippy::unwrap_used)]

use std::io::{Read, Write};
use std::time::Duration;

use vita_link::{Cancel, Command, Device, Entry, Error, Link, Result, Transport, Vita};

/// A console that answers every command with the same text, and has only empty partitions.
struct Says(&'static str);

fn no_files<T>() -> Result<T> {
	Err(Error::NotFound(String::new()))
}

impl Transport for Says {
	fn link(&self) -> Link {
		Link::Net
	}

	fn address(&self) -> String {
		"test".into()
	}

	fn max_command(&self) -> usize {
		100
	}

	fn list(&mut self, _: &str) -> Result<Vec<Entry>> {
		no_files()
	}

	fn stat(&mut self, path: &str) -> Result<Entry> {
		Ok(Entry {
			name: path.into(),
			is_dir: true,
			size: 0,
			modified: None,
		})
	}

	fn get(&mut self, _: &str, _: u64, _: u64, _: &mut dyn Write) -> Result<u64> {
		no_files()
	}

	fn put(&mut self, _: &str, _: u64, _: &mut dyn Read, _: &mut dyn FnMut(u64)) -> Result<()> {
		no_files()
	}

	fn mkdir(&mut self, _: &str) -> Result<()> {
		no_files()
	}

	fn remove(&mut self, _: &str) -> Result<()> {
		no_files()
	}

	fn rename(&mut self, _: &str, _: &str) -> Result<()> {
		no_files()
	}

	fn command(&mut self, _: &str, _: Duration) -> Result<String> {
		Ok(self.0.into())
	}

	fn set_cancel(&mut self, _: Option<Cancel>) {}
}

/// Any machine at the console's address can send this, and programs show it in a terminal.
#[test]
fn its_version_and_errors_cannot_steer_a_terminal() {
	let info = Device::new(Says("vitacompanion 1.13\x1b[2J\x07\n")).info().unwrap();
	assert_eq!(info.companion, "1.13[2J");
	let refused = Device::new(Says("Error: no\x1b]0;x\x07\n")).run(&[Command::Screenshot]);
	assert!(matches!(refused, Err(Error::Refused(why)) if why == "no]0;x"));
}
