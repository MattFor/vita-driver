//! The real program without a daemon, on every system. Each run has a new simulated console.

#![allow(clippy::unwrap_used)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

struct Dir(PathBuf);

impl Dir {
	fn new(name: &str) -> Self {
		let dir = std::env::temp_dir().join(format!("vita-direct-{}-{name}", std::process::id()));
		fs::create_dir_all(dir.join("home")).unwrap();
		Self(dir)
	}

	/// Run `vita` here; it must end with `code`. Returns its standard output and standard error.
	#[track_caller]
	fn run(&self, args: &[&str], code: i32) -> (String, String) {
		let mut c = Command::new(env!("CARGO_BIN_EXE_vita"));
		c.args(args)
			.current_dir(&self.0)
			.stdin(Stdio::null())
			.env("VITAD_SIM", "1");
		// No way to a daemon of the user.
		for name in ["HOME", "XDG_RUNTIME_DIR", "TMPDIR"] {
			c.env(name, self.0.join("home"));
		}
		let Output { status, stdout, stderr } = c.output().unwrap();
		let (out, err) = (String::from_utf8(stdout).unwrap(), String::from_utf8(stderr).unwrap());
		assert_eq!(status.code(), Some(code), "{args:?}: {out}{err}");
		(out, err)
	}
}

impl Drop for Dir {
	fn drop(&mut self) {
		let _ = fs::remove_dir_all(&self.0);
	}
}

const CONFIG: &str = "ur0:tai/config.txt";

#[test]
fn takes_every_kind_of_local_path() {
	let dir = Dir::new("paths");
	let config = dir.run(&["cat", CONFIG], 0).0;
	let folder = dir.0.join("Größe 日本");
	fs::create_dir(&folder).unwrap();
	let whole = folder.join("ü.txt");
	for (to, file) in [
		(".", dir.0.join("config.txt")),
		("Größe 日本", folder.join("config.txt")),
		// With a drive letter and backslashes on Windows.
		(whole.to_str().unwrap(), whole.clone()),
	] {
		dir.run(&["get", CONFIG, to], 0);
		assert_eq!(fs::read_to_string(&file).unwrap(), config, "{to}");
		assert!(dir.run(&["get", CONFIG, to], 7).1.contains("--force replaces it"));
	}
	let (_, told) = dir.run(&["put", whole.to_str().unwrap(), "Größe 日本", "ux0:data"], 0);
	assert!(
		told.contains("-> ux0:data/ü.txt") && told.contains("-> ux0:data/Größe 日本"),
		"{told}"
	);
	let missing = format!("none{}", std::path::MAIN_SEPARATOR);
	assert!(dir.run(&["get", CONFIG, &missing], 6).1.contains("is not a folder"));
	assert_eq!(fs::read_dir(&folder).unwrap().count(), 2, "nothing is left over");
}

#[test]
fn answers_as_with_a_daemon() {
	let dir = Dir::new("answers");
	assert!(
		dir.run(&["status"], 0)
			.0
			.starts_with("Console       VitaCompanion 1.13")
	);
	assert_eq!(dir.run(&["ls"], 0).0, "ur0:\nux0:\n");
	dir.run(&["screenshot", "a.png"], 0);
	assert!(fs::read(dir.0.join("a.png")).unwrap().starts_with(b"\x89PNG"));
	dir.run(&["get", CONFIG], 0);
	let (_, e) = dir.run(&["--json", "put", "--force", "config.txt", CONFIG], 1);
	let e: serde_json::Value = serde_json::from_str(&e).unwrap();
	assert_eq!(e["error"]["kind"], "not_allowed");
	assert!(dir.run(&["reboot"], 2).1.contains("--yes"));
	dir.run(&["--target", "COM250", "ls"], 3);
	for shell in ["bash", "powershell", "zsh"] {
		assert!(dir.run(&["completions", shell], 0).0.contains("check-config"));
	}
	dir.run(&["man", "."], 0);
	assert!(Path::new(&dir.0.join("vita.1")).exists());
}
