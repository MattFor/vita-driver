//! `PARAM.SFO`: the key and value table that describes an application, a patch or a save.

use std::io::Read;

use crate::{Error, Result, c_str, one_line, u16_at, u32_at};

/// The largest file that is read. Real ones have a few KiB.
const MAX_SIZE: u64 = 1 << 20;
/// Longer than every real key.
const MAX_KEY: usize = 64;

/// The value of a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
	/// Text.
	Text(String),
	/// A number.
	Number(u32),
	/// Bytes without a meaning of their own.
	Binary(Vec<u8>),
}

/// A parsed `PARAM.SFO`.
///
/// ```no_run
/// let sfo = vita_formats::Sfo::parse(&std::fs::read("param.sfo")?)?;
/// println!("{} ({})", sfo.title().unwrap_or_default(), sfo.title_id().unwrap_or("no title ID"));
/// # Ok::<(), vita_formats::Error>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sfo {
	entries: Vec<(String, Value)>,
}

impl Sfo {
	/// Read and parse.
	pub fn read(reader: impl Read) -> Result<Self> {
		let mut data = Vec::new();
		if reader.take(MAX_SIZE + 1).read_to_end(&mut data)? as u64 > MAX_SIZE {
			return Err(invalid("is larger than 1 MiB"));
		}
		Self::parse(&data)
	}

	/// Parse the bytes of a file.
	pub fn parse(data: &[u8]) -> Result<Self> {
		if !data.starts_with(b"\0PSF") {
			return Err(invalid("does not start with \\0PSF"));
		}
		let header = |at| {
			u32_at(data, at)
				.map(|v| v as usize)
				.ok_or_else(|| invalid("is cut short"))
		};
		let (keys, values, count) = (header(8)?, header(12)?, header(16)?);
		let table = data.get(20..).unwrap_or_default();
		if count > table.len() / 16 || 20 + 16 * count > keys || keys > values || values > data.len() {
			return Err(invalid("has tables that do not fit the file"));
		}
		let (keys, values) = (&data[keys..values], &data[values..]);
		let mut left = values.len();
		let mut entries = Vec::with_capacity(count);
		for row in table.as_chunks::<16>().0.iter().take(count) {
			let field = |at| u32_at(row, at).unwrap_or_default() as usize;
			let key = keys
				.get(u16_at(row, 0).unwrap_or_default().into()..)
				.and_then(|k| k.iter().take(MAX_KEY).position(|b| *b == 0).map(|end| &k[..end]))
				.ok_or_else(|| invalid("has a key that does not end"))?;
			let key = String::from_utf8_lossy(key).into_owned();
			let (mut used, at) = (field(4), field(12));
			if row[3] == 2 {
				// Adrenaline Bubbles Manager writes a length of 1 for a longer title. The console reads up to the NUL.
				// Without one, all of its room is the text, and counts below: a small file must not cost much time.
				let room = values.get(at..).unwrap_or_default();
				let room = &room[..room.len().min(field(8))];
				used = used.max(room.iter().position(|b| *b == 0).unwrap_or(room.len()));
			}
			let value = at
				.checked_add(used)
				.and_then(|end| values.get(at..end))
				.ok_or_else(|| invalid(&format!("has a value outside the file: {key}")))?;
			// Real values share no bytes. Without this check a small file could ask for gigabytes.
			left = left
				.checked_sub(used)
				.ok_or_else(|| invalid("has values that overlap"))?;
			let value = match row[3] {
				2 => Value::Text(c_str(value)),
				4 => Value::Number(
					u32_at(value, 0).ok_or_else(|| invalid(&format!("has a number that is too short: {key}")))?,
				),
				_ => Value::Binary(value.to_vec()),
			};
			entries.push((key, value));
		}
		Ok(Self { entries })
	}

	/// Every key and value, in the order of the file.
	pub fn entries(&self) -> &[(String, Value)] {
		&self.entries
	}

	/// The value of `key`, e.g. `CATEGORY`.
	pub fn get(&self, key: &str) -> Option<&Value> {
		self.entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
	}

	/// The value of `key`, if it is text.
	pub fn text(&self, key: &str) -> Option<&str> {
		match self.get(key)? {
			Value::Text(text) => Some(text),
			_ => None,
		}
	}

	/// The application's name on one line.
	pub fn title(&self) -> Option<String> {
		["TITLE", "STITLE"]
			.iter()
			.filter_map(|key| self.text(key))
			.map(one_line)
			.find(|title| !title.is_empty())
	}

	/// The title ID, e.g. `ABCD00001`; `None` if it is not nine upper-case letters and digits, as the console wants it.
	pub fn title_id(&self) -> Option<&str> {
		self.text("TITLE_ID")
			.filter(|id| id.len() == 9 && id.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()))
	}

	/// The application's version, e.g. `01.00`.
	pub fn version(&self) -> Option<&str> {
		self.text("APP_VER").or_else(|| self.text("VERSION"))
	}

	/// The content ID, e.g. `EP9000-ABCD00001_00-0000000000000000`. Homebrew often has none.
	pub fn content_id(&self) -> Option<&str> {
		self.text("CONTENT_ID").filter(|id| !id.is_empty())
	}
}

fn invalid(why: &str) -> Error {
	Error::Invalid(format!("the PARAM.SFO {why}"))
}
