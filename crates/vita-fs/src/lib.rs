//! A PlayStation Vita as a mounted drive, over any [`Vita`]. Linux only.
//!
//! ```no_run,ignore-darwin,ignore-windows
//! # fn main() -> vita_link::Result<()> {
//! # let vita: Box<dyn vita_link::Vita> = todo!();
//! let mount = vita_fs::mount(vita, "/run/user/1000/vita/PSVita".as_ref(), vita_fs::MountOptions::default())?;
//! // ux0/, ur0/, ... are folders of the mount point until `mount` is dropped.
//! mount.unmount()
//! # }
//! ```
//!
//! Mounting needs `/dev/fuse` and `fusermount3`.
//!
//! **Tree.** Each partition is a folder of the mount's root. A rename between two of them is `EXDEV`, so `mv` copies.
//! System files show as read-only, and every change of them is `EROFS`; [`vita_link::Device`] decides which ones are.
//! Names that differ only in case are one file to the console, so creating the second one is `EEXIST`.
//!
//! **Listings** answer `stat` and `ls` for 3 seconds, and longer while a transfer keeps the console busy. The kernel
//! keeps them as long again, so a change made on the console shows within 6 seconds. Over USB the console tells no
//! times: the drive shows when it first saw or last wrote a file, so `rsync` needs `--size-only` or `--checksum`.
//! Modes, owners and times are accepted and ignored.
//!
//! **Reading** fetches ranges of 1 MiB, keeps the last 16 of them, and fetches the next one early for a program that
//! reads from start to end.
//!
//! **Writing** goes to a file on this computer first. `close` and `fsync` upload it and report how that went, so a
//! large copy waits at its end. Changing a part of an existing file fetches it first; above 256 MiB that is `EFBIG`.
//! What the console did not take is moved to the recovery folder; see [`unsaved`].
//!
//! **Temporary files** of editors, `rsync` and browsers stay on this computer until they are renamed to a real name.
//! Those that are left at the end go to the recovery folder. `.DS_Store`, `.directory`, `Thumbs.db` and the like stay
//! here too, and are forgotten.
//!
//! **Free space** shows as 1 TiB, since the console does not tell it. A full card is `ENOSPC` on `close`.
//!
//! **A console that goes away** ends every waiting call with `EIO` or `ETIMEDOUT`. The mount stays until its owner drops
//! it.

#![cfg(target_os = "linux")]

mod caller;
mod core;
mod fuse;
mod names;
mod spool;

use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use fuser::{BackgroundSession, Config, MountOption, Session};
use log::{info, warn};
use vita_link::{Error, Result, Vita};

use crate::core::{Core, Limits};
use crate::fuse::Fuse;
use crate::spool::Store;

/// Threads that take requests from the kernel.
const THREADS: usize = 4;
/// How long an unmount waits for open files before it leaves the detached mount to end by itself.
const UNMOUNT_WAIT: Duration = Duration::from_secs(2);

/// How to mount a console.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountOptions {
	/// The source in the mount table; the type is `fuse.vita`. Characters other than ASCII letters, digits and
	/// `._+-:@/` become `_`.
	pub name: String,
	/// The folder with `spool`, for files on their way to the console, and `unsaved`, for those that did not get there.
	/// `None`: `$XDG_STATE_HOME/vita`, or `~/.local/state/vita`: a file in it can be the only copy, so it is no cache
	/// that a cleaner may empty. It must be on a disk, not in memory.
	pub state: Option<PathBuf>,
	/// List the mount among the devices of GTK file managers, or hide it from them.
	pub show_in_file_managers: bool,
}

impl Default for MountOptions {
	fn default() -> Self {
		Self {
			name: "vita".into(),
			state: None,
			show_in_file_managers: true,
		}
	}
}

impl MountOptions {
	fn state(&self) -> io::Result<PathBuf> {
		let from = |name| std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute());
		self.state
			.clone()
			.or_else(|| Some(from("XDG_STATE_HOME")?.join("vita")))
			.or_else(|| Some(from("HOME")?.join(".local/state/vita")))
			.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "set HOME: files for the console need a folder"))
	}

	/// The name in a form that the mount helper passes on unchanged.
	fn source(&self) -> String {
		let allowed = |c: char| c.is_ascii_alphanumeric() || "._+-:@/".contains(c);
		let name: String = self.name.chars().map(|c| if allowed(c) { c } else { '_' }).collect();
		if name.is_empty() { "vita".into() } else { name }
	}

	fn mount_options(&self) -> Vec<MountOption> {
		let show = if self.show_in_file_managers {
			"x-gvfs-show"
		} else {
			"x-gvfs-hide"
		};
		vec![
			MountOption::FSName(self.source()),
			MountOption::Subtype("vita".into()),
			MountOption::NoExec,
			MountOption::NoSuid,
			MountOption::NoDev,
			MountOption::NoAtime,
			// GTK reads these from the table that fusermount3 writes.
			MountOption::CUSTOM(show.into()),
			MountOption::CUSTOM("x-gvfs-notrash".into()),
		]
	}
}

/// A file that a mount could not save to the console.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unsaved {
	/// Where it belongs, e.g. `ux0:data/x`. A later version of the same file ends in ` (2)`. `interrupted:` holds what
	/// a killed process had open.
	pub path: String,
	/// Its contents on this computer.
	pub file: PathBuf,
}

/// The files in the recovery folder: those of this mount, of earlier ones, and with `options` alone also after the mount
/// is gone. A file leaves the list when someone deletes it, or when the same contents reach the console.
pub fn unsaved(options: &MountOptions) -> Vec<Unsaved> {
	let Ok(root) = options.state().map(|s| s.join("unsaved")) else {
		return Vec::new();
	};
	let mut files = Vec::new();
	spool::files(&root, &mut files);
	files.sort();
	files
		.into_iter()
		.filter_map(|file| {
			let path = file.strip_prefix(&root).ok()?.to_string_lossy().replacen('/', ":", 1);
			Some(Unsaved { path, file })
		})
		.collect()
}

/// A mounted console. Dropping it unmounts, like [`Mount::unmount`].
pub struct Mount {
	session: Option<BackgroundSession>,
	core: Arc<Core>,
	dir: PathBuf,
}

impl Mount {
	/// Where the console is mounted.
	pub fn dir(&self) -> &Path {
		&self.dir
	}

	/// Unmount, and move what the console does not have to the recovery folder. Returns after about 2 seconds at most:
	/// a mount in use is detached, and ends when its last file is closed.
	pub fn unmount(mut self) -> Result<()> {
		Ok(self.finish()?)
	}

	fn finish(&mut self) -> io::Result<()> {
		let Some(session) = self.session.take() else {
			return Ok(());
		};
		let (done, wait) = mpsc::channel();
		let spawned = std::thread::Builder::new()
			.name("vita-fs-unmount".into())
			.spawn(move || {
				let _ = done.send(session.umount_and_join());
			});
		let ended = spawned.map(|_| wait.recv_timeout(UNMOUNT_WAIT));
		self.core.rescue();
		match ended? {
			Ok(result) => {
				info!("unmounted {}", self.dir.display());
				result
			}
			Err(_) => {
				info!("{} is in use: it ends when its last file is closed", self.dir.display());
				Ok(())
			}
		}
	}
}

impl Drop for Mount {
	fn drop(&mut self) {
		if let Err(e) = self.finish() {
			warn!("unmounting {}: {e}", self.dir.display());
		}
	}
}

/// Mount `vita` at `dir`, an existing folder. The drive runs on threads of its own until the [`Mount`] is dropped.
pub fn mount(vita: Box<dyn Vita>, dir: &Path, options: MountOptions) -> Result<Mount> {
	mount_with(vita, dir, &options, Limits::default())
}

fn mount_with(mut vita: Box<dyn Vita>, dir: &Path, options: &MountOptions, limits: Limits) -> Result<Mount> {
	let partitions = vita.info()?.partitions;
	let store = Store::open(&options.state()?, limits.reserve)?;
	let core = Arc::new(Core::new(vita, partitions, store, limits));
	// `/proc/self` belongs to the user and group of this process.
	let me = std::fs::metadata("/proc/self")?;
	let session = |mount_options| {
		let mut config = Config::default();
		config.n_threads = Some(THREADS);
		config.mount_options = mount_options;
		Session::new(Fuse::new(Arc::clone(&core), (me.uid(), me.gid())), dir, &config)
	};
	let mut mount_options = options.mount_options();
	let session = session(mount_options.clone())
		.or_else(|e| {
			// Some mount helpers refuse `x-` options.
			if !e.to_string().contains("x-gvfs") {
				return Err(e);
			}
			warn!("mounting without options for file managers: {e}");
			mount_options.retain(|o| !matches!(o, MountOption::CUSTOM(_)));
			session(mount_options)
		})
		.and_then(Session::spawn)
		.map_err(|e| {
			let why = format!(
				"mounting at {}: {e}; this needs /dev/fuse, and fusermount3 from the package fuse3",
				dir.display()
			);
			Error::Io(io::Error::new(e.kind(), why))
		})?;
	info!("mounted {} at {}", options.name, dir.display());
	Ok(Mount {
		session: Some(session),
		core,
		dir: dir.to_owned(),
	})
}

#[cfg(test)]
mod mount_tests;
#[cfg(test)]
mod testing;
