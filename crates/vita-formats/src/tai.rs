//! taiHEN's `config.txt`: which plugins load, and when.
//!
//! taiHEN accepts nearly every file and drops what it cannot use without a word, so a check on the host is the only one
//! there is. The rules here follow its [parser](https://github.com/DaveeFTW/taihen-parser).

use std::collections::{HashMap, HashSet};

use crate::{Finding, Level};

/// The largest file that is checked. Real ones have a few KiB.
const MAX_SIZE: usize = 1 << 20;
/// taiHEN stops reading the file at a line of this many bytes.
const LINE_LIMIT: usize = 256;
/// Every partition of the console, and `uma0`-like names that plugins add.
const DEVICES: [&str; 15] = [
	"ux0", "ur0", "uma0", "imc0", "xmc0", "grw0", "gro0", "vs0", "os0", "sa0", "pd0", "vd0", "tm0", "ud0", "sd0",
];
/// Plugins that all put storage at `ux0:`.
const STORAGE: [&str; 4] = ["storagemgr", "gamesd", "usbmc", "yamt"];

/// One plugin line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plugin {
	/// Its line, from 1.
	pub line: usize,
	/// The section it is in: `KERNEL`, `ALL`, `main` or a title ID.
	pub section: String,
	/// The path as written.
	pub path: String,
}

/// What a line of the file is to taiHEN.
enum Line<'a> {
	/// `*NAME`, or `*!NAME`, which ends the file for that title.
	Section {
		name: &'a str,
		halt: bool,
	},
	Path(&'a str),
}

/// A line that taiHEN cannot use.
struct Broken {
	/// Whether it also ends the file for taiHEN.
	ends: bool,
	why: &'static str,
}

/// The lines that mean something, with their numbers.
fn lines(config: &[u8]) -> Vec<(usize, std::result::Result<Line<'_>, Broken>)> {
	let mut found = Vec::new();
	let mut number = 1;
	// A lone carriage return ends a line too; CRLF only adds an empty one.
	for physical in config.split(|b| *b == b'\n') {
		for raw in physical.split(|b| *b == b'\r') {
			let mut broken = |ends, why| found.push((number, Err(Broken { ends, why })));
			if raw.contains(&0) {
				broken(true, "has a NUL byte, which ends the file; save it as plain UTF-8 text");
				return found;
			}
			if raw.len() >= LINE_LIMIT {
				broken(
					true,
					"has 256 bytes or more; taiHEN ignores it and the rest of the file",
				);
				continue;
			}
			let Ok(text) = std::str::from_utf8(raw) else {
				broken(false, "is not valid UTF-8; save the file as UTF-8");
				continue;
			};
			let text = trim(text);
			if let Some(name) = text.strip_prefix('*') {
				let name = trim(name);
				let halted = name.strip_prefix('!');
				let name = halted.map_or(name, trim);
				found.push((
					number,
					Ok(Line::Section {
						name,
						halt: halted.is_some(),
					}),
				));
			} else if !text.is_empty() && !text.starts_with('#') {
				found.push((number, Ok(Line::Path(text))));
			}
		}
		number += 1;
	}
	found
}

/// Remove what C's `isspace` calls a space.
fn trim(text: &str) -> &str {
	text.trim_matches([' ', '\t', '\n', '\r', '\x0B', '\x0C'])
}

/// Every plugin that taiHEN can load from this file, in its order. Lines that it never reaches are left out.
pub fn plugins(config: &[u8]) -> Vec<Plugin> {
	let mut section = None;
	let mut found = Vec::new();
	for (line, content) in lines(config) {
		match content {
			Ok(Line::Section { name, .. }) => section = Some(name),
			Ok(Line::Path(path)) => found.extend(section.map(|section| Plugin {
				line,
				section: section.to_owned(),
				path: path.to_owned(),
			})),
			Err(broken) if broken.ends => break,
			Err(_) => {}
		}
	}
	found
}

/// Check a file on its own. [`compare`] checks it against the file it replaces.
pub fn check(config: &[u8]) -> Vec<Finding> {
	let mut found = Vec::new();
	let mut add = |level, line, text: String| found.push(Finding { level, line, text });
	if config.len() > MAX_SIZE {
		add(
			Level::Error,
			None,
			"is larger than 1 MiB, so it is no taiHEN configuration".into(),
		);
		return found;
	}
	// taiHEN allocates whole pages and does not end the text itself.
	if !config.is_empty() && config.len().is_multiple_of(4096) {
		add(
			Level::Warning,
			None,
			"the size is a multiple of 4096 bytes, and taiHEN can then read past the end; add an empty line".into(),
		);
	}
	let bom = config.starts_with(b"\xEF\xBB\xBF");
	if bom {
		add(
			Level::Error,
			Some(1),
			"starts with a byte order mark, so taiHEN does not see the first section; save as UTF-8 without BOM".into(),
		);
	}
	let config = if bom { &config[3..] } else { config };

	let mut section: Option<&str> = None;
	let mut halted: HashSet<&str> = HashSet::new();
	let mut halting = None;
	let mut listed: HashSet<(&str, String)> = HashSet::new();
	let mut in_a_title: HashSet<String> = HashSet::new();
	let mut storage: HashMap<&str, usize> = HashMap::new();
	let mut plugins = 0;
	for (line, content) in lines(config) {
		let mut add = |level, text: String| add(level, Some(line), text);
		match content {
			Err(broken) => add(Level::Error, format!("the line {}", broken.why)),
			Ok(Line::Section { name, halt }) => {
				halted.extend(halting.take());
				if halt {
					halting = Some(name);
				}
				if halted.contains(name) || (name != "KERNEL" && halted.contains("ALL")) {
					add(
						Level::Warning,
						format!("the section *{name} is never read: a section with *! above ends the file for it"),
					);
				}
				section = Some(name);
				if let Some((level, text)) = check_section(name) {
					add(level, text);
				}
			}
			Ok(Line::Path(path)) => {
				plugins += 1;
				let Some(section) = section else {
					add(
						Level::Error,
						format!("{path} is above the first section, so it never loads; put a line like *main above it"),
					);
					continue;
				};
				let kernel = section == "KERNEL";
				if let Some(text) = check_path(path, kernel) {
					add(Level::Error, text);
					continue;
				}
				let lower = path.to_lowercase().replacen(":/", ":", 1);
				if kernel && !lower.starts_with("ur0:") {
					add(
						Level::Warning,
						format!("{path} is not on ur0:, so the kernel plugin is gone when the card is out"),
					);
				}
				if let Some(name) = STORAGE.iter().find(|name| kernel && lower.contains(**name)) {
					storage.insert(name, line);
				}
				let twice = listed.contains(&(section, lower.clone()))
					|| (!kernel && listed.contains(&("ALL", lower.clone())))
					|| (section == "ALL" && in_a_title.contains(&lower));
				if twice {
					add(
						Level::Warning,
						format!("{path} loads twice: the same list has it already"),
					);
				}
				if !kernel {
					in_a_title.insert(lower.clone());
				}
				listed.insert((section, lower));
			}
		}
	}
	if storage.len() > 1 {
		let mut names: Vec<_> = storage.keys().copied().collect();
		names.sort_unstable();
		add(
			Level::Warning,
			storage.values().copied().max(),
			format!("{} all mount storage and conflict; keep one", names.join(" and ")),
		);
	}
	if plugins == 0 {
		add(Level::Warning, None, "loads no plugin, not even HENkaku's own".into());
	}
	found
}

fn check_section(name: &str) -> Option<(Level, String)> {
	let error = |text| Some((Level::Error, text));
	if name.is_empty() {
		return error("a section without a name; write *KERNEL, *main, *ALL or a title ID".into());
	}
	if name.contains(char::is_whitespace) || name.contains('#') {
		return error(format!(
			"*{name}: everything after the * is the section's name; put a comment on a line of its own"
		));
	}
	let title = name.len() == 9 && name.bytes().all(|b| b.is_ascii_alphanumeric());
	let right = match name.to_ascii_lowercase().as_str() {
		"kernel" => "KERNEL".to_owned(),
		"main" => "main".to_owned(),
		"all" => "ALL".to_owned(),
		_ if title => name.to_ascii_uppercase(),
		_ => {
			return Some((
				Level::Warning,
				format!("*{name} is not KERNEL, main, ALL or a title ID like PCSE00000"),
			));
		}
	};
	if right == name {
		None
	} else {
		error(format!(
			"*{name} matches nothing: upper and lower case count; write *{right}"
		))
	}
}

fn check_path(path: &str, kernel: bool) -> Option<String> {
	let lower = path.to_lowercase();
	let ends = |suffix: &str| lower.ends_with(suffix);
	if path.contains('\\') || path.starts_with('/') {
		return Some(format!("{path}: write the path like ur0:tai/plugin.suprx"));
	}
	let Some((device, _)) = lower.split_once(':') else {
		return Some(format!("{path} has no partition; write it like ur0:tai/plugin.suprx"));
	};
	if !DEVICES.contains(&device) {
		return Some(format!("{path}: the console has no partition {device}:"));
	}
	if !ends(".skprx") && !ends(".suprx") {
		return Some(if lower.contains(".skprx") || lower.contains(".suprx") {
			format!("{path}: text after the path is read as part of it; put a comment on a line of its own")
		} else {
			format!("{path} is not a plugin: its name must end in .suprx, or in .skprx under *KERNEL")
		});
	}
	match (kernel, ends(".skprx")) {
		(true, false) => Some(format!("{path} is a user plugin; it cannot load under *KERNEL")),
		(false, true) => Some(format!("{path} is a kernel plugin; it loads only under *KERNEL")),
		_ => None,
	}
}

/// What a new file loses against the `old` one that would hurt: HENkaku, VitaCompanion, or every kernel plugin.
pub fn compare(old: &[u8], new: &[u8]) -> Vec<Finding> {
	let key = |p: &Plugin| (p.section.clone(), p.path.to_lowercase().replacen(":/", ":", 1));
	let (before, after) = (plugins(old), plugins(new));
	let kept: HashSet<_> = after.iter().map(key).collect();
	let mut found: Vec<_> = before
		.iter()
		.filter(|p| !kept.contains(&key(p)))
		.filter_map(|p| {
			let name = p.path.rsplit(['/', ':']).next().unwrap_or_default().to_lowercase();
			let (level, why) = if name.starts_with("henkaku.") {
				(Level::Error, "HENkaku does not work without it")
			} else if name.starts_with("vitacompanion") {
				(Level::Warning, "a computer cannot reach the console without it")
			} else {
				return None;
			};
			Some(Finding {
				level,
				line: None,
				text: format!("{} is gone from *{}: {why}", p.path, p.section),
			})
		})
		.collect();
	let kernel = |list: &[Plugin]| list.iter().any(|p| p.section == "KERNEL");
	if kernel(&before) && !kernel(&after) {
		found.push(Finding {
			level: Level::Warning,
			line: None,
			text: "the old file had kernel plugins under *KERNEL, the new one has none".into(),
		});
	}
	found
}

/// Check a file before it goes to `target` (`ur0:tai/config.txt`) on a console: [`check`], [`compare`] with the file
/// there, whether every plugin exists, and whether taiHEN reads that file at all. Changes nothing.
#[cfg(feature = "install")]
pub fn check_on(
	vita: &mut dyn vita_link::Vita,
	target: &vita_link::VitaPath,
	config: &[u8],
) -> crate::Result<Vec<Finding>> {
	use vita_link::VitaPath;

	let exists = |vita: &mut dyn vita_link::Vita, path: &VitaPath| match vita.stat(path) {
		Ok(entry) => Ok(!entry.is_dir),
		Err(vita_link::Error::NotFound(_)) => Ok(false),
		Err(e) => Err(e),
	};
	let mut found = check(config);
	let mut seen = HashSet::new();
	for plugin in plugins(config) {
		// A path on a firmware partition is out of reach, and `check` has told about a malformed one.
		let Ok(path) = VitaPath::parse(&plugin.path) else {
			continue;
		};
		if seen.insert(path.as_str().to_lowercase()) && !exists(vita, &path)? {
			found.push(Finding {
				level: Level::Error,
				line: Some(plugin.line),
				text: format!("{path} is not on the console"),
			});
		}
	}
	if exists(vita, target)? {
		let mut old = Vec::new();
		vita.read(target, 0, MAX_SIZE as u64, &mut old)?;
		found.extend(compare(&old, config));
	}
	let first = VitaPath::parse("ux0:tai/config.txt")?;
	if target.partition() != "ux0" && exists(vita, &first)? {
		found.push(Finding {
			level: Level::Warning,
			line: None,
			text: format!("taiHEN reads {first} instead and ignores {target}; edit that file, or remove it"),
		});
	}
	Ok(found)
}
