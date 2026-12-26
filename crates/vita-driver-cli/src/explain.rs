//! What a file or a number of the console means: crash, check-config, error.

use std::fs::{self, File, OpenOptions};
use std::io::Seek;
use std::path::Path;

use serde_json::json;
use vita_formats::dump::{Dump, Symbols};
use vita_formats::{Finding, Level, error, tai};
use vita_link::{Error as Link, Vita, VitaPath};

use crate::error::{CliError, Result, code};
use crate::files::remote;
use crate::{Ctx, output, stoppable};

/// One byte more than the check takes, so that a larger file is a finding.
pub const MAX_CONFIG: u64 = (1 << 20) + 1;

/// taiHEN reads the first one that exists, and only that.
const CONFIGS: [&str; 2] = ["ux0:tai/config.txt", "ur0:tai/config.txt"];

/// Whether a path is a configuration that taiHEN reads.
pub fn is_config(path: &VitaPath) -> bool {
	CONFIGS.iter().any(|c| path.as_str().eq_ignore_ascii_case(c))
}

/// Whether the console would not work as the file says.
pub fn broken(found: &[Finding]) -> bool {
	found.iter().any(|f| f.level >= Level::Error)
}

/// The configuration that taiHEN reads on this console.
pub fn active_config(vita: &mut dyn Vita) -> vita_link::Result<VitaPath> {
	let [first, second] = CONFIGS;
	let first = VitaPath::parse(first)?;
	match vita.stat(&first) {
		Err(Link::NotFound(_)) => VitaPath::parse(second),
		found => found.map(|_| first),
	}
}

/// Read a configuration from the console and check it there.
pub fn check_there(vita: &mut dyn Vita, path: &VitaPath) -> Result<Vec<Finding>> {
	let size = vita.stat(path)?.size.min(MAX_CONFIG);
	let mut config = Vec::new();
	vita.read(path, 0, size, &mut config)?;
	Ok(tai::check_on(vita, path, &config)?)
}

pub fn check_config(ctx: &Ctx, file: Option<&str>) -> Result<()> {
	let there = file.and_then(remote).transpose()?;
	let (name, found) = match (there, file) {
		(None, Some(file)) => {
			let config = fs::read(file).map_err(CliError::local(Path::new(file)))?;
			(file.to_owned(), tai::check(&config))
		}
		(path, _) => {
			let mut vita = ctx.connect()?;
			let path = match path {
				Some(path) => path,
				None => active_config(vita.as_mut())?,
			};
			(path.to_string(), check_there(vita.as_mut(), &path)?)
		}
	};
	if ctx.out.json {
		let found = found
			.iter()
			.map(|f| json!({ "level": f.level.to_string(), "line": f.line, "text": f.text }));
		ctx.out
			.json(&json!({ "file": name, "findings": found.collect::<serde_json::Value>() }))?;
	} else {
		let mut text: String = found.iter().map(|f| format!("{name}: {f}\n")).collect();
		if text.is_empty() {
			text = format!("{name}: nothing wrong\n");
		}
		ctx.out.text(&text)?;
	}
	if broken(&found) { Err(CliError::found()) } else { Ok(()) }
}

pub fn error(ctx: &Ctx, text: &str) -> Result<()> {
	let code = error::parse(text).ok_or_else(|| {
		CliError::usage(format!("{text:?} is not an error code"))
			.hint("write it like 0x80010002, 80010002 or -2147418110")
	})?;
	let found = error::describe(code)
		.ok_or_else(|| CliError::usage(format!("0x{code:08X} is no error: every error code starts with 0x8")))?;
	if ctx.out.json {
		let hex = format!("0x{code:08X}");
		return ctx
			.out
			.json(&json!({ "code": hex, "facility": found.facility, "name": found.name, "meaning": found.meaning }));
	}
	ctx.out.text(&format!("{found}\n"))
}

pub fn crash(ctx: &Ctx, file: Option<&str>, elf: Option<&Path>) -> Result<()> {
	let symbols = match elf {
		Some(path) => Some(Symbols::parse(&fs::read(path).map_err(CliError::local(path))?)?),
		None => None,
	};
	let there = file.and_then(remote).transpose()?;
	let (name, file) = match (there, file) {
		(None, Some(file)) => (
			file.to_owned(),
			File::open(file).map_err(CliError::local(Path::new(file)))?,
		),
		(path, _) => {
			let mut vita = ctx.connect()?;
			let path = match path {
				Some(path) => path,
				None => newest_dump(vita.as_mut())?,
			};
			stoppable(vita.as_mut())?;
			(path.to_string(), fetch(ctx, vita.as_mut(), &path)?)
		}
	};
	let dump = Dump::read(file)?;
	let report = dump.report(symbols.as_ref());
	if ctx.out.json {
		return ctx.out.json(&json!({ "dump": name, "report": report }));
	}
	ctx.out.text(&format!("{name}\n{report}"))
}

/// The newest dump of the console. The time is in the name, and USB tells no other.
fn newest_dump(vita: &mut dyn Vita) -> Result<VitaPath> {
	let folder = VitaPath::parse("ux0:data")?;
	let time = |name: &str| -> Option<u64> {
		let rest = name.strip_prefix("psp2core-")?.strip_suffix(".psp2dmp")?;
		rest.split('-').next()?.parse().ok()
	};
	let dumps = vita.list(&folder)?.into_iter().filter(|e| !e.is_dir);
	let newest = dumps
		.filter_map(|e| Some((time(&e.name)?, e.name)))
		.max()
		.ok_or_else(|| CliError::new(code::NOT_FOUND, "not_found", "there is no crash dump in ux0:data"))?;
	Ok(folder.join(&newest.1)?)
}

/// Copy a dump into a temporary file. It can hold private data, so it has no name and is gone with the program.
fn fetch(ctx: &Ctx, vita: &mut dyn Vita, path: &VitaPath) -> Result<File> {
	let temporary = std::env::temp_dir().join(format!("vita-{}.psp2dmp", std::process::id()));
	let mut options = OpenOptions::new();
	options.read(true).write(true).create_new(true);
	#[cfg(unix)]
	std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
	let mut file = options.open(&temporary).map_err(CliError::local(&temporary))?;
	fs::remove_file(&temporary).map_err(CliError::local(&temporary))?;
	let size = vita.stat(path)?.size;
	let mut bar = ctx.out.bar(output::size);
	let mut done = 0;
	while done < size {
		let got = vita.read(path, done, (size - done).min(1 << 20), &mut file)?;
		if got == 0 {
			return Err(Link::Protocol(format!("{path} ended after {done} of {size} bytes")).into());
		}
		done += got;
		bar.update(vita_link::Progress { done, total: size });
	}
	file.rewind()?;
	Ok(file)
}

/// The title and version of an installed application, as far as they can be read.
pub fn description(vita: &mut dyn Vita, id: &str) -> Result<Option<vita_formats::Sfo>> {
	let mut data = Vec::new();
	let path = VitaPath::parse(&format!("ux0:app/{id}/sce_sys/param.sfo"))?;
	match vita.read(&path, 0, 1 << 16, &mut data) {
		Ok(_) => Ok(vita_formats::Sfo::parse(&data).ok()),
		Err(e @ (Link::Timeout(_) | Link::Disconnected(_) | Link::Cancelled | Link::Busy(_))) => Err(e.into()),
		Err(_) => Ok(None),
	}
}
