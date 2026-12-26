//! What several programs do with a console: whole folders, screenshots, applications. Everything here works on any
//! [`Vita`], and a cancel check ([`Vita::set_cancel`]) ends each of these early too.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::command::{Command, Input, TitleId};
use crate::error::{Error, Result};
use crate::path::{VitaPath, check_change, private};
use crate::types::{Access, Entry, Progress, Vita, WriteOptions};

/// More files than a card holds: a folder that never ends must not fill the memory.
const MAX_ENTRIES: usize = 1_000_000;
/// Where the console saves screenshots, in folders of its own choice.
const SCREENSHOTS: &str = "ux0:picture/SCREENSHOT";
/// Far more than a picture of 960 x 544 pixels needs.
const MAX_SCREENSHOT: u64 = 16 << 20;

/// What [`walk`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tree {
	/// The path itself, then everything below it. A folder comes before what is in it.
	pub entries: Vec<(VitaPath, Entry)>,
	/// Names that no program on a computer can use, because the console or the protocol would read them as another one.
	pub skipped: Vec<String>,
}

/// Options of [`download_tree`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DownloadOptions {
	/// Replace local files. Without it an existing file is an error before anything is downloaded.
	pub overwrite: bool,
	/// Download account and licence files ([`crate::path::private`]) too. Without it they are skipped.
	pub private: bool,
}

/// List a file or folder with everything below it.
pub fn walk(vita: &mut dyn Vita, path: &VitaPath) -> Result<Tree> {
	let mut tree = Tree {
		entries: vec![(path.clone(), vita.stat(path)?)],
		skipped: Vec::new(),
	};
	let mut next = 0;
	while let Some((folder, entry)) = tree.entries.get(next).cloned() {
		next += 1;
		if !entry.is_dir {
			continue;
		}
		for entry in vita.list(&folder)? {
			match folder.join(&entry.name) {
				Ok(path) => tree.entries.push((path, entry)),
				Err(_) => tree.skipped.push(format!("{folder}/{}", entry.name.escape_debug())),
			}
			if tree.entries.len() + tree.skipped.len() > MAX_ENTRIES {
				return Err(Error::Protocol(format!("{path} has more than {MAX_ENTRIES} entries")));
			}
		}
	}
	Ok(tree)
}

/// Create a folder and its missing parents. An existing folder is fine.
pub fn make_dirs(vita: &mut dyn Vita, path: &VitaPath) -> Result<()> {
	match vita.stat(path) {
		Ok(entry) if entry.is_dir => return Ok(()),
		Ok(_) => return Err(Error::NotDirectory(path.to_string())),
		Err(Error::NotFound(_)) => {}
		Err(e) => return Err(e),
	}
	let parent = path.parent().ok_or_else(|| Error::NotFound(path.to_string()))?;
	make_dirs(vita, &parent)?;
	match vita.mkdir(path) {
		Err(Error::AlreadyExists(_)) => Ok(()),
		result => result,
	}
}

/// Upload a local file or folder as `to`, and return the local paths that were skipped: symbolic links and special files.
///
/// Files merge into an existing folder. Names that the console cannot hold, and two names that are one for it (`A` and
/// `a`), are an error before the first change. `progress` gets the path on the console and the bytes of the whole tree.
pub fn upload_tree(
	vita: &mut dyn Vita,
	from: &Path,
	to: &VitaPath,
	options: WriteOptions,
	progress: &mut dyn FnMut(&str, Progress),
) -> Result<Vec<PathBuf>> {
	let meta = fs::metadata(from).map_err(at(from))?;
	if !meta.is_dir() && !meta.is_file() {
		return Err(Error::InvalidPath(format!(
			"{} is not a file or a folder",
			from.display()
		)));
	}
	let mut items = vec![(from.to_owned(), to.clone(), meta)];
	let (mut skipped, mut names) = (Vec::new(), HashSet::new());
	let mut next = 0;
	while let Some((folder, target, meta)) = items.get(next).cloned() {
		next += 1;
		if !meta.is_dir() {
			continue;
		}
		for child in fs::read_dir(&folder).map_err(at(&folder))? {
			let child = child.map_err(at(&folder))?;
			let local = child.path();
			// Does not follow a link.
			let meta = child.metadata().map_err(at(&local))?;
			if !meta.is_dir() && !meta.is_file() {
				skipped.push(local);
				continue;
			}
			let name = child.file_name();
			let name = name
				.to_str()
				.ok_or_else(|| Error::InvalidPath(format!("{} is not a UTF-8 name", local.display())))?;
			let target = target.join(name)?;
			if !names.insert(target.as_str().to_lowercase()) {
				return Err(Error::InvalidPath(format!(
					"{}: another name here differs only in case, and the console takes both for one",
					local.display()
				)));
			}
			items.push((local, target, meta));
		}
	}

	let total = items.iter().filter(|(.., m)| m.is_file()).map(|(.., m)| m.len()).sum();
	let mut before = 0;
	for (local, target, meta) in &items {
		if meta.is_dir() {
			make_dirs(vita, target)?;
			continue;
		}
		let mut file = File::open(local).map_err(at(local))?;
		// The size now, not when the tree was read.
		let size = file.metadata().map_err(at(local))?.len();
		vita.write(target, size, &mut file, options, &mut |p| {
			let done = before + p.done;
			progress(target.as_str(), Progress { done, total });
		})?;
		before += size;
	}
	Ok(skipped)
}

/// Download a file or folder as `to`, and return the paths that were skipped: names that cannot be used, and account and
/// licence files unless `options` asks for them.
///
/// A file appears under its name only once it is complete. Nothing is written through a symbolic link below `to`.
/// `progress` gets the path on the console and the bytes of the whole tree.
pub fn download_tree(
	vita: &mut dyn Vita,
	from: &VitaPath,
	to: &Path,
	options: DownloadOptions,
	progress: &mut dyn FnMut(&str, Progress),
) -> Result<Vec<String>> {
	let Tree {
		mut entries,
		mut skipped,
	} = walk(vita, from)?;
	entries.retain(|(path, _)| {
		let keep = options.private || !private(path);
		if !keep {
			skipped.push(path.to_string());
		}
		keep
	});
	let items: Vec<_> = entries
		.iter()
		.map(|(path, entry)| {
			let below = path.as_str().strip_prefix(from.as_str()).unwrap_or_default();
			let names = below.split('/').filter(|n| !n.is_empty());
			let local = names.fold(to.to_owned(), |dir, name| dir.join(local_name(name)));
			(path, entry, local)
		})
		.collect();
	if !options.overwrite
		&& let Some((.., taken)) = items
			.iter()
			.find(|(_, entry, local)| !entry.is_dir && local.symlink_metadata().is_ok())
	{
		return Err(Error::AlreadyExists(taken.display().to_string()));
	}

	let mut total = items
		.iter()
		.fold(0, |sum: u64, (_, entry, _)| sum.saturating_add(entry.size));
	let mut before = 0_u64;
	for (path, entry, local) in items {
		if entry.is_dir {
			make_local_dir(local.as_path(), local == to)?;
			continue;
		}
		// The size now, not when the tree was read.
		let size = vita.stat(path)?.size;
		total = total.saturating_sub(entry.size).saturating_add(size);
		receive(vita, path, size, &local, options.overwrite, &mut |done| {
			let done = before.saturating_add(done);
			progress(path.as_str(), Progress { done, total });
		})?;
		before = before.saturating_add(size);
	}
	Ok(skipped)
}

/// Delete a file, or a folder with everything in it, and return how many entries there were.
///
/// Everything is listed first. A partition's root, a system file ([`crate::path::protected`]) anywhere in the tree, or a
/// name that cannot be deleted is an error before the first deletion, whatever the connection's access. `progress`
/// counts entries, not bytes; its first call is 0 of all. To ask the user with that number first, use [`walk`].
pub fn remove_tree(vita: &mut dyn Vita, path: &VitaPath, progress: &mut dyn FnMut(&str, Progress)) -> Result<usize> {
	check_change(path, Access::Normal)?;
	let tree = walk(vita, path)?;
	for (path, _) in &tree.entries {
		check_change(path, Access::Normal)?;
	}
	if let Some(name) = tree.skipped.first() {
		return Err(Error::InvalidPath(format!(
			"{name} has a name that only the console can delete; nothing was deleted"
		)));
	}
	let total = tree.entries.len();
	let mut report = |path: &VitaPath, done: usize| {
		progress(
			path.as_str(),
			Progress {
				done: done as u64,
				total: total as u64,
			},
		);
	};
	report(path, 0);
	for (done, (path, _)) in tree.entries.iter().rev().enumerate() {
		vita.remove(path)?;
		report(path, done + 1);
	}
	Ok(total)
}

/// Take a screenshot and return its path on the console and the picture, usually a PNG. It stays in the gallery.
///
/// The console does not say where it saves the picture, so this waits up to 10 s for a new file below
/// `ux0:picture/SCREENSHOT`. Some applications do not allow screenshots: that ends in [`Error::Timeout`].
pub fn screenshot(vita: &mut dyn Vita) -> Result<(VitaPath, Vec<u8>)> {
	screenshot_within(vita, Duration::from_secs(10), Duration::from_millis(250))
}

fn screenshot_within(vita: &mut dyn Vita, limit: Duration, pause: Duration) -> Result<(VitaPath, Vec<u8>)> {
	let before: HashSet<_> = screenshots(vita)?.into_iter().map(|(path, _)| path).collect();
	vita.run(&[Command::Screenshot])?;
	let end = Instant::now() + limit;
	let mut last = None;
	while Instant::now() < end {
		thread::sleep(pause);
		let new = screenshots(vita)?
			.into_iter()
			.filter(|(path, entry)| entry.size > 0 && !before.contains(path));
		// Names have the date and time in them.
		let Some((path, entry)) = new.max_by(|(a, x), (b, y)| (x.modified, a).cmp(&(y.modified, b))) else {
			continue;
		};
		if last != Some((path.clone(), entry.size)) {
			last = Some((path, entry.size));
			continue;
		}
		if entry.size > MAX_SCREENSHOT {
			return Err(Error::Protocol(format!(
				"{path} has {} bytes, too many for a screenshot",
				entry.size
			)));
		}
		let mut picture = Vec::new();
		vita.read(&path, 0, entry.size, &mut picture)?;
		return Ok((path, picture));
	}
	Err(Error::Timeout(format!(
		"no new picture in {SCREENSHOTS}; some applications do not allow screenshots"
	)))
}

fn screenshots(vita: &mut dyn Vita) -> Result<Vec<(VitaPath, Entry)>> {
	match walk(vita, &VitaPath::parse(SCREENSHOTS)?) {
		Ok(tree) => Ok(tree.entries.into_iter().filter(|(_, e)| !e.is_dir).collect()),
		// The console creates it with the first screenshot.
		Err(Error::NotFound(_)) => Ok(Vec::new()),
		Err(e) => Err(e),
	}
}

/// Hold inputs down together for a time, then let them go. If anything fails, every input is released, and a cancel
/// check is removed for that.
pub fn tap(vita: &mut dyn Vita, inputs: &[Input], hold: Duration) -> Result<()> {
	let press = inputs.iter().copied().map(Command::Press);
	let release = inputs.iter().copied().map(Command::Release);
	let chain: Vec<_> = press.chain([Command::Wait(hold)]).chain(release).collect();
	let result = vita.run(&chain);
	if result.is_err() {
		vita.set_cancel(None);
		let _ = vita.run(&[Command::ReleaseAll]);
	}
	result.map(|_| ())
}

/// Start an installed application and return the console's answer. An ID that is not installed is
/// [`Error::NotFound`]: the console would say `Launched.` and then wait in front of a dialog.
///
/// Applications of the system (`NPXS…`) are on a partition that a host cannot see, so they are started unchecked. A game
/// card cannot be seen either; [`Command::Launch`] starts it.
pub fn launch(vita: &mut dyn Vita, id: &TitleId) -> Result<String> {
	if !id.as_str().starts_with("NPXS") {
		vita.stat(&VitaPath::parse(&format!("ux0:app/{id}"))?)
			.map_err(|e| match e {
				Error::NotFound(path) => Error::NotFound(format!("{path}; {id} is not installed")),
				e => e,
			})?;
	}
	vita.run(&[Command::Launch(id.clone())])
}

/// The name for a local copy of a file of the console. It differs only on Windows, for the names of devices: `con.txt`
/// becomes `_con.txt`. [`download_tree`] does this below its target; a caller does it for the target itself.
pub fn local_name(name: &str) -> String {
	// The rules of the console already forbid everything else.
	without_devices(name, cfg!(windows))
}

fn without_devices(name: &str, windows: bool) -> String {
	let stem = name
		.split('.')
		.next()
		.unwrap_or_default()
		.trim_end()
		.to_ascii_uppercase();
	let numbered = stem
		.strip_prefix("COM")
		.or_else(|| stem.strip_prefix("LPT"))
		.is_some_and(|n| n.chars().count() == 1 && n.contains(|c: char| c.is_ascii_digit() || "¹²³".contains(c)));
	let device = numbered || ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"].contains(&stem.as_str());
	if windows && device {
		format!("_{name}")
	} else {
		name.to_owned()
	}
}

/// Create a folder unless it exists. A link is not a folder here, except for the target that the user named.
fn make_local_dir(path: &Path, target: bool) -> Result<()> {
	if target {
		return fs::create_dir_all(path).map_err(at(path));
	}
	match path.symlink_metadata() {
		Ok(meta) if meta.is_dir() => Ok(()),
		Ok(_) => Err(Error::NotDirectory(format!(
			"{}; it is a file or a symbolic link, and the download stays in its folder",
			path.display()
		))),
		Err(_) => fs::create_dir(path).map_err(at(path)),
	}
}

/// Download one file under a temporary name beside `to`, then rename it.
fn receive(
	vita: &mut dyn Vita,
	from: &VitaPath,
	size: u64,
	to: &Path,
	overwrite: bool,
	report: &mut dyn FnMut(u64),
) -> Result<()> {
	static NEXT: AtomicU32 = AtomicU32::new(0);
	if to.symlink_metadata().is_ok_and(|m| m.is_dir()) {
		return Err(Error::IsDirectory(to.display().to_string()));
	}
	let (part, file) = loop {
		let n = NEXT.fetch_add(1, Ordering::Relaxed);
		let part = to.with_file_name(format!(".vita-{}-{n}.part", std::process::id()));
		match File::create_new(&part) {
			// Left by a process of the same number.
			Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
			file => break (part, file.map_err(at(to))?),
		}
	};
	let mut sink = Counted { file, done: 0, report };
	let result = vita.read(from, 0, size, &mut sink).and_then(|got| {
		if got == size {
			Ok(())
		} else {
			Err(Error::Protocol(format!("{from} ended after {got} of {size} bytes")))
		}
	});
	// Windows does not rename an open file.
	drop(sink);
	let result = result.and_then(|()| {
		// Somebody may have written one during the download.
		if !overwrite && to.symlink_metadata().is_ok() {
			return Err(Error::AlreadyExists(to.display().to_string()));
		}
		fs::rename(&part, to).map_err(at(to))
	});
	if result.is_err() {
		let _ = fs::remove_file(&part);
	}
	result
}

struct Counted<'a> {
	file: File,
	done: u64,
	report: &'a mut dyn FnMut(u64),
}

impl Write for Counted<'_> {
	fn write(&mut self, data: &[u8]) -> io::Result<usize> {
		let n = self.file.write(data)?;
		self.done += n as u64;
		(self.report)(self.done);
		Ok(n)
	}

	fn flush(&mut self) -> io::Result<()> {
		self.file.flush()
	}
}

/// Name the local path in an error.
fn at(path: &Path) -> impl Fn(io::Error) -> Error {
	move |e| Error::Io(io::Error::new(e.kind(), format!("{}: {e}", path.display())))
}

#[cfg(all(test, feature = "sim"))]
mod tests {
	use super::*;
	use crate::Device;
	use crate::sim::{Memory, State};

	#[test]
	fn renames_only_the_devices_of_windows() {
		for name in ["con", "NUL.txt", "Com1", "lpt9.a.b", "aux .c", "COM¹"] {
			assert_eq!(without_devices(name, true), format!("_{name}"));
			assert_eq!(without_devices(name, false), name);
		}
		for name in ["console", "com", "COM10", "comx", "a.con", "日本.png"] {
			assert_eq!(without_devices(name, true), name);
		}
	}

	#[test]
	fn waits_for_the_whole_screenshot() {
		let (limit, pause) = (Duration::from_secs(5), Duration::from_millis(1));
		let state = State::new();
		// A full card: the simulated console cannot save its own picture.
		state.lock().free = 0;
		let mut vita = Device::new(Memory::new(state.clone()));
		let refused = screenshot_within(&mut vita, Duration::from_millis(20), pause);
		assert!(matches!(refused, Err(Error::Timeout(_))), "{refused:?}");

		// The check runs before every request, so here it is the console, which saves a picture bit by bit.
		let size = AtomicU32::new(0);
		vita.set_cancel(Some(std::sync::Arc::new(move || {
			let mut c = state.lock();
			if c.commands.len() == 2 {
				let data = vec![7; size.fetch_add(1, Ordering::Relaxed).min(9) as usize];
				c.free = 100;
				let _ = c.mkdir("ux0:picture/SCREENSHOT/Game");
				c.write("ux0:picture/SCREENSHOT/Game/1.png", data).unwrap();
			}
			false
		})));
		let (path, picture) = screenshot_within(&mut vita, limit, pause).unwrap();
		assert_eq!(path.as_str(), "ux0:picture/SCREENSHOT/Game/1.png");
		assert_eq!(picture, [7; 9]);
	}
}
