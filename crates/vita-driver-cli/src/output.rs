//! Printing. Results go to standard output, everything else to standard error. Text of the console passes [`clean`].

use std::fmt::Write as _;
use std::io::{self, IsTerminal, Write};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::error::{CliError, Result, code};

/// How to talk to the user.
#[derive(Debug, Clone, Copy)]
pub struct Out {
	pub json: bool,
	pub yes: bool,
}

/// Characters that a terminal obeys, or that show a name in another order than it has.
fn hostile(c: char) -> bool {
	c.is_control() || matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// Text for one line of a terminal.
pub fn clean(text: &str) -> String {
	text.replace(hostile, "?")
}

/// Clean text of several lines.
fn clean_lines(text: &str) -> String {
	text.replace(|c| hostile(c) && !matches!(c, '\n' | '\t'), "?")
}

/// A value as JSON that is safe on a terminal too: serde_json escapes only the characters below U+0020.
pub fn json_text(value: &Value) -> String {
	let mut text = String::new();
	for c in format!("{value:#}\n").chars() {
		if hostile(c) && c != '\n' {
			let _ = write!(text, "\\u{:04x}", u32::from(c));
		} else {
			text.push(c);
		}
	}
	text
}

impl Out {
	/// Tell what happened; not with `--json`.
	pub fn note(self, text: &str) {
		if !self.json {
			eprintln!("{}", clean_lines(text));
		}
	}

	/// Print a result.
	pub fn text(self, text: &str) -> Result<()> {
		write_out(clean_lines(text).as_bytes())
	}

	/// Print a result for a script.
	pub fn json(self, value: &Value) -> Result<()> {
		write_out(json_text(value).as_bytes())
	}

	/// Ask before something that cannot be taken back. Without a terminal only `--yes` is an answer.
	pub fn ask(self, question: &str) -> Result<()> {
		if self.yes {
			return Ok(());
		}
		if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
			return Err(CliError::usage(question.replace('\n', " ")).hint("Answer in a terminal, or with --yes."));
		}
		eprint!("{} [y/N] ", clean_lines(question));
		let mut answer = String::new();
		io::stdin().read_line(&mut answer)?;
		if matches!(answer.trim().to_lowercase().as_str(), "y" | "yes") {
			Ok(())
		} else {
			Err(CliError::new(code::CANCELLED, "cancelled", "nothing was changed"))
		}
	}

	/// Progress on a terminal. `unit` writes an amount.
	pub fn bar(self, unit: fn(u64) -> String) -> Bar {
		Bar {
			unit: (!self.json && io::stderr().is_terminal()).then_some(unit),
			shown: None,
		}
	}
}

/// One line that tells how far a transfer is; it goes away at the end.
pub struct Bar {
	unit: Option<fn(u64) -> String>,
	shown: Option<Instant>,
}

impl Bar {
	pub fn update(&mut self, p: vita_link::Progress) {
		let Some(unit) = self.unit else { return };
		if self.shown.is_some_and(|t| t.elapsed() < Duration::from_millis(100)) {
			return;
		}
		self.shown = Some(Instant::now());
		let percent = (u128::from(p.done) * 100).checked_div(p.total.into()).unwrap_or(100);
		let line = format!("{percent:3}%  {} of {}", unit(p.done), unit(p.total));
		// Spaces cover the longer line before it: the classic console of Windows shows escape sequences as text.
		eprint!("\r{line:<40}");
	}
}

impl Drop for Bar {
	fn drop(&mut self) {
		if self.shown.is_some() {
			eprint!("\r{:40}\r", "");
		}
	}
}

fn write_out(data: &[u8]) -> Result<()> {
	let mut out = io::stdout().lock();
	out.write_all(data)?;
	Ok(out.flush()?)
}

/// Standard output for the contents of a file: as they are, but clean on a terminal.
pub fn contents() -> Box<dyn Write> {
	if io::stdout().is_terminal() {
		Box::new(Screen {
			to: io::stdout(),
			rest: Vec::new(),
		})
	} else {
		Box::new(io::stdout())
	}
}

struct Screen<W: Write> {
	to: W,
	/// The start of a character whose end has not come yet.
	rest: Vec<u8>,
}

impl<W: Write> Write for Screen<W> {
	fn write(&mut self, data: &[u8]) -> io::Result<usize> {
		self.rest.extend_from_slice(data);
		let whole = match std::str::from_utf8(&self.rest) {
			Err(e) if e.error_len().is_none() => e.valid_up_to(),
			_ => self.rest.len(),
		};
		let text = clean_lines(&String::from_utf8_lossy(&self.rest[..whole]));
		self.rest.drain(..whole);
		self.to.write_all(text.as_bytes())?;
		Ok(data.len())
	}

	fn flush(&mut self) -> io::Result<()> {
		self.to.flush()
	}
}

/// `12.3 MiB`.
pub fn size(bytes: u64) -> String {
	let mut value = bytes as f64;
	let mut unit = "B";
	for next in ["KiB", "MiB", "GiB", "TiB"] {
		if value < 1024.0 {
			break;
		}
		value /= 1024.0;
		unit = next;
	}
	if unit == "B" {
		format!("{bytes} B")
	} else {
		format!("{value:.1} {unit}")
	}
}

/// `1 entry`, `2 entries`.
pub fn entries(n: u64) -> String {
	format!("{n} {}", if n == 1 { "entry" } else { "entries" })
}

/// Seconds since 1970 as `2026-12-26 14:30`, by the console's clock.
pub fn date(seconds: i64) -> String {
	let (day, time) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
	// Howard Hinnant's `civil_from_days`.
	let z = day + 719_468;
	let era = z.div_euclid(146_097);
	let doe = z.rem_euclid(146_097);
	let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
	let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
	let mp = (5 * doy + 2) / 153;
	let month = if mp < 10 { mp + 3 } else { mp - 9 };
	let year = yoe + era * 400 + i64::from(month <= 2);
	let (hour, minute) = (time / 3600, time % 3600 / 60);
	format!(
		"{year:04}-{month:02}-{:02} {hour:02}:{minute:02}",
		doy - (153 * mp + 2) / 5 + 1
	)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_terminal_gets_no_control_characters() {
		assert_eq!(clean("a\x1b[2J\nb\u{9b}c\u{202e}d é"), "a?[2J?b?c?d é");
		let json = json_text(&Value::from("\u{9b}\x7f\x1b\n"));
		assert_eq!(json, "\"\\u009b\\u007f\\u001b\\n\"\n");
		assert_eq!(
			serde_json::from_str::<String>(&json).unwrap(),
			"\u{9b}\x7f\x1b\n",
			"nothing is lost"
		);
	}

	#[test]
	fn a_file_on_a_terminal_is_clean_wherever_it_is_cut() {
		let file = "é\t日\u{9b}2J\x1b\n".as_bytes();
		for cut in 0..=file.len() {
			let mut to = Vec::new();
			let mut screen = Screen {
				to: &mut to,
				rest: Vec::new(),
			};
			screen.write_all(&file[..cut]).unwrap();
			screen.write_all(&file[cut..]).unwrap();
			assert_eq!(String::from_utf8(to).unwrap(), "é\t日?2J?\n", "cut at {cut}");
		}
	}

	#[test]
	fn writes_dates_and_sizes() {
		for (seconds, text) in [
			(0, "1970-01-01 00:00"),
			(-1, "1969-12-31 23:59"),
			(951_782_400, "2000-02-29 00:00"),
			(1_763_400_000, "2025-11-17 17:20"),
			(4_107_542_399, "2100-02-28 23:59"),
		] {
			assert_eq!(date(seconds), text);
		}
		assert_eq!(size(1023), "1023 B");
		assert_eq!(size(96_862_208), "92.4 MiB");
	}
}
