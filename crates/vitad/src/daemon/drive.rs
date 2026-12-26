//! Where consoles are mounted. The rules are those of nspired, from the same author.
//!
//! File managers built on GIO list a mount below the home folder, and with gvfs also one that is marked `x-gvfs-show` in
//! `/run/mount/utab`, wherever it is. So a console is mounted in `$XDG_RUNTIME_DIR/vita/PS Vita` when that mark works,
//! which leaves the home folder alone, and in `~/vita/PS Vita` otherwise.

#[cfg(target_os = "linux")]
pub use linux::{Drive, Drives};

/// Only Linux has the drive.
#[cfg(not(target_os = "linux"))]
mod stub {
	use std::path::{Path, PathBuf};
	use std::sync::Arc;

	use vita_link::{Error, Result};

	use crate::daemon::console::Console;
	use crate::proto::FailedUpload;

	/// No drive can exist.
	pub enum Drive {}

	impl Drive {
		pub(crate) fn dir(&self) -> &Path {
			match *self {}
		}
	}

	/// Mounts nothing.
	pub struct Drives;

	impl Drives {
		/// Nothing to choose.
		pub fn standard(_folder: &Path) -> Option<Self> {
			None
		}

		/// Nothing to choose.
		pub fn below(_base: PathBuf, _state: Option<PathBuf>) -> Self {
			Self
		}

		pub(crate) fn clean(&self) {}

		pub(crate) fn mount(&self, _console: &Arc<Console>) -> Result<Drive> {
			Err(Error::Unsupported("only Linux has the drive".into()))
		}

		pub(crate) fn unsaved(&self) -> Vec<FailedUpload> {
			Vec::new()
		}
	}

	pub(crate) fn mounted(_dir: &Path) -> bool {
		false
	}
}
#[cfg(not(target_os = "linux"))]
pub(super) use stub::mounted;
#[cfg(not(target_os = "linux"))]
pub use stub::{Drive, Drives};

#[cfg(target_os = "linux")]
pub(super) use linux::mounted;

#[cfg(target_os = "linux")]
mod linux {
	use std::fs;
	use std::io;
	use std::path::{Path, PathBuf};
	use std::process::{Command, Stdio};
	use std::sync::{Arc, Mutex};

	use log::{info, warn};
	use vita_fs::{Mount, MountOptions};
	use vita_link::Result;

	use crate::daemon::console::{Console, Handle, lock};
	use crate::proto::FailedUpload;

	/// The folder of the first console; others get a number.
	const NAME: &str = "PS Vita";

	/// The folder that holds the mounts.
	#[derive(Debug)]
	struct Base {
		dir: PathBuf,
		/// Where to go for good when file managers would not show mounts in `dir`.
		fallback: Option<PathBuf>,
		/// This daemon made `dir`, so it may remove it.
		created: bool,
	}

	/// Mounts consoles.
	pub struct Drives {
		base: Arc<Mutex<Base>>,
		/// Where the drive keeps files on their way; `None` is its own default.
		state: Option<PathBuf>,
	}

	/// A mounted console. Dropping it unmounts the console and removes the empty folder.
	pub struct Drive {
		mount: Option<Mount>,
		dir: PathBuf,
		base: Arc<Mutex<Base>>,
	}

	impl Drives {
		/// The usual place, next to the daemon's own folder or in the home folder.
		pub fn standard(folder: &Path) -> Option<Self> {
			let home = std::env::var_os("HOME")
				.map(PathBuf::from)
				.filter(|h| h.is_absolute())
				.map(|h| h.join("vita"));
			if gvfs_lists_marked_mounts() {
				Some(Self::new(folder.with_file_name("vita"), home, None))
			} else {
				Some(Self::new(home?, None, None))
			}
		}

		/// Below `base`, whether file managers show it or not.
		pub fn below(base: PathBuf, state: Option<PathBuf>) -> Self {
			Self::new(base, None, state)
		}

		/// Unmount what a killed daemon left behind. The caller holds the lock, so none of it is in use.
		pub(crate) fn clean(&self) {
			let base = lock(&self.base);
			for (point, kind) in mounts() {
				let parent = point.parent();
				let here = parent == Some(&base.dir) || parent.is_some() && parent == base.fallback.as_deref();
				if here && kind == "fuse.vita" {
					warn!("unmounting {}, which an earlier vitad left behind", point.display());
					if let Err(e) = lazy_unmount(&point) {
						warn!("cannot unmount {}: {e}", point.display());
					}
					let _ = fs::remove_dir(&point);
				}
			}
		}

		fn new(dir: PathBuf, fallback: Option<PathBuf>, state: Option<PathBuf>) -> Self {
			Self {
				base: Arc::new(Mutex::new(Base {
					dir,
					fallback,
					created: false,
				})),
				state,
			}
		}

		fn options(&self) -> MountOptions {
			MountOptions {
				state: self.state.clone(),
				..MountOptions::default()
			}
		}

		/// Mount a console.
		pub(crate) fn mount(&self, console: &Arc<Console>) -> Result<Drive> {
			loop {
				let dir = prepare(&mut lock(&self.base))?;
				let mut drive = Drive {
					mount: None,
					dir,
					base: Arc::clone(&self.base),
				};
				let options = MountOptions {
					name: format!("vita:{}", console.address()),
					show_in_file_managers: true,
					..self.options()
				};
				let handle = Box::new(Handle::new(Arc::clone(console)));
				drive.mount = Some(vita_fs::mount(handle, &drive.dir, options)?);
				let fallback = lock(&self.base).fallback.clone();
				if let Some(fallback) = fallback.filter(|_| !marked(&drive.dir)) {
					info!(
						"file managers would not show {}; using {}",
						drive.dir.display(),
						fallback.display()
					);
					drop(drive);
					*lock(&self.base) = Base {
						dir: fallback,
						fallback: None,
						created: false,
					};
					continue;
				}
				return Ok(drive);
			}
		}

		/// Files that never reached a console, also those of an earlier daemon.
		pub(crate) fn unsaved(&self) -> Vec<FailedUpload> {
			vita_fs::unsaved(&self.options())
				.into_iter()
				.map(|u| FailedUpload {
					path: u.path,
					file: u.file,
				})
				.collect()
		}
	}

	impl Drive {
		pub(crate) fn dir(&self) -> &Path {
			&self.dir
		}
	}

	impl Drop for Drive {
		fn drop(&mut self) {
			if let Some(Err(e)) = self.mount.take().map(Mount::unmount) {
				warn!("cannot unmount {}: {e}", self.dir.display());
			}
			// Both only when empty: they may hold files of the user.
			let _ = fs::remove_dir(&self.dir);
			let mut base = lock(&self.base);
			if base.created && fs::remove_dir(&base.dir).is_ok() {
				base.created = false;
			}
		}
	}

	/// Make a mount folder: `PS Vita`, else `PS Vita (2)` and so on. A mount, a file or a folder with contents is skipped.
	fn prepare(base: &mut Base) -> io::Result<PathBuf> {
		if !base.dir.exists() {
			fs::create_dir_all(&base.dir)?;
			base.created = true;
		}
		for n in 1..=99 {
			let dir = base.dir.join(if n == 1 {
				NAME.to_owned()
			} else {
				format!("{NAME} ({n})")
			});
			if mounted(&dir) {
				continue;
			}
			match fs::create_dir(&dir) {
				Ok(()) => return Ok(dir),
				Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
				Err(_) => {}
			}
			let empty = fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir())
				&& fs::read_dir(&dir).is_ok_and(|mut entries| entries.next().is_none());
			if empty {
				return Ok(dir);
			}
		}
		Err(io::Error::other(format!(
			"{} is full of other folders",
			base.dir.display()
		)))
	}

	/// Undo the kernel's octal escapes, such as `\040` for a space.
	fn unescape(s: &str) -> String {
		let mut out = Vec::with_capacity(s.len());
		let mut rest = s.as_bytes();
		while let Some((&b, tail)) = rest.split_first() {
			let code = tail
				.get(..3)
				.filter(|_| b == b'\\')
				.and_then(|d| std::str::from_utf8(d).ok())
				.and_then(|d| u8::from_str_radix(d, 8).ok());
			out.push(code.unwrap_or(b));
			rest = if code.is_some() { &tail[3..] } else { tail };
		}
		String::from_utf8_lossy(&out).into_owned()
	}

	/// The mount points and types in the text of `/proc/self/mountinfo`.
	fn parse_mounts(text: &str) -> Vec<(PathBuf, String)> {
		text.lines()
			.filter_map(|line| {
				let (left, right) = line.split_once(" - ")?;
				let point = left.split(' ').nth(4)?;
				Some((unescape(point).into(), right.split(' ').next()?.to_owned()))
			})
			.collect()
	}

	fn mounts() -> Vec<(PathBuf, String)> {
		parse_mounts(&fs::read_to_string("/proc/self/mountinfo").unwrap_or_default())
	}

	/// Whether something is mounted at `dir`; the user can unmount it in the file manager.
	pub(crate) fn mounted(dir: &Path) -> bool {
		mounts().iter().any(|(point, _)| point == dir)
	}

	/// Whether `/run/mount/utab` marks the mount at `dir` for file managers.
	fn marked(dir: &Path) -> bool {
		fs::read_to_string("/run/mount/utab").is_ok_and(|text| parse_mark(&text, dir))
	}

	fn parse_mark(utab: &str, dir: &Path) -> bool {
		utab.lines().any(|line| {
			let field = |key| line.split(' ').find_map(|f| f.strip_prefix(key)).map(unescape);
			field("TARGET=").is_some_and(|t| Path::new(&t) == dir)
				&& field("OPTS=").is_some_and(|o| o.split(',').any(|o| o == "x-gvfs-show"))
		})
	}

	/// Whether gvfs's volume monitor is installed.
	fn gvfs_lists_marked_mounts() -> bool {
		let dirs = std::env::var("XDG_DATA_DIRS").unwrap_or_default();
		dirs.split(':').chain(["/usr/local/share", "/usr/share"]).any(|d| {
			Path::new(d)
				.join("dbus-1/services/org.gtk.vfs.UDisks2VolumeMonitor.service")
				.is_file()
		})
	}

	fn lazy_unmount(dir: &Path) -> io::Result<()> {
		let done = Command::new("fusermount3")
			.arg("-uz")
			.arg(dir)
			.stdin(Stdio::null())
			.output()?;
		if done.status.success() {
			Ok(())
		} else {
			Err(io::Error::other(
				String::from_utf8_lossy(&done.stderr).trim().to_owned(),
			))
		}
	}

	#[cfg(test)]
	mod tests {
		use super::*;

		#[test]
		fn reads_the_mount_tables() {
			let text = "36 35 98:0 /mnt1 /mnt/parent rw,noatime master:1 - ext3 /dev/root rw\n\
				80 47 0:52 / /home/u/vita/PS\\040Vita rw,nosuid shared:5 - fuse.vita vita:/dev/ttyACM0 rw\ngarbage\n";
			assert_eq!(
				parse_mounts(text),
				[
					("/mnt/parent".into(), "ext3".to_owned()),
					("/home/u/vita/PS Vita".into(), "fuse.vita".to_owned())
				]
			);
			assert_eq!(unescape("a\\134b\\0\\9é"), "a\\b\\0\\9é");
			assert!(mounted(Path::new("/")));
			let utab = "SRC=vita:x TARGET=/run/user/1/vita/PS\\040Vita ROOT=/ OPTS=x-gvfs-show\n\
				SRC=x TARGET=/mnt/other ROOT=/ OPTS=x-gvfs-hide,x-y\n";
			assert!(parse_mark(utab, Path::new("/run/user/1/vita/PS Vita")));
			assert!(!parse_mark(utab, Path::new("/mnt/other")) && !parse_mark("", Path::new("/")));
		}

		#[test]
		fn never_mounts_over_files_of_the_user() {
			let dir = std::env::temp_dir().join(format!("vitad-base-{}", std::process::id()));
			let _ = fs::remove_dir_all(&dir);
			let mut base = Base {
				dir: dir.join("vita"),
				fallback: None,
				created: false,
			};
			let first = prepare(&mut base).unwrap();
			assert_eq!(first, dir.join("vita/PS Vita"));
			assert!(base.created);
			assert_eq!(prepare(&mut base).unwrap(), first, "an empty folder is used again");
			fs::write(first.join("mine"), b"x").unwrap();
			fs::write(dir.join("vita/PS Vita (2)"), b"x").unwrap();
			assert_eq!(prepare(&mut base).unwrap(), dir.join("vita/PS Vita (3)"));
			fs::remove_dir_all(&dir).unwrap();
		}
	}
}
