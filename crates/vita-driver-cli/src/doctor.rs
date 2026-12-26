//! The state of the connection: status, doctor, find.

use std::time::Duration;

use nusb::MaybeFuture;
use serde_json::{Value, json};
use vita_formats::Level;
use vita_link::command::UsbMode;
use vita_link::usb::{Mode, Port, ports};
use vita_link::{Command, Error as Link, Info, Link as Way, Vita, VitaPath, net};
use vitad::{ConsoleStatus, Status};

use crate::error::{CliError, Result, code};
use crate::explain::{active_config, check_there};
use crate::{Ctx, output};

/// The rule of `packaging/udev/70-ps-vita.rules`; a test compares them.
const RULE: &str = r#"ACTION!="remove", SUBSYSTEM=="tty", ATTRS{idVendor}=="054c", ATTRS{idProduct}=="133[78]", TAG+="uaccess", ENV{ID_MM_DEVICE_IGNORE}="1""#;

const USB_MODE: &str = "USB mode";

pub fn status(ctx: &Ctx) -> Result<()> {
	let daemon = vitad::status()?;
	if let Some(status) = daemon
		.as_ref()
		.filter(|s| ctx.target.is_none() && !s.consoles.is_empty())
	{
		return show(ctx, daemon.as_ref(), &status.consoles);
	}
	let info = match ctx.connect().and_then(|mut v| Ok(v.info()?)) {
		Ok(info) => info,
		Err(e) => {
			show(ctx, daemon.as_ref(), &[])?;
			return Err(e);
		}
	};
	// The daemon knows a console from the first use on.
	let daemon = if daemon.is_some() { vitad::status()? } else { None };
	let mut known = daemon.iter().flat_map(|s| &s.consoles);
	let console = known.find(|c| c.address == info.address);
	let console = console.cloned().unwrap_or_else(|| ConsoleStatus {
		address: info.address.clone(),
		info: Some(info),
		problem: None,
		running: None,
		waiting: 0,
		mount: None,
	});
	show(ctx, daemon.as_ref(), &[console])
}

fn show(ctx: &Ctx, daemon: Option<&Status>, consoles: &[ConsoleStatus]) -> Result<()> {
	let uploads = daemon.map(|s| s.failed_uploads.as_slice()).unwrap_or_default();
	if ctx.out.json {
		return ctx.out.json(&json!({
			"daemon": daemon.map(|s| &s.version),
			"consoles": serde_json::to_value(consoles).unwrap_or_default(),
			"failed_uploads": serde_json::to_value(uploads).unwrap_or_default(),
		}));
	}
	let mut text = String::new();
	let mut row = |name: &str, value: &str| text += &format!("{name:<14}{}\n", output::clean(value));
	for c in consoles {
		match &c.info {
			Some(info) => {
				let way = way(info.link);
				row(
					"Console",
					&format!("VitaCompanion {} at {}, {way}", info.companion, c.address),
				);
				row("Partitions", &info.partitions.join(" "));
			}
			None => row("Console", &c.address),
		}
		if let Some(problem) = &c.problem {
			row("Problem", problem);
		}
		if let Some(running) = &c.running {
			row("Running", &format!("{running}; {} waiting", c.waiting));
		}
		if daemon.is_some() {
			let mount = c.mount.as_ref().map(|m| m.display().to_string());
			row("Drive", mount.as_deref().unwrap_or("not mounted"));
		}
	}
	if cfg!(unix) {
		match daemon {
			Some(s) => row("Daemon", &format!("vitad {}", s.version)),
			None => row("Daemon", "does not run"),
		}
	}
	for upload in uploads {
		row(
			"Not uploaded",
			&format!("{}, kept as {}", upload.path, upload.file.display()),
		);
	}
	ctx.out.text(&text)
}

fn way(link: Way) -> &'static str {
	match link {
		Way::Usb => "over USB",
		Way::Net => "over Wi-Fi",
	}
}

pub fn find(ctx: &Ctx) -> Result<()> {
	let found = net::find(Duration::from_secs(8));
	if ctx.out.json {
		let rows = found
			.iter()
			.map(|f| json!({ "address": f.address.to_string(), "companion": f.companion }));
		ctx.out.json(&rows.collect::<Value>())?;
	} else {
		let row = |f: &net::Found| {
			let address = f.address.to_string();
			format!("{address:<15}  VitaCompanion {}\n", output::clean(&f.companion))
		};
		ctx.out.text(&found.iter().map(row).collect::<String>())?;
	}
	match found.first() {
		Some(f) => {
			ctx.out.note(&format!("To use it: vita --target {} status", f.address));
			Ok(())
		}
		None => Err(
			CliError::new(code::NO_CONSOLE, "no_console", "no console answered in this network").hint(
				"The console must be awake, on the same Wi-Fi, and run VitaCompanion.\nIf its address is known, use --target.",
			),
		),
	}
}

/// How a step went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
	Ok,
	/// It works, but there is something to know.
	Note,
	Problem,
}

impl State {
	fn name(self) -> &'static str {
		match self {
			Self::Ok => "ok",
			Self::Note => "note",
			Self::Problem => "problem",
		}
	}
}

/// One link of the chain from the cable to the plugins.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Step {
	topic: &'static str,
	state: State,
	found: String,
	next: Option<String>,
}

fn step(topic: &'static str, state: State, found: impl Into<String>, next: &str) -> Step {
	Step {
		topic,
		state,
		found: found.into(),
		next: (!next.is_empty()).then(|| next.to_owned()),
	}
}

pub fn doctor(ctx: &Ctx) -> Result<()> {
	let steps = examine(ctx);
	if ctx.out.json {
		let steps = steps
			.iter()
			.map(|s| json!({ "step": s.topic, "state": s.state.name(), "found": s.found, "next": s.next }));
		ctx.out.json(&steps.collect::<Value>())?;
	} else {
		ctx.out.text(&steps.iter().map(line).collect::<String>())?;
	}
	if steps.iter().any(|s| s.state == State::Problem) {
		Err(CliError::found())
	} else {
		Ok(())
	}
}

fn line(s: &Step) -> String {
	let mut text = format!("{:<8} {:<14} {}\n", s.state.name(), s.topic, output::clean(&s.found));
	for next in s.next.iter().flat_map(|n| n.lines()) {
		text += &format!("{:24}{}\n", "", output::clean(next));
	}
	text
}

fn examine(ctx: &Ctx) -> Vec<Step> {
	let target = ctx.target.as_deref();
	let (cable, port) = match on_usb() {
		Ok((ports, others)) => (usb(&ports, &others), ports.into_iter().find_map(|p| p.path)),
		Err(e) => (step("USB", State::Note, e.to_string(), ""), None),
	};
	let daemon = vitad::status();
	let connected = ctx.open().and_then(|mut v| Ok((v.info()?, v)));

	let blocked = cable.state == State::Problem;
	let mut steps = vec![cable];
	if blocked && (target.is_some() || connected.is_ok()) {
		// The console is reached in another way.
		steps[0].state = State::Note;
	}
	if cfg!(unix) {
		steps.push(daemon_step(&daemon));
	}
	match connected {
		Ok((info, mut vita)) => {
			let (way, version) = (way(info.link), &info.companion);
			let found = format!("VitaCompanion {version} answers {way} at {}", info.address);
			steps.push(step("Connection", State::Ok, found, ""));
			steps.push(usb_mode(vita.as_mut(), &info, target));
			steps.extend(config(vita.as_mut()));
		}
		// The cable already says why, unless another console was meant.
		Err(_) if blocked && target.is_none() => {}
		Err(e) => {
			let owners = match (&port, &daemon) {
				(Some(port), Ok(None)) => owners(port),
				_ => Vec::new(),
			};
			steps.push(no_connection(&e, &owners));
		}
	}
	steps
}

/// The consoles on USB, and the names of other Sony devices. Opens none of them.
fn on_usb() -> vita_link::Result<(Vec<Port>, Vec<String>)> {
	#[cfg(feature = "sim")]
	if std::env::var_os("VITAD_SIM").is_some() {
		let port = Port {
			mode: Mode::Companion,
			path: Some("/dev/ttySIM0".into()),
		};
		return Ok((vec![port], Vec::new()));
	}
	let ports = ports()?;
	let devices = nusb::list_devices().wait().into_iter().flatten();
	let others = devices
		.filter(|d| d.vendor_id() == 0x054C && ![0x1337, 0x1338, 0x04E4].contains(&d.product_id()))
		.map(|d| format!("054c:{:04x} {}", d.product_id(), d.product_string().unwrap_or_default()))
		.collect();
	Ok((ports, others))
}

fn usb(ports: &[Port], others: &[String]) -> Step {
	const MODE_ON: &str = "\
VitaCompanion's USB mode is off at first. Turn it on in one of these ways, restart the console and wait 15 s:
- Over Wi-Fi: vita find, then vita --target ADDRESS usb auto
- In VitaShell: create an empty file ur0:tai/vitacompanion_usb.txt
VitaCompanion must be version 1.13 or newer.";
	const CABLE: &str = "\
Wake the console, and connect it to a port of the computer itself, not to a hub.
If it charges and still does not show here, use another cable: some have no data wires.";
	let problem = |found: &str, next: &str| step("USB", State::Problem, found, next);
	if let Some(port) = ports.iter().find_map(|p| p.path.as_ref()) {
		return step("USB", State::Ok, format!("a console with a serial port, {port}"), "");
	}
	match ports.first().map(|p| p.mode) {
		Some(Mode::ContentManager) => problem("a console in its normal USB mode, without a serial port", MODE_ON),
		Some(Mode::VitastreamOnly) => problem(
			"a console whose vitastream has no serial port, so only its picture can be used",
			"Update vitastream to 2.4 or newer, or set serial=on in ur0:tai/vitastream.cfg. Then restart the console.",
		),
		Some(Mode::Companion | Mode::Vitastream) => problem(
			"a console in the right mode, but this computer has made no serial port for it",
			if cfg!(target_os = "linux") {
				"Wait a few seconds and try again. If nothing changes: sudo modprobe cdc_acm"
			} else {
				"Wait a few seconds and try again. If nothing changes, disconnect the cable and connect it again."
			},
		),
		None if others.is_empty() => problem("no Sony device", &format!("{CABLE}\n{MODE_ON}")),
		None => problem(
			&format!("no console, but another Sony device: {}", others.join(", ")),
			"If this is the console in the USB mode of VitaShell, press Cancel in VitaShell.",
		),
	}
}

fn daemon_step(status: &vita_link::Result<Option<Status>>) -> Step {
	const TOPIC: &str = "Daemon";
	let ours = env!("CARGO_PKG_VERSION");
	let status = match status {
		Err(e) => {
			return step(
				TOPIC,
				State::Problem,
				e.to_string(),
				"Stop vitad and start it again: vitad &",
			);
		}
		Ok(None) => {
			let found = "vitad does not run, so there is no drive, and only one program at a time can use the console";
			return step(TOPIC, State::Note, found, "To start it: vitad &");
		}
		Ok(Some(status)) => status,
	};
	let mut found = format!("vitad {} runs", status.version);
	for c in &status.consoles {
		found += &match (&c.problem, &c.mount) {
			(Some(problem), _) => format!("; {}: {problem}", c.address),
			(None, Some(mount)) => format!("; {} is mounted at {}", c.address, mount.display()),
			(None, None) => format!("; {} is not mounted", c.address),
		};
	}
	let mut next = Vec::new();
	if !status.failed_uploads.is_empty() {
		found += "; some files of the drive never reached the console";
		next.push("vita status lists them, and where their copies are.".to_owned());
	}
	if status.version != ours {
		next.push(format!("This program is {ours}. Update both, then restart vitad."));
	}
	let state = if next.is_empty() { State::Ok } else { State::Note };
	step(TOPIC, state, found, &next.join("\n"))
}

fn no_connection(e: &Link, owners: &[String]) -> Step {
	let next = match e {
		Link::PermissionDenied(_) if cfg!(target_os = "linux") => format!(
			"Allow it for the user at this computer:\n\
			 echo '{RULE}' | sudo tee /etc/udev/rules.d/70-ps-vita.rules\n\
			 sudo udevadm control --reload\n\
			 sudo udevadm trigger --subsystem-match=tty --sysname-match='ttyACM*'"
		),
		Link::Busy(_) if !owners.is_empty() => format!("Close it, or wait until it is done: {}", owners.join(", ")),
		Link::Busy(_) => {
			"Wait until it is done, or close that program. It can be one of another user, such as ModemManager.".into()
		}
		Link::Timeout(_) => "Wake the console, then disconnect the cable and connect it again.\n\
		                     If that does not help, restart the console: VitaCompanion starts with it."
			.into(),
		Link::Unsupported(_) => "Install VitaCompanion 1.13 or newer.".into(),
		Link::Disconnected(_) => {
			"On Wi-Fi the console must be awake. vita find looks for it, and --target ADDRESS names it.".into()
		}
		_ => String::new(),
	};
	step("Connection", State::Problem, e.to_string(), &next)
}

/// The user's own programs that have a serial port open. Those of other users cannot be seen.
fn owners(port: &str) -> Vec<String> {
	let folders = std::fs::read_dir("/proc").into_iter().flatten().flatten();
	folders
		// Not `self`, which is one of them again.
		.filter(|p| p.file_name().to_str().is_some_and(|n| n.parse::<u32>().is_ok()))
		.filter(|p| {
			let open = std::fs::read_dir(p.path().join("fd")).into_iter().flatten().flatten();
			open.filter_map(|f| std::fs::read_link(f.path()).ok())
				.any(|f| f.as_os_str() == port)
		})
		.map(|p| {
			let name = std::fs::read_to_string(p.path().join("comm")).unwrap_or_default();
			format!("{} (process {})", name.trim(), p.file_name().display())
		})
		.collect()
}

fn usb_mode(vita: &mut dyn Vita, info: &Info, target: Option<&str>) -> Step {
	if !info.commands.iter().any(|c| c == "usb") {
		let found = "this VitaCompanion cannot use the cable";
		return step(USB_MODE, State::Note, found, "Install VitaCompanion 1.13 or newer.");
	}
	match vita.run(&[Command::Usb(UsbMode::Status)]) {
		Ok(answer) => starts(answer.trim(), target),
		Err(e) => step(USB_MODE, State::Note, e.to_string(), ""),
	}
}

/// What `usb status` says about the next start: "USB on, connected, starts manually."
fn starts(answer: &str, target: Option<&str>) -> Step {
	if answer.contains("starts at boot") {
		return step(USB_MODE, State::Ok, "starts with the console", "");
	}
	let target = target.map(|t| format!("--target {t} ")).unwrap_or_default();
	let next = format!("To let it start with the console: vita {target}usb auto");
	if answer.contains("starts manually") {
		let found = "off after the next restart of the console";
		step(USB_MODE, State::Note, found, &next)
	} else {
		step(USB_MODE, State::Note, answer, &next)
	}
}

fn config(vita: &mut dyn Vita) -> Vec<Step> {
	const TOPIC: &str = "Configuration";
	let problem = |found: String, next: &str| vec![step(TOPIC, State::Problem, found, next)];
	let path = match active_config(vita) {
		Ok(path) => path,
		Err(e) => return problem(e.to_string(), ""),
	};
	match check_there(vita, &path) {
		Ok(found) if found.is_empty() => vec![step(TOPIC, State::Ok, format!("{path}: nothing wrong"), "")],
		Ok(found) => {
			let next = format!("To correct it: vita get {path}, edit config.txt, vita put --system config.txt {path}");
			let last = found.len() - 1;
			let steps = found.iter().enumerate().map(|(n, f)| {
				let state = if f.level >= Level::Error {
					State::Problem
				} else {
					State::Note
				};
				let line = f.line.map(|n| format!(" line {n}")).unwrap_or_default();
				let next = if n == last { &next } else { "" };
				step(TOPIC, state, format!("{path}{line}: {}", f.text), next)
			});
			steps.collect()
		}
		Err(e) if e.code == code::NOT_FOUND => {
			let old = format!("{path}.vita-old");
			let kept = VitaPath::parse(&old).is_ok_and(|old| vita.stat(&old).is_ok());
			let how = if kept {
				format!("The former one is still there: vita mv --system {old} {path}")
			} else {
				"Put the file back: vita put --system config.txt ur0:tai/config.txt".into()
			};
			problem(
				"the console has no config.txt, so it loads no plugin after a restart".into(),
				&format!("Do not restart it. {how}"),
			)
		}
		Err(e) => problem(e.message, ""),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn port(mode: Mode, path: Option<&str>) -> Port {
		Port {
			mode,
			path: path.map(str::to_owned),
		}
	}

	#[test]
	fn every_state_of_the_cable_has_a_next_step() {
		let good = usb(
			&[port(Mode::ContentManager, None), port(Mode::Vitastream, Some("COM3"))],
			&[],
		);
		assert_eq!((good.state, good.next), (State::Ok, None));
		assert!(good.found.contains("COM3"));
		let pad = ["054c:0ce6 DualSense".to_owned()];
		for (ports, others, words) in [
			(vec![], &[][..], "another cable"),
			(vec![], &[], "usb auto"),
			(vec![], &pad, "VitaShell"),
			(vec![port(Mode::ContentManager, None)], &pad, "usb auto"),
			(vec![port(Mode::VitastreamOnly, None)], &[], "serial=on"),
			(vec![port(Mode::Companion, None)], &[], "try again"),
		] {
			let step = usb(&ports, others);
			assert_eq!(step.state, State::Problem);
			assert!(step.next.as_ref().is_some_and(|n| n.contains(words)), "{step:?}");
		}
	}

	#[test]
	#[cfg(target_os = "linux")]
	fn permission_needs_the_rule_of_the_package() {
		let file = concat!(env!("CARGO_MANIFEST_DIR"), "/../../packaging/udev/70-ps-vita.rules");
		let rule = std::fs::read_to_string(file).unwrap();
		assert!(rule.lines().any(|l| l == RULE), "{rule}");
		let step = no_connection(&Link::PermissionDenied("/dev/ttyACM0".into()), &[]);
		assert!(step.next.is_some_and(|n| n.contains(RULE) && !RULE.contains('\'')));
	}

	#[test]
	#[cfg(target_os = "linux")]
	fn names_the_program_that_has_the_port() {
		let path = std::env::temp_dir().join(format!("vita-owner-{}", std::process::id()));
		let file = std::fs::File::create(&path).unwrap();
		let found = owners(path.to_str().unwrap());
		drop(file);
		std::fs::remove_file(&path).unwrap();
		let process = format!("(process {})", std::process::id());
		assert!(found.len() == 1 && found[0].ends_with(&process), "{found:?}");
		let step = no_connection(&Link::Busy("another program uses it".into()), &found);
		assert!(step.next.is_some_and(|n| n.contains(&process)));
	}

	#[test]
	fn tells_whether_usb_starts_with_the_console() {
		assert_eq!(starts("USB on, connected, starts at boot.", None).state, State::Ok);
		let step = starts("USB off, not connected, starts manually.", Some("vita.lan"));
		assert_eq!(step.state, State::Note);
		assert!(step.next.unwrap().ends_with("vita --target vita.lan usb auto"));
	}

	#[test]
	fn the_daemon_step_tells_what_is_wrong() {
		let console = ConsoleStatus {
			address: "vita.lan".into(),
			info: None,
			problem: Some("it sleeps".into()),
			running: None,
			waiting: 0,
			mount: None,
		};
		let mut status = Status {
			version: env!("CARGO_PKG_VERSION").into(),
			consoles: vec![console],
			failed_uploads: Vec::new(),
		};
		let step = daemon_step(&Ok(Some(status.clone())));
		assert!(step.state == State::Ok && step.found.ends_with("vita.lan: it sleeps"));
		status.version = "9.9.9".into();
		let step = daemon_step(&Ok(Some(status)));
		assert!(step.state == State::Note && step.next.unwrap().contains("restart vitad"));
		assert_eq!(daemon_step(&Ok(None)).state, State::Note);
		assert_eq!(daemon_step(&Err(Link::Timeout("x".into()))).state, State::Problem);
	}
}
