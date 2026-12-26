//! The `vitad` program, and `vitad::connect` in processes with an environment of their own.

#![cfg(unix)]
#![allow(clippy::unwrap_used)]

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::time::Duration;

use common::{Dir, soon};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use vitad::Client;

const BIN: &str = env!("CARGO_BIN_EXE_vitad");

/// A program with the simulated console and no way to the user's own files.
fn command(program: &Path, dir: &Dir) -> Command {
	let mut c = Command::new(program);
	c.env("VITAD_SIM", "1")
		.env("XDG_RUNTIME_DIR", &dir.0)
		.env("XDG_CONFIG_HOME", dir.0.join("config"))
		.env("XDG_STATE_HOME", dir.0.join("state"))
		.env("HOME", dir.0.join("home"))
		.stdin(Stdio::null());
	c
}

struct Running(Child);

impl Running {
	fn start(dir: &Dir, args: &[&str]) -> Self {
		let mut child = Self(
			command(Path::new(BIN), dir)
				.args(args)
				.stderr(Stdio::null())
				.spawn()
				.unwrap(),
		);
		let socket = dir.0.join("vitad-sim/vitad.sock");
		soon("vitad listens", || {
			assert!(child.0.try_wait().unwrap().is_none(), "vitad ended");
			Client::status_at(&socket).is_ok_and(|s| s.is_some_and(|s| s.consoles.iter().any(|c| c.info.is_some())))
		});
		child
	}

	fn end(mut self, signal: Signal) -> ExitStatus {
		kill(Pid::from_raw(self.0.id() as i32), signal).unwrap();
		let mut status = None;
		soon("vitad ends", || {
			status = self.0.try_wait().unwrap();
			status.is_some()
		});
		status.unwrap()
	}
}

impl Drop for Running {
	fn drop(&mut self) {
		let _ = self.0.kill();
		let _ = self.0.wait();
	}
}

#[test]
fn explains_itself() {
	let dir = Dir::new();
	let run = |args: &[&str]| command(Path::new(BIN), &dir).args(args).output().unwrap();
	let version = run(&["--version"]);
	assert!(version.status.success());
	assert_eq!(
		String::from_utf8(version.stdout).unwrap(),
		format!("vitad {}\n", env!("CARGO_PKG_VERSION"))
	);
	assert!(
		String::from_utf8(run(&["--help"]).stdout)
			.unwrap()
			.contains("--no-mount")
	);
	for bad in [&["--x"][..], &["--mount-dir"], &["--mount-dir", "relative"]] {
		let out = run(bad);
		assert_eq!(out.status.code(), Some(2), "{bad:?}");
		assert!(String::from_utf8(out.stderr).unwrap().contains("Usage"));
	}
	assert!(!dir.0.join("vitad-sim").exists());
}

#[test]
fn refuses_a_folder_that_others_can_change() {
	let dir = Dir::new();
	fs::set_permissions(&dir.0, fs::Permissions::from_mode(0o777)).unwrap();
	let out = command(Path::new(BIN), &dir).arg("--no-mount").output().unwrap();
	assert_eq!(out.status.code(), Some(1));
	assert!(String::from_utf8(out.stderr).unwrap().contains("chmod 700"));
}

/// Run by [`connect`] in a process of its own, because the environment belongs to a whole process.
#[test]
#[ignore = "a part of another test"]
fn child_connects() {
	// `cargo test -- --ignored` must not reach a real console.
	if std::env::var_os("VITAD_SIM").is_none() {
		return;
	}
	let running = vitad::status().unwrap().is_some();
	let info = vitad::connect(None).unwrap().info().unwrap();
	println!("daemon {running}, {}", info.address);
}

fn connect(dir: &Dir) -> Output {
	command(&std::env::current_exe().unwrap(), dir)
		.args(["--exact", "child_connects", "--ignored", "--nocapture"])
		.output()
		.unwrap()
}

#[test]
fn connects_with_and_without_a_daemon() {
	let dir = Dir::new();
	let text = |out: Output| String::from_utf8(out.stdout).unwrap() + &String::from_utf8(out.stderr).unwrap();
	assert!(text(connect(&dir)).contains("daemon false, /dev/ttySIM0"));

	let vitad = Running::start(&dir, &["--no-mount"]);
	assert!(text(connect(&dir)).contains("daemon true, /dev/ttySIM0"));
	let second = command(Path::new(BIN), &dir).output().unwrap();
	assert_eq!(second.status.code(), Some(3));
	assert!(String::from_utf8(second.stderr).unwrap().contains("runs already"));

	// A daemon that cannot be trusted is an error, not a reason to go around it.
	let folder = dir.0.join("vitad-sim");
	fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
	let out = text(connect(&dir));
	assert!(out.contains("not safe") && !out.contains("ttySIM0"), "{out}");
	fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();

	assert!(vitad.end(Signal::SIGTERM).success());
	assert!(!folder.join("vitad.sock").exists());
	assert!(text(connect(&dir)).contains("daemon false"));

	// A killed daemon leaves its socket behind; that is no daemon either.
	Running::start(&dir, &["--no-mount"]).end(Signal::SIGKILL);
	assert!(folder.join("vitad.sock").exists());
	assert!(text(connect(&dir)).contains("daemon false"));
	assert!(Running::start(&dir, &["--no-mount"]).end(Signal::SIGINT).success());
}

#[test]
fn reads_the_consoles_on_wifi_from_its_configuration() {
	let dir = Dir::new();
	fs::create_dir_all(dir.0.join("config/vitad")).unwrap();
	fs::write(dir.0.join("config/vitad/consoles"), "# mine\n\n  Vita.lan \n").unwrap();
	let _vitad = Running::start(&dir, &["--no-mount"]);
	let status = Client::status_at(&dir.0.join("vitad-sim/vitad.sock")).unwrap().unwrap();
	let known: Vec<_> = status.consoles.iter().map(|c| c.address.as_str()).collect();
	assert_eq!(known, ["/dev/ttySIM0", "vita.lan"]);
	soon("the reason shows", || {
		let status = Client::status_at(&dir.0.join("vitad-sim/vitad.sock")).unwrap().unwrap();
		status.consoles[1]
			.problem
			.as_ref()
			.is_some_and(|p| p.contains("vita.lan"))
	});
}

#[cfg(target_os = "linux")]
#[test]
fn mounts_consoles_and_cleans_up() {
	use common::{REPLACE, p};
	use vita_link::Vita;

	if !Path::new("/dev/fuse").exists() || Command::new("fusermount3").arg("-V").output().is_err() {
		eprintln!("skipped: no FUSE on this system");
		return;
	}
	let dir = Dir::new();
	let base = dir.0.join("drives");
	let args = ["--mount-dir", base.to_str().unwrap()];
	let drive = base.join("PS Vita");
	let mounted = || {
		let text = fs::read_to_string("/proc/self/mountinfo").unwrap();
		text.contains(&format!("{}/PS\\040Vita ", base.display()))
	};

	let vitad = Running::start(&dir, &args);
	soon("it is mounted", || fs::read_dir(&drive).is_ok_and(|d| d.count() == 2));
	fs::write(drive.join("ux0/data/note"), b"from the drive").unwrap();
	let socket = dir.0.join("vitad-sim/vitad.sock");
	let mut client = Client::open(&socket, None).unwrap().unwrap();
	let mut got = Vec::new();
	client.read(&p("ux0:data/note"), 0, 99, &mut got).unwrap();
	assert_eq!(got, b"from the drive");
	client
		.write(&p("ux0:data/other"), 5, &mut &b"hello"[..], REPLACE, &mut |_| {})
		.unwrap();
	soon("the drive shows it", || {
		fs::read(drive.join("ux0/data/other")).is_ok_and(|d| d == b"hello")
	});
	let status = Client::status_at(&socket).unwrap().unwrap();
	assert_eq!(status.consoles[0].mount.as_deref(), Some(drive.as_path()));
	assert_eq!(status.failed_uploads, []);

	// The next daemon unmounts what a killed one left behind.
	vitad.end(Signal::SIGKILL);
	assert!(mounted());
	assert!(fs::read_dir(&drive).is_err(), "a dead mount");
	let vitad = Running::start(&dir, &args);
	soon("it is mounted again", || {
		fs::read_dir(&drive).is_ok_and(|d| d.count() == 2)
	});
	// Also with a file open.
	let open = fs::File::open(drive.join("ur0/tai/config.txt")).unwrap();
	assert!(vitad.end(Signal::SIGTERM).success());
	assert!(!mounted());
	drop(open);
	assert!(!base.exists() || fs::read_dir(&base).unwrap().count() == 0);
}

/// The daemon here stands for the one that has the user's console: that is `/dev/ttyTEST0`, and the simulated one is
/// `/dev/ttySIM0`.
#[test]
fn a_simulation_never_goes_to_the_daemon_of_the_user() {
	let rig = common::Rig::new(Duration::ZERO);
	let out = String::from_utf8(connect(&rig.dir).stdout).unwrap();
	assert!(out.contains("daemon false, /dev/ttySIM0"), "{out}");
}

/// Without `--mount-dir` it would mount in the usual place, and first unmount what is there.
#[test]
fn a_simulation_leaves_the_usual_drive_alone() {
	let dir = Dir::new();
	let _vitad = Running::start(&dir, &[]);
	let status = Client::status_at(&dir.0.join("vitad-sim/vitad.sock")).unwrap().unwrap();
	assert_eq!(status.consoles[0].mount, None);
	assert!(!dir.0.join("vita").exists() && !dir.0.join("home/vita").exists());
}

/// The runtime folder goes at the end of the login session. A daemon that a service manager started lives on, and would
/// keep the console from the next one.
#[test]
fn ends_when_its_folder_is_gone() {
	let dir = Dir::new();
	let mut vitad = Running::start(&dir, &["--no-mount"]);
	fs::remove_dir_all(dir.0.join("vitad-sim")).unwrap();
	let mut status = None;
	soon("it ends", || {
		status = vitad.0.try_wait().unwrap();
		status.is_some()
	});
	assert_eq!(status.unwrap().code(), Some(1));
	Running::start(&dir, &["--no-mount"]);
}

#[test]
fn its_log_cannot_steer_a_terminal() {
	let dir = Dir::new();
	let run = dir.0.join("a\x1b[2Jb");
	fs::create_dir(&run).unwrap();
	// Others may change it, so the daemon names it in an error and ends.
	fs::set_permissions(&run, fs::Permissions::from_mode(0o777)).unwrap();
	let mut vitad = command(Path::new(BIN), &dir);
	let out = vitad.env("XDG_RUNTIME_DIR", &run).arg("--no-mount").output().unwrap();
	let log = String::from_utf8(out.stderr).unwrap();
	assert!(log.contains("a?[2Jb") && !log.contains('\x1b'), "{log:?}");
}

/// Run by the next test, in a process of its own.
#[test]
#[ignore = "a part of another test"]
fn child_prints_its_folders() {
	let runtime = vita_link::usb::runtime_folder();
	println!("{runtime:?} {:?}", vitad::daemon::folder());
}

/// `vita` and `vitad` must agree where the mark of an upload is, however each of them was started.
#[cfg(target_os = "linux")]
#[test]
fn finds_the_runtime_folder_without_its_variable() {
	let dir = Dir::new();
	let run = |value: Option<&Path>| {
		let mut c = command(&std::env::current_exe().unwrap(), &dir);
		c.env_remove("VITAD_SIM").env_remove("XDG_RUNTIME_DIR");
		if let Some(value) = value {
			c.env("XDG_RUNTIME_DIR", value);
		}
		c.args(["--exact", "child_prints_its_folders", "--ignored", "--nocapture"]);
		String::from_utf8(c.output().unwrap().stdout).unwrap()
	};
	let expected = |base: Option<&Path>| format!("{base:?} {:?}", base.map(|b| b.join("vitad")));
	assert!(run(Some(&dir.0)).contains(&expected(Some(&dir.0))));
	let session = format!("/run/user/{}", nix::unistd::getuid());
	let session = Some(Path::new(&session)).filter(|s| s.is_dir());
	for value in [None, Some(Path::new("relative"))] {
		let out = run(value);
		assert!(out.contains(&expected(session)), "{value:?}: {out}");
	}
}

/// runit gives a service only the system's folders, and `./install` puts `vitad` into `~/.local/bin`.
#[cfg(target_os = "linux")]
#[test]
fn the_runit_service_finds_an_installed_vitad() {
	let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packaging/runit/vitad/run");
	let dir = Dir::new();
	let bin = dir.0.join(".local/bin");
	fs::create_dir_all(&bin).unwrap();
	fs::write(bin.join("vitad"), "#!/bin/sh\necho started\n").unwrap();
	fs::set_permissions(bin.join("vitad"), fs::Permissions::from_mode(0o755)).unwrap();
	let service = || {
		let mut c = Command::new("sh");
		c.arg(&script).env_clear().env("PATH", "/usr/bin:/usr/sbin:/bin");
		c
	};
	let text = |out: Output| (out.status.code(), String::from_utf8(out.stdout).unwrap());
	let (code, out) = text(service().output().unwrap());
	assert!(code == Some(1) && out.contains("HOME is not set"), "{out}");
	if !Path::new(&format!("/run/user/{}", nix::unistd::getuid())).is_dir() {
		eprintln!("skipped: no login session on this system");
		return;
	}
	assert_eq!(
		text(service().env("HOME", &dir.0).output().unwrap()),
		(Some(0), "started\n".into())
	);
}
