//! Homebrew packages: a ZIP archive with `eboot.bin` and `sce_sys/param.sfo`.

use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::{Mutex, PoisonError};

use flate2::read::DeflateDecoder;
use rawzip::{CompressionMethod, ReaderAt, ZipArchive, ZipArchiveEntryWayfinder, ZipLocator};

use crate::module::{self, Imports, Module};
use crate::{Error, Finding, Level, Result, Sfo, one_line};

/// The most that a package may hold when it is extracted.
const MAX_TOTAL: u64 = 16 << 30;
/// The longest path in a package that still fits a path of the console.
const MAX_PATH: usize = 440;
/// Deflate cannot pack better than this.
const MAX_RATIO: u64 = 1032;

/// A file or folder of a package.
#[derive(Debug, Clone)]
pub struct Entry {
	path: String,
	is_dir: bool,
	size: u64,
	packed: bool,
	place: ZipArchiveEntryWayfinder,
}

impl Entry {
	/// The path in the package, e.g. `sce_sys/param.sfo`. It is relative, has no `..`, and the console can hold it.
	pub fn path(&self) -> &str {
		&self.path
	}

	/// Whether it is a folder.
	pub fn is_dir(&self) -> bool {
		self.is_dir
	}

	/// Bytes when extracted. Reading never gives more.
	pub fn size(&self) -> u64 {
		self.size
	}
}

/// An open package. Its list of files is checked, its contents are read on demand.
///
/// ```no_run
/// let vpk = vita_formats::Vpk::open(std::fs::File::open("game.vpk")?)?;
/// for finding in vpk.findings() {
///     println!("{finding}");
/// }
/// # Ok::<(), vita_formats::Error>(())
/// ```
pub struct Vpk<R> {
	archive: ZipArchive<Shared<R>>,
	entries: Vec<Entry>,
	sfo: Option<Sfo>,
	findings: Vec<Finding>,
}

/// Reads at a position from anything that can seek.
struct Shared<R>(Mutex<R>);

impl<R: Read + Seek> ReaderAt for Shared<R> {
	fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
		let mut reader = self.0.lock().unwrap_or_else(PoisonError::into_inner);
		reader.seek(SeekFrom::Start(offset))?;
		reader.read(buf)
	}
}

impl<R: Read + Seek> Vpk<R> {
	/// Open a package and check it. An archive that is damaged, that would write outside its folder, or whose sizes lie
	/// is an error. Everything else that is wrong with it is in [`Vpk::findings`].
	pub fn open(mut reader: R) -> Result<Self> {
		let size = reader.seek(SeekFrom::End(0))?;
		let mut buffer = vec![0; rawzip::MAX_CENTRAL_DIRECTORY_RECORD_SIZE];
		let archive = ZipLocator::new()
			.locate_in_reader(Shared(Mutex::new(reader)), &mut buffer, size)
			.map_err(|(_, e)| damaged(&e))?;
		let entries = read_entries(&archive, &mut buffer, size)?;
		let mut vpk = Self {
			archive,
			entries,
			sfo: None,
			findings: Vec::new(),
		};
		vpk.findings = vpk.check();
		Ok(vpk)
	}

	/// Every file and folder, in the order of the archive.
	pub fn entries(&self) -> &[Entry] {
		&self.entries
	}

	/// The file at `path`. Upper and lower case do not matter, as on the console.
	pub fn find(&self, path: &str) -> Option<&Entry> {
		self.entries
			.iter()
			.find(|e| !e.is_dir && e.path.eq_ignore_ascii_case(path))
	}

	/// Bytes of all files when extracted.
	pub fn size(&self) -> u64 {
		self.entries.iter().map(|e| e.size).sum()
	}

	/// The description of the application; `None` if it is missing or damaged, which is a finding too.
	pub fn sfo(&self) -> Option<&Sfo> {
		self.sfo.as_ref()
	}

	/// What a user should know before an installation. With a [`Level::Error`] the console would refuse the package. A
	/// [`Level::Danger`] says that it can brick the console.
	pub fn findings(&self) -> &[Finding] {
		&self.findings
	}

	/// Read a file. The reader fails at the end if the contents are not what the archive promised.
	pub fn read(&self, entry: &Entry) -> Result<impl Read + '_> {
		let zip = self.archive.get_entry(entry.place).map_err(|e| damaged(&e))?;
		let plain: Box<dyn Read + '_> = if entry.packed {
			Box::new(DeflateDecoder::new(zip.reader()))
		} else {
			Box::new(zip.reader())
		};
		Ok(zip.verifying_reader(plain))
	}

	fn check(&mut self) -> Vec<Finding> {
		let mut found = Vec::new();
		let mut budget = module::MAX_PACKAGE;
		let mut add = |level, text| {
			found.push(Finding {
				level,
				line: None,
				text,
			});
		};
		match self.find("sce_sys/param.sfo").map(|e| Sfo::read(self.read(e)?)) {
			None => add(
				Level::Error,
				"sce_sys/param.sfo is missing, so this is not an application".into(),
			),
			Some(Err(e)) => add(Level::Error, format!("sce_sys/param.sfo: {e}")),
			Some(Ok(sfo)) => self.sfo = Some(sfo),
		}
		if let Some(sfo) = &self.sfo {
			match sfo.title_id() {
				None => add(
					Level::Error,
					format!(
						"the title ID {:?} is not nine upper-case letters and digits",
						sfo.text("TITLE_ID").map(one_line).unwrap_or_default()
					),
				),
				Some("VITASHELL") => add(
					Level::Warning,
					"it replaces VitaShell, the file manager that repairs a console".into(),
				),
				Some(id) if id.starts_with("NPXS") || id.starts_with("PCS") => add(
					Level::Warning,
					format!(
						"the title ID {id} belongs to system software or a commercial game, which it would replace"
					),
				),
				Some(_) => {}
			}
		}
		match self.find("eboot.bin").map(|e| self.start(e, module::MAGIC.len())) {
			None => add(
				Level::Error,
				"eboot.bin is missing, so there is no program to start".into(),
			),
			Some(Ok(start)) if start != module::MAGIC => add(
				Level::Error,
				"eboot.bin is not a program for the console (no SCE header)".into(),
			),
			Some(_) => {}
		}
		let (mut extended, mut imports, mut pictures) = (Vec::new(), Vec::new(), Vec::new());
		for entry in self.entries.iter().filter(|e| !e.is_dir && e.size > 0) {
			let path = &entry.path;
			match self.inspect(entry, &mut budget) {
				Err(e) => add(Level::Error, format!("{path:?} is damaged: {e}")),
				Ok(Content::Other) => {}
				Ok(Content::Picture { palette }) => {
					if !palette {
						pictures.push(format!("{path:?}"));
					}
				}
				Ok(Content::Module(module)) => {
					if module.extended {
						extended.push(format!("{path:?}"));
					}
					imports.extend(import_findings(path, &module.imports));
				}
			}
		}
		// The pictures last, for a caller that shows only the first ones.
		if !extended.is_empty() {
			found.push(unsafe_homebrew(&extended.join(", ")));
		}
		found.extend(imports);
		if !pictures.is_empty() {
			found.push(Finding {
				level: Level::Warning,
				line: None,
				text: format!(
					"no PNG with an 8-bit palette: {}. The console often refuses that (0x8010113D)",
					pictures.join(", ")
				),
			});
		}
		found.sort_by_key(|f| std::cmp::Reverse(f.level));
		found
	}

	/// The first bytes of a file.
	fn start(&self, entry: &Entry, len: usize) -> Result<Vec<u8>> {
		let mut start = Vec::new();
		self.read(entry)?.take(len as u64).read_to_end(&mut start)?;
		Ok(start)
	}

	fn inspect(&self, entry: &Entry, budget: &mut u64) -> Result<Content> {
		let mut reader = self.read(entry)?;
		let mut start = Vec::new();
		// Up to the colour type in the header of a PNG.
		reader.by_ref().take(26).read_to_end(&mut start)?;
		if start.starts_with(module::MAGIC) {
			return Ok(Content::Module(module::inspect(start.chain(reader), budget)?));
		}
		let path = entry.path.to_ascii_lowercase();
		if path.starts_with("sce_sys/") && path.ends_with(".png") {
			return Ok(Content::Picture {
				palette: start.starts_with(b"\x89PNG") && start.get(25) == Some(&3),
			});
		}
		Ok(Content::Other)
	}
}

/// Whether a file is a ZIP archive, whatever its name: a file manager on the console can install one as a package. Also
/// `true` for a damaged one.
pub fn is_archive<R: Read + Seek>(mut reader: R) -> io::Result<bool> {
	let size = reader.seek(SeekFrom::End(0))?;
	let mut buffer = vec![0; rawzip::MAX_CENTRAL_DIRECTORY_RECORD_SIZE];
	match ZipLocator::new().locate_in_reader(Shared(Mutex::new(reader)), &mut buffer, size) {
		Ok(_) => Ok(true),
		Err((_, e)) => match e.kind() {
			rawzip::ErrorKind::MissingEndOfCentralDirectory => Ok(false),
			rawzip::ErrorKind::IO(e) => Err(io::Error::new(e.kind(), e.to_string())),
			_ => Ok(true),
		},
	}
}

/// What is dangerous about one module (`eboot.bin`, `.suprx`, `.skprx`) outside a package, the worst first. Empty for a
/// file that is not a module.
pub fn check_module(name: &str, mut reader: impl Read) -> io::Result<Vec<Finding>> {
	let mut start = Vec::new();
	reader
		.by_ref()
		.take(module::MAGIC.len() as u64)
		.read_to_end(&mut start)?;
	if start != module::MAGIC {
		return Ok(Vec::new());
	}
	let mut budget = module::MAX_PACKAGE;
	let module = module::inspect(start.chain(reader), &mut budget)?;
	let mut found = import_findings(name, &module.imports);
	if module.extended {
		found.push(unsafe_homebrew(&format!("{name:?}")));
	}
	found.sort_by_key(|f| std::cmp::Reverse(f.level));
	Ok(found)
}

fn import_findings(path: &str, imports: &std::result::Result<Imports, &'static str>) -> Vec<Finding> {
	let mut found = Vec::new();
	let mut add = |level, text| {
		found.push(Finding {
			level,
			line: None,
			text,
		});
	};
	match imports {
		Err(why) => add(
			Level::Warning,
			format!("{path:?} cannot be checked for dangerous functions: {why}"),
		),
		Ok(imports) => {
			if imports.mounts {
				add(
					Level::Danger,
					format!(
						"{path:?} can remount the partitions of the firmware (SceVshBridge); a fault in it can brick the console"
					),
				);
			}
			if imports.kernel {
				add(
					Level::Warning,
					format!("{path:?} is a kernel plugin: nothing limits it, so it can damage the firmware too"),
				);
			}
			if let Some(library) = imports.library {
				add(
					Level::Warning,
					format!("{path:?} uses {library}, which can install and remove applications"),
				);
			}
		}
	}
	found
}

fn unsafe_homebrew(names: &str) -> Finding {
	Finding {
		level: Level::Warning,
		line: None,
		text: format!(
			"unsafe homebrew: full access to the console for {names}. It runs only with \"Enable Unsafe Homebrew\" in \
			 HENkaku Settings, and can then change every file"
		),
	}
}

enum Content {
	Module(Module),
	Picture { palette: bool },
	Other,
}

fn read_entries<R: ReaderAt>(archive: &ZipArchive<R>, buffer: &mut [u8], archive_size: u64) -> Result<Vec<Entry>> {
	let mut entries: Vec<Entry> = Vec::new();
	// The console takes `A` and `a` for one name.
	let mut names: HashMap<String, bool> = HashMap::new();
	let (mut total, mut stored) = (0_u64, 0_u64);
	let mut records = archive.entries(buffer);
	while let Some(record) = records.next_entry().map_err(|e| damaged(&e))? {
		let raw = record.file_path();
		let path = std::str::from_utf8(raw.as_bytes()).map_err(|_| refused("a name that is not UTF-8"))?;
		let is_dir = record.is_dir();
		let path = path.strip_suffix('/').filter(|_| is_dir).unwrap_or(path);
		check_path(path).map_err(|why| refused(&format!("the name {path:?}, which {why}")))?;
		if record.mode().is_symlink() {
			return Err(refused(&format!("a symbolic link: {path:?}")));
		}
		if record.flags().is_encrypted() {
			return Err(refused(&format!("a file with a password: {path:?}")));
		}
		let method = record.compression_method();
		let packed = method == CompressionMethod::DEFLATE;
		if !packed && method != CompressionMethod::STORE {
			return Err(refused(&format!(
				"a file with the unusual compression {method}: {path:?}"
			)));
		}
		if let Some(was_dir) = names.insert(path.to_lowercase(), is_dir)
			&& !(was_dir && is_dir)
		{
			return Err(refused(&format!("two files that are one for the console: {path:?}")));
		}
		let (size, stored_size) = (record.uncompressed_size_hint(), record.compressed_size_hint());
		let most = if packed {
			stored_size.saturating_mul(MAX_RATIO)
		} else {
			stored_size
		};
		total = total.saturating_add(size);
		stored = stored.saturating_add(stored_size);
		if size > most || stored > archive_size {
			return Err(refused(&format!("sizes that cannot be true: {path:?}")));
		}
		if total > MAX_TOTAL {
			return Err(refused("more than 16 GiB of files"));
		}
		entries.push(Entry {
			path: path.to_owned(),
			is_dir,
			size: if is_dir { 0 } else { size },
			packed,
			place: record.wayfinder(),
		});
	}
	// A path that needs a file to be a folder.
	let files: HashSet<&str> = names.iter().filter(|(_, d)| !**d).map(|(n, _)| n.as_str()).collect();
	for name in names.keys() {
		if name.match_indices('/').any(|(end, _)| files.contains(&name[..end])) {
			return Err(refused(&format!("a file and a folder of the same name: {name:?}")));
		}
	}
	Ok(entries)
}

/// The names that the console can hold, below one folder. The same rules as `vita_link::VitaPath`, which a test compares.
fn check_path(path: &str) -> std::result::Result<(), &'static str> {
	if path.len() > MAX_PATH {
		return Err("is too long for the console");
	}
	for name in path.split('/') {
		if name.is_empty() {
			return Err("is absolute or has an empty part");
		}
		if name == "." || name == ".." {
			return Err("leaves its folder");
		}
		if name.chars().any(|c| c.is_control() || "\\:*?\"<>|".contains(c)) {
			return Err("has a character that the console refuses");
		}
		if name.ends_with(['.', ' ']) || name.starts_with(' ') {
			return Err("starts or ends with a character that the console drops");
		}
		if name.encode_utf16().count() > 255 {
			return Err("has a part longer than 255 characters");
		}
	}
	Ok(())
}

fn damaged(e: &rawzip::Error) -> Error {
	Error::Invalid(format!("not a VPK, or a damaged one: {e}"))
}

fn refused(what: &str) -> Error {
	Error::Invalid(format!("the package is refused: it has {what}"))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn agrees_with_the_paths_of_the_console() {
		let long = "x".repeat(256);
		for path in [
			"eboot.bin",
			"a/b c/d",
			"日本/x.png",
			"a.b.c",
			"../x",
			"a/../b",
			"./a",
			"a/./b",
			"a.",
			"a /b",
			" a",
			"a:b",
			"C:/x",
			"a\\b",
			"a\nb",
			"a?b",
			"a|b",
			"a\"b",
			&long,
		] {
			let console = vita_link::VitaPath::parse(&format!("ux0:data/{path}"));
			assert_eq!(check_path(path).is_ok(), console.is_ok(), "{path:?}");
		}
		// `VitaPath` reads these as another path; in an archive they are a trick.
		assert!(check_path("/a").is_err() && check_path("a//b").is_err() && check_path("").is_err());
	}
}
