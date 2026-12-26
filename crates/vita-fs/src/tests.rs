//! The core over the simulated console, without a mount.

use std::path::PathBuf;
use std::thread;

use super::*;
use crate::caller::Stopped;
use crate::testing::{Console, Fault, data, eventually, folder};

struct Drive {
	console: Console,
	core: Arc<Core>,
	state: PathBuf,
}

/// Listings stay fresh for a whole test unless it says otherwise; blocks are 16 bytes.
fn limits() -> Limits {
	Limits {
		ttl: Duration::from_secs(600),
		root_ttl: Duration::from_secs(600),
		meta_wait: Duration::from_millis(100),
		back_off: Duration::from_millis(200),
		busy_wait: Duration::from_millis(400),
		save_wait: Duration::from_millis(800),
		block: 16,
		blocks: 4,
		partial: 100,
		reserve: 0,
	}
}

impl Drive {
	fn new(limits: Limits, setup: impl FnOnce(&Console)) -> Self {
		let console = Console::new();
		setup(&console);
		let state = folder("core");
		let store = Store::open(&state, limits.reserve).unwrap();
		let mut vita = console.vita();
		let partitions = vita.info().unwrap().partitions;
		let core = Arc::new(Core::new(vita, partitions, store, limits));
		console.log();
		Self { console, core, state }
	}

	fn ino(&self, path: &str) -> Result<u64> {
		let names = path.split(['/', ':']).filter(|n| !n.is_empty());
		names
			.into_iter()
			.try_fold(ROOT, |dir, name| Ok(self.core.lookup(dir, name.as_ref())?.ino))
	}

	/// The folder of a path, and its last name.
	fn split<'a>(&self, path: &'a str) -> Result<(u64, &'a OsStr)> {
		let at = path.rfind('/').or(path.find(':')).unwrap();
		Ok((self.ino(&path[..at])?, path[at + 1..].as_ref()))
	}

	/// Like the kernel, which looks a file up again on `ESTALE`, once.
	fn open(&self, path: &str, write: bool) -> Result<u64> {
		match self.core.open(self.ino(path)?, write) {
			Err(libc::ESTALE) => self.core.open(self.ino(path)?, write),
			r => r,
		}
	}

	fn create(&self, path: &str) -> Result<u64> {
		let (dir, name) = self.split(path)?;
		Ok(self.core.create(dir, name, true, false)?.1)
	}

	/// Save like a program: create or cut, write, close.
	fn save(&self, path: &str, data: &[u8]) -> Result<()> {
		let fh = match self.create(path) {
			Err(libc::EEXIST) => {
				let fh = self.open(path, true)?;
				self.core.truncate(self.ino(path)?, 0)?;
				fh
			}
			r => r?,
		};
		let saved = self.core.write(fh, 0, data).and_then(|_| self.core.flush(fh));
		self.core.release(fh);
		saved
	}

	fn load(&self, path: &str) -> Result<Vec<u8>> {
		let fh = self.open(path, false)?;
		let data = self.core.read(fh, 0, 1 << 20);
		self.core.release(fh);
		data
	}

	fn rename(&self, from: &str, to: &str) -> Result<()> {
		let ((a, name), (b, new)) = (self.split(from)?, self.split(to)?);
		self.core.rename(a, name, b, new, false)
	}

	fn remove(&self, path: &str, dir: bool) -> Result<()> {
		let (parent, name) = self.split(path)?;
		self.core.remove(parent, name, dir)
	}

	/// Files in the recovery folder with their contents.
	fn unsaved(&self) -> Vec<(String, Vec<u8>)> {
		let options = crate::MountOptions {
			state: Some(self.state.clone()),
			..Default::default()
		};
		let found = crate::unsaved(&options);
		found
			.into_iter()
			.map(|u| (u.path, std::fs::read(u.file).unwrap()))
			.collect()
	}

	fn spooled(&self) -> usize {
		let mut files = Vec::new();
		crate::spool::files(&self.state.join("spool"), &mut files);
		files.len()
	}
}

impl Drop for Drive {
	fn drop(&mut self) {
		let _ = std::fs::remove_dir_all(&self.state);
	}
}

#[test]
fn one_listing_answers_for_all_its_files() {
	let d = Drive::new(limits(), |c| {
		for i in 0..50 {
			c.add(&format!("ux0:data/f{i}"), b"x");
		}
	});
	for i in 0..50 {
		let ino = d.ino(&format!("ux0:data/f{i}")).unwrap();
		assert_eq!(d.core.getattr(ino).unwrap().size, 1);
	}
	assert_eq!(d.ino("ux0:data/none"), Err(libc::ENOENT));
	assert_eq!(d.console.log(), ["list ux0:", "list ux0:data"]);

	// Changes on the console show when the listing is old; inode numbers stay.
	let d = Drive::new(
		Limits {
			ttl: Duration::ZERO,
			..limits()
		},
		|c| c.add("ux0:data/a", b"1"),
	);
	let ino = d.ino("ux0:data/a").unwrap();
	d.console.add("ux0:data/a", b"22");
	d.console.add("ux0:data/b", b"");
	assert_eq!(d.core.getattr(ino).unwrap().size, 2);
	assert!(d.ino("ux0:data/b").is_ok());
	d.console.state.lock().remove("ux0:data/a").unwrap();
	assert_eq!(d.core.getattr(ino), Err(libc::ENOENT));
}

#[test]
fn reads_ranges_and_fetches_ahead() {
	let all = data(100, 0);
	let d = Drive::new(limits(), |c| c.add("ux0:data/a", &all));
	let fh = d.open("ux0:data/a", false).unwrap();
	d.console.log();
	for (at, len) in [(0, 5), (5, 40), (90, 50), (100, 1), (99, 1), (500, 3), (13, 6)] {
		let end = (at + len).min(100);
		let expect = all.get(at..end).unwrap_or_default();
		assert_eq!(d.core.read(fh, at as u64, len as u32).unwrap(), expect, "{at}+{len}");
	}
	let log = d.console.log();
	// Four fit, so the first two were fetched again at the end.
	assert_eq!(log.len(), 7, "{log:?}");
	assert_eq!(log[4], "get ux0:data/a 96+4");
	assert_eq!(d.core.state().blocks.len(), 4);
	d.core.release(fh);

	// A sequential reader finds the next block there. One that only looks at the start causes no more.
	let fh = d.open("ux0:data/a", false).unwrap();
	d.core.state().blocks.clear();
	let before = lock(&d.core.line).next;
	d.console.log();
	for (block, fetched) in [1, 3, 4, 5, 6, 7, 7].into_iter().enumerate() {
		for part in 0..2 {
			let at = (block * 16 + part * 8) as u64;
			let read = d.core.read(fh, at, 8).unwrap();
			assert_eq!(read, all[(at as usize).min(100)..(at as usize + 8).min(100)]);
			d.core.read_ahead(fh, at, 8);
		}
		let last = lock(&d.core.line).next;
		assert_eq!(last - before, fetched, "after block {block}");
	}
	assert_eq!(d.console.log().len(), 7, "each block once");
	d.core.release(fh);
}

#[test]
fn parallel_readers_share_a_fetch() {
	let all = data(64, 3);
	let d = Drive::new(limits(), |c| c.add("ux0:data/a", &all));
	let fh = d.open("ux0:data/a", false).unwrap();
	d.console.log();
	d.console.hold("get");
	thread::scope(|s| {
		for _ in 0..8 {
			s.spawn(|| assert_eq!(d.core.read(fh, 0, 64).unwrap(), all));
		}
		d.console.wait_held();
		d.console.go();
	});
	assert_eq!(d.console.log().len(), 4);
}

#[test]
fn a_file_that_shrank_is_an_error_and_not_zeros() {
	let d = Drive::new(limits(), |c| c.add("ux0:data/a", &data(40, 0)));
	let fh = d.open("ux0:data/a", false).unwrap();
	d.console.add("ux0:data/a", b"short");
	assert_eq!(d.core.read(fh, 0, 40), Err(libc::EIO));
	// The folder was listed again.
	assert_eq!(d.load("ux0:data/a").unwrap(), b"short");
}

#[test]
fn writes_reach_the_console_when_the_file_closes() {
	let d = Drive::new(limits(), |_| {});
	let fh = d.create("ux0:data/a").unwrap();
	for (i, part) in data(300, 1).chunks(7).enumerate() {
		d.core.write(fh, i as u64 * 7, part).unwrap();
	}
	assert_eq!(d.console.file("ux0:data/a"), None);
	assert_eq!(d.core.read(fh, 290, 20).unwrap(), data(300, 1)[290..]);
	d.core.flush(fh).unwrap();
	assert_eq!(d.console.file("ux0:data/a").unwrap(), data(300, 1));
	d.console.log();
	d.core.flush(fh).unwrap();
	d.core.release(fh);
	assert_eq!(d.console.log(), [""; 0], "nothing changed since");
	assert_eq!(d.spooled(), 0);
	assert_eq!(d.load("ux0:data/a").unwrap(), data(300, 1));
	assert_eq!(d.console.names("ux0:data"), ["a"]);

	// Cutting to nothing fetches nothing, and an empty file is a file.
	d.console.log();
	d.save("ux0:data/a", b"new").unwrap();
	assert!(!d.console.log().iter().any(|l| l.starts_with("get ux0:data/a ")));
	d.save("ux0:data/empty", b"").unwrap();
	assert_eq!(d.console.file("ux0:data/empty").unwrap(), b"");
	assert_eq!(d.unsaved(), []);
}

#[test]
fn changing_a_part_fetches_the_file_first_up_to_a_limit() {
	let all = data(100, 0);
	let d = Drive::new(limits(), |c| {
		c.add("ux0:data/a", &all);
		c.add("ux0:data/big", &data(101, 0));
	});
	// Opening for writing and reading fetches only what is read.
	let fh = d.open("ux0:data/a", true).unwrap();
	d.console.log();
	d.core.read(fh, 50, 1).unwrap();
	assert_eq!(d.console.log(), ["get ux0:data/a 48+16"]);
	d.core.write(fh, 40, b"xyz").unwrap();
	d.core.write(fh, 100, b"end").unwrap();
	d.core.write(fh, 110, b"gap").unwrap();
	d.core.flush(fh).unwrap();
	d.core.release(fh);
	let mut expect = all.clone();
	expect[40..43].copy_from_slice(b"xyz");
	expect.extend_from_slice(b"end\0\0\0\0\0\0\0gap");
	assert_eq!(d.console.file("ux0:data/a").unwrap(), expect);

	let fh = d.open("ux0:data/big", true).unwrap();
	assert_eq!(d.core.write(fh, 0, b"x"), Err(libc::EFBIG));
	d.core.flush(fh).unwrap();
	d.core.release(fh);
	assert_eq!(d.console.file("ux0:data/big").unwrap(), data(101, 0));

	// `truncate` without an open file uploads at once, and fetches only what stays.
	let ino = d.ino("ux0:data/big").unwrap();
	d.console.log();
	d.core.truncate(ino, 20).unwrap();
	assert_eq!(d.console.file("ux0:data/big").unwrap(), data(101, 0)[..20]);
	let fetched: Vec<_> = d.console.log().into_iter().filter(|l| l.contains("big ")).collect();
	assert_eq!(fetched[..2], ["get ux0:data/big 0+16", "get ux0:data/big 16+16"]);
	d.core.truncate(ino, 25).unwrap();
	assert_eq!(
		d.console.file("ux0:data/big").unwrap(),
		[&data(101, 0)[..20], &[0; 5]].concat()
	);
	assert_eq!((d.core.getattr(ino).unwrap().size, d.spooled()), (25, 0));
}

#[test]
fn a_failed_upload_is_reported_and_kept() {
	let d = Drive::new(limits(), |c| c.add("ux0:data/dir/a", b"old"));
	d.console.state.lock().free = 5;
	assert_eq!(d.save("ux0:data/dir/a", &data(50, 1)), Err(libc::ENOSPC));
	assert_eq!(d.save("ux0:data/dir/new", &data(50, 2)), Err(libc::ENOSPC));
	assert_eq!(d.console.file("ux0:data/dir/a").unwrap(), b"old");
	assert_eq!(d.load("ux0:data/dir/a").unwrap(), b"old");
	assert_eq!(d.ino("ux0:data/dir/new"), Err(libc::ENOENT));
	let first = [
		("ux0:data/dir/a".to_owned(), data(50, 1)),
		("ux0:data/dir/new".to_owned(), data(50, 2)),
	];
	assert_eq!(d.unsaved(), first);

	// The same contents once more leave one copy, other contents a second one.
	assert_eq!(d.save("ux0:data/dir/a", &data(50, 1)), Err(libc::ENOSPC));
	assert_eq!(d.unsaved().len(), 2);
	assert_eq!(d.save("ux0:data/dir/a", &data(50, 3)), Err(libc::ENOSPC));
	assert_eq!(d.unsaved()[1], ("ux0:data/dir/a (2)".to_owned(), data(50, 3)));

	// A copy goes once the console has the same contents.
	d.console.state.lock().free = 1 << 20;
	d.save("ux0:data/dir/a", &data(50, 1)).unwrap();
	d.save("ux0:data/dir/new", &data(50, 2)).unwrap();
	assert_eq!(d.unsaved(), [("ux0:data/dir/a (2)".to_owned(), data(50, 3))]);
	d.save("ux0:data/dir/a", &data(50, 3)).unwrap();
	assert_eq!(d.unsaved(), []);
	assert!(!d.state.join("unsaved/ux0").exists());
	assert_eq!(d.spooled(), 0);
}

#[test]
fn a_cable_pulled_anywhere_loses_nothing() {
	for step in 0..14 {
		let d = Drive::new(limits(), |c| c.add("ux0:data/a", b"old"));
		let fh = d.open("ux0:data/a", true).unwrap();
		d.core.truncate(d.ino("ux0:data/a").unwrap(), 0).unwrap();
		d.core.write(fh, 0, b"new").unwrap();
		d.console.pull_after(Some(step));
		let saved = d.core.flush(fh);
		d.core.release(fh);
		if saved.is_ok() {
			assert_eq!(d.console.file("ux0:data/a").unwrap(), b"new", "step {step}");
			continue;
		}
		assert_eq!(saved, Err(libc::EIO), "step {step}");
		assert_eq!(d.unsaved(), [("ux0:data/a".to_owned(), b"new".to_vec())], "step {step}");
		let old = ["ux0:data/a", "ux0:data/a.vita-old"].map(|f| d.console.file(f));
		assert!(
			old.contains(&Some(b"old".to_vec())) || old[0].as_deref() == Some(b"new"),
			"step {step}"
		);
	}
}

#[test]
fn a_console_that_goes_away_ends_every_wait_together() {
	for (fault, errno) in [(Fault::Silent, libc::ETIMEDOUT), (Fault::Gone, libc::EIO)] {
		let d = Drive::new(limits(), |c| {
			for i in 0..20 {
				c.add(&format!("ux0:data/f{i}"), &data(40, i));
			}
		});
		d.save("ux0:data/f0", &data(9, 9)).unwrap();
		let open: Vec<_> = (0..20)
			.map(|i| d.open(&format!("ux0:data/f{i}"), false).unwrap())
			.collect();
		d.console.hold("get");
		let started = thread::scope(|s| {
			for fh in open {
				let core = &d.core;
				s.spawn(move || assert_eq!(core.read(fh, 0, 40), Err(errno)));
			}
			d.console.wait_held();
			assert!(eventually(|| lock(&d.core.line).waiting.len() == 19));
			let started = Instant::now();
			d.console.fault(fault);
			d.console.go();
			started
		});
		assert!(
			started.elapsed() < Duration::from_secs(2),
			"{fault:?}: {:?}",
			started.elapsed()
		);
		// It works again when the console is back.
		d.console.fault(Fault::None);
		assert_eq!(d.load("ux0:data/f3").unwrap(), data(40, 3));
	}
}

#[test]
fn another_program_on_the_console_only_delays() {
	let d = Drive::new(
		Limits {
			ttl: Duration::ZERO,
			..limits()
		},
		|c| c.add("ux0:data/a", b"1234"),
	);
	let ino = d.ino("ux0:data/a").unwrap();
	let fh = d.core.open(ino, false).unwrap();
	d.console.fault(Fault::Busy);
	// Known folders answer at once, unknown ones do not.
	assert_eq!(d.core.getattr(ino).unwrap().size, 4);
	assert_eq!(d.ino("ur0:tai"), Err(libc::EBUSY));
	assert_eq!(d.core.read(fh, 0, 4), Err(libc::EBUSY));
	thread::scope(|s| {
		s.spawn(|| {
			thread::sleep(Duration::from_millis(150));
			d.console.fault(Fault::None);
		});
		assert_eq!(d.core.read(fh, 0, 4).unwrap(), b"1234");
	});
	d.core.release(fh);

	let fh = d.create("ux0:data/b").unwrap();
	d.core.write(fh, 0, b"b").unwrap();
	d.console.fault(Fault::Busy);
	assert_eq!(d.core.flush(fh), Err(libc::EBUSY));
	d.core.release(fh);
	assert_eq!(d.unsaved(), [("ux0:data/b".to_owned(), b"b".to_vec())]);
}

#[test]
fn listings_go_before_reads_and_reads_before_read_ahead() {
	let d = Drive::new(
		Limits {
			meta_wait: Duration::from_secs(5),
			..limits()
		},
		|c| {
			c.add("ux0:data/a", &data(64, 0));
			c.add("ux0:data/dir/b", b"");
		},
	);
	let (ino, dir) = (d.ino("ux0:data/a").unwrap(), d.ino("ux0:data/dir").unwrap());
	d.console.log();
	d.console.hold("get");
	thread::scope(|s| {
		let waiting = |n| assert!(eventually(|| lock(&d.core.line).waiting.len() == n));
		s.spawn(|| d.core.block(ino, 0, Class::Work));
		d.console.wait_held();
		s.spawn(|| d.core.block(ino, 1, Class::Ahead));
		waiting(1);
		s.spawn(|| d.core.block(ino, 2, Class::Work));
		waiting(2);
		s.spawn(|| d.core.opendir(dir));
		waiting(3);
		d.console.go();
	});
	assert_eq!(
		d.console.log(),
		[
			"get ux0:data/a 0+16",
			"list ux0:data/dir",
			"get ux0:data/a 32+16",
			"get ux0:data/a 16+16"
		]
	);
}

#[test]
fn a_long_upload_leaves_known_folders_usable() {
	let d = Drive::new(
		Limits {
			ttl: Duration::ZERO,
			..limits()
		},
		|c| c.add("ux0:data/a", b"1"),
	);
	d.ino("ux0:data/a").unwrap();
	let fh = d.create("ux0:data/b").unwrap();
	d.core.write(fh, 0, b"first").unwrap();
	d.console.hold("put");
	thread::scope(|s| {
		let upload = s.spawn(|| d.core.flush(fh));
		d.console.wait_held();
		let started = Instant::now();
		for _ in 0..20 {
			d.ino("ux0:data/a").unwrap();
		}
		assert!(
			started.elapsed() < Duration::from_millis(800),
			"{:?}",
			started.elapsed()
		);
		// A change meanwhile is a second upload, not a damaged first one.
		d.core.write(fh, 5, b" second").unwrap();
		d.console.go();
		upload.join().unwrap().unwrap();
	});
	d.core.flush(fh).unwrap();
	d.core.release(fh);
	assert_eq!(d.console.file("ux0:data/b").unwrap(), b"first second");
}

#[test]
fn a_stop_signal_ends_a_wait_and_an_upload() {
	let d = Drive::new(limits(), |c| c.add("ux0:data/a", b"old"));
	let read = d.open("ux0:data/a", false).unwrap();
	let write = d.open("ux0:data/a", true).unwrap();
	d.core.truncate(d.ino("ux0:data/a").unwrap(), 0).unwrap();
	d.core.write(write, 0, b"new").unwrap();
	d.console.hold("put");
	let sender = Stopped::new();
	let pid = sender.pid();
	thread::scope(|s| {
		let upload = s.spawn(|| {
			caller::set(pid);
			d.core.flush(write)
		});
		d.console.wait_held();
		let list = s.spawn(|| {
			caller::set(pid);
			d.core.mkdir(d.ino("ux0:data").unwrap(), "dir".as_ref())
		});
		sender.kill("-INT");
		assert_eq!(list.join().unwrap(), Err(libc::EINTR));
		assert_eq!(upload.join().unwrap(), Err(libc::EINTR));
	});
	d.console.go();
	d.core.release(write);
	d.core.release(read);
	assert_eq!(d.console.file("ux0:data/a").unwrap(), b"old");
	assert_eq!(d.console.names("ux0:data"), ["a"]);
	assert_eq!(d.unsaved(), [("ux0:data/a".to_owned(), b"new".to_vec())]);
}

#[test]
fn refuses_names_the_console_cannot_hold() {
	let d = Drive::new(limits(), |c| c.add("ux0:data/Notes.txt", b"1"));
	let long = "n".repeat(480);
	for (name, errno) in [
		("a:b", libc::EINVAL),
		("a?", libc::EINVAL),
		("dot.", libc::EINVAL),
		("a\nb", libc::EINVAL),
		("notes.TXT", libc::EEXIST),
		("Notes.txt", libc::EEXIST),
		(".Trash-1000", libc::EPERM),
		("a.vita-new", libc::EPERM),
		("a.vita-old", libc::EPERM),
		(&long, libc::ENAMETOOLONG),
	] {
		let dir = d.ino("ux0:data").unwrap();
		assert_eq!(d.create(&format!("ux0:data/{name}")).err(), Some(errno), "{name:?}");
		assert_eq!(d.core.mkdir(dir, name.as_ref()).err(), Some(errno), "{name:?}");
		if errno != libc::EEXIST {
			assert_eq!(
				d.rename("ux0:data/Notes.txt", &format!("ux0:data/{name}")),
				Err(errno),
				"{name:?}"
			);
		}
	}
	assert_eq!(d.core.mkdir(ROOT, "x".as_ref()), Err(libc::EROFS));
	assert_eq!(d.core.remove(ROOT, "ux0".as_ref(), true).err(), Some(libc::ENOTEMPTY));
	assert_eq!(d.console.names("ux0:data"), ["Notes.txt"]);
	d.rename("ux0:data/Notes.txt", "ux0:data/notes.TXT").unwrap();
	assert_eq!(d.console.names("ux0:data"), ["notes.TXT"]);
	assert!(d.ino("ux0:data/notes.TXT").is_ok() && d.ino("ux0:data/Notes.txt").is_err());
}

#[test]
fn system_files_are_read_only() {
	let d = Drive::new(limits(), |c| c.add("ux0:data/a", b"1"));
	let read_only = |path: &str| d.core.getattr(d.ino(path).unwrap()).unwrap().read_only;
	for path in [
		"ur0:tai",
		"ur0:tai/config.txt",
		"ux0:app/VITASHELL",
		"ux0:app/VITASHELL/eboot.bin",
	] {
		assert!(read_only(path), "{path}");
	}
	for path in ["ux0:", "ux0:app", "ux0:data", "ux0:data/a"] {
		assert!(!read_only(path), "{path}");
	}
	assert!(!d.load("ur0:tai/config.txt").unwrap().is_empty());
	let config = d.ino("ur0:tai/config.txt").unwrap();
	assert_eq!(d.core.open(config, true), Err(libc::EROFS));
	assert_eq!(d.core.truncate(config, 0), Err(libc::EROFS));
	assert_eq!(d.create("ur0:tai/new.txt"), Err(libc::EROFS));
	assert_eq!(d.remove("ur0:tai/config.txt", false), Err(libc::EROFS));
	assert_eq!(d.rename("ur0:tai/config.txt", "ur0:config.txt"), Err(libc::EROFS));
	assert_eq!(d.rename("ux0:data", "ux0:tai"), Err(libc::EROFS));
	assert_eq!(d.rename("ux0:app", "ux0:apps"), Err(libc::EROFS));
	assert_eq!(d.console.names("ur0:tai"), ["config.txt"]);
}

#[test]
fn renames() {
	let d = Drive::new(limits(), |c| {
		c.add("ux0:data/a", b"a");
		c.add("ux0:data/b", b"b");
		c.add("ux0:data/full/x", b"x");
		c.add("ux0:data/dir/y", b"y");
		c.state.lock().mkdir("ux0:data/empty").unwrap();
	});
	d.console.log();
	assert_eq!(d.rename("ux0:data/a", "ur0:a"), Err(libc::EXDEV));
	assert!(!d.console.log().iter().any(|l| l.starts_with("rename")));
	let dir = d.ino("ux0:data").unwrap();
	assert_eq!(
		d.core.rename(dir, "a".as_ref(), dir, "b".as_ref(), true),
		Err(libc::EEXIST)
	);

	// Over a file: its inode goes, ours stays.
	let ino = d.ino("ux0:data/a").unwrap();
	d.rename("ux0:data/a", "ux0:data/b").unwrap();
	assert_eq!(d.ino("ux0:data/b"), Ok(ino));
	assert_eq!(d.ino("ux0:data/a"), Err(libc::ENOENT));
	assert_eq!(d.load("ux0:data/b").unwrap(), b"a");
	assert_eq!(d.console.names("ux0:data"), ["b", "dir", "empty", "full"]);

	// Folders take the place of an empty one only, and files in them go along.
	let y = d.ino("ux0:data/dir/y").unwrap();
	assert_eq!(d.rename("ux0:data/dir", "ux0:data/full"), Err(libc::ENOTEMPTY));
	assert_eq!(d.rename("ux0:data/dir", "ux0:data/dir/in"), Err(libc::EINVAL));
	assert_eq!(d.rename("ux0:data/dir", "ux0:data/b"), Err(libc::ENOTDIR));
	assert_eq!(d.rename("ux0:data/b", "ux0:data/dir"), Err(libc::EISDIR));
	let fh = d.core.open(y, false).unwrap();
	d.rename("ux0:data/dir", "ux0:data/empty").unwrap();
	assert_eq!(d.core.read(fh, 0, 9).unwrap(), b"y");
	assert_eq!(d.ino("ux0:data/empty/y"), Ok(y));
	d.rename("ux0:data/empty/y", "ux0:y").unwrap();
	assert_eq!(d.console.file("ux0:y").unwrap(), b"y");
	d.remove("ux0:data/empty", true).unwrap();
	assert_eq!(d.remove("ux0:data/full", true), Err(libc::ENOTEMPTY));
	assert_eq!(d.remove("ux0:data/full", false), Err(libc::EISDIR));
	assert_eq!(d.remove("ux0:data/b", true), Err(libc::ENOTDIR));
}

#[test]
fn a_replacing_rename_that_is_cut_keeps_both_files() {
	for step in 0..12 {
		let d = Drive::new(limits(), |c| {
			c.add("ux0:data/a", b"new");
			c.add("ux0:data/b", b"old");
		});
		d.ino("ux0:data/a").unwrap();
		d.console.pull_after(Some(step));
		let renamed = d.rename("ux0:data/a", "ux0:data/b");
		d.console.pull_after(None);
		let c = |name: &str| d.console.file(&format!("ux0:data/{name}"));
		if renamed.is_ok() {
			assert_eq!(c("b").unwrap(), b"new");
			continue;
		}
		let new = [c("a"), c("b")].contains(&Some(b"new".to_vec()));
		let old = [c("b"), c("b.vita-old")].contains(&Some(b"old".to_vec()));
		assert!(new && old, "step {step}");
		// The next save under that name repairs the swap.
		d.save("ux0:data/b", b"next").unwrap();
		assert_eq!(c("b").unwrap(), b"next", "step {step}");
	}

	// One that an earlier cut left behind is no obstacle, and it is not lost.
	let d = Drive::new(limits(), |c| {
		c.add("ux0:data/a", b"new");
		c.add("ux0:data/b", b"old");
		c.add("ux0:data/b.vita-old", b"older");
	});
	d.rename("ux0:data/a", "ux0:data/b").unwrap();
	assert_eq!(d.console.names("ux0:data"), ["b", "b.vita-old-1"]);
	assert_eq!(d.console.file("ux0:data/b.vita-old-1").unwrap(), b"older");
}

#[test]
fn temporary_files_stay_here_until_they_get_a_real_name() {
	let d = Drive::new(limits(), |c| c.add("ux0:data/doc.txt", b"1"));
	d.console.log();
	d.save("ux0:data/.goutputstream-ABC123", b"2").unwrap();
	d.save("ux0:data/.DS_Store", b"litter").unwrap();
	assert_eq!(d.load("ux0:data/.goutputstream-ABC123").unwrap(), b"2");
	assert!(!d.console.log().iter().any(|l| l.starts_with("put")));
	d.rename("ux0:data/.goutputstream-ABC123", "ux0:data/doc.txt").unwrap();
	assert_eq!(d.console.file("ux0:data/doc.txt").unwrap(), b"2");
	assert_eq!(d.console.names("ux0:data"), ["doc.txt"]);

	// Also while it is still open: the rest follows on close.
	let fh = d.create("ux0:data/big.zip.part").unwrap();
	d.core.write(fh, 0, b"half").unwrap();
	d.rename("ux0:data/big.zip.part", "ux0:data/big.zip").unwrap();
	d.core.write(fh, 4, b" done").unwrap();
	d.core.flush(fh).unwrap();
	d.core.release(fh);
	assert_eq!(d.console.file("ux0:data/big.zip").unwrap(), b"half done");

	// A failed rename leaves the temporary file; the end of the mount keeps it, but no litter.
	d.save("ux0:data/x.part", b"download").unwrap();
	d.console.state.lock().free = 0;
	assert_eq!(d.rename("ux0:data/x.part", "ux0:data/x"), Err(libc::ENOSPC));
	assert_eq!(d.load("ux0:data/x.part").unwrap(), b"download");
	d.core.rescue();
	assert_eq!(d.unsaved(), [("ux0:data/x.part".to_owned(), b"download".to_vec())]);
	d.remove("ux0:data/.DS_Store", false).unwrap();
	assert_eq!(d.spooled(), 0);
}

#[test]
fn the_end_of_a_mount_keeps_what_is_still_open() {
	let d = Drive::new(limits(), |_| {});
	let fh = d.create("ux0:data/a").unwrap();
	d.core.write(fh, 0, b"one").unwrap();
	d.core.rescue();
	assert_eq!(d.unsaved(), [("ux0:data/a".to_owned(), b"one".to_vec())]);
	// A detached mount goes on until the file is closed; then the console has it.
	d.core.write(fh, 3, b" two").unwrap();
	assert_eq!(d.unsaved(), [("ux0:data/a".to_owned(), b"one two".to_vec())]);
	d.core.flush(fh).unwrap();
	d.core.release(fh);
	assert_eq!(d.console.file("ux0:data/a").unwrap(), b"one two");
	assert_eq!(d.unsaved(), []);

	// Without the console it stays.
	let fh = d.create("ux0:data/b").unwrap();
	d.core.write(fh, 0, b"b").unwrap();
	d.core.rescue();
	d.console.fault(Fault::Gone);
	assert_eq!(d.core.flush(fh), Err(libc::EIO));
	d.core.release(fh);
	assert_eq!(d.unsaved(), [("ux0:data/b".to_owned(), b"b".to_vec())]);
}

#[test]
fn a_change_during_the_last_upload_after_an_unmount_is_kept() {
	let d = Drive::new(limits(), |_| {});
	let fh = d.create("ux0:data/a").unwrap();
	d.core.write(fh, 0, b"one").unwrap();
	d.core.rescue();
	d.console.hold("put");
	thread::scope(|s| {
		let upload = s.spawn(|| d.core.flush(fh));
		d.console.wait_held();
		d.core.write(fh, 0, b"two").unwrap();
		d.console.go();
		upload.join().unwrap().unwrap();
	});
	d.console.fault(Fault::Gone);
	assert_eq!(d.core.flush(fh), Err(libc::EIO));
	d.core.release(fh);
	assert_eq!(d.unsaved(), [("ux0:data/a".to_owned(), b"two".to_vec())]);
}

#[test]
fn a_path_that_became_too_long_is_kept() {
	let (short, long) = ("s".repeat(200), "l".repeat(230));
	let d = Drive::new(limits(), |c| c.add(&format!("ux0:data/dir/{short}/a"), b"old"));
	let fh = d.create(&format!("ux0:data/dir/{short}/{}", "f".repeat(100))).unwrap();
	d.core.write(fh, 0, b"new").unwrap();
	d.rename("ux0:data/dir", &format!("ux0:data/{long}")).unwrap();
	assert_eq!(d.core.flush(fh), Err(libc::ENAMETOOLONG));
	d.core.release(fh);
	assert_eq!(d.unsaved(), [(format!("ux0:{}", "f".repeat(100)), b"new".to_vec())]);
}

#[test]
fn a_failed_cut_keeps_an_earlier_unsaved_change() {
	let d = Drive::new(limits(), |c| c.add("ux0:data/a", b"old"));
	let ino = d.ino("ux0:data/a").unwrap();
	let reader = d.open("ux0:data/a", false).unwrap();
	d.console.state.lock().free = 0;
	assert_eq!(d.save("ux0:data/a", b"longer"), Err(libc::ENOSPC));
	assert_eq!(d.core.truncate(ino, 5), Err(libc::ENOSPC));
	d.core.release(reader);
	assert_eq!(d.unsaved(), [("ux0:data/a".to_owned(), b"longe".to_vec())]);
	assert_eq!(d.load("ux0:data/a").unwrap(), b"old");

	// Alone, a cut that fails changes nothing and leaves nothing.
	assert_eq!(d.core.truncate(ino, 9), Err(libc::ENOSPC));
	assert_eq!((d.load("ux0:data/a").unwrap(), d.spooled()), (b"old".to_vec(), 0));
}

#[test]
fn files_of_a_killed_process_are_found_again() {
	let state = folder("killed");
	let dead = state.join("spool/4194304-1-0");
	std::fs::create_dir_all(&dead).unwrap();
	std::fs::write(dead.join("7-notes.txt"), b"mine").unwrap();
	std::fs::write(dead.join("8-empty"), b"").unwrap();
	let store = Arc::new(Store::open(&state, 0).unwrap());
	assert!(!dead.exists());
	let saved = state.join("unsaved/interrupted/7-notes.txt");
	assert_eq!(std::fs::read(saved).unwrap(), b"mine");

	// A living one keeps its own, and the longest names fit.
	let spool = store.create(&"ż".repeat(255)).unwrap();
	let again = Store::open(&state, 0).unwrap();
	let mut files = Vec::new();
	crate::spool::files(&state.join("spool"), &mut files);
	assert_eq!(files.len(), 1);
	drop((spool, again, store));
	assert_eq!(std::fs::read_dir(state.join("spool")).unwrap().count(), 0);
	std::fs::remove_dir_all(state).unwrap();
}

#[test]
fn a_full_disk_here_is_noticed_before_the_transfer() {
	let limits = Limits {
		reserve: u64::MAX / 2,
		..limits()
	};
	let d = Drive::new(limits, |c| c.add("ux0:data/a", b"old"));
	assert_eq!(d.save("ux0:data/new", b"x"), Err(libc::ENOSPC));
	let fh = d.open("ux0:data/a", true).unwrap();
	d.console.log();
	assert_eq!(d.core.write(fh, 1, b"x"), Err(libc::ENOSPC));
	assert_eq!(d.console.log(), [""; 0]);
	d.core.flush(fh).unwrap();
	d.core.release(fh);
	assert_eq!(d.console.file("ux0:data/a").unwrap(), b"old");
}

#[test]
fn a_folder_deleted_on_the_console_does_not_swallow_a_save() {
	let d = Drive::new(
		Limits {
			ttl: Duration::ZERO,
			..limits()
		},
		|c| c.add("ux0:data/dir/a", b"old"),
	);
	let fh = d.open("ux0:data/dir/a", true).unwrap();
	d.core.write(fh, 0, b"new").unwrap();
	for path in ["ux0:data/dir/a", "ux0:data/dir"] {
		d.console.state.lock().remove(path).unwrap();
	}
	d.ino("ux0:data").unwrap();
	d.core.opendir(d.ino("ux0:data").unwrap()).unwrap();
	assert_eq!(d.core.flush(fh), Err(libc::ENOENT));
	d.core.release(fh);
	assert_eq!(d.unsaved(), [("ux0:data/dir/a".to_owned(), b"new".to_vec())]);
	assert_eq!(d.ino("ux0:data/dir"), Err(libc::ENOENT));
}

#[test]
fn a_late_release_does_not_upload_the_next_writers_half() {
	let d = Drive::new(limits(), |_| {});
	let first = d.create("ux0:data/a").unwrap();
	d.core.write(first, 0, b"first").unwrap();
	d.core.flush(first).unwrap();
	let second = d.open("ux0:data/a", true).unwrap();
	d.core.truncate(d.ino("ux0:data/a").unwrap(), 0).unwrap();
	d.core.release(first);
	assert_eq!(d.console.file("ux0:data/a").unwrap(), b"first");
	d.core.write(second, 0, b"second").unwrap();
	d.core.release(second);
	assert_eq!(d.console.file("ux0:data/a").unwrap(), b"second");
}

#[test]
fn a_deleted_open_file_is_not_uploaded() {
	let d = Drive::new(limits(), |c| c.add("ux0:data/a", b"old"));
	let old = d.open("ux0:data/a", true).unwrap();
	d.core.write(old, 0, b"x").unwrap();
	let new = d.create("ux0:data/b").unwrap();
	d.core.write(new, 0, b"x").unwrap();
	d.remove("ux0:data/a", false).unwrap();
	d.remove("ux0:data/b", false).unwrap();
	for fh in [old, new] {
		assert_eq!(d.core.read(fh, 0, 1).unwrap(), b"x");
		d.core.flush(fh).unwrap();
		d.core.release(fh);
	}
	assert!(d.console.names("ux0:data").is_empty());
	assert_eq!((d.unsaved(), d.spooled()), (vec![], 0));
}

#[test]
fn our_own_save_does_not_change_the_time_twice() {
	let d = Drive::new(
		Limits {
			ttl: Duration::ZERO,
			..limits()
		},
		|c| c.add("ux0:data/a", b"1"),
	);
	let time = || d.core.getattr(d.ino("ux0:data/a").unwrap()).unwrap().time;
	let listed = d.console.state.lock().get("ux0:data/a").unwrap().modified;
	assert_eq!(time(), SystemTime::UNIX_EPOCH + Duration::from_secs(listed as u64));
	d.save("ux0:data/a", b"22").unwrap();
	let saved = time();
	assert!(saved.elapsed().unwrap() < Duration::from_secs(60));
	assert_eq!(time(), saved);
	d.console.add("ux0:data/a", b"33");
	assert_ne!(time(), saved);
}

/// Listings get old at once, as after 3 s, but a busy console makes the last one answer for 30 s more.
fn aging() -> Limits {
	Limits {
		ttl: Duration::ZERO,
		back_off: Duration::from_secs(30),
		..limits()
	}
}

/// Another program's transfer makes the file longer. A file manager looked at the folder meanwhile.
fn grown_behind_a_busy_console() -> (Drive, Vec<u8>) {
	let d = Drive::new(aging(), |c| c.add("ux0:data/a", &data(20, 0)));
	d.ino("ux0:data/a").unwrap();
	d.console.fault(Fault::Busy);
	d.ino("ux0:data/a").unwrap();
	let new = data(60, 1);
	d.console.add("ux0:data/a", &new);
	d.console.fault(Fault::None);
	(d, new)
}

#[test]
fn an_append_does_not_cut_what_another_program_wrote() {
	let (d, new) = grown_behind_a_busy_console();
	let ino = d.ino("ux0:data/a").unwrap();
	assert_eq!(d.core.open(ino, true), Err(libc::ESTALE), "the kernel has the old size");
	let fh = d.open("ux0:data/a", true).unwrap();
	// `>>`: the kernel writes at the size it was told.
	let end = d.core.getattr(ino).unwrap().size;
	let saved = d.core.write(fh, end, b"+").and_then(|_| d.core.flush(fh));
	d.core.release(fh);
	let now = d.console.file("ux0:data/a").unwrap();
	assert!(
		now.starts_with(&new),
		"{saved:?}: {} of {} bytes left",
		now.len(),
		new.len()
	);
}

#[test]
fn a_move_to_the_computer_takes_the_whole_file() {
	let (d, new) = grown_behind_a_busy_console();
	// `mv`: copy, then delete.
	let copy = d.load("ux0:data/a");
	let deleted = copy.is_ok() && d.remove("ux0:data/a", false).is_ok();
	assert!(
		!deleted || copy.as_ref() == Ok(&new),
		"the console's file is deleted, the copy has {} of {} bytes",
		copy.unwrap().len(),
		new.len()
	);
}

#[test]
fn a_reader_that_stays_open_does_not_pin_our_last_save() {
	let d = Drive::new(aging(), |c| c.add("ux0:data/a", b"one"));
	let viewer = d.open("ux0:data/a", false).unwrap();
	d.save("ux0:data/a", b"two").unwrap();
	d.console.add("ux0:data/a", b"three, by another program");
	let ino = d.ino("ux0:data/a").unwrap();
	let fh = d.core.open(ino, true).unwrap();
	let end = d.core.getattr(ino).unwrap().size;
	d.core.write(fh, end, b"+").unwrap();
	d.core.flush(fh).unwrap();
	d.core.release(fh);
	d.core.release(viewer);
	let now = String::from_utf8(d.console.file("ux0:data/a").unwrap()).unwrap();
	assert_eq!(now, "three, by another program+");
}

#[test]
fn a_reader_that_stays_open_does_not_pin_old_blocks() {
	let d = Drive::new(aging(), |c| c.add("ux0:data/a", &[b'o'; 40]));
	d.console.no_times();
	let viewer = d.open("ux0:data/a", false).unwrap();
	d.core.read(viewer, 0, 10).unwrap();
	d.console.add("ux0:data/a", &[b'n'; 40]);
	let fh = d.open("ux0:data/a", true).unwrap();
	d.core.write(fh, 39, b"+").unwrap();
	d.core.flush(fh).unwrap();
	d.core.release(fh);
	d.core.release(viewer);
	let now = String::from_utf8(d.console.file("ux0:data/a").unwrap()).unwrap();
	assert_eq!(now, "n".repeat(39) + "+");
}

#[test]
fn the_end_of_a_download_renamed_during_its_upload_reaches_the_console() {
	let d = Drive::new(limits(), |_| {});
	let fh = d.create("ux0:data/x.zip.part").unwrap();
	d.core.write(fh, 0, b"half").unwrap();
	d.console.hold("put");
	thread::scope(|s| {
		let mv = s.spawn(|| d.rename("ux0:data/x.zip.part", "ux0:data/x.zip"));
		d.console.wait_held();
		// The downloader writes the rest and closes: all is well, it hears.
		d.core.write(fh, 4, b" and half").unwrap();
		d.core.flush(fh).unwrap();
		d.core.release(fh);
		d.console.go();
		mv.join().unwrap().unwrap();
	});
	assert_eq!(
		d.load("ux0:data/x.zip").unwrap(),
		b"half and half",
		"the drive shows it all"
	);
	let there = String::from_utf8(d.console.file("ux0:data/x.zip").unwrap()).unwrap();
	assert_eq!(there, "half and half");
}

#[test]
fn a_hidden_file_with_a_six_letter_ending_is_saved() {
	let d = Drive::new(limits(), |_| {});
	for name in [".save.backup", ".env.sample", ".app.config", ".notes.sqlite"] {
		let path = format!("ux0:data/{name}");
		d.save(&path, b"mine").unwrap();
		assert_eq!(d.console.file(&path).as_deref(), Some(&b"mine"[..]), "{name}");
	}
}

#[test]
fn a_write_that_failed_here_does_not_replace_the_good_file() {
	let d = Drive::new(limits(), |c| c.add("ux0:data/a", b"the good old file"));
	let fh = d.open("ux0:data/a", true).unwrap();
	d.core.truncate(d.ino("ux0:data/a").unwrap(), 0).unwrap();
	d.core.write(fh, 0, b"half of").unwrap();
	// More than any disk has.
	assert_eq!(d.core.write(fh, 1 << 60, b"the new"), Err(libc::ENOSPC));
	// `cp` gives up and closes.
	assert_eq!(d.core.flush(fh), Err(libc::ENOSPC));
	d.core.release(fh);
	assert_eq!(d.console.file("ux0:data/a").unwrap(), b"the good old file");
	assert_eq!(d.unsaved(), [("ux0:data/a".to_owned(), b"half of".to_vec())]);
	d.save("ux0:data/a", b"the new file").unwrap();
	assert_eq!(d.console.file("ux0:data/a").unwrap(), b"the new file");
}

#[test]
fn a_replacing_rename_never_deletes_the_only_old_copy() {
	let d = Drive::new(limits(), |c| {
		c.add("ux0:data/a", b"new");
		c.add("ux0:data/b", b"old");
	});
	d.ino("ux0:data/b").unwrap();
	// Another program's swap of `b` stops half-way.
	d.console
		.state
		.lock()
		.rename("ux0:data/b", "ux0:data/b.vita-old")
		.unwrap();
	let renamed = d.rename("ux0:data/a", "ux0:data/b");
	let left = d.console.names("ux0:data");
	assert!(
		renamed.is_ok() || left.contains(&"b.vita-old".into()),
		"{renamed:?}, left: {left:?}"
	);
}

#[test]
fn a_lost_reply_does_not_take_the_file_away() {
	// A save, then a rename over a file. The link lives on.
	for rename in [false, true] {
		let d = Drive::new(limits(), |c| {
			c.add("ux0:data/a", b"new");
			c.add("ux0:data/b", b"old");
		});
		d.ino("ux0:data/b").unwrap();
		d.console.lose_reply("rename");
		let done = if rename {
			d.rename("ux0:data/a", "ux0:data/b")
		} else {
			d.save("ux0:data/b", b"new")
		};
		assert!(
			d.console.file("ux0:data/b").is_some(),
			"rename {rename}: {done:?}, left: {:?}",
			d.console.names("ux0:data")
		);
	}
}

#[test]
fn a_new_file_does_not_replace_one_that_came_meanwhile() {
	let theirs = &b"put there by another program"[..];
	for listed in [false, true] {
		let d = Drive::new(limits(), |_| {});
		let fh = d.create("ux0:data/a").unwrap();
		d.core.write(fh, 0, b"ours").unwrap();
		d.console.add("ux0:data/a", theirs);
		if listed {
			let dir = d.ino("ux0:data").unwrap();
			d.core.state().stale(dir);
			d.ino("ux0:data/a").unwrap();
		}
		assert_eq!(d.core.flush(fh), Err(libc::EEXIST));
		d.core.release(fh);
		assert_eq!(d.console.file("ux0:data/a").unwrap(), theirs);
		assert_eq!(d.unsaved(), [("ux0:data/a".to_owned(), b"ours".to_vec())]);
		assert_eq!(d.load("ux0:data/a").unwrap(), theirs);
	}

	// The end of a download.
	let d = Drive::new(limits(), |_| {});
	d.save("ux0:data/a.part", b"ours").unwrap();
	d.console.add("ux0:data/a", theirs);
	assert_eq!(d.rename("ux0:data/a.part", "ux0:data/a"), Err(libc::EEXIST));
	assert_eq!(d.load("ux0:data/a.part").unwrap(), b"ours");
	// Now the drive shows the file, and a rename onto it means it.
	d.rename("ux0:data/a.part", "ux0:data/a").unwrap();
	assert_eq!(d.console.file("ux0:data/a").unwrap(), b"ours");

	// So does one of a file that is still open.
	let fh = d.create("ux0:data/b").unwrap();
	d.core.write(fh, 0, b"next").unwrap();
	d.rename("ux0:data/b", "ux0:data/a").unwrap();
	d.core.flush(fh).unwrap();
	d.core.release(fh);
	assert_eq!(d.console.file("ux0:data/a").unwrap(), b"next");
}

#[test]
fn a_file_that_is_deleted_elsewhere_while_it_is_open_here() {
	let d = Drive::new(aging(), |c| {
		c.add("ux0:data/a", b"1");
		c.add("ux0:data/dir/b", b"1");
	});
	let (a, b) = (
		d.open("ux0:data/a", true).unwrap(),
		d.open("ux0:data/dir/b", true).unwrap(),
	);
	for fh in [a, b] {
		d.core.write(fh, 0, b"one").unwrap();
		d.core.flush(fh).unwrap();
	}
	let delete = |path: &str| d.console.state.lock().remove(path).unwrap();
	delete("ux0:data/a");
	delete("ux0:data/dir/b");
	delete("ux0:data/dir");
	d.ino("ux0:data/a").unwrap();
	for fh in [a, b] {
		d.core.write(fh, 3, b" two").unwrap();
	}
	d.core.flush(a).unwrap();
	assert_eq!(d.console.file("ux0:data/a").unwrap(), b"one two");
	assert_eq!(d.core.flush(b), Err(libc::ENOENT));
	d.core.release(b);
	assert_eq!(d.unsaved(), [("ux0:data/dir/b".to_owned(), b"one two".to_vec())]);

	// Without another write it is gone.
	delete("ux0:data/a");
	d.ino("ux0:data/a").unwrap();
	d.core.release(a);
	assert_eq!(d.ino("ux0:data/a"), Err(libc::ENOENT));
	assert_eq!(d.unsaved().len(), 1);
}
