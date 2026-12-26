//! The real program against a daemon with a simulated console.

#![cfg(unix)]
#![allow(clippy::unwrap_used)]

#[path = "../../vita-formats/tests/common/mod.rs"]
mod files;

use std::fs::{self, File, Permissions};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use serde_json::{Value, json};
use vita_link::sim::{PICTURE, State};
use vitad::Client;
use vitad::daemon::{Config, Daemon};
use vitad::sim::Sim;

const USB: &str = "/dev/ttySIM0";
const CONFIG: &str = "ur0:tai/config.txt";

/// What the program did.
#[derive(Debug)]
struct Done {
	code: i32,
	out: String,
	err: String,
}

impl Done {
	#[track_caller]
	fn exits(self, code: i32) -> Self {
		assert_eq!(self.code, code, "{self:#?}");
		self
	}

	#[track_caller]
	fn says(self, text: &str) -> Self {
		assert!(self.err.contains(text), "{text:?} is missing: {self:#?}");
		self
	}

	#[track_caller]
	fn prints(self, text: &str) -> Self {
		assert_eq!(self.out, text, "{}", self.err);
		self
	}

	fn json(&self) -> Value {
		serde_json::from_str(&self.out).unwrap()
	}
}

/// A daemon with one console, and an empty local folder to work in.
struct Rig {
	_daemon: Option<Daemon>,
	sim: Sim,
	state: State,
	dir: PathBuf,
}

impl Drop for Rig {
	fn drop(&mut self) {
		let _ = fs::remove_dir_all(&self.dir);
	}
}

impl Rig {
	fn new() -> Self {
		Self::with(true, Duration::ZERO)
	}

	/// `pace` is the time for each 64 KiB. Without a daemon, the program makes a simulated console of its own.
	fn with(daemon: bool, pace: Duration) -> Self {
		static NEXT: AtomicU32 = AtomicU32::new(0);
		let n = NEXT.fetch_add(1, Ordering::Relaxed);
		let dir = std::env::temp_dir().join(format!("vita-cli-{}-{n}", std::process::id()));
		fs::create_dir_all(dir.join("work")).unwrap();
		fs::set_permissions(&dir, Permissions::from_mode(0o700)).unwrap();
		let (sim, state) = (Sim::default(), State::new());
		// The plugins that the simulated configuration names.
		for plugin in ["vitacompanion_kernel.skprx", "henkaku.suprx"] {
			state.lock().write(&format!("ur0:tai/{plugin}"), vec![1]).unwrap();
		}
		sim.plug(USB, &state, pace);
		let daemon = daemon.then(|| {
			let mut config = Config::new(dir.join("vitad-sim"));
			config.poll = Duration::from_millis(10);
			config.pause = Duration::from_millis(30);
			Daemon::start(config, Box::new(sim.clone())).unwrap()
		});
		let rig = Self {
			_daemon: daemon,
			sim,
			state,
			dir,
		};
		if rig._daemon.is_some() {
			soon("the daemon has the console", || {
				let status = Client::status_at(&rig.dir.join("vitad-sim/vitad.sock"));
				status.is_ok_and(|s| s.is_some_and(|s| s.consoles.iter().any(|c| c.info.is_some())))
			});
			// The daemon lets go of every input at a new connection; a test looks only at what `vita` sends.
			rig.state.lock().commands.clear();
		}
		rig
	}

	fn command(&self, args: &[&str]) -> Command {
		let mut c = Command::new(env!("CARGO_BIN_EXE_vita"));
		c.args(args)
			.current_dir(self.dir.join("work"))
			// Never the user's own daemon, files or console.
			.env("VITAD_SIM", "1")
			.env("XDG_RUNTIME_DIR", &self.dir)
			.env("HOME", &self.dir)
			.stdin(Stdio::null())
			.stdout(Stdio::piped())
			.stderr(Stdio::piped());
		c
	}

	fn run(&self, args: &[&str]) -> Done {
		let out = self.command(args).output().unwrap();
		Done {
			code: out.status.code().unwrap_or(-1),
			out: String::from_utf8(out.stdout).unwrap(),
			err: String::from_utf8(out.stderr).unwrap(),
		}
	}

	/// Run with a terminal and type `answer`. `screen`: standard output is the terminal too.
	fn terminal(&self, args: &[&str], answer: &str, screen: bool) -> Done {
		let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
		grantpt(&master).unwrap();
		unlockpt(&master).unwrap();
		let name = ptsname(&master, Vec::new()).unwrap();
		let open = || {
			File::options()
				.read(true)
				.write(true)
				.open(name.to_str().unwrap())
				.unwrap()
		};
		let mut command = self.command(args);
		command.stdin(open()).stderr(open());
		if screen {
			command.stdout(open());
		}
		let mut child = command.spawn().unwrap();
		// The parent's copies would keep the terminal open after the program.
		drop(command);
		let mut master = File::from(master);
		master.write_all(answer.as_bytes()).unwrap();
		let (mut err, mut out) = (Vec::new(), String::new());
		// Linux ends the terminal with EIO.
		let _ = master.read_to_end(&mut err);
		if let Some(mut pipe) = child.stdout.take() {
			pipe.read_to_string(&mut out).unwrap();
		}
		Done {
			code: child.wait().unwrap().code().unwrap_or(-1),
			out,
			err: String::from_utf8(err).unwrap().replace("\r\n", "\n"),
		}
	}

	fn local(&self, name: &str, data: &[u8]) -> PathBuf {
		let path = self.dir.join("work").join(name);
		fs::create_dir_all(path.parent().unwrap()).unwrap();
		fs::write(&path, data).unwrap();
		path
	}

	fn read(&self, name: &str) -> Vec<u8> {
		fs::read(self.dir.join("work").join(name)).unwrap()
	}

	fn put(&self, path: &str, data: &[u8]) {
		self.state.lock().write(path, data.to_vec()).unwrap();
	}

	fn there(&self, path: &str) -> Option<Vec<u8>> {
		self.state.lock().read(path).ok().map(<[u8]>::to_vec)
	}

	/// The commands that the console got, without those of the connection itself.
	fn commands(&self) -> Vec<String> {
		let all = self.state.lock().commands.clone();
		all.into_iter().filter(|c| c != "version" && c != "help").collect()
	}
}

#[track_caller]
fn soon(what: &str, mut done: impl FnMut() -> bool) {
	let since = Instant::now();
	while !done() {
		assert!(since.elapsed() < Duration::from_secs(20), "{what}");
		thread::sleep(Duration::from_millis(5));
	}
}

#[test]
fn status_shows_the_console_and_the_daemon() {
	let version = env!("CARGO_PKG_VERSION");
	let rig = Rig::new();
	rig.run(&["status"]).exits(0).prints(&format!(
		"Console       VitaCompanion 1.13 at /dev/ttySIM0, over USB\n\
		 Partitions    ux0 ur0\n\
		 Drive         not mounted\n\
		 Daemon        vitad {version}\n"
	));
	let status = rig.run(&["--json", "status"]).exits(0).json();
	assert_eq!(status["daemon"], version);
	assert_eq!(status["consoles"][0]["info"]["partitions"], json!(["ux0", "ur0"]));

	rig.sim.unplug(USB);
	soon("the daemon forgets the console", || {
		let done = rig.run(&["status"]);
		done.code == 3 && done.err.contains("vita doctor") && done.out == format!("Daemon        vitad {version}\n")
	});
	let e = rig.run(&["ls", "--json"]).exits(3);
	let e: Value = serde_json::from_str(&e.err).unwrap();
	assert_eq!(
		(&e["error"]["kind"], &e["error"]["code"]),
		(&json!("disconnected"), &json!(3))
	);
}

/// Only the drive keeps such files.
#[cfg(target_os = "linux")]
#[test]
fn tells_which_files_never_reached_the_console() {
	use vitad::daemon::Drives;

	let rig = Rig::with(false, Duration::ZERO);
	let kept = rig.dir.join("cache/unsaved/ux0/data/save.bin");
	fs::create_dir_all(kept.parent().unwrap()).unwrap();
	fs::write(&kept, b"progress").unwrap();
	let mut config = Config::new(rig.dir.join("vitad-sim"));
	config.drives = Some(Drives::below(rig.dir.join("mnt"), Some(rig.dir.join("cache"))));
	// No console, so nothing is mounted.
	let _daemon = Daemon::start(config, Box::new(Sim::default())).unwrap();
	let line = format!("Not uploaded  ux0:data/save.bin, kept as {}\n", kept.display());
	let done = rig.run(&["status"]).exits(3);
	assert!(done.out.ends_with(&line), "{done:?}");
	let status = rig.run(&["status", "--json"]).exits(3).json();
	assert_eq!(
		status["failed_uploads"],
		json!([{ "path": "ux0:data/save.bin", "file": kept }])
	);
	let done = rig.run(&["doctor"]).exits(1);
	assert!(done.out.contains("never reached the console") && done.out.contains("vita status lists them"));

	fs::remove_file(&kept).unwrap();
	assert!(!rig.run(&["status"]).exits(3).out.contains("Not uploaded"));
}

#[test]
fn works_without_a_daemon() {
	let rig = Rig::with(false, Duration::ZERO);
	rig.run(&["status"]).exits(0).prints(
		"Console       VitaCompanion 1.13 at /dev/ttySIM0, over USB\n\
		 Partitions    ux0 ur0\n\
		 Daemon        does not run\n",
	);
	let steps = rig.run(&["doctor", "--json"]).exits(1).json();
	assert_eq!(
		(&steps[1]["step"], &steps[1]["state"]),
		(&json!("Daemon"), &json!("note"))
	);
	rig.run(&["--target", "/dev/ttyNONE", "ls"])
		.exits(3)
		.says("/dev/ttyNONE");
}

#[test]
fn doctor_walks_the_chain() {
	let version = env!("CARGO_PKG_VERSION");
	let rig = Rig::new();
	let good = format!(
		"ok       USB            a console with a serial port, /dev/ttySIM0\n\
		 ok       Daemon         vitad {version} runs; /dev/ttySIM0 is not mounted\n\
		 ok       Connection     VitaCompanion 1.13 answers over USB at /dev/ttySIM0\n\
		 note     USB mode       off after the next restart of the console\n\
		 {:24}To let it start with the console: vita usb auto\n",
		""
	);
	let done = rig.run(&["doctor"]).exits(0);
	assert_eq!(
		done.out,
		format!("{good}ok       Configuration  {CONFIG}: nothing wrong\n")
	);
	assert_eq!(rig.commands(), ["usb status"], "it changes nothing");

	rig.put(CONFIG, b"*KERNEL\nur0:tai/none.skprx\n*main\nur0:tai/henkaku.suprx\n");
	let done = rig.run(&["doctor"]).exits(1);
	assert!(
		done.out
			.contains("problem  Configuration  ur0:tai/config.txt line 2: ur0:tai/none.skprx is not")
	);
	assert!(
		done.out.contains("vita put --system config.txt ur0:tai/config.txt\n"),
		"{}",
		done.out
	);
	rig.state.lock().remove(CONFIG).unwrap();
	let done = rig.run(&["doctor"]).exits(1);
	assert!(done.out.contains("no config.txt") && done.out.contains("Do not restart it. Put the file back"));

	rig.put("ur0:tai/config.txt.vita-old", b"*KERNEL\n");
	let done = rig.run(&["doctor"]).exits(1);
	let undo = "vita mv --system ur0:tai/config.txt.vita-old ur0:tai/config.txt";
	assert!(done.out.contains(undo), "{}", done.out);
	rig.run(&["mv", "--system", "-y", "ur0:tai/config.txt.vita-old", CONFIG])
		.exits(0);
	rig.run(&["doctor"]).exits(0);
}

#[test]
fn a_console_on_wifi_needs_its_address() {
	let rig = Rig::new();
	let (sim, other) = (rig.sim.clone(), State::new());
	other.lock().mkdir("ux0:data/other").unwrap();
	sim.plug("vita.lan", &other, Duration::ZERO);
	let wifi = |args: &[&str]| rig.run(&[&["--target", "Vita.lan"], args].concat());
	wifi(&["ls", "ux0:data"]).exits(0).prints("other/\n");
	let status = wifi(&["status"]).exits(0).out;
	assert!(
		status.starts_with("Console       VitaCompanion 1.13 at vita.lan, over Wi-Fi\n"),
		"{status}"
	);
	let done = wifi(&["doctor"]);
	assert!(
		done.out
			.contains("ok       Connection     VitaCompanion 1.13 answers over Wi-Fi at vita.lan\n")
	);
	assert!(done.out.contains("vita --target Vita.lan usb auto\n"), "{}", done.out);
	let gone = rig.run(&["--target", "none.lan", "doctor"]).exits(1);
	assert!(gone.out.contains("problem  Connection"), "{}", gone.out);
	rig.run(&["--target", "none.lan", "ls"]).exits(3).says("vita doctor");
}

#[test]
fn copies_folders_both_ways() {
	let rig = Rig::new();
	rig.local("game/a.txt", b"one");
	rig.local("game/sub/b", b"three");
	std::os::unix::fs::symlink("a.txt", rig.dir.join("work/game/link")).unwrap();
	rig.run(&["put", "game", "ux0:data"])
		.exits(0)
		.says("game -> ux0:data/game")
		.says("Skipped game/link");
	rig.run(&["ls", "-R", "ux0:data"])
		.exits(0)
		.prints("ux0:data/game/\nux0:data/game/a.txt\nux0:data/game/sub/\nux0:data/game/sub/b\n");
	rig.run(&["ls", "ux0:data/game"]).exits(0).prints("a.txt\nsub/\n");
	rig.run(&["ls"]).exits(0).prints("ur0:\nux0:\n");
	let long = rig.run(&["ls", "-l", "ux0:data/game/a.txt"]).exits(0).out;
	assert!(
		long.starts_with("           3  2026-12-23 ") && long.ends_with("  a.txt\n"),
		"{long}"
	);
	let row = &rig.run(&["--json", "ls", "ux0:data/game"]).json()[0];
	assert_eq!((&row["path"], &row["size"]), (&json!("ux0:data/game/a.txt"), &json!(3)));

	rig.run(&["cat", "ux0:data/game/a.txt", "ux0:data/game/sub/b"])
		.exits(0)
		.prints("onethree");
	rig.run(&["get", "ux0:data/game", "copy"]).exits(0);
	assert_eq!(rig.read("copy/sub/b"), b"three");
	let done = rig.run(&["get", "--json", "ux0:data/game/a.txt"]).exits(0);
	assert_eq!(
		done.json()["copied"],
		json!([{ "from": "ux0:data/game/a.txt", "to": "./a.txt" }])
	);

	rig.local("a.txt", b"mine");
	for args in [&["get", "ux0:data/game/a.txt"][..], &["put", "a.txt", "ux0:data/game"]] {
		rig.run(args).exits(7).says("--force replaces it");
	}
	assert_eq!(
		(rig.read("a.txt"), rig.there("ux0:data/game/a.txt")),
		(b"mine".to_vec(), Some(b"one".to_vec()))
	);
	let done = rig
		.terminal(&["put", "--force", "a.txt", "ux0:data/game"], "", false)
		.exits(0)
		.says("4 B of 4 B");
	assert!(!done.err.contains('\x1b'), "not every console obeys them: {done:?}");
	assert_eq!(rig.there("ux0:data/game/a.txt").unwrap(), b"mine");
}

#[test]
fn refuses_copies_that_make_no_sense() {
	let rig = Rig::new();
	rig.local("a", b"1");
	rig.local("dir/A", b"2");
	rig.run(&["put", "a", "dir/A", "ux0:data"])
		.exits(2)
		.says("two of them would become");
	rig.run(&["put", "a", "ux0:data/none/"])
		.exits(6)
		.says("vita mkdir ux0:data/none");
	rig.run(&["put", "a", "ux0:data/none/x"])
		.exits(6)
		.says("vita mkdir ux0:data/none");
	rig.run(&["put", "a", "dir/A", "ux0:data/none"])
		.exits(1)
		.says("not a directory");
	rig.run(&["put", "ux0:data/x", "ux0:data/y"])
		.exits(2)
		.says("on the console");
	rig.run(&["put", "none", "ux0:data"]).exits(6).says("none: ");
	rig.run(&["put", "a", "os0:kernel/a"]).exits(1).says("not allowed");
	rig.run(&["get", "data/x"]).exits(2).says("write it like ux0:data/file");
	rig.run(&["get", "ux0:data", "ux0:app", "none"])
		.exits(6)
		.says("not a folder");
	rig.run(&["ls", "ux0:none"]).exits(6);
	rig.run(&["cat", "ux0:data"]).exits(1).says("is a directory");
	assert!(rig.state.lock().list("ux0:data").unwrap().is_empty());
}

#[test]
fn keeps_account_files_out_unless_asked() {
	let rig = Rig::new();
	rig.put("ux0:id.dat", b"secret");
	rig.run(&["cat", "ux0:id.dat"]).exits(1).says("--private");
	rig.run(&["get", "ux0:id.dat"]).exits(1).says("--private");
	rig.run(&["get", "ux0:", "card"])
		.exits(0)
		.says("Skipped ux0:id.dat: account");
	assert!(!rig.dir.join("work/card/id.dat").exists());
	rig.run(&["get", "--private", "ux0:id.dat"]).exits(0);
	assert_eq!(rig.read("id.dat"), b"secret");
}

#[test]
fn asks_before_it_deletes_a_folder() {
	let rig = Rig::new();
	rig.run(&["mkdir", "ux0:data/a/b", "ux0:data/a"]).exits(0);
	rig.put("ux0:data/a/b/c", &[0; 2048]);
	rig.run(&["rm", "ux0:data/a"]).exits(1).says("-r deletes a folder");
	let question = "Delete ux0:data/a: 3 entries, 2.0 KiB? There is no undo.";
	rig.run(&["rm", "-r", "ux0:data/a"])
		.exits(2)
		.says(question)
		.says("--yes");
	for no in ["n\n", "\n", "\x04"] {
		rig.terminal(&["rm", "-r", "ux0:data/a"], no, false)
			.exits(10)
			.says(question)
			.says("nothing was changed");
	}
	assert!(rig.there("ux0:data/a/b/c").is_some());
	rig.terminal(&["rm", "-r", "ux0:data/a"], "y\n", false)
		.exits(0)
		.says("Deleted ux0:data/a");
	assert!(rig.state.lock().get("ux0:data/a").is_err());

	rig.put("ux0:data/file", b"x");
	rig.run(&["rm", "ux0:data/file"]).exits(0);
	assert!(rig.there("ux0:data/file").is_none());
	for never in ["ux0:", "ux0:app", "ur0:tai"] {
		let done = rig.run(&["rm", "-r", "-y", never]).exits(1);
		assert!(!done.err.contains("--system"), "{done:?}");
	}
}

#[test]
fn a_move_never_costs_a_file() {
	let rig = Rig::new();
	rig.put("ux0:data/a", b"a");
	rig.put("ux0:data/b", b"b");
	rig.put("ur0:c", b"c");
	rig.run(&["mv", "ux0:data/a", "ux0:data/b"]).exits(7).says("--force");
	// The same file under another case is no file to replace.
	rig.run(&["mv", "--force", "ux0:data/a", "ux0:data/A"]).exits(0);
	assert_eq!(rig.state.lock().get("ux0:data/a").unwrap().path, "ux0:data/A");
	rig.run(&["mv", "--force", "ux0:data/a", "ux0:data/a"]).exits(0);
	rig.run(&["mv", "--force", "ux0:data/a", "ur0:c"])
		.exits(1)
		.says("vita get");
	rig.run(&["mv", "--force", "ux0:none", "ux0:data/b"]).exits(6);
	rig.run(&["mv", "--force", "ux0:data/a", CONFIG]).exits(1);
	let all = ["ux0:data/a", "ux0:data/b", "ur0:c"].map(|p| rig.there(p).unwrap());
	assert_eq!(all, [b"a", b"b", b"c"]);
	rig.run(&["mv", "--force", "ux0:data/a", "ux0:data/b"]).exits(0);
	assert_eq!(
		(rig.there("ux0:data/a"), rig.there("ux0:data/b").unwrap()),
		(None, b"a".to_vec())
	);
	rig.run(&["mkdir", "ux0:data/dir/sub"]).exits(0);
	rig.run(&["mv", "ux0:data/dir", "ux0:data/DIR/sub"])
		.exits(2)
		.says("into itself");
	rig.run(&["mv", "ux0:data/b", "ux0:data/dir"]).exits(0);
	assert!(rig.there("ux0:data/dir/b").is_some());
}

#[test]
fn system_files_need_the_option_and_an_answer() {
	let rig = Rig::new();
	let before = rig.there(CONFIG).unwrap();
	let new = b"# new\n*KERNEL\nur0:tai/vitacompanion_kernel.skprx\n*main\nur0:tai/henkaku.suprx\n";
	rig.local("config.txt", new);
	let put = ["put", "--system", "config.txt", "ur0:tai"];
	rig.run(&["put", "--force", "config.txt", "ur0:tai"])
		.exits(1)
		.says("--system changes system files");
	rig.run(&["rm", CONFIG]).exits(1).says("--system changes system files");
	rig.run(&put).exits(2).says("--yes");
	rig.terminal(&put, "no\n", false)
		.exits(10)
		.says("tai holds the plugins")
		.says("To undo: a replaced file stays beside the new one as NAME.vita-old.")
		.says("hold L while it starts");
	assert_eq!(rig.there(CONFIG).unwrap(), before);
	rig.terminal(&put, "y\n", false).exits(0);
	assert_eq!(rig.there(CONFIG).unwrap(), new);
	// The undo that the question names.
	let old = format!("{CONFIG}.vita-old");
	assert_eq!(rig.there(&old).unwrap(), before);
	rig.run(&["mv", "--system", "--force", "-y", &old, CONFIG]).exits(0);
	assert_eq!((rig.there(CONFIG).unwrap(), rig.there(&old)), (before.clone(), None));
	// A move over the file keeps it too.
	rig.put("ur0:tai/new.txt", new);
	rig.terminal(&["mv", "--system", "--force", "ur0:tai/new.txt", CONFIG], "y\n", false)
		.exits(0)
		.says(&format!("A file that it replaces stays as {old}"));
	assert_eq!(
		(rig.there(CONFIG).unwrap(), rig.there(&old)),
		(new.to_vec(), Some(before.clone()))
	);
	// Without the file, the error tells where its backup is.
	rig.run(&["rm", "--system", "-y", CONFIG]).exits(0);
	rig.run(&["get", CONFIG]).exits(6).says(&old);
	rig.run(&["mv", "--system", "-y", &old, CONFIG]).exits(0);
	assert_eq!(rig.there(CONFIG).unwrap(), before);

	rig.put("ur0:tai/x", b"x");
	rig.run(&["rm", "--system", "-y", "ur0:tai/x"]).exits(0);
	rig.run(&["mkdir", "ur0:tai/dir"]).exits(1).says("--system");
	rig.run(&["mkdir", "--system", "-y", "ur0:tai/dir"]).exits(0);
	for never in ["ur0:tai/boot_config.txt", "ux0:eex/x"] {
		let done = rig.run(&["put", "--system", "-y", "--force", "config.txt", never]);
		assert!(done.code != 0 && rig.there(never).is_none(), "{done:?}");
	}
}

#[test]
fn a_bad_configuration_does_not_reach_the_console() {
	let rig = Rig::new();
	let before = rig.there(CONFIG).unwrap();
	let bad = b"*KERNEL\nur0:tai/none.skprx\n*main\nur0:tai/henkaku.suprx\n";
	rig.local("config.txt", bad);
	rig.local("card/TAI/Config.txt", bad);
	rig.put("ur0:tai/other.txt", bad);
	for args in [
		&["put", "--system", "-y", "config.txt", CONFIG][..],
		&["put", "--system", "-y", "card/TAI", "ur0:"],
		&["mv", "--system", "-y", "ur0:tai/other.txt", CONFIG],
	] {
		rig.run(args)
			.says("ur0:tai/none.skprx is not on the console")
			.says("--force")
			.exits(1);
		assert_eq!(rig.there(CONFIG).unwrap(), before, "{args:?}");
	}
	rig.run(&["put", "--system", "--force", "-y", "config.txt", CONFIG])
		.exits(0);
	assert_eq!(rig.there(CONFIG).unwrap(), bad);
}

#[test]
fn checks_a_configuration() {
	let rig = Rig::new();
	rig.run(&["check-config"])
		.exits(0)
		.prints("ur0:tai/config.txt: nothing wrong\n");
	rig.local(
		"config.txt",
		b"*KERNEL\nur0:tai/a.skprx\n*main\nur0:tai/henkaku.suprx\n",
	);
	rig.sim.unplug(USB);
	// A local file needs no console.
	rig.run(&["check-config", "config.txt"])
		.exits(0)
		.prints("config.txt: nothing wrong\n");
	rig.local("config.txt", b"\xEF\xBB\xBF*KERNEL\n");
	let found = rig.run(&["check-config", "--json", "config.txt"]).exits(1).json();
	assert_eq!(found["findings"][0]["level"], "error");
}

#[test]
fn installs_after_a_question() {
	let rig = Rig::new();
	let good = files::vpk("ABCD00001", &files::module(files::SAFE, &[], true));
	rig.local("good.vpk", &good);
	rig.terminal(&["install", "good.vpk"], "n\n", false)
		.exits(10)
		.says("A Game 01.02 (ABCD00001)");
	assert!(rig.there("ux0:app/ABCD00001/eboot.bin").is_none());
	rig.terminal(&["install", "good.vpk"], "y\n", false)
		.exits(0)
		.says("vita launch ABCD00001");
	assert!(rig.there("ux0:app/ABCD00001/eboot.bin").is_some());
	let done = rig.run(&["install", "--json", "-y", "good.vpk"]).exits(0).json();
	assert_eq!((&done["id"], &done["replaced"]), (&json!("ABCD00001"), &json!(true)));
	assert!(rig.commands().contains(&"quit ABCD00001".to_owned()));

	rig.run(&["apps"])
		.exits(0)
		.prints("ABCD00001  01.02  A Game\nVITASHELL  -      -\n");
	assert_eq!(rig.run(&["apps", "--json"]).json()[0]["title"], "A Game");

	let count = rig.commands().len();
	// Remounting a partition for writing.
	let eboot = files::module(files::UNSAFE, &[("SceVshBridge", &[1, 0x3C52_2C35])], true);
	rig.local("bad.vpk", &files::vpk("ABCD00002", &eboot));
	rig.run(&["install", "-y", "bad.vpk"])
		.exits(1)
		.says("--allow-dangerous");
	assert_eq!(rig.commands().len(), count, "nothing reached the console");
	rig.run(&["install", "-y", "--allow-dangerous", "bad.vpk"])
		.exits(0)
		.says("danger: ");
	rig.local("broken.vpk", &good[..good.len() / 2]);
	rig.run(&["install", "-y", "broken.vpk"]).exits(1);
}

#[test]
fn runs_applications_and_presses_buttons() {
	let rig = Rig::new();
	rig.run(&["launch", "vitashell"]).exits(0).says("Launched.");
	rig.run(&["launch", "ABCD00009"]).exits(6).says("not installed");
	rig.run(&["launch", "nonsense"]).exits(2).says("not a title ID");
	rig.run(&["quit", "VITASHELL"]).exits(0);
	rig.run(&["quit"]).exits(2);
	rig.run(&["quit", "--all"]).exits(0);
	rig.run(&["uninstall", "ABCD00009"]).exits(6).says("vita apps");
	rig.state.lock().mkdir("ux0:app/ABCD00001").unwrap();
	rig.run(&["uninstall", "ABCD00001"]).exits(2).says("Remove ABCD00001?");
	rig.run(&["uninstall", "-y", "ABCD00001"]).exits(0);
	rig.run(&["uninstall", "-y", "VITASHELL"])
		.exits(1)
		.says("is the file manager that repairs a console")
		.says("--system changes system files");
	rig.run(&["uninstall", "--system", "VITASHELL"])
		.exits(2)
		.says("is the file manager that repairs a console")
		.says("Remove VITASHELL?");
	rig.run(&["uninstall", "--system", "-y", "VITASHELL"]).exits(0);
	rig.run(&["press", "--hold", "200", "Cross", "l1+start"]).exits(0);
	rig.run(&["press", "l"]).exits(2).says("the buttons are");
	rig.run(&["touch", "959", "543"]).exits(0);
	rig.run(&["touch", "960", "0"]).exits(2);
	rig.run(&["reboot"]).exits(2).says("not saved is lost");
	rig.run(&["usb", "auto"]).exits(0);
	rig.run(&["reboot", "-y"]).exits(0);
	assert_eq!(
		rig.commands(),
		[
			"launch VITASHELL",
			"quit VITASHELL",
			"quit all",
			"uninstall ABCD00001",
			"uninstall VITASHELL",
			"press cross; wait 200ms; release cross",
			"press l1; press start; wait 200ms; release l1; release start",
			"press front-touch 0 1918 1086; wait 80ms; release front-touch 0",
			"usb auto",
			"reboot"
		]
	);
}

#[test]
fn saves_a_screenshot() {
	let rig = Rig::new();
	let name = rig.run(&["screenshot"]).exits(0).out;
	assert_eq!(rig.read(name.trim()), PICTURE);
	rig.run(&["screenshot", "a.png"]).exits(0).prints("a.png\n");
	let taken = rig.commands().len();
	rig.run(&["screenshot", "a.png"]).exits(7).says("--force");
	assert_eq!(rig.commands().len(), taken, "no picture without a place for it");
	rig.run(&["screenshot", "--force", "a.png"]).exits(0);
	let out = rig.command(&["screenshot", "-"]).output().unwrap();
	assert_eq!(out.stdout, PICTURE);
}

#[test]
fn explains_the_newest_crash() {
	let rig = Rig::new();
	rig.run(&["crash"]).exits(6).says("no crash dump");
	let dump = files::gzip(&files::core());
	for (name, data) in [
		("psp2core-1766000000-0x0000000001-eboot.bin.psp2dmp", &b"old"[..]),
		("psp2core-1766000009-0x0000000001-eboot.bin.psp2dmp", &dump),
		("psp2core-1766000009999.txt", b"other"),
	] {
		rig.put(&format!("ux0:data/{name}"), data);
	}
	let done = rig.run(&["crash"]).exits(0);
	assert!(done.out.starts_with("ux0:data/psp2core-1766000009-"), "{}", done.out);
	assert!(
		done.out.contains("ABCD00001") && done.out.contains("game.elf@1+0x104"),
		"{}",
		done.out
	);
	rig.local("dump", &dump);
	let same = rig.run(&["crash", "--json", "dump"]).exits(0).json();
	assert!(done.out.ends_with(same["report"].as_str().unwrap()));
	rig.run(&["crash", "ux0:data/psp2core-1766000000-0x0000000001-eboot.bin.psp2dmp"])
		.exits(1);
	rig.run(&["crash", "dump", "--elf", "dump"]).exits(1).says("ELF");
}

#[test]
fn explains_an_error_code() {
	let rig = Rig::with(false, Duration::ZERO);
	for code in ["0x8001001C", "8001001c", "-2147418084"] {
		let done = rig.run(&["error", code]).exits(0);
		assert!(
			done.out.starts_with("0x8001001C ") && done.out.contains("ENOSPC"),
			"{done:?}"
		);
	}
	assert_eq!(rig.run(&["error", "--json", "0x8001001C"]).json()["name"], "ENOSPC");
	rig.run(&["error", "text"]).exits(2);
	rig.run(&["error", "5"]).exits(2);
}

#[test]
fn a_terminal_never_gets_the_control_characters_of_the_console() {
	let rig = Rig::new();
	rig.put("ux0:data/a\x1b[2J\n\u{9b}b", b"x\x1b[2Jy\n");
	rig.run(&["ls", "ux0:data"]).exits(0).prints("a?[2J??b\n");
	let done = rig.run(&["ls", "--json", "ux0:data"]).exits(0);
	assert!(!done.out.contains(['\x1b', '\u{9b}']));
	assert_eq!(done.json()[0]["name"], "a\x1b[2J\n\u{9b}b");
	rig.run(&["ls", "-R", "ux0:data"])
		.exits(0)
		.says("Only the console can use this name");
	rig.put("ux0:data/file", b"x\x1b[2Jy\n");
	rig.run(&["cat", "ux0:data/file"]).prints("x\x1b[2Jy\n");
	let done = rig.terminal(&["cat", "ux0:data/file"], "", true).exits(0);
	assert_eq!(done.err, "x?[2Jy\n");
}

#[test]
fn ctrl_c_leaves_no_half_files() {
	let rig = Rig::with(true, Duration::from_millis(20));
	let big = vec![7; 8 << 20];
	rig.local("big", &big);
	rig.put("ux0:data/there", &big);
	// By name: the daemon may still end the cancelled upload when the download starts.
	for (args, name) in [
		(["put", "big", "ux0:data/new"], "write ux0:data/new"),
		(["get", "ux0:data/there", "new"], "read ux0:data/there"),
	] {
		let mut child: Child = rig.command(&args).spawn().unwrap();
		let socket = rig.dir.join("vitad-sim/vitad.sock");
		soon("the transfer runs", || {
			let status = Client::status_at(&socket).unwrap().unwrap();
			status.consoles[0].running.as_deref() == Some(name)
		});
		thread::sleep(Duration::from_millis(50));
		let pid = child.id().to_string();
		assert!(Command::new("kill").args(["-INT", &pid]).status().unwrap().success());
		let status = child.wait().unwrap();
		assert_eq!(status.code(), Some(10), "{args:?}: {status}");
	}
	soon("the daemon cleans up", || {
		rig.state.lock().list("ux0:data").unwrap().len() == 1
	});
	let names: Vec<_> = fs::read_dir(rig.dir.join("work")).unwrap().flatten().collect();
	assert_eq!(names.len(), 1, "{names:?}");
}

#[test]
fn writes_completions_and_man_pages() {
	let rig = Rig::with(false, Duration::ZERO);
	assert!(rig.run(&["completions", "bash"]).exits(0).out.contains("check-config"));
	rig.run(&["man", "."]).exits(0);
	assert!(rig.read("vita.1").starts_with(b".") && !rig.read("vita-put.1").is_empty());
	rig.run(&["man", "none"]).exits(6);
	// A reader that has enough is no error.
	let mut child = rig.command(&["completions", "bash"]).spawn().unwrap();
	drop(child.stdout.take());
	assert_eq!(child.wait().unwrap().code(), Some(0));
}
