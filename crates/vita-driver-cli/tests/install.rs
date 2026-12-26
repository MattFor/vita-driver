//! The `install` script of the repository, in a home folder of its own.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used)]

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

struct Home(PathBuf);

impl Drop for Home {
	fn drop(&mut self) {
		let _ = fs::remove_dir_all(&self.0);
	}
}

fn program(path: &Path, text: &str) {
	fs::create_dir_all(path.parent().unwrap()).unwrap();
	fs::write(path, text).unwrap();
	fs::set_permissions(path, Permissions::from_mode(0o755)).unwrap();
}

impl Home {
	fn new(name: &str) -> Self {
		// The characters that sed, systemd and desktop entries treat in their own ways.
		let home = Self(std::env::temp_dir().join(format!("vita-install-{name}-{} 5% a&b|c", std::process::id())));
		let _ = fs::remove_dir_all(&home.0);
		for name in ["sudo", "systemctl"] {
			let log = home.0.join("called");
			program(
				&home.0.join("stub").join(name),
				&format!("#!/bin/sh\necho {name} >>'{}'\nexit 1\n", log.display()),
			);
		}
		program(&home.0.join("build/vita"), "#!/bin/sh\necho one\n");
		// A program that waits: a shell under the daemon's name.
		fs::copy(fs::canonicalize("/bin/sh").unwrap(), home.0.join("build/vitad")).unwrap();
		home
	}

	/// Run the script; `true` if it succeeded, and what it said.
	fn install(&self, args: &[&str]) -> (bool, String) {
		let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../../install");
		let path = format!("{}:{}", self.0.join("stub").display(), std::env::var("PATH").unwrap());
		let out = Command::new(script)
			.args(args)
			.env_clear()
			.env("PATH", path)
			.env("HOME", &self.0)
			.stdin(Stdio::null())
			.output()
			.unwrap();
		let text = [out.stdout, out.stderr].concat();
		(out.status.success(), String::from_utf8(text).unwrap())
	}

	fn build(&self) -> [String; 2] {
		["--bin-dir".into(), self.0.join("build").to_str().unwrap().into()]
	}

	fn setup(&self) -> (bool, String) {
		let [option, dir] = self.build();
		self.install(&[&option, &dir])
	}

	fn sudo_ran(&self) -> bool {
		fs::read_to_string(self.0.join("called")).is_ok_and(|c| c.contains("sudo"))
	}
}

fn waiting(program: PathBuf) -> Child {
	Command::new(program)
		// Busybox picks its applet by this name.
		.arg0("sh")
		.args(["-c", "read line"])
		.stdin(Stdio::piped())
		.spawn()
		.unwrap()
}

#[test]
fn installs_and_removes_only_its_own_files() {
	let home = Home::new("all");
	let (ok, text) = home.setup();
	assert!(ok, "{text}");
	assert!(
		text.contains("udev rule") && text.contains("vita doctor") && !home.sudo_ran(),
		"{text}"
	);
	let bin = home.0.join(".local/bin");
	let entry = home.0.join(".config/autostart/vitad.desktop");
	let exec = fs::read_to_string(&entry).unwrap();
	let quoted = format!("Exec=\"{}/vitad\"\n", bin.display().to_string().replace('%', "%%"));
	assert!(
		exec.contains(&quoted) && exec.contains(&format!("TryExec={}/vitad\n", bin.display())),
		"{exec}"
	);

	// Again, with a new version.
	program(&home.0.join("build/vita"), "#!/bin/sh\necho two\n");
	assert!(home.setup().0);
	assert!(fs::read_to_string(bin.join("vita")).unwrap().contains("two"));

	let mut own = waiting(bin.join("vitad"));
	let mut other = waiting(home.0.join("build/vitad"));
	let (ok, text) = home.install(&["--uninstall"]);
	assert!(ok, "{text}");
	assert!(own.wait().unwrap().code().is_none(), "ended by a signal");
	assert!(other.try_wait().unwrap().is_none(), "a vitad from elsewhere runs on");
	other.kill().unwrap();
	other.wait().unwrap();
	for path in [
		bin.join("vita"),
		bin.join("vitad"),
		entry,
		home.0.join(".local/share/vita-driver"),
	] {
		assert!(!path.exists(), "{}", path.display());
	}
	assert!(!home.sudo_ran());
	assert!(!home.install(&["--uninstall"]).0, "nothing is left to remove");
}

#[test]
fn leaves_the_files_of_the_user_alone() {
	let home = Home::new("kept");
	let vita = home.0.join(".local/bin/vita");
	program(&vita, "mine");
	let (ok, text) = home.setup();
	assert!(!ok && text.contains("move it away first"), "{text}");
	assert!(!home.0.join(".local/bin/vitad").exists());
	assert_eq!(fs::read_to_string(&vita).unwrap(), "mine");

	fs::remove_file(&vita).unwrap();
	assert!(home.setup().0);
	fs::write(&vita, "changed").unwrap();
	assert!(!home.setup().0);
	let (ok, text) = home.install(&["--uninstall"]);
	assert!(ok && text.contains("Kept"), "{text}");
	assert_eq!(fs::read_to_string(&vita).unwrap(), "changed");
}

#[test]
fn refuses_what_it_does_not_know() {
	let home = Home::new("usage");
	assert!(!home.install(&["--nonsense"]).0);
	assert!(!home.install(&["--bin-dir"]).0);
	assert!(!home.install(&["--bin-dir", "/none"]).0);
	assert!(home.install(&["--help"]).1.contains("Usage: ./install"));
	assert!(!home.0.join(".local").exists());
}
