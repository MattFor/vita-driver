//! Paths on the console, and which of them a host may change.

use std::fmt;
use std::str::FromStr;

use crate::error::{Error, Result};
use crate::types::Access;

/// The partitions a host may use. The firmware partitions (`os0`, `vs0`, `vd0`, `tm0`, `sa0`, `pd0`, `ud0`) are left out
/// on purpose: a wrong write there can brick the console, and VitaCompanion itself guards nothing.
pub const PARTITIONS: [&str; 6] = ["ux0", "ur0", "uma0", "imc0", "xmc0", "grw0"];

/// The longest path in bytes that the USB protocol carries.
pub const MAX_PATH: usize = 479;

/// Suffix of an upload that is not checked yet.
pub const NEW_SUFFIX: &str = ".vita-new";
/// Suffix of the old file while an upload takes its place.
pub const OLD_SUFFIX: &str = ".vita-old";

/// A checked path such as `ux0:data/notes.txt`; `ux0:` is the root of a partition.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(try_from = "String", into = "String"))]
pub struct VitaPath {
	text: String,
	colon: usize,
}

impl VitaPath {
	/// Parse `ux0:data/x`, `ux0:/data/x` or `/ux0:/data/x`. Repeated slashes collapse; `.` and `..` are refused.
	pub fn parse(text: &str) -> Result<Self> {
		let invalid = |why: &str| Error::InvalidPath(format!("{text:?} {why}"));
		let (partition, rest) = text
			.strip_prefix('/')
			.unwrap_or(text)
			.split_once(':')
			.ok_or_else(|| invalid("has no partition; write it like ux0:data/file"))?;
		let partition = partition.to_ascii_lowercase();
		if !PARTITIONS.contains(&partition.as_str()) {
			return Err(Error::NotAllowed(format!(
				"{partition}: is not one of {}",
				PARTITIONS.join(", ")
			)));
		}
		let mut out = format!("{partition}:");
		let colon = partition.len();
		for name in rest.split('/').filter(|n| !n.is_empty()) {
			check_name(name).map_err(invalid)?;
			if out.len() > colon + 1 {
				out.push('/');
			}
			out.push_str(name);
		}
		if out.len() > MAX_PATH {
			return Err(invalid("is longer than 479 bytes"));
		}
		Ok(Self { text: out, colon })
	}

	/// The whole path.
	pub fn as_str(&self) -> &str {
		&self.text
	}

	/// The partition without its colon.
	pub fn partition(&self) -> &str {
		&self.text[..self.colon]
	}

	/// The part after the colon; empty for a root.
	pub fn rest(&self) -> &str {
		&self.text[self.colon + 1..]
	}

	/// Whether this is a partition's root.
	pub fn is_root(&self) -> bool {
		self.rest().is_empty()
	}

	/// The last component, or the partition's name for a root.
	pub fn name(&self) -> &str {
		if self.is_root() {
			self.partition()
		} else {
			self.rest().rsplit('/').next().unwrap_or_default()
		}
	}

	/// The folder it is in; `None` for a root.
	pub fn parent(&self) -> Option<Self> {
		if self.is_root() {
			return None;
		}
		let end = self.text.rfind('/').unwrap_or(self.colon + 1);
		Some(Self {
			text: self.text[..end].to_owned(),
			colon: self.colon,
		})
	}

	/// The path of `name` in this folder.
	pub fn join(&self, name: &str) -> Result<Self> {
		if name.is_empty() || name.contains('/') {
			return Err(Error::InvalidPath(format!("{name:?} is not a file name")));
		}
		Self::parse(&format!("{}/{name}", self.text))
	}
}

impl TryFrom<String> for VitaPath {
	type Error = Error;

	fn try_from(text: String) -> Result<Self> {
		text.parse()
	}
}

impl From<VitaPath> for String {
	fn from(path: VitaPath) -> Self {
		path.text
	}
}

impl fmt::Display for VitaPath {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&self.text)
	}
}

impl FromStr for VitaPath {
	type Err = Error;

	fn from_str(s: &str) -> Result<Self> {
		Self::parse(s)
	}
}

/// Names the console's exFAT and both protocols can hold. A trailing dot or space would alias another name, and FTP
/// trims it.
fn check_name(name: &str) -> std::result::Result<(), &'static str> {
	if name == "." || name == ".." {
		return Err("must not use . or ..");
	}
	if name.chars().any(|c| c.is_control() || "\\:*?\"<>|".contains(c)) {
		return Err("has a character the console refuses");
	}
	if name.ends_with(['.', ' ']) || name.starts_with(' ') {
		return Err("has a name that ends in a dot or space, or starts with a space");
	}
	if name.encode_utf16().count() > 255 {
		return Err("has a name longer than 255 characters");
	}
	Ok(())
}

/// Folders and files that keep a modded console working, and why. A `*` partition is every partition.
const SYSTEM: [(&str, &str, &str); 8] = [
	("*", "tai", "holds the plugins and their configuration"),
	("ur0", "shell", "holds the home screen's database"),
	// A second card was `ux0:` once, and has the same folders.
	("*", "user", "holds the account, saves and trophies"),
	("*", "license", "holds licences"),
	("*", "id.dat", "ties the card to the console"),
	("ux0", "app/vitashell", "is the file manager that repairs a console"),
	// The FAT short name of the same folder.
	("ux0", "app/vitash~1", "is the file manager that repairs a console"),
	("ur0", "appmeta", "holds the home screen's icons"),
];

/// The path without its partition, for a comparison. Upper case first: a file system may fold `ſ` to `S` and `ı` to `I`,
/// which lower case alone keeps apart.
fn folded(path: &VitaPath) -> String {
	path.rest().to_uppercase().to_lowercase()
}

/// Check that `access` may create, replace, delete or rename `path`.
pub fn check_change(path: &VitaPath, access: Access) -> Result<()> {
	let rest = folded(path);
	let never = |why: &str| Err(Error::NotAllowed(format!("{path} {why}")));
	if rest.is_empty() {
		return never("is a whole partition");
	}
	let inside = |dir: &str| {
		rest.strip_prefix(dir)
			.is_some_and(|r| r.is_empty() || r.starts_with('/'))
	};
	if path.partition() == "ux0" && inside("eex") {
		return never("belongs to the boot loader; a wrong file there can stop the console from booting");
	}
	// `~` too: a FAT short name could stand for boot_config.txt.
	if inside("tai") && (rest.contains("/boot_config") || rest.contains('~')) {
		return never("is read by the boot loader; a wrong file there can stop the console from booting");
	}
	for (partition, dir, why) in SYSTEM {
		if partition != "*" && partition != path.partition() {
			continue;
		}
		if rest == dir && dir != "id.dat" || dir.strip_prefix(&rest).is_some_and(|r| r.starts_with('/')) {
			return never("cannot be replaced, moved or deleted as a whole");
		}
		if inside(dir) && access == Access::Normal {
			return Err(Error::NotAllowed(format!("{path} is a system file: {dir} {why}")));
		}
	}
	Ok(())
}

/// Whether `path` is a system file, which only [`Access::System`] may change.
pub fn protected(path: &VitaPath) -> bool {
	check_change(path, Access::Normal).is_err()
}

/// Whether `path` holds account or licence data, which must not reach a log or an agent.
pub fn private(path: &VitaPath) -> bool {
	let rest = folded(path);
	rest == "id.dat"
		// `work.bin` is a `.rif` under the name that it has in the folder of an application.
		|| matches!(rest.rsplit('/').next(), Some("act.dat" | "work.bin"))
		|| rest.ends_with(".rif")
		|| ["license", "user/00/np", "user/00/trophy"]
			.iter()
			.any(|d| rest == *d || rest.starts_with(&format!("{d}/")))
}

#[cfg(test)]
mod tests {
	use super::*;

	fn p(s: &str) -> VitaPath {
		VitaPath::parse(s).unwrap()
	}

	#[test]
	fn parses_every_spelling_to_one() {
		for s in [
			"ux0:data/a b.txt",
			"ux0:/data/a b.txt",
			"/ux0:/data//a b.txt",
			"UX0:data/a b.txt/",
		] {
			assert_eq!(p(s).as_str(), "ux0:data/a b.txt");
		}
		assert!(p("ur0:").is_root());
		assert_eq!(p("ur0:").name(), "ur0");
		assert_eq!(p("ux0:data").parent(), Some(p("ux0:")));
		assert_eq!(p("ux0:data/a").parent(), Some(p("ux0:data")));
		assert_eq!(p("ux0:").join("data").unwrap(), p("ux0:data"));
		assert!(p("ux0:").join("../x").is_err());
	}

	#[test]
	fn refuses_firmware_and_tricks() {
		for s in ["os0:kernel", "vs0:", "tm0:npdrm/act.dat", "host0:x"] {
			assert!(matches!(VitaPath::parse(s), Err(Error::NotAllowed(_))), "{s}");
		}
		for s in [
			"data/x",
			"ux0:../ur0:tai",
			"ux0:a/./b",
			"ux0:tai./x",
			"ux0:tai /x",
			"ux0:a\nb",
			"ux0:a\\b",
			"ux0:a:b",
		] {
			assert!(matches!(VitaPath::parse(s), Err(Error::InvalidPath(_))), "{s}");
		}
		assert!(VitaPath::parse(&format!("ux0:{}", "a/".repeat(300))).is_err());
	}

	#[test]
	fn guards_system_files() {
		for s in [
			"ux0:data/x",
			"ux0:app/ABCD00001/eboot.bin",
			"uma0:x",
			"ux0:taiwan/x",
			"ur0:data/x",
		] {
			assert!(check_change(&p(s), Access::Normal).is_ok(), "{s}");
		}
		for s in [
			"ur0:tai/config.txt",
			"UX0:TAI/Config.txt",
			"uma0:tai/x",
			"xmc0:user/00/savedata/ABCD00001",
			"uma0:license/app/ABCD00001",
			"xmc0:id.dat",
			"ux0:id.dat",
			"ux0:app/VITASHELL/eboot.bin",
			"ux0:app/VITASH~1/eboot.bin",
			"ur0:taı/config.txt",
			"ur0:ſhell/db/app.db",
			"ux0:licenſe/app/x",
		] {
			assert!(check_change(&p(s), Access::Normal).is_err(), "{s}");
			assert!(check_change(&p(s), Access::System).is_ok(), "{s}");
		}
		for s in [
			"ur0:",
			"ur0:tai",
			"ux0:TAI",
			"ur0:shell",
			"ux0:app",
			"ux0:eex/boot_config.txt",
			"ur0:tai/boot_config.txt",
			"ur0:tai/BOOT_C~1.TXT",
		] {
			assert!(check_change(&p(s), Access::System).is_err(), "{s}");
		}
		assert!(
			private(&p("ux0:license/app/ABCD00001/x.rif")) && private(&p("ux0:id.dat")) && !private(&p("ux0:data/x"))
		);
		assert!(private(&p("ux0:licenſe/app/x")) && private(&p("ux0:ıd.dat")));
		assert!(private(&p("ux0:app/ABCD00001/sce_sys/package/work.bin")));
	}
}
