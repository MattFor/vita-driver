//! The simulated console's files, shared by every fake server and by the tests that look inside.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// `sceIo` results: `0x80010000 + errno`.
pub mod code {
	#![allow(missing_docs)]
	pub const ENOENT: i32 = 0x8001_0002_u32 as i32;
	pub const EEXIST: i32 = 0x8001_0011_u32 as i32;
	pub const EXDEV: i32 = 0x8001_0012_u32 as i32;
	pub const ENOTDIR: i32 = 0x8001_0014_u32 as i32;
	pub const EISDIR: i32 = 0x8001_0015_u32 as i32;
	pub const ENOSPC: i32 = 0x8001_001C_u32 as i32;
	pub const ENOTEMPTY: i32 = 0x8001_005A_u32 as i32;
}

/// A file or folder of the simulated console.
#[derive(Debug, Clone)]
pub struct Node {
	/// The path as it was first written, e.g. `ux0:Data/a`; a root is `ux0:`.
	pub path: String,
	/// The contents; `None` for a folder.
	pub data: Option<Vec<u8>>,
	/// Seconds since 1970.
	pub modified: i64,
}

/// The whole console.
#[derive(Debug)]
pub struct Console {
	nodes: BTreeMap<String, Node>,
	/// Every command line received, in order.
	pub commands: Vec<String>,
	/// Bytes that still fit; an upload past it fails with `ENOSPC`.
	pub free: u64,
	clock: i64,
}

/// A handle to one simulated console; clones share it.
#[derive(Debug, Clone)]
pub struct State(Arc<Mutex<Console>>);

impl Default for State {
	fn default() -> Self {
		Self::new()
	}
}

/// `ux0:/a//b/` and `ux0:a/b` are one path, and case does not matter.
fn key(path: &str) -> String {
	let (partition, rest) = path.trim_start_matches('/').split_once(':').unwrap_or((path, ""));
	let rest: Vec<_> = rest.split('/').filter(|n| !n.is_empty()).collect();
	format!("{partition}:{}", rest.join("/")).to_lowercase()
}

fn parent(key: &str) -> String {
	key.rfind('/')
		.or_else(|| key.find(':').map(|i| i + 1))
		.map_or_else(String::new, |i| key[..i].to_owned())
}

impl State {
	/// A console with `ux0:` and `ur0:`, a taiHEN configuration and VitaShell.
	pub fn new() -> Self {
		let mut c = Console {
			nodes: BTreeMap::new(),
			commands: Vec::new(),
			free: 1 << 30,
			clock: 1_798_000_000,
		};
		for path in ["ux0:", "ur0:"] {
			c.nodes.insert(
				path.into(),
				Node {
					path: path.into(),
					data: None,
					modified: c.clock,
				},
			);
		}
		for path in [
			"ux0:data",
			"ux0:app",
			"ux0:app/VITASHELL",
			"ux0:picture",
			"ux0:picture/SCREENSHOT",
			"ur0:tai",
		] {
			c.mkdir(path).expect("a new console takes its folders");
		}
		c.write(
			"ur0:tai/config.txt",
			b"*KERNEL\nur0:tai/vitacompanion_kernel.skprx\n\n*main\nur0:tai/henkaku.suprx\n".to_vec(),
		)
		.expect("a new console takes its files");
		c.write("ux0:app/VITASHELL/eboot.bin", b"SCE\0".to_vec())
			.expect("a new console takes its files");
		Self(Arc::new(Mutex::new(c)))
	}

	/// Look at or change the console.
	pub fn lock(&self) -> MutexGuard<'_, Console> {
		self.0.lock().unwrap_or_else(PoisonError::into_inner)
	}
}

impl Console {
	/// A file or folder.
	pub fn get(&self, path: &str) -> Result<&Node, i32> {
		self.nodes.get(&key(path)).ok_or(code::ENOENT)
	}

	/// A file's contents.
	pub fn read(&self, path: &str) -> Result<&[u8], i32> {
		self.get(path)?.data.as_deref().ok_or(code::EISDIR)
	}

	/// The children of a folder.
	pub fn list(&self, path: &str) -> Result<Vec<&Node>, i32> {
		if self.get(path)?.data.is_some() {
			return Err(code::ENOTDIR);
		}
		let dir = key(path);
		Ok(self
			.nodes
			.iter()
			.filter(|(k, _)| **k != dir && parent(k) == dir)
			.map(|(_, n)| n)
			.collect())
	}

	fn check_parent(&self, path: &str) -> Result<(), i32> {
		match self.nodes.get(&parent(&key(path))) {
			None => Err(code::ENOENT),
			Some(n) if n.data.is_some() => Err(code::ENOTDIR),
			Some(_) => Ok(()),
		}
	}

	fn insert(&mut self, path: &str, data: Option<Vec<u8>>) {
		self.clock += 1;
		let node = Node {
			path: path.trim_start_matches('/').replacen(":/", ":", 1),
			data,
			modified: self.clock,
		};
		self.nodes.insert(key(path), node);
	}

	/// Create or truncate a file.
	pub fn write(&mut self, path: &str, data: Vec<u8>) -> Result<(), i32> {
		self.check_parent(path)?;
		let old = match self.nodes.get(&key(path)) {
			Some(Node { data: None, .. }) => return Err(code::EISDIR),
			Some(Node { data: Some(d), .. }) => d.len() as u64,
			None => 0,
		};
		self.free = (self.free + old).checked_sub(data.len() as u64).ok_or(code::ENOSPC)?;
		self.insert(path, Some(data));
		Ok(())
	}

	/// Create a folder.
	pub fn mkdir(&mut self, path: &str) -> Result<(), i32> {
		self.check_parent(path)?;
		if self.nodes.contains_key(&key(path)) {
			return Err(code::EEXIST);
		}
		self.insert(path, None);
		Ok(())
	}

	/// Delete a file or an empty folder.
	pub fn remove(&mut self, path: &str) -> Result<(), i32> {
		if self.get(path)?.data.is_none() && !self.list(path)?.is_empty() {
			return Err(code::ENOTEMPTY);
		}
		if let Some(Node { data: Some(d), .. }) = self.nodes.remove(&key(path)) {
			self.free += d.len() as u64;
		}
		Ok(())
	}

	/// Rename; an existing target is refused, as `sceIoRename` is believed to do.
	pub fn rename(&mut self, from: &str, to: &str) -> Result<(), i32> {
		let (a, b) = (key(from), key(to));
		self.get(from)?;
		if a.split(':').next() != b.split(':').next() {
			return Err(code::EXDEV);
		}
		self.check_parent(to)?;
		if a != b && self.nodes.contains_key(&b) {
			return Err(code::EEXIST);
		}
		let to = to.trim_start_matches('/').replacen(":/", ":", 1);
		let moved: Vec<_> = self
			.nodes
			.keys()
			.filter(|k| **k == a || k.starts_with(&format!("{a}/")))
			.cloned()
			.collect();
		for k in moved {
			if let Some(mut node) = self.nodes.remove(&k) {
				node.path = format!("{to}{}", node.path.get(a.len()..).unwrap_or_default());
				self.nodes.insert(format!("{b}{}", &k[a.len()..]), node);
			}
		}
		Ok(())
	}
}

/// What a screenshot holds: a whole PNG of one pixel.
pub const PICTURE: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\x0DIHDR\0\0\0\x01\0\0\0\x01\x08\0\0\0\0:~\x9BU\0\0\0\x0AIDATx\x9Cc`\0\0\0\x02\0\x01H\xAF\xA4q\0\0\0\0IEND\xAEB`\x82";

/// The commands of VitaCompanion 1.13 and their first success line.
const COMMANDS: [(&str, &str); 16] = [
	("help", ""),
	("launch", "Launched."),
	("nosleep", "No-sleep enabled."),
	("panel", "Turning panel on..."),
	("press", "Input pressed."),
	("promote", "Promoted."),
	("quit", "Quit."),
	("reboot", "Rebooting..."),
	("record", "Recording started."),
	("release", "Input released."),
	("screen", "Turning display on..."),
	("screenshot", "Screenshot requested."),
	("uninstall", "Uninstalled."),
	("usb", "USB on, connected, starts manually."),
	("version", "vitacompanion 1.13"),
	("wait", "Waited."),
];

impl Console {
	/// Run a line of commands as VitaCompanion does: an unknown one stops the whole line before it starts. `wait` takes
	/// no time. `screenshot` saves a file, and `promote` moves the folder to `ux0:app`.
	pub fn exec(&mut self, line: &str) -> String {
		self.commands.push(line.to_owned());
		let parts: Vec<Vec<&str>> = line
			.split(';')
			.map(|c| c.split_whitespace().collect())
			.filter(|c: &Vec<&str>| !c.is_empty())
			.collect();
		if parts.is_empty() {
			return "Error: Empty command.\n".into();
		}
		if parts.iter().any(|c| !COMMANDS.iter().any(|(name, _)| *name == c[0])) {
			return "Error: Unknown command.\n".into();
		}
		let mut reply = String::new();
		for part in parts {
			let done = COMMANDS
				.iter()
				.find(|(name, _)| *name == part[0])
				.map_or("", |(_, text)| text);
			match part[0] {
				"help" => {
					reply.push_str("Command\t\tDescription\n");
					reply.extend(COMMANDS.iter().map(|(name, _)| format!("{name:<12}\t\tdoes {name}\n")));
					continue;
				}
				"screenshot" => {
					let name = format!("ux0:picture/SCREENSHOT/{}.png", self.clock);
					let _ = self.write(&name, PICTURE.to_vec());
				}
				"promote" => {
					let Some(id) = part.get(1).and_then(|p| p.rsplit('/').next()) else {
						return reply + "Error: Incorrect number of arguments.\n";
					};
					// An installed application of the same ID is replaced.
					if self.get(&format!("{}/sce_sys/param.sfo", part[1])).is_ok() {
						let app = key(&format!("ux0:app/{id}"));
						let free = &mut self.free;
						self.nodes.retain(|k, node| {
							let goes = *k == app || k.starts_with(&format!("{app}/"));
							if goes {
								*free += node.data.as_ref().map_or(0, |d| d.len() as u64);
							}
							!goes
						});
					}
					if self.get(&format!("{}/sce_sys/param.sfo", part[1])).is_err()
						|| self.rename(part[1], &format!("ux0:app/{id}")).is_err()
					{
						return reply + "Error: Directory does not contain a promotable Vita application.\n";
					}
				}
				_ => {}
			}
			reply.push_str(done);
			reply.push('\n');
		}
		reply
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn promotes_over_an_installed_application() {
		let state = State::new();
		let mut c = state.lock();
		let free = c.free;
		for (text, extra) in [(&b"one"[..], true), (b"two", false)] {
			for dir in ["ux0:data/ABCD00001", "ux0:data/ABCD00001/sce_sys"] {
				c.mkdir(dir).unwrap();
			}
			c.write("ux0:data/ABCD00001/sce_sys/param.sfo", text.to_vec()).unwrap();
			if extra {
				c.write("ux0:data/ABCD00001/old", vec![0; 9]).unwrap();
			}
			assert_eq!(c.exec("promote ux0:data/ABCD00001"), "Promoted.\n");
		}
		assert_eq!(c.read("ux0:app/ABCD00001/sce_sys/param.sfo"), Ok(&b"two"[..]));
		assert!(c.get("ux0:app/ABCD00001/old").is_err() && c.get("ux0:data/ABCD00001").is_err());
		assert_eq!(c.free, free - 3);
	}

	#[test]
	fn behaves_like_a_file_system() {
		let state = State::new();
		let mut c = state.lock();
		assert_eq!(c.write("ux0:none/x", vec![]), Err(code::ENOENT));
		c.mkdir("ux0:data/Dir").unwrap();
		c.write("/ux0:/data/dir/File", vec![1, 2]).unwrap();
		assert_eq!(c.read("ux0:DATA/dir/file"), Ok(&[1, 2][..]));
		assert_eq!(c.remove("ux0:data/dir"), Err(code::ENOTEMPTY));
		assert_eq!(c.rename("ux0:data/dir", "ur0:dir"), Err(code::EXDEV));
		c.rename("ux0:data/dir", "ux0:moved").unwrap();
		assert_eq!(c.get("ux0:moved/file").unwrap().path, "ux0:moved/File");
		assert_eq!(c.list("ux0:data").unwrap().len(), 0);
		assert!(c.list("ux0:").unwrap().iter().any(|n| n.path == "ux0:moved"));
		c.free = 1;
		assert_eq!(c.write("ux0:data/big", vec![0; 2]), Err(code::ENOSPC));
	}
}
