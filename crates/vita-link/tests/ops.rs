//! Whole folders, screenshots and applications on the simulated console.
#![cfg(feature = "sim")]
#![allow(clippy::unwrap_used)]

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use vita_link::command::{Button, Input};
use vita_link::ops::{self, DownloadOptions};
use vita_link::sim::{Memory, State};
use vita_link::{Device, Error, Progress, TitleId, Vita, VitaPath, WriteOptions};

/// A local folder that is deleted at the end.
struct Dir(PathBuf);

impl Dir {
	fn new() -> Self {
		static NEXT: AtomicU32 = AtomicU32::new(0);
		let n = NEXT.fetch_add(1, Ordering::Relaxed);
		let dir = std::env::temp_dir().join(format!("vita-link-ops-{}-{n}", std::process::id()));
		let _ = fs::remove_dir_all(&dir);
		fs::create_dir_all(&dir).unwrap();
		Self(dir)
	}

	fn join(&self, name: &str) -> PathBuf {
		self.0.join(name)
	}
}

impl Drop for Dir {
	fn drop(&mut self) {
		let _ = fs::remove_dir_all(&self.0);
	}
}

fn console() -> (Device<Memory>, State) {
	let state = State::new();
	(Device::new(Memory::new(state.clone())), state)
}

fn p(path: &str) -> VitaPath {
	path.parse().unwrap()
}

/// `ux0:data/game` with two files and an empty folder.
fn with_game() -> (Device<Memory>, State) {
	let (vita, state) = console();
	{
		let mut c = state.lock();
		for dir in ["ux0:data/game", "ux0:data/game/sub", "ux0:data/game/empty"] {
			c.mkdir(dir).unwrap();
		}
		c.write("ux0:data/game/a", b"one".to_vec()).unwrap();
		c.write("ux0:data/game/sub/b", b"three".to_vec()).unwrap();
	}
	(vita, state)
}

fn quiet(_: &str, _: Progress) {}

const REPLACE: DownloadOptions = DownloadOptions {
	overwrite: true,
	private: false,
};

#[test]
fn uploads_and_downloads_a_folder() {
	let (mut vita, state) = console();
	let dir = Dir::new();
	let from = dir.join("from");
	fs::create_dir_all(from.join("sub/deep")).unwrap();
	fs::create_dir(from.join("empty")).unwrap();
	fs::write(from.join("a b.txt"), "hello").unwrap();
	fs::write(from.join("sub/deep/日本"), vec![9; 5000]).unwrap();
	fs::write(from.join("sub/none"), "").unwrap();

	let target = p("ux0:data/new/game");
	let mut steps = Vec::new();
	let skipped = ops::upload_tree(&mut vita, &from, &target, WriteOptions::default(), &mut |path, p| {
		steps.push((path.to_owned(), p));
	});
	assert!(skipped.unwrap().is_empty());
	assert!(
		steps
			.iter()
			.all(|(path, p)| path.starts_with("ux0:data/new/game/") && p.total == 5005)
	);
	assert_eq!(steps.iter().map(|(_, p)| p.done).max(), Some(5005));
	assert!(steps.is_sorted_by_key(|(_, p)| p.done));
	assert_eq!(state.lock().read("ux0:data/new/game/sub/deep/日本").unwrap(), [9; 5000]);
	assert!(state.lock().list("ux0:data/new/game/empty").unwrap().is_empty());

	// The same again: refused without `overwrite`, fine with it.
	let again = ops::upload_tree(&mut vita, &from, &target, WriteOptions::default(), &mut quiet);
	assert!(matches!(again, Err(Error::AlreadyExists(_))));
	let replace = WriteOptions {
		overwrite: true,
		..WriteOptions::default()
	};
	ops::upload_tree(&mut vita, &from, &target, replace, &mut quiet).unwrap();

	let to = dir.join("to/here");
	let mut last = None;
	let skipped = ops::download_tree(&mut vita, &target, &to, DownloadOptions::default(), &mut |_, p| {
		last = Some(p);
	});
	assert!(skipped.unwrap().is_empty());
	assert_eq!(
		last,
		Some(Progress {
			done: 5005,
			total: 5005
		})
	);
	assert_eq!(fs::read(to.join("a b.txt")).unwrap(), b"hello");
	assert_eq!(fs::read(to.join("sub/deep/日本")).unwrap(), [9; 5000]);
	assert_eq!(fs::read(to.join("sub/none")).unwrap(), b"");
	assert!(to.join("empty").is_dir());
	assert_eq!(fs::read_dir(&to).unwrap().count(), 3, "no temporary file stays");
}

#[test]
fn copies_a_single_file() {
	let (mut vita, state) = with_game();
	let dir = Dir::new();
	ops::download_tree(
		&mut vita,
		&p("ux0:data/game/a"),
		&dir.join("x"),
		DownloadOptions::default(),
		&mut quiet,
	)
	.unwrap();
	assert_eq!(fs::read(dir.join("x")).unwrap(), b"one");
	ops::upload_tree(
		&mut vita,
		&dir.join("x"),
		&p("ux0:data/y"),
		WriteOptions::default(),
		&mut quiet,
	)
	.unwrap();
	assert_eq!(state.lock().read("ux0:data/y"), Ok(&b"one"[..]));
}

#[test]
fn keeps_local_files() {
	let (mut vita, _) = with_game();
	let dir = Dir::new();
	fs::create_dir(dir.join("sub")).unwrap();
	fs::write(dir.join("sub/b"), "mine").unwrap();
	let result = ops::download_tree(
		&mut vita,
		&p("ux0:data/game"),
		&dir.0,
		DownloadOptions::default(),
		&mut quiet,
	);
	assert!(matches!(result, Err(Error::AlreadyExists(_))));
	assert_eq!(fs::read(dir.join("sub/b")).unwrap(), b"mine");
	assert!(!dir.join("a").exists(), "nothing was downloaded");

	// A cut cable: the old file stays whole, and no part of the new one.
	for step in 0..12 {
		vita.transport().fail_after = Some(step);
		let result = ops::download_tree(&mut vita, &p("ux0:data/game"), &dir.0, REPLACE, &mut quiet);
		let now = fs::read(dir.join("sub/b")).unwrap();
		assert!(now == b"mine" || now == b"three");
		assert!(
			fs::read_dir(&dir.0)
				.unwrap()
				.all(|f| !f.unwrap().file_name().to_string_lossy().ends_with(".part"))
		);
		if result.is_ok() {
			assert_eq!(now, b"three");
			return;
		}
	}
	panic!("12 steps are enough for this folder");
}

#[cfg(unix)]
#[test]
fn a_file_that_changes_during_the_download() {
	let (mut vita, state) = with_game();
	let dir = Dir::new();
	// The console goes on writing the second file while the first one is on its way.
	ops::download_tree(
		&mut vita,
		&p("ux0:data/game"),
		&dir.join("game"),
		DownloadOptions::default(),
		&mut |path, _| {
			if path.ends_with("/a") {
				state
					.lock()
					.write("ux0:data/game/sub/b", b"three, then more".to_vec())
					.unwrap();
			}
		},
	)
	.unwrap();
	assert_eq!(fs::read(dir.join("game/sub/b")).unwrap(), b"three, then more");

	// Another program saves under the local name meanwhile.
	let to = dir.join("a");
	let got = ops::download_tree(
		&mut vita,
		&p("ux0:data/game/a"),
		&to,
		DownloadOptions::default(),
		&mut |_, _| fs::write(&to, "the user's").unwrap(),
	);
	assert!(matches!(got, Err(Error::AlreadyExists(_))), "{got:?}");
	assert_eq!(fs::read(&to).unwrap(), b"the user's");
	assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 2, "the part is gone");
}

#[cfg(unix)]
#[test]
fn never_writes_through_a_link() {
	use std::os::unix::fs::symlink;

	let (mut vita, _) = with_game();
	let dir = Dir::new();
	let (target, outside) = (dir.join("target"), dir.join("outside"));
	fs::create_dir(&target).unwrap();
	fs::create_dir(&outside).unwrap();
	fs::write(outside.join("file"), "safe").unwrap();
	symlink(&outside, target.join("sub")).unwrap();
	let result = ops::download_tree(&mut vita, &p("ux0:data/game"), &target, REPLACE, &mut quiet);
	assert!(matches!(result, Err(Error::NotDirectory(_))), "{result:?}");
	assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);

	// A link in place of a file is replaced, not followed.
	fs::remove_file(target.join("sub")).unwrap();
	let _ = fs::remove_file(target.join("a"));
	symlink(outside.join("file"), target.join("a")).unwrap();
	ops::download_tree(&mut vita, &p("ux0:data/game"), &target, REPLACE, &mut quiet).unwrap();
	assert_eq!(fs::read(outside.join("file")).unwrap(), b"safe");
	assert_eq!(fs::read(target.join("a")).unwrap(), b"one");
	assert!(target.join("a").symlink_metadata().unwrap().is_file());

	// An upload tells which links it left out.
	symlink(&outside, target.join("link")).unwrap();
	let skipped = ops::upload_tree(
		&mut vita,
		&target,
		&p("ux0:data/up"),
		WriteOptions::default(),
		&mut quiet,
	);
	assert_eq!(skipped.unwrap(), [target.join("link")]);
}

#[cfg(target_os = "linux")]
#[test]
fn refuses_names_before_the_first_change() {
	let (mut vita, state) = console();
	for names in [["A", "a"], ["fine", "bad?"], ["fine", "end."]] {
		let dir = Dir::new();
		for name in names {
			fs::write(dir.join(name), "x").unwrap();
		}
		let result = ops::upload_tree(
			&mut vita,
			&dir.0,
			&p("ux0:data/up"),
			WriteOptions::default(),
			&mut quiet,
		);
		assert!(matches!(result, Err(Error::InvalidPath(_))), "{names:?}: {result:?}");
		assert!(state.lock().get("ux0:data/up").is_err());
	}
}

#[test]
fn leaves_out_private_files_and_impossible_names() {
	let (mut vita, state) = with_game();
	{
		let mut c = state.lock();
		c.write("ux0:data/game/act.dat", b"secret".to_vec()).unwrap();
		c.write("ux0:data/game/end.", b"x".to_vec()).unwrap();
	}
	let dir = Dir::new();
	let mut skipped = ops::download_tree(&mut vita, &p("ux0:data/game"), &dir.0, REPLACE, &mut quiet).unwrap();
	skipped.sort();
	assert_eq!(skipped, ["ux0:data/game/act.dat", "ux0:data/game/end."]);
	assert!(!dir.join("act.dat").exists());
	let all = DownloadOptions {
		private: true,
		..REPLACE
	};
	ops::download_tree(&mut vita, &p("ux0:data/game"), &dir.0, all, &mut quiet).unwrap();
	assert_eq!(fs::read(dir.join("act.dat")).unwrap(), b"secret");

	// The folder cannot be emptied, so nothing in it is deleted.
	let result = ops::remove_tree(&mut vita, &p("ux0:data/game"), &mut quiet);
	assert!(matches!(result, Err(Error::InvalidPath(_))));
	assert!(state.lock().read("ux0:data/game/a").is_ok());
}

#[test]
fn removes_a_folder() {
	let (mut vita, state) = with_game();
	let mut steps = Vec::new();
	let count = ops::remove_tree(&mut vita, &p("ux0:data/game"), &mut |_, p| {
		steps.push((p.done, p.total))
	});
	assert_eq!(count.unwrap(), 5);
	assert_eq!(steps, [(0, 5), (1, 5), (2, 5), (3, 5), (4, 5), (5, 5)]);
	assert!(state.lock().list("ux0:data").unwrap().is_empty());
	assert!(matches!(
		ops::remove_tree(&mut vita, &p("ux0:data/game"), &mut quiet),
		Err(Error::NotFound(_))
	));
}

#[test]
fn never_removes_what_the_console_needs() {
	let (mut vita, state) = console();
	vita.set_access(vita_link::Access::System);
	let before = state.lock().commands.len();
	for path in [
		"ux0:",
		"ur0:",
		"ur0:tai",
		"ur0:tai/config.txt",
		"ux0:app",
		"ux0:app/VITASHELL",
	] {
		let result = ops::remove_tree(&mut vita, &p(path), &mut quiet);
		assert!(matches!(result, Err(Error::NotAllowed(_))), "{path}: {result:?}");
	}
	assert_eq!(state.lock().commands.len(), before);
	assert!(state.lock().read("ux0:app/VITASHELL/eboot.bin").is_ok());
}

#[test]
fn stops_when_cancelled() {
	let (mut vita, state) = with_game();
	let asked = AtomicU32::new(0);
	vita.set_cancel(Some(Arc::new(move || asked.fetch_add(1, Ordering::Relaxed) >= 8)));
	assert!(matches!(
		ops::remove_tree(&mut vita, &p("ux0:data/game"), &mut quiet),
		Err(Error::Cancelled)
	));
	assert!(state.lock().get("ux0:data/game").is_ok());
	let dir = Dir::new();
	let result = ops::download_tree(&mut vita, &p("ux0:data/game"), &dir.0, REPLACE, &mut quiet);
	assert!(matches!(result, Err(Error::Cancelled)));
}

#[test]
fn takes_a_screenshot() {
	let (mut vita, state) = console();
	state
		.lock()
		.write("ux0:picture/SCREENSHOT/zzz-old.png", b"old".to_vec())
		.unwrap();
	let (path, picture) = ops::screenshot(&mut vita).unwrap();
	assert!(path.as_str().starts_with("ux0:picture/SCREENSHOT/") && path.name() != "zzz-old.png");
	assert!(picture.starts_with(b"\x89PNG"));
}

#[test]
fn taps_and_always_lets_go() {
	let (mut vita, state) = console();
	let both = [Input::Button(Button::Ps), Input::Button(Button::Cross)];
	ops::tap(&mut vita, &both, Duration::from_millis(80)).unwrap();
	assert_eq!(
		state.lock().commands,
		["press ps; press cross; wait 80ms; release ps; release cross"]
	);
	// Cancelled before the chain is sent; the release still goes out.
	vita.set_cancel(Some(Arc::new(|| true)));
	assert!(matches!(
		ops::tap(&mut vita, &both, Duration::ZERO),
		Err(Error::Cancelled)
	));
	assert_eq!(state.lock().commands.last().unwrap(), "release all");
}

#[test]
fn launches_only_what_is_installed() {
	let (mut vita, state) = console();
	let id = |s: &str| s.parse::<TitleId>().unwrap();
	assert_eq!(ops::launch(&mut vita, &id("VITASHELL")).unwrap(), "Launched.\n");
	ops::launch(&mut vita, &id("NPXS10015")).unwrap();
	let sent = state.lock().commands.len();
	assert!(matches!(
		ops::launch(&mut vita, &id("ABCD00001")),
		Err(Error::NotFound(_))
	));
	assert_eq!(state.lock().commands.len(), sent);
}
