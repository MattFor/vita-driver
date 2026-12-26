//! The drive mounted for real, over the simulated console, with the programs people use. Skipped without `/dev/fuse` or
//! `fusermount3`. Contents are compared with the console's, not only through the mount.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{FileExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use nix::sys::sendfile::sendfile;

use crate::core::Limits;
use crate::testing::{Console, Fault, data, eventually, folder};
use crate::{Mount, MountOptions, mount_with, unsaved};

const BLOCK: usize = 64 << 10;
/// The words of glibc and of musl.
const EIO_TEXTS: [&str; 2] = ["Input/output error", "I/O error"];

fn limits() -> Limits {
	Limits {
		ttl: Duration::from_millis(200),
		meta_wait: Duration::from_millis(500),
		busy_wait: Duration::from_secs(1),
		save_wait: Duration::from_secs(2),
		block: BLOCK as u64,
		blocks: 4,
		partial: 4 << 20,
		reserve: 0,
		..Limits::default()
	}
}

/// Listings that never get old while a test runs.
fn calm() -> Limits {
	Limits {
		ttl: Duration::from_secs(600),
		..limits()
	}
}

/// One drive at a time on musl, or two tests can stop each other for good: `fork`, for `fusermount3`, keeps `malloc`
/// locked while a program starts in the other test, and that start waits until a drive of this process closes a file.
static ALONE: Mutex<()> = Mutex::new(());

/// A mounted console with a folder for local files. `None` where nothing can be mounted.
struct Env {
	console: Console,
	mount: Option<Mount>,
	base: PathBuf,
	dir: PathBuf,
	options: MountOptions,
	_alone: Option<MutexGuard<'static, ()>>,
}

impl Env {
	fn new(name: &str, limits: Limits, setup: impl FnOnce(&Console)) -> Option<Self> {
		let alone = cfg!(target_env = "musl").then(|| ALONE.lock().unwrap_or_else(PoisonError::into_inner));
		if !Path::new("/dev/fuse").exists() || Command::new("fusermount3").arg("-V").output().is_err() {
			eprintln!("skipped: /dev/fuse or fusermount3 is missing");
			return None;
		}
		let console = Console::new();
		setup(&console);
		let base = folder(name);
		let dir = base.join("vita");
		fs::create_dir(&dir).unwrap();
		// Hidden, so that the desktop does not look into it.
		let options = MountOptions {
			name: "vita:/dev/test".into(),
			state: Some(base.join("state")),
			show_in_file_managers: false,
		};
		let mount = mount_with(console.vita(), &dir, &options, limits).unwrap();
		console.log();
		Some(Self {
			console,
			mount: Some(mount),
			base,
			dir,
			options,
			_alone: alone,
		})
	}

	fn p(&self, path: &str) -> PathBuf {
		self.dir.join(path)
	}

	/// Run a shell script with `$V` as the mount, `$L` as a local folder.
	fn sh(&self, script: &str) -> Output {
		let mut c = Command::new("sh");
		c.args(["-ec", script]).env("V", &self.dir).env("L", &self.base);
		c.env("LC_ALL", "C").output().unwrap()
	}

	fn ok(&self, script: &str) -> String {
		let out = self.sh(script);
		let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
		assert!(out.status.success(), "{script}: {}", text(&out.stderr));
		text(&out.stdout)
	}

	fn fails(&self, script: &str) -> String {
		let out = self.sh(script);
		assert!(!out.status.success(), "{script} succeeded");
		String::from_utf8_lossy(&out.stderr).into_owned()
	}

	/// Everything below a folder of the console, folders as `None`.
	fn tree(&self, dir: &str) -> BTreeMap<String, Option<Vec<u8>>> {
		let mut found = BTreeMap::new();
		let mut left = vec![dir.to_owned()];
		while let Some(d) = left.pop() {
			for name in self.console.names(&d) {
				let path = if d.ends_with(':') {
					d.clone() + &name
				} else {
					format!("{d}/{name}")
				};
				let data = self.console.file(&path);
				if data.is_none() {
					left.push(path.clone());
				}
				found.insert(path[dir.len()..].trim_start_matches('/').to_owned(), data);
			}
		}
		found
	}

	fn unmount(&mut self) {
		if let Some(mount) = self.mount.take() {
			mount.unmount().unwrap();
		}
		assert!(!mounted(&self.dir), "still mounted");
	}
}

impl Drop for Env {
	fn drop(&mut self) {
		drop(self.mount.take());
		// Never into a live mount.
		if mounted(&self.dir) {
			eprintln!("{} is still mounted", self.dir.display());
		} else {
			let _ = fs::remove_dir_all(&self.base);
		}
	}
}

fn mounted(dir: &Path) -> bool {
	let info = fs::read_to_string("/proc/self/mountinfo").unwrap();
	info.lines().any(|l| l.split(' ').nth(4) == dir.to_str())
}

/// A local folder's contents in the form of [`Env::tree`].
fn local(dir: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
	let mut found = BTreeMap::new();
	let mut left = vec![dir.to_owned()];
	while let Some(d) = left.pop() {
		for entry in fs::read_dir(&d).unwrap() {
			let path = entry.unwrap().path();
			let name = path.strip_prefix(dir).unwrap().to_str().unwrap().to_owned();
			found.insert(name, fs::read(&path).ok());
			if path.is_dir() {
				left.push(path);
			}
		}
	}
	found
}

/// Files of boundary sizes, in folders, with names that are not ASCII.
fn make_tree(dir: &Path) {
	fs::create_dir_all(dir.join("a/b")).unwrap();
	fs::create_dir(dir.join("empty")).unwrap();
	let sizes = [0, 1, 511, 512, 4096, BLOCK - 1, BLOCK, BLOCK + 1, 6 * BLOCK + 7];
	for (i, size) in sizes.into_iter().enumerate() {
		fs::write(dir.join(format!("a/size{i}")), data(size, i)).unwrap();
	}
	fs::write(dir.join("a/b/zażółć ü 日本.txt"), b"utf8").unwrap();
	fs::write(dir.join(".hidden"), b"h").unwrap();
	let script = Command::new("chmod").arg("700").arg(dir.join(".hidden")).status();
	assert!(script.unwrap().success());
}

fn errno(e: &std::io::Error) -> i32 {
	e.raw_os_error().unwrap()
}

#[test]
fn looks_like_a_drive() {
	let Some(env) = Env::new("look", limits(), |c| c.add("ux0:data/a", &data(3000, 0))) else {
		return;
	};
	assert_eq!(env.ok("ls $V"), "ur0\nux0\n");
	assert_eq!(env.ok("cd $V; stat -c '%s %a %F' ux0/data/a ux0/data ux0 ."), {
		"3000 644 regular file\n0 755 directory\n0 755 directory\n0 555 directory\n"
	});
	assert_eq!(
		env.ok("cd $V; stat -c '%a' ur0/tai ur0/tai/config.txt ux0/app"),
		"555\n444\n755\n"
	);
	assert_eq!(env.ok("stat -f -c '%S %a' $V/ux0"), "4096 268435456\n");
	let info = fs::read_to_string("/proc/self/mountinfo").unwrap();
	let line = info.lines().find(|l| l.contains(env.dir.to_str().unwrap())).unwrap();
	assert!(line.contains(" - fuse.vita vita:/dev/test "), "{line}");
	assert!(line.contains("nosuid,nodev,noexec,noatime"), "{line}");
	match fs::read_to_string("/run/mount/utab") {
		Ok(t) if t.contains(env.dir.to_str().unwrap()) => {
			assert!(t.contains("x-gvfs-hide") && t.contains("x-gvfs-notrash"), "{t}");
		}
		_ => eprintln!("skipped: fusermount3 keeps no table here"),
	}
}

#[test]
fn copies_trees_both_ways() {
	let Some(env) = Env::new("trees", limits(), |_| {}) else {
		return;
	};
	make_tree(&env.base.join("src"));
	let src = local(&env.base.join("src"));
	env.ok("cp -a $L/src $V/ux0/data/cp");
	assert_eq!(env.tree("ux0:data/cp"), src);
	env.ok("tar -C $L -cf - src | tar -C $V/ux0/data -xpf -");
	assert_eq!(env.tree("ux0:data/src"), src);
	env.ok("mkdir $L/out; tar -C $V/ux0/data -cf - cp | tar -C $L/out -xf -; cp -a $V/ux0/data/src $L/out/");
	assert_eq!(local(&env.base.join("out/cp")), src);
	assert_eq!(local(&env.base.join("out/src")), src);
	env.ok("diff -r $L/src $V/ux0/data/cp; rm -r $V/ux0/data/cp");
	assert_eq!(env.console.names("ux0:data"), ["src"]);
}

#[test]
fn rsync_works_and_leaves_no_temporary_files() {
	let Some(env) = Env::new("rsync", limits(), |_| {}) else {
		return;
	};
	if Command::new("rsync").arg("--version").output().is_err() {
		eprintln!("skipped: rsync is missing");
		return;
	}
	make_tree(&env.base.join("src"));
	env.ok("rsync -a $L/src/ $V/ux0/data/r/");
	assert_eq!(env.tree("ux0:data/r"), local(&env.base.join("src")));
	fs::write(env.base.join("src/a/size4"), b"changed").unwrap();
	fs::remove_file(env.base.join("src/a/size1")).unwrap();
	env.console.log();
	env.ok("rsync -a --size-only --delete $L/src/ $V/ux0/data/r/");
	assert_eq!(env.tree("ux0:data/r"), local(&env.base.join("src")));
	let puts: Vec<_> = env.console.log().into_iter().filter(|l| l.starts_with("put")).collect();
	assert_eq!(puts, ["put ux0:data/r/a/size4.vita-new 7"]);
}

#[test]
fn moves_within_and_across_partitions() {
	let Some(env) = Env::new("moves", limits(), |c| {
		c.add("ux0:data/dir/a", &data(BLOCK * 2, 1));
		c.add("ux0:data/b", b"b");
		c.state.lock().mkdir("ur0:data").unwrap();
	}) else {
		return;
	};
	let e = fs::rename(env.p("ux0/data/b"), env.p("ur0/data/b")).unwrap_err();
	assert_eq!(errno(&e), libc::EXDEV);
	env.console.log();
	env.ok("mv $V/ux0/data/b $V/ux0/data/c");
	assert!(env.console.log().contains(&"rename ux0:data/b ux0:data/c".to_owned()));
	env.ok("mv $V/ux0/data/dir $V/ux0/data/c $V/ur0/data/");
	assert_eq!(env.console.file("ur0:data/dir/a").unwrap(), data(BLOCK * 2, 1));
	assert_eq!(env.console.file("ur0:data/c").unwrap(), b"b");
	assert!(env.console.names("ux0:data").is_empty());
	env.ok("echo x > $L/x; mv $L/x $V/ur0/data/c; mv $V/ur0/data/c $L/back");
	assert_eq!(fs::read(env.base.join("back")).unwrap(), b"x\n");
	assert_eq!(env.console.names("ur0:data"), ["dir"]);
}

#[test]
fn editors_save() {
	let Some(env) = Env::new("editors", limits(), |c| c.add("ux0:data/doc.txt", b"one\n")) else {
		return;
	};
	let doc = || String::from_utf8(env.console.file("ux0:data/doc.txt").unwrap()).unwrap();
	// GTK: a hidden file, `fsync`, then a rename.
	let tmp = env.p("ux0/data/.goutputstream-K3J9QZ");
	let mut f = File::create(&tmp).unwrap();
	f.write_all(b"two\n").unwrap();
	f.sync_all().unwrap();
	fs::rename(&tmp, env.p("ux0/data/doc.txt")).unwrap();
	drop(f);
	assert_eq!(doc(), "two\n");
	env.ok("sed -i s/two/three/ $V/ux0/data/doc.txt");
	assert_eq!(doc(), "three\n");
	if Command::new("vim").arg("--version").output().is_ok() {
		env.ok("vim -Nu NONE -es -c 's/three/four/' -c 'wq' $V/ux0/data/doc.txt </dev/null");
		assert_eq!(doc(), "four\n");
		env.ok(
			"vim -Nu NONE -es -c 'set backup backupskip= backupcopy=no' -c 's/four/five/' -c 'wq' $V/ux0/data/doc.txt </dev/null",
		);
		assert_eq!(doc(), "five\n");
		assert_eq!(env.console.file("ux0:data/doc.txt~").unwrap(), b"four\n");
		env.ok("rm $V/ux0/data/doc.txt~");
	}
	// A browser: an empty placeholder, the data beside it, a rename over it.
	env.ok("cd $V/ux0/data; : > dl.zip; echo data > dl.zip.part; mv -f dl.zip.part dl.zip");
	assert_eq!(env.console.file("ux0:data/dl.zip").unwrap(), b"data\n");
	assert_eq!(env.console.names("ux0:data"), ["dl.zip", "doc.txt"]);
}

#[test]
fn changes_parts_of_files() {
	let all = data(3 * BLOCK, 5);
	let Some(env) = Env::new("parts", limits(), |c| c.add("ux0:data/a", &all)) else {
		return;
	};
	let on_console = || env.console.file("ux0:data/a").unwrap();
	env.ok("printf XYZ | dd of=$V/ux0/data/a bs=1 seek=70000 conv=notrunc status=none");
	let mut expect = all.clone();
	expect[70_000..70_003].copy_from_slice(b"XYZ");
	assert!(on_console() == expect);
	env.ok("printf end >> $V/ux0/data/a");
	expect.extend_from_slice(b"end");
	assert!(on_console() == expect);
	env.ok("truncate -s 100000 $V/ux0/data/a");
	expect.truncate(100_000);
	assert!(on_console() == expect);
	env.ok("truncate -s 100100 $V/ux0/data/a; dd if=$V/ux0/data/a of=$L/part bs=1000 skip=99 count=2 status=none");
	expect.resize(100_100, 0);
	assert!(on_console() == expect);
	assert_eq!(fs::read(env.base.join("part")).unwrap(), expect[99_000..]);
	env.ok(": > $V/ux0/data/a; stat -c %s $V/ux0/data/a | grep -qx 0");
	assert_eq!(on_console(), b"");

	// One descriptor that reads and writes sees its own changes.
	let mut f = OpenOptions::new()
		.read(true)
		.write(true)
		.open(env.p("ux0/data/a"))
		.unwrap();
	f.write_all(b"hello world").unwrap();
	f.write_all_at(b"W", 6).unwrap();
	f.seek(SeekFrom::Start(0)).unwrap();
	let mut text = String::new();
	f.read_to_string(&mut text).unwrap();
	assert_eq!(text, "hello World");
	f.set_len(5).unwrap();
	drop(f);
	assert_eq!(on_console(), b"hello");
}

#[test]
fn a_shared_mapping_is_saved() {
	let Some(env) = Env::new("mmap", limits(), |c| c.add("ux0:data/a", b"hello world")) else {
		return;
	};
	if Command::new("python3").arg("-V").output().is_err() {
		eprintln!("skipped: python3 is missing");
		return;
	}
	env.ok("python3 -Ic 'import mmap, sys
f = open(sys.argv[1], \"r+b\")
m = mmap.mmap(f.fileno(), 0)
f.close()
m[0:5] = b\"HELLO\"' $V/ux0/data/a");
	assert!(eventually(|| env.console.file("ux0:data/a").unwrap() == b"HELLO world"));
}

#[test]
fn parallel_readers_get_a_file_larger_than_the_cache() {
	let all = data(20 * BLOCK + 123, 7);
	let Some(env) = Env::new("readers", calm(), |c| {
		c.add("ux0:data/big", &all);
		c.add("ux0:data/small", b"small");
	}) else {
		return;
	};
	thread::scope(|s| {
		for i in 0..6 {
			let (env, all) = (&env, &all);
			s.spawn(move || {
				assert!(fs::read(env.p("ux0/data/big")).unwrap() == *all);
				assert_eq!(fs::read(env.p("ux0/data/small")).unwrap(), b"small");
				let f = File::open(env.p("ux0/data/big")).unwrap();
				for step in 0..40 {
					let at = (step * 7919 * (i + 1) * 31) % (all.len() - 5000);
					let mut part = vec![0; 5000];
					f.read_exact_at(&mut part, at as u64).unwrap();
					assert!(part == all[at..at + 5000], "{at}");
				}
			});
		}
	});
	let gets = env.console.log();
	let largest = gets
		.iter()
		.filter_map(|l| l.strip_prefix("get ")?.rsplit_once('+')?.1.parse::<usize>().ok());
	assert_eq!(largest.max(), Some(BLOCK), "a read is one range, never the whole file");
}

#[test]
fn parallel_writers() {
	let Some(env) = Env::new("writers", limits(), |_| {}) else {
		return;
	};
	thread::scope(|s| {
		for i in 0..6 {
			let env = &env;
			s.spawn(move || {
				for j in 0..5 {
					fs::write(env.p(&format!("ux0/data/w{i}-{j}")), data(i * 10_000 + j, i)).unwrap();
					fs::read_dir(env.p("ux0/data")).unwrap().count();
				}
			});
		}
	});
	for i in 0..6 {
		for j in 0..5 {
			let file = env.console.file(&format!("ux0:data/w{i}-{j}")).unwrap();
			assert!(file == data(i * 10_000 + j, i), "{i}-{j}");
		}
	}
	assert_eq!(env.console.names("ux0:data").len(), 30);
}

#[test]
fn a_full_card_fails_the_copy() {
	let Some(env) = Env::new("full", limits(), |c| c.add("ux0:data/keep", b"old")) else {
		return;
	};
	env.console.state.lock().free = 100;
	fs::write(env.base.join("x"), data(5000, 1)).unwrap();
	let error = env.fails("cp $L/x $V/ux0/data/x");
	assert!(error.contains("No space left on device"), "{error}");
	let mut f = File::create(env.p("ux0/data/keep")).unwrap();
	f.write_all(&data(5000, 2)).unwrap();
	assert_eq!(errno(&f.sync_all().unwrap_err()), libc::ENOSPC);
	drop(f);
	assert_eq!(env.console.file("ux0:data/keep").unwrap(), b"old");
	assert!(eventually(|| unsaved(&env.options).len() == 2));
	assert!(eventually(
		|| fs::read(env.p("ux0/data/keep")).is_ok_and(|d| d == b"old")
	));
	assert!(!env.p("ux0/data/x").exists());
	// The user makes room and copies again.
	env.console.state.lock().free = 1 << 20;
	env.ok("cp $L/x $V/ux0/data/x");
	let left = unsaved(&env.options);
	assert_eq!(left.len(), 1);
	assert_eq!(
		(left[0].path.as_str(), fs::read(&left[0].file).unwrap()),
		("ux0:data/keep", data(5000, 2))
	);
}

#[test]
fn system_files_and_odd_names_are_refused() {
	let Some(env) = Env::new("refused", limits(), |c| c.add("ux0:data/Notes", b"1")) else {
		return;
	};
	let before = env.tree("ur0:");
	for script in [
		"echo x > $V/ur0/tai/config.txt",
		"echo x > $V/ur0/tai/new",
		"rm -f $V/ur0/tai/config.txt",
		"mv $V/ur0/tai/config.txt $V/ur0/x",
		"mv $V/ux0/app $V/ux0/apps",
		"mkdir $V/new",
		"touch $V/new",
		"echo x > $V/ux0/app/VITASHELL/eboot.bin",
	] {
		let error = env.fails(script);
		assert!(error.contains("Read-only file system"), "{script}: {error}");
	}
	assert!(!env.sh("test -w $V/ur0/tai/config.txt").status.success());
	assert!(env.sh("test -w $V/ux0/data/Notes").status.success());
	assert_eq!(env.tree("ur0:"), before);
	for (script, message) in [
		("echo x > $V/ux0/data/notes", "File exists"),
		("cp $V/ux0/data/Notes $V/ux0/data/a:b", "Invalid argument"),
		("mkdir $V/ux0/.Trash-1000", "Operation not permitted"),
		("ln -s Notes $V/ux0/data/link", "Operation not permitted"),
		("ln $V/ux0/data/Notes $V/ux0/data/link", "Operation not permitted"),
		("mkfifo $V/ux0/data/fifo", "Operation not permitted"),
	] {
		let error = env.fails(script);
		assert!(error.contains(message), "{script}: {error}");
	}
	// What copy tools set and the console does not store.
	env.ok("cd $V/ux0/data; chmod 600 Notes; chown $(id -u) Notes; touch -d 2001-01-01 Notes; echo x > .DS_Store");
	assert_eq!(env.console.names("ux0:data"), ["Notes"]);
}

#[test]
fn a_pulled_cable_during_a_read_a_write_and_a_close() {
	for op in ["get", "put"] {
		let Some(mut env) = Env::new("pulled", limits(), |c| c.add("ux0:data/a", &data(5 * BLOCK, 0))) else {
			return;
		};
		fs::read_dir(env.p("ux0/data")).unwrap().count();
		let started = Instant::now();
		if op == "get" {
			env.console.pull_in(op);
			assert_eq!(errno(&fs::read(env.p("ux0/data/a")).unwrap_err()), libc::EIO);
		} else {
			let mut f = File::create(env.p("ux0/data/a")).unwrap();
			f.write_all(&data(BLOCK, 1)).unwrap();
			env.console.pull_in(op);
			assert_eq!(errno(&f.sync_all().unwrap_err()), libc::EIO);
			// The program goes on, not knowing.
			f.write_all(&data(BLOCK, 2)).unwrap();
			drop(f);
			let error = env.fails("cp /etc/hostname $V/ux0/data/new");
			assert!(EIO_TEXTS.iter().any(|t| error.contains(t)), "{error}");
		}
		thread::sleep(Duration::from_millis(250));
		assert_eq!(errno(&fs::read_dir(env.p("ux0/data")).unwrap_err()), libc::EIO);
		// Never asks the console.
		env.ok("stat -f $V");
		assert!(
			started.elapsed() < Duration::from_secs(3),
			"{op}: {:?}",
			started.elapsed()
		);
		env.unmount();
		assert!(
			started.elapsed() < Duration::from_secs(6),
			"{op}: {:?}",
			started.elapsed()
		);
		if op == "put" {
			let left = unsaved(&env.options);
			assert_eq!(left[0].path, "ux0:data/a");
			assert!(fs::read(&left[0].file).unwrap() == [data(BLOCK, 1), data(BLOCK, 2)].concat());
			assert!(
				env.console.file("ux0:data/a").unwrap() == data(5 * BLOCK, 0),
				"the old file is whole"
			);
		}
	}
}

#[test]
fn closing_without_a_console_fails_soon_and_keeps_the_file() {
	for (fault, texts) in [
		(Fault::Gone, EIO_TEXTS),
		(Fault::Silent, ["Connection timed out", "Operation timed out"]),
	] {
		let Some(mut env) = Env::new("close", calm(), |_| {}) else {
			return;
		};
		fs::write(env.base.join("x"), data(3 * BLOCK, 4)).unwrap();
		fs::read_dir(env.p("ux0/data")).unwrap().count();
		env.console.fault(fault);
		let started = Instant::now();
		let error = env.fails("cp $L/x $V/ux0/data/x");
		assert!(texts.iter().any(|t| error.contains(t)), "{error}");
		assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
		env.unmount();
		let left = unsaved(&env.options);
		assert_eq!((left.len(), left[0].path.as_str()), (1, "ux0:data/x"));
		assert!(fs::read(&left[0].file).unwrap() == data(3 * BLOCK, 4));
		let mode = fs::metadata(&left[0].file).unwrap().permissions().mode();
		assert_eq!(mode & 0o777, 0o600);
	}
}

#[test]
fn the_end_of_the_mount_keeps_temporary_and_open_files() {
	let Some(mut env) = Env::new("end", limits(), |c| c.add("ux0:data/a", &data(3 * BLOCK, 0))) else {
		return;
	};
	fs::write(env.p("ux0/data/movie.mkv.part"), data(1000, 1)).unwrap();
	fs::write(env.p("ux0/data/.directory"), b"litter").unwrap();
	let mut open = File::create(env.p("ux0/data/open")).unwrap();
	open.write_all(b"half").unwrap();
	let mut reader = File::open(env.p("ux0/data/a")).unwrap();
	let mut head = [0; 10];
	reader.read_exact(&mut head).unwrap();

	let started = Instant::now();
	env.unmount();
	assert!(started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());
	let paths = || {
		let found = unsaved(&env.options);
		found.into_iter().map(|u| u.path).collect::<Vec<_>>()
	};
	assert_eq!(paths(), ["ux0:data/movie.mkv.part", "ux0:data/open"]);
	// Detached, not dead: open files work until they are closed.
	let mut rest = Vec::new();
	reader.read_to_end(&mut rest).unwrap();
	assert!([&head[..], &rest].concat() == data(3 * BLOCK, 0));
	open.write_all(b" and half").unwrap();
	drop(open);
	assert_eq!(env.console.file("ux0:data/open").unwrap(), b"half and half");
	drop(reader);
	assert!(eventually(|| paths() == ["ux0:data/movie.mkv.part"]));
	assert!(eventually(|| fs::read_dir(env.base.join("state/spool"))
		.unwrap()
		.count()
		== 0));
}

#[test]
fn slow_reads_do_not_hold_up_a_known_folder() {
	let Some(env) = Env::new("slow", calm(), |c| {
		for i in 0..6 {
			c.add(&format!("ux0:data/f{i}"), &data(100, i));
		}
	}) else {
		return;
	};
	env.ok("ls -l $V/ux0/data");
	env.console.hold("get");
	thread::scope(|s| {
		for i in 0..6 {
			let env = &env;
			s.spawn(move || assert_eq!(fs::read(env.p(&format!("ux0/data/f{i}"))).unwrap(), data(100, i)));
		}
		env.console.wait_held();
		let started = Instant::now();
		assert_eq!(env.ok("ls -l $V/ux0/data").lines().count(), 7);
		let elapsed = started.elapsed();
		env.console.go();
		assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
	});
}

#[test]
fn ctrl_c_ends_a_program_that_waits_for_the_console() {
	let Some(env) = Env::new("ctrl-c", calm(), |c| c.add("ux0:data/a", &data(100, 0))) else {
		return;
	};
	fs::write(env.base.join("x"), data(100, 1)).unwrap();
	env.ok("ls $V/ux0/data");
	env.console.hold("put");
	let start = |program: &str, args: [&PathBuf; 2]| {
		let mut c = Command::new(program);
		c.args(args)
			.stdout(Stdio::null())
			.stderr(Stdio::null())
			.spawn()
			.unwrap()
	};
	let to = env.p("ux0/data/x");
	let mut cp = start("cp", [&env.base.join("x"), &to]);
	env.console.wait_held();
	let from = env.p("ux0/data/a");
	let mut cat = start("cat", [&from, &from]);
	thread::sleep(Duration::from_millis(100));
	let started = Instant::now();
	for child in [&mut cat, &mut cp] {
		let kill = Command::new("kill").args(["-INT", &child.id().to_string()]).status();
		assert!(kill.unwrap().success());
		child.wait().unwrap();
		assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
	}
	env.console.go();
	assert_eq!(fs::read(&from).unwrap(), data(100, 0));
	assert!(eventually(|| unsaved(&env.options).len() == 1));
	assert_eq!(env.console.names("ux0:data"), ["a"]);
}

/// A program started while a file is open closes its copy of the handle. That must not upload the half-written file.
#[test]
fn a_child_that_closes_an_inherited_file_uploads_nothing() {
	let Some(env) = Env::new("inherit", limits(), |c| c.add("ux0:data/a", b"old")) else {
		return;
	};
	env.ok(
		"exec 3> $V/ux0/data/a; echo one >&3; /bin/true; /bin/echo two >&3; cat $L/none 2>/dev/null || true; : > $L/check",
	);
	assert_eq!(env.console.file("ux0:data/a").unwrap(), b"one\ntwo\n");
	let mut f = File::create(env.p("ux0/data/a")).unwrap();
	f.write_all(b"half").unwrap();
	env.ok("true");
	assert_eq!(env.console.file("ux0:data/a").unwrap(), b"one\ntwo\n");
	drop(f);
	assert_eq!(env.console.file("ux0:data/a").unwrap(), b"half");
}

#[test]
fn a_file_manager_types_files_without_fetching_them() {
	let Some(env) = Env::new("gio", calm(), |c| c.add("ux0:data/a", b"text")) else {
		return;
	};
	let path = env.p("ux0/data/a");
	let sniff = || OpenOptions::new().read(true).custom_flags(libc::O_NOATIME).open(&path);
	assert_eq!(sniff().unwrap_err().kind(), ErrorKind::PermissionDenied);
	if Command::new("gio").arg("version").output().is_ok() {
		env.console.log();
		env.ok("gio info -a standard::content-type $V/ux0/data/a");
		assert!(!env.console.log().iter().any(|l| l.starts_with("get")));
	}
	// Once its start is here, there is nothing to save.
	assert_eq!(fs::read(&path).unwrap(), b"text");
	assert!(sniff().is_ok());
}

#[test]
fn without_a_console_nothing_is_mounted() {
	let console = Console::new();
	console.fault(Fault::Gone);
	let base = folder("none");
	let options = MountOptions {
		state: Some(base.join("state")),
		..MountOptions::default()
	};
	let error = crate::mount(console.vita(), &base, options.clone()).err().unwrap();
	assert!(matches!(error, vita_link::Error::Disconnected(_)), "{error}");
	assert!(!mounted(&base) && unsaved(&options).is_empty());
	fs::remove_dir_all(base).unwrap();
}

#[test]
fn a_move_between_partitions_keeps_a_hidden_file_on_the_console() {
	let Some(mut env) = Env::new("mv", limits(), |c| {
		c.add("ux0:data/.save.backup", b"the only copy");
		c.state.lock().mkdir("ur0:data").unwrap();
	}) else {
		return;
	};
	env.ok("mv $V/ux0/data/.save.backup $V/ur0/data/");
	env.unmount();
	let there = [
		env.console.file("ux0:data/.save.backup"),
		env.console.file("ur0:data/.save.backup"),
	];
	let here = unsaved(&env.options);
	assert!(
		there.iter().any(Option::is_some),
		"not on the console; on this computer: {here:?}"
	);
}

#[test]
fn a_close_after_the_opener_ended_reports_a_full_card() {
	let Some(env) = Env::new("child", limits(), |_| {}) else {
		return;
	};
	if Command::new("python3").arg("-V").output().is_err() {
		return;
	}
	env.console.state.lock().free = 5;
	// The usual way into the background: open, fork, and the parent ends. With `exec` it is a zombie until the child ends.
	let script = "exec python3 -Ic 'import os, sys, time
f = os.open(sys.argv[1], os.O_WRONLY | os.O_CREAT)
if os.fork():
    os._exit(0)
time.sleep(0.5)
os.write(f, b\"x\" * 100)
try:
    os.close(f)
    said = \"ok\"
except OSError as e:
    said = e.strerror
open(sys.argv[2], \"w\").write(said)' $V/ux0/data/a $L/said";
	env.ok(script);
	assert!(eventually(|| env.base.join("said").exists()));
	thread::sleep(Duration::from_millis(200));
	let said = fs::read_to_string(env.base.join("said")).unwrap();
	assert_eq!(
		said,
		"No space left on device",
		"console: {:?}",
		env.console.file("ux0:data/a")
	);
}

/// A folder that a file manager shows while another program uploads a longer version of `a`.
fn after_another_transfer(name: &str) -> Option<(Env, Vec<u8>)> {
	let env = Env::new(name, limits(), |c| c.add("ux0:data/a", &data(1000, 0)))?;
	env.ok("ls -l $V/ux0/data");
	env.console.fault(Fault::Busy);
	thread::sleep(Duration::from_millis(500));
	env.ok("ls -l $V/ux0/data");
	let new = data(5000, 1);
	env.console.add("ux0:data/a", &new);
	env.console.fault(Fault::None);
	// Longer than both caches are said to last. Then come 30 s in which the drive does not ask.
	thread::sleep(Duration::from_millis(700));
	Some((env, new))
}

#[test]
fn a_move_after_another_transfer_takes_the_whole_file() {
	let Some((env, new)) = after_another_transfer("stale-mv") else {
		return;
	};
	env.ok("mv $V/ux0/data/a $L/a");
	assert!(env.console.file("ux0:data/a").is_none(), "mv deleted it");
	let copy = fs::read(env.base.join("a")).unwrap();
	assert!(copy == new, "{} of 5000 bytes are left, anywhere", copy.len());
}

/// `mv` of BusyBox copies with `sendfile`, which ends at the size that the kernel has and asks for no other.
#[test]
fn sendfile_after_another_transfer_gets_the_whole_file() {
	let Some((env, new)) = after_another_transfer("stale-sendfile") else {
		return;
	};
	let from = File::open(env.p("ux0/data/a")).unwrap();
	let to = File::create(env.base.join("a")).unwrap();
	while sendfile(&to, &from, None, 1 << 20).unwrap() > 0 {}
	let copy = fs::read(env.base.join("a")).unwrap();
	assert!(copy == new, "{} of 5000 bytes", copy.len());
}

#[test]
fn an_append_after_another_transfer_goes_to_the_end() {
	let Some((env, new)) = after_another_transfer("stale-append") else {
		return;
	};
	env.ok("echo end >> $V/ux0/data/a");
	let now = env.console.file("ux0:data/a").unwrap();
	assert!(
		now == [&new[..], b"end\n"].concat(),
		"{} bytes are left, not 5004",
		now.len()
	);
}

/// `COMMAND > FILE`: the shell opens the file, copies the handle and closes the first one, all before the command runs.
#[test]
fn a_redirection_does_not_empty_the_file_before_the_command_ran() {
	let Some(mut env) = Env::new("redirect", limits(), |c| c.add("ux0:data/a", b"the good old file")) else {
		return;
	};
	env.ok("mkfifo $L/slow");
	let mut sh = Command::new("sh")
		.args(["-c", "cat $L/slow > $V/ux0/data/a"])
		.env("V", &env.dir)
		.env("L", &env.base)
		.spawn()
		.unwrap();
	let mut slow = OpenOptions::new().write(true).open(env.base.join("slow")).unwrap();
	slow.write_all(b"half").unwrap();
	assert!(eventually(|| fs::metadata(env.p("ux0/data/a")).unwrap().len() == 4));
	// The cable goes while the command works.
	env.console.fault(Fault::Gone);
	drop(slow);
	sh.wait().unwrap();
	env.unmount();
	let now = String::from_utf8(env.console.file("ux0:data/a").unwrap()).unwrap();
	assert_eq!(now, "the good old file", "recovery: {:?}", unsaved(&env.options));
}
