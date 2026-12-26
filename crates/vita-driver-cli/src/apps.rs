//! Applications, input, screenshots, restart and the USB mode.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};
use vita_formats::{Error as Formats, Level, Sfo, Vpk};
use vita_link::command::{Input, Panel, UsbMode};
use vita_link::path::protected;
use vita_link::{Command, Error as Link, TitleId, Vita, VitaPath, ops};

use crate::cli::{Chord, Usb};
use crate::error::{CliError, Result, code};
use crate::explain::description;
use crate::files::{allow, permitted};
use crate::{Ctx, output, stoppable};

/// The pause between two presses: applications look at the buttons once per picture.
const PAUSE: Duration = Duration::from_millis(80);

/// `A Game 01.02 (ABCD00001)`, as far as it is known.
fn label(sfo: Option<&Sfo>, id: &str) -> String {
	match (sfo.and_then(Sfo::title), sfo.and_then(Sfo::version)) {
		(Some(title), Some(version)) => format!("{title} {version} ({id})"),
		(Some(title), None) => format!("{title} ({id})"),
		(None, _) => id.to_owned(),
	}
}

fn installed(vita: &mut dyn Vita, id: &TitleId) -> Result<bool> {
	match vita.stat(&VitaPath::parse(&format!("ux0:app/{id}"))?) {
		Ok(_) => Ok(true),
		Err(Link::NotFound(_)) => Ok(false),
		Err(e) => Err(e.into()),
	}
}

pub fn install(ctx: &Ctx, file: &Path, allow_dangerous: bool) -> Result<()> {
	let vpk = Vpk::open(File::open(file).map_err(CliError::local(file))?)?;
	// Refused before a question that would have no use.
	let texts = |level| {
		let found = vpk.findings().iter().filter(|f| f.level == level);
		found.map(|f| f.text.as_str()).collect::<Vec<_>>().join("; ")
	};
	let (errors, dangers) = (texts(Level::Error), texts(Level::Danger));
	let Some(id) = vpk.sfo().and_then(Sfo::title_id).filter(|_| errors.is_empty()) else {
		return Err(Formats::NotInstallable(errors).into());
	};
	if !dangers.is_empty() && !allow_dangerous {
		return Err(Formats::Dangerous(dangers).into());
	}
	let id: TitleId = id.parse()?;
	let label = label(vpk.sfo(), id.as_str());
	ctx.out.note(&format!("{label}, {}", output::size(vpk.size())));
	for finding in vpk.findings() {
		ctx.out.note(&finding.to_string());
	}

	let mut vita = ctx.connect()?;
	let replaces = installed(vita.as_mut(), &id)?;
	ctx.out.ask(if replaces {
		"It replaces the installed application of this ID, which is closed first: what it has not saved is lost.\nInstall it?"
	} else {
		"Install it?"
	})?;
	if replaces {
		// An error only says that it does not run.
		let _ = vita.run(&[Command::Quit(id.clone())]);
	}
	stoppable(vita.as_mut())?;
	let mut bar = ctx.out.bar(output::size);
	let done = vita_formats::install(vita.as_mut(), &vpk, allow_dangerous, &mut |_, p| bar.update(p));
	drop(bar);
	done?;
	ctx.out.note(&format!("Installed. To start it: vita launch {id}"));
	if ctx.out.json {
		let found = vpk.findings().iter();
		let found = found.map(|f| json!({ "level": f.level.to_string(), "text": f.text }));
		return ctx
			.out
			.json(&json!({ "id": id, "replaced": replaces, "findings": found.collect::<Value>() }));
	}
	Ok(())
}

pub fn apps(ctx: &Ctx) -> Result<()> {
	let mut vita = ctx.connect()?;
	let mut rows = Vec::new();
	for entry in vita.list(&VitaPath::parse("ux0:app")?)? {
		if !entry.is_dir || VitaPath::parse(&format!("ux0:app/{}", entry.name)).is_err() {
			continue;
		}
		let sfo = description(vita.as_mut(), &entry.name)?;
		let title = sfo.as_ref().and_then(Sfo::title);
		let version = sfo.as_ref().and_then(Sfo::version).map(str::to_owned);
		rows.push((entry.name, version, title));
	}
	rows.sort();
	if ctx.out.json {
		let rows = rows
			.iter()
			.map(|(id, version, title)| json!({ "id": id, "title": title, "version": version }));
		return ctx.out.json(&rows.collect::<Value>());
	}
	let row = |(id, version, title): &(String, Option<String>, Option<String>)| {
		let (version, title) = (version.as_deref().unwrap_or("-"), title.as_deref().unwrap_or("-"));
		output::clean(&format!("{id:<9}  {version:<5}  {title}")) + "\n"
	};
	ctx.out.text(&rows.iter().map(row).collect::<String>())
}

pub fn launch(ctx: &Ctx, id: &TitleId) -> Result<()> {
	let answer = ops::launch(ctx.connect()?.as_mut(), id)?;
	ctx.out.note(answer.trim());
	Ok(())
}

pub fn quit(ctx: &Ctx, id: Option<TitleId>) -> Result<()> {
	let command = id.map_or(Command::QuitAll, Command::Quit);
	let answer = ctx.connect()?.run(&[command])?;
	ctx.out.note(answer.trim());
	Ok(())
}

pub fn uninstall(ctx: &Ctx, id: TitleId, system: bool) -> Result<()> {
	let mut vita = ctx.connect()?;
	if !installed(vita.as_mut(), &id)? {
		return Err(
			CliError::new(code::NOT_FOUND, "not_found", format!("{id} is not installed on ux0:"))
				.hint("vita apps lists what is"),
		);
	}
	let program = VitaPath::parse(&format!("ux0:app/{id}/eboot.bin"))?;
	permitted(&program, system)?;
	let sfo = description(vita.as_mut(), id.as_str())?;
	let question = format!("Remove {}? There is no undo.", label(sfo.as_ref(), id.as_str()));
	if protected(&program) {
		allow(ctx, vita.as_mut(), system, &[&program], &question)?;
	} else {
		ctx.out.ask(&question)?;
	}
	let answer = vita.run(&[Command::Uninstall(id)])?;
	ctx.out.note(answer.trim());
	Ok(())
}

pub fn press(ctx: &Ctx, buttons: &[Chord], hold: u64) -> Result<()> {
	let mut vita = ctx.connect()?;
	for (n, Chord(together)) in buttons.iter().enumerate() {
		if n > 0 {
			thread::sleep(PAUSE);
		}
		let inputs: Vec<_> = together.iter().copied().map(Input::Button).collect();
		ops::tap(vita.as_mut(), &inputs, Duration::from_millis(hold))?;
	}
	Ok(())
}

pub fn touch(ctx: &Ctx, x: u16, y: u16, hold: u64) -> Result<()> {
	// The panel counts two steps for each pixel.
	let finger = Input::Touch(Panel::Front, 0, 2 * x, 2 * y);
	Ok(ops::tap(
		ctx.connect()?.as_mut(),
		&[finger],
		Duration::from_millis(hold),
	)?)
}

pub fn screenshot(ctx: &Ctx, file: Option<PathBuf>, force: bool) -> Result<()> {
	let taken = |file: &Path| {
		let error = CliError::new(code::EXISTS, "already_exists", format!("{} exists", file.display()));
		error.hint("--force replaces it")
	};
	if let Some(file) = file.as_ref().filter(|f| !force && f.exists()) {
		return Err(taken(file));
	}
	let (path, picture) = ops::screenshot(ctx.connect()?.as_mut())?;
	let file = file.unwrap_or_else(|| path.name().into());
	if file.as_os_str() == "-" {
		let mut to = output::contents();
		to.write_all(&picture)?;
		return Ok(to.flush()?);
	}
	if file.exists() && !force {
		return Err(taken(&file));
	}
	fs::write(&file, picture).map_err(CliError::local(&file))?;
	if ctx.out.json {
		return ctx
			.out
			.json(&json!({ "file": file.to_string_lossy(), "console": path }));
	}
	ctx.out.text(&format!("{}\n", file.display()))
}

pub fn reboot(ctx: &Ctx) -> Result<()> {
	let mut vita = ctx.connect()?;
	ctx.out
		.ask("Restart the console? What an application has not saved is lost.")?;
	vita.run(&[Command::Reboot])?;
	Ok(())
}

pub fn usb(ctx: &Ctx, mode: Usb) -> Result<()> {
	let answer = ctx.connect()?.run(&[Command::Usb(UsbMode::from(mode))])?;
	if ctx.out.json {
		return ctx.out.json(&json!({ "answer": answer.trim() }));
	}
	// Without an answer the change has ended the connection.
	match answer.trim() {
		"" => Ok(()),
		answer => ctx.out.text(&format!("{answer}\n")),
	}
}
