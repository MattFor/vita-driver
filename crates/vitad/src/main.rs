//! The daemon. It runs in the foreground and logs to stderr; `RUST_LOG` sets how much, `info` without it.

#[cfg(not(unix))]
fn main() -> std::process::ExitCode {
	eprintln!("vitad is for Linux and macOS; on this system each program opens the console itself");
	std::process::ExitCode::FAILURE
}

#[cfg(unix)]
fn main() -> std::process::ExitCode {
	unix::main()
}

#[cfg(unix)]
mod unix {
	use std::ffi::OsString;
	use std::io::{ErrorKind, Write};
	use std::path::PathBuf;
	use std::process::ExitCode;
	use std::thread;
	use std::time::Duration;

	use log::{error, info};
	use nix::sys::signal::{SigSet, Signal, kill};
	use nix::unistd::Pid;
	use vitad::daemon::{self, Config, Daemon, Drives};

	const USAGE: &str = "\
Usage: vitad [--mount-dir DIR | --no-mount]
       vitad --version | --help

Connects to every PlayStation Vita that runs VitaCompanion, mounts it as a drive (Linux only) and shares it
with other programs. It runs in the foreground.

  --mount-dir DIR   mount consoles below DIR, not where file managers show them
  --no-mount        mount nothing

A console on Wi-Fi needs its host name or address in ~/.config/vitad/consoles, one on each line.
RUST_LOG=debug logs more. Exit status 3: another vitad runs already.";

	enum Failure {
		Usage(String),
		/// Another daemon runs; a service manager must not start this one again.
		Running(String),
		Other(String),
	}

	pub(super) fn main() -> ExitCode {
		env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
			.format(|out, line| {
				// Text of a console may hold escape sequences.
				let text = line.args().to_string().replace(char::is_control, "?");
				writeln!(out, "[{:<5} {}] {text}", line.level(), line.target())
			})
			.init();
		match run(std::env::args_os().skip(1)) {
			Ok(()) => ExitCode::SUCCESS,
			Err(Failure::Usage(text)) => {
				eprintln!("vitad: {text}\n\n{USAGE}");
				ExitCode::from(2)
			}
			Err(Failure::Running(text)) => {
				error!("{text}");
				ExitCode::from(3)
			}
			Err(Failure::Other(text)) => {
				error!("{text}");
				ExitCode::FAILURE
			}
		}
	}

	fn run(mut args: impl Iterator<Item = OsString>) -> Result<(), Failure> {
		let (mut mount, mut dir) = (true, None);
		while let Some(arg) = args.next() {
			match arg.to_str() {
				Some("--version" | "-V") => {
					println!("vitad {}", env!("CARGO_PKG_VERSION"));
					return Ok(());
				}
				Some("--help" | "-h") => {
					println!("{USAGE}");
					return Ok(());
				}
				Some("--no-mount") => mount = false,
				Some("--mount-dir") => {
					let value = args.next().map(PathBuf::from).filter(|d| d.is_absolute());
					dir = Some(value.ok_or_else(|| Failure::Usage("--mount-dir needs an absolute path".into()))?);
				}
				_ => return Err(Failure::Usage(format!("unknown argument {}", arg.display()))),
			}
		}

		// Every thread inherits this, so that only `wait` below takes the signals.
		let signals: SigSet = [Signal::SIGTERM, Signal::SIGINT, Signal::SIGHUP].into_iter().collect();
		let failed = |e: nix::Error| Failure::Other(format!("cannot handle signals: {e}"));
		signals.thread_block().map_err(failed)?;

		let folder = daemon::folder().ok_or_else(|| {
			Failure::Other("no folder for the socket: XDG_RUNTIME_DIR is not set, and there is no login session".into())
		})?;
		let mut config = Config::new(folder);
		config.drives = match dir {
			_ if !mount => None,
			Some(dir) => Some(Drives::below(dir, None)),
			// The usual place belongs to the daemon that has the user's console.
			None if daemon::simulated() => None,
			None => Drives::standard(&config.folder),
		};
		config.wifi = wifi_consoles();
		info!("vitad {} starts", env!("CARGO_PKG_VERSION"));
		let bus = daemon::system().map_err(|e| Failure::Usage(e.to_string()))?;
		let daemon = Daemon::start(config, bus).map_err(|e| match e.kind() {
			ErrorKind::AddrInUse => Failure::Running(e.to_string()),
			_ => Failure::Other(e.to_string()),
		})?;
		let (reachable, still_reachable) = (daemon.reachable(), daemon.reachable());
		let watch = move || {
			while still_reachable() {
				thread::sleep(Duration::from_secs(1));
			}
			let _ = kill(Pid::this(), Signal::SIGTERM);
		};
		thread::Builder::new()
			.name("folder".into())
			.spawn(watch)
			.map_err(|e| Failure::Other(e.to_string()))?;
		let signal = signals.wait().map_err(failed)?;
		if !reachable() {
			return Err(Failure::Other(format!(
				"{} is gone, so no program could find this vitad: it stops",
				daemon.socket().display()
			)));
		}
		info!("{signal}: vitad stops");
		drop(daemon);
		Ok(())
	}

	/// The addresses in `consoles` in the configuration folder.
	fn wifi_consoles() -> Vec<String> {
		let set = |name| std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute());
		let file = set("XDG_CONFIG_HOME")
			.or_else(|| set("HOME").map(|h| h.join(".config")))
			.map(|c| c.join("vitad/consoles"));
		let text = file.and_then(|f| std::fs::read_to_string(f).ok()).unwrap_or_default();
		text.lines()
			.map(str::trim)
			.filter(|l| !l.is_empty() && !l.starts_with('#'))
			.map(str::to_owned)
			.collect()
	}
}
