//! Files on their way to the console, and the recovery folder for those that never got there.

use std::ffi::OsStr;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use log::{error, info, warn};
use vita_link::VitaPath;

/// Tells this process's spool folders and files apart.
static NEXT: AtomicU64 = AtomicU64::new(0);
/// Held while recovery copies are compared, moved or deleted.
static COPIES: Mutex<()> = Mutex::new(());

/// The two folders of a mount.
pub(crate) struct Store {
	/// This mount's own folder in the spool.
	spool: PathBuf,
	pub(crate) unsaved: PathBuf,
	/// Bytes that stay free on this computer.
	reserve: u64,
}

/// The local copy of an open or temporary file. Dropping it deletes the file, unless it was kept.
pub(crate) struct Spool {
	pub(crate) file: Arc<File>,
	pub(crate) len: u64,
	path: PathBuf,
	/// Its contents must outlive this mount.
	pub(crate) kept: bool,
	store: Arc<Store>,
}

impl Drop for Spool {
	fn drop(&mut self) {
		if !self.kept {
			self.store.delete(&self.path);
		}
	}
}

impl Drop for Store {
	fn drop(&mut self) {
		// Fails while a file that could not be moved is still in it: the next mount tries again.
		let _ = fs::remove_dir(&self.spool);
	}
}

impl Store {
	/// Make the folders in `state`, and move what a killed process left in the spool to the recovery folder.
	pub(crate) fn open(state: &Path, reserve: u64) -> io::Result<Self> {
		let (spools, unsaved) = (state.join("spool"), state.join("unsaved"));
		folder(&unsaved)?;
		folder(&spools)?;
		for entry in fs::read_dir(&spools)?.flatten() {
			if entry.file_name().to_str().is_some_and(|n| !alive(n)) {
				sweep(&entry.path(), &unsaved);
			}
		}
		let pid = std::process::id();
		let started = started(&pid.to_string()).unwrap_or_default();
		let spool = spools.join(format!("{pid}-{started}-{}", NEXT.fetch_add(1, Ordering::Relaxed)));
		folder(&spool)?;
		Ok(Self {
			spool,
			unsaved,
			reserve,
		})
	}

	/// An empty file for the contents of `name`.
	pub(crate) fn create(self: &Arc<Self>, name: &str) -> io::Result<Spool> {
		let number = NEXT.fetch_add(1, Ordering::Relaxed);
		let path = self.spool.join(format!("{number}-{}", short(name)));
		let file = OpenOptions::new()
			.read(true)
			.write(true)
			.create_new(true)
			.mode(0o600)
			.open(&path)?;
		Ok(Spool {
			file: Arc::new(file),
			len: 0,
			path,
			kept: false,
			store: Arc::clone(self),
		})
	}

	/// Fail when `more` bytes do not fit on this computer.
	pub(crate) fn room(&self, more: u64) -> io::Result<()> {
		if more == 0 {
			return Ok(());
		}
		let disk = nix::sys::statvfs::statvfs(&self.spool)?;
		// The two have different widths on some systems.
		let free = disk.blocks_available() as u128 * disk.fragment_size() as u128;
		if free < u128::from(self.reserve) + u128::from(more) {
			warn!("{more} bytes for the console do not fit in {}", self.spool.display());
			return Err(io::ErrorKind::StorageFull.into());
		}
		Ok(())
	}

	fn copy_of(&self, path: &VitaPath) -> PathBuf {
		let mut to = self.unsaved.join(path.partition());
		to.extend(path.rest().split('/').map(short));
		to
	}

	/// Move contents that the console does not have to the recovery folder. The open file stays usable.
	pub(crate) fn keep(&self, path: &VitaPath, spool: &mut Spool) {
		if spool.len == 0 || spool.kept {
			return;
		}
		let _one = COPIES.lock().unwrap_or_else(PoisonError::into_inner);
		let first = self.copy_of(path);
		// A program that tries again and again leaves one copy.
		if let Some(copy) = copies(&first).find(|c| *c != spool.path && same(c, &spool.file, spool.len)) {
			error!(
				"{path} was not saved to the console; its contents are in {}",
				copy.display()
			);
			return;
		}
		spool.kept = true;
		if spool.path.starts_with(&self.unsaved) {
			return;
		}
		let to = free_name(&first);
		match move_file(&spool.path, &to) {
			Ok(()) => spool.path = to,
			Err(e) => warn!("{}: {e}", to.display()),
		}
		error!(
			"{path} was not saved to the console; its contents are in {}",
			spool.path.display()
		);
	}

	/// The console has these contents as `path` now: copies of them in the recovery folder are not needed any more.
	pub(crate) fn forget(&self, path: &VitaPath, file: &File, len: u64) {
		let _one = COPIES.lock().unwrap_or_else(PoisonError::into_inner);
		// After an unmount the open file itself can be a recovery copy, and may have changed during the upload.
		let id = |m: io::Result<fs::Metadata>| m.ok().map(|m| (m.dev(), m.ino()));
		let open = id(file.metadata());
		for copy in copies(&self.copy_of(path)).filter(|c| id(fs::metadata(c)) != open && same(c, file, len)) {
			info!("{path} is on the console now: deleting its copy {}", copy.display());
			self.delete(&copy);
		}
	}

	/// Delete a file, and the folders in the recovery folder that this leaves empty.
	fn delete(&self, file: &Path) {
		let _ = fs::remove_file(file);
		for dir in file.ancestors().skip(1) {
			if !dir.starts_with(&self.unsaved) || dir == self.unsaved || fs::remove_dir(dir).is_err() {
				break;
			}
		}
	}
}

/// Add every file below `dir` to `found`.
pub(crate) fn files(dir: &Path, found: &mut Vec<PathBuf>) {
	for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
		if entry.file_type().is_ok_and(|t| t.is_dir()) {
			files(&entry.path(), found);
		} else {
			found.push(entry.path());
		}
	}
}

/// Create a folder that only the user can open.
fn folder(dir: &Path) -> io::Result<()> {
	DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

fn move_file(from: &Path, to: &Path) -> io::Result<()> {
	to.parent().map_or(Ok(()), folder)?;
	fs::rename(from, to)
}

/// When a process started, in ticks since the computer did: tells it from a later one with the same number.
fn started(pid: &str) -> Option<String> {
	let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
	// The program's name, in brackets, may hold spaces.
	stat.rsplit_once(')')?.1.split_whitespace().nth(19).map(str::to_owned)
}

/// Whether the process that made a spool folder still runs.
fn alive(folder: &str) -> bool {
	let mut parts = folder.split('-');
	let (pid, start) = (parts.next(), parts.next());
	pid.and_then(started).is_some_and(|s| start == Some(s.as_str()))
}

fn sweep(spool: &Path, unsaved: &Path) {
	let _one = COPIES.lock().unwrap_or_else(PoisonError::into_inner);
	let mut left = Vec::new();
	files(spool, &mut left);
	for file in left {
		if file.metadata().is_ok_and(|m| m.len() == 0) {
			let _ = fs::remove_file(&file);
			continue;
		}
		let to = free_name(&unsaved.join("interrupted").join(file.file_name().unwrap_or_default()));
		match move_file(&file, &to) {
			Ok(()) => warn!("an earlier mount was killed; a file it had open is in {}", to.display()),
			Err(e) => warn!("{}: {e}", file.display()),
		}
	}
	let _ = fs::remove_dir(spool);
}

/// `name`, cut so that this computer takes it with a number added.
fn short(name: &str) -> &str {
	let mut end = name.len().min(230);
	while !name.is_char_boundary(end) {
		end -= 1;
	}
	&name[..end]
}

/// `path`, or `path (2)`, `path (3)`, ... when it exists.
fn free_name(path: &Path) -> PathBuf {
	let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
	let mut free = path.to_owned();
	let mut number = 2;
	while free.symlink_metadata().is_ok() {
		free.set_file_name(format!("{name} ({number})"));
		number += 1;
	}
	free
}

/// The files at `path` and at the numbered names of [`free_name`].
fn copies(path: &Path) -> impl Iterator<Item = PathBuf> + use<> {
	let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
	let entries = path.parent().and_then(|d| fs::read_dir(d).ok());
	entries
		.into_iter()
		.flatten()
		.flatten()
		.map(|e| e.path())
		.filter(move |p| {
			let rest = p
				.file_name()
				.and_then(OsStr::to_str)
				.and_then(|n| n.strip_prefix(&name));
			rest.is_some_and(|r| {
				let number = r.strip_prefix(" (").and_then(|r| r.strip_suffix(')'));
				r.is_empty() || number.is_some_and(|n| n.parse::<u32>().is_ok())
			})
		})
}

/// Whether the file at `path` holds the first `len` bytes of `file`, and nothing else.
fn same(path: &Path, file: &File, len: u64) -> bool {
	let compare = || -> io::Result<bool> {
		let meta = fs::symlink_metadata(path)?;
		if !meta.is_file() || meta.len() != len {
			return Ok(false);
		}
		let copy = File::open(path)?;
		let (mut a, mut b) = (vec![0; 1 << 16], vec![0; 1 << 16]);
		let mut at = 0;
		while at < len {
			let n = (len - at).min(1 << 16) as usize;
			copy.read_exact_at(&mut a[..n], at)?;
			file.read_exact_at(&mut b[..n], at)?;
			if a[..n] != b[..n] {
				return Ok(false);
			}
			at += n as u64;
		}
		Ok(true)
	};
	compare().unwrap_or(false)
}
