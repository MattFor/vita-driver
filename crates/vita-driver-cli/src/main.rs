//! `vita`: files, applications, input and screenshots on a PlayStation Vita. `docs/usage.md` describes it.

mod apps;
mod cli;
mod doctor;
mod error;
mod explain;
mod files;
mod output;

use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use clap::{CommandFactory, Parser};
use vita_link::Vita;

use crate::cli::{Cli, Command};
use crate::error::{CliError, Result, code};
use crate::output::Out;

/// What every command gets.
pub struct Ctx {
	/// How to talk to the user.
	pub out: Out,
	/// The console of `--target`.
	pub target: Option<String>,
}

impl Ctx {
	/// Connect to the console.
	pub fn connect(&self) -> Result<Box<dyn Vita>> {
		self.open().map_err(|e| {
			let missing = matches!(e, vita_link::Error::Disconnected(_));
			let e = CliError::from(e);
			CliError {
				code: if missing { code::NO_CONSOLE } else { e.code },
				..e
			}
		})
	}

	/// Connect, and say so when it takes long: over USB it can be half a minute after an earlier program left the
	/// console in the middle of something.
	pub fn open(&self) -> vita_link::Result<Box<dyn Vita>> {
		let (_done, wait) = mpsc::channel::<()>();
		let out = self.out;
		thread::spawn(move || {
			if wait.recv_timeout(Duration::from_secs(3)) == Err(mpsc::RecvTimeoutError::Timeout) {
				out.note("Waiting for the console; this can take half a minute.");
			}
		});
		vitad::connect(self.target.as_deref())
	}
}

/// Let Ctrl+C end a transfer cleanly, so that no half a file stays on either side. A second one ends the program.
pub fn stoppable(vita: &mut dyn Vita) -> Result<()> {
	use signal_hook::consts::SIGINT;
	let stop = Arc::new(AtomicBool::new(false));
	signal_hook::flag::register_conditional_shutdown(SIGINT, 130, Arc::clone(&stop))?;
	signal_hook::flag::register(SIGINT, Arc::clone(&stop))?;
	vita.set_cancel(Some(Arc::new(move || stop.load(Ordering::Relaxed))));
	Ok(())
}

fn main() -> ExitCode {
	let cli = Cli::parse();
	let json = cli.global.json;
	let ctx = Ctx {
		out: Out {
			json,
			yes: cli.global.yes,
		},
		target: cli.global.target,
	};
	match run(&ctx, cli.command) {
		Ok(()) => ExitCode::SUCCESS,
		Err(e) => {
			e.report(json);
			ExitCode::from(e.code)
		}
	}
}

fn run(ctx: &Ctx, command: Command) -> Result<()> {
	match command {
		Command::Status => doctor::status(ctx),
		Command::Doctor => doctor::doctor(ctx),
		Command::Find => doctor::find(ctx),
		Command::Ls { long, recursive, path } => files::ls(ctx, path.as_ref(), long, recursive),
		Command::Cat { paths } => files::cat(ctx, &paths),
		Command::Get { paths, force, private } => files::get(ctx, paths, force, private),
		Command::Put {
			local,
			to,
			force,
			system,
		} => files::put(ctx, &local, &to, force, system),
		Command::Rm {
			recursive,
			system,
			paths,
		} => files::rm(ctx, &paths, recursive, system),
		Command::Mkdir { system, paths } => files::mkdir(ctx, &paths, system),
		Command::Mv {
			from,
			to,
			force,
			system,
		} => files::mv(ctx, &from, &to, force, system),
		Command::Install { file, allow_dangerous } => apps::install(ctx, &file, allow_dangerous),
		Command::Apps => apps::apps(ctx),
		Command::Launch { id } => apps::launch(ctx, &id),
		Command::Quit { id, .. } => apps::quit(ctx, id),
		Command::Uninstall { id, system } => apps::uninstall(ctx, id, system),
		Command::Press { buttons, hold } => apps::press(ctx, &buttons, hold.ms),
		Command::Touch { x, y, hold } => apps::touch(ctx, x, y, hold.ms),
		Command::Screenshot { file, force } => apps::screenshot(ctx, file, force),
		Command::Reboot => apps::reboot(ctx),
		Command::Usb { mode } => apps::usb(ctx, mode),
		Command::Crash { file, elf } => explain::crash(ctx, file.as_deref(), elf.as_deref()),
		Command::CheckConfig { file } => explain::check_config(ctx, file.as_deref()),
		Command::Error { code } => explain::error(ctx, &code),
		Command::Completions { shell } => {
			let mut script = Vec::new();
			clap_complete::generate(shell, &mut Cli::command(), "vita", &mut script);
			ctx.out.text(&String::from_utf8_lossy(&script))
		}
		Command::Man { dir } => clap_mangen::generate_to(Cli::command(), &dir).map_err(CliError::local(&dir)),
	}
}
