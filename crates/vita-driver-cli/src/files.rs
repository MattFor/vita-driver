//! Files: ls, cat, get, put, rm, mkdir, mv.

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use vita_link::ops::{self, DownloadOptions};
use vita_link::path::{check_change, private, protected};
use vita_link::{Access, Entry, Error as Link, Vita, VitaPath, WriteOptions};

use crate::error::{CliError, Result, code};
use crate::explain::{self, is_config};
use crate::output::{self, clean};
use crate::{Ctx, stoppable};

const FORCE: &str = "--force replaces it";
const SYSTEM: &str = "--system changes system files, after a question";

/// A path on the console, or `None` for one on this computer. The name of every partition ends in 0, also of those that
/// are out of reach, so that the error for them is the right one. A drive of Windows is a single letter.
pub fn remote(path: &str) -> Option<vita_link::Result<VitaPath>> {
	let (partition, _) = path.strip_prefix('/').unwrap_or(path).split_once(':')?;
	let known = (3..=5).contains(&partition.len())
		&& partition.ends_with('0')
		&& partition.bytes().all(|b| b.is_ascii_alphanumeric());
	known.then(|| VitaPath::parse(path))
}

pub fn ls(ctx: &Ctx, path: Option<&VitaPath>, long: bool, recursive: bool) -> Result<()> {
	let mut vita = ctx.connect()?;
	let mut skipped = Vec::new();
	// The path if it can be used, the name to show, and the rest.
	let mut rows: Vec<(Option<VitaPath>, String, Entry)> = match path {
		None => {
			let root = |name: String| Entry {
				name,
				is_dir: true,
				size: 0,
				modified: None,
			};
			let partitions = vita.info()?.partitions.into_iter().map(|p| format!("{p}:"));
			partitions
				.map(|p| (p.parse().ok(), p.clone(), root(p.trim_end_matches(':').into())))
				.collect()
		}
		Some(path) if recursive => {
			let tree = ops::walk(vita.as_mut(), path)?;
			skipped = tree.skipped;
			let below = usize::from(tree.entries[0].1.is_dir);
			let entries = tree.entries.into_iter().skip(below);
			entries.map(|(p, e)| (Some(p.clone()), p.to_string(), e)).collect()
		}
		Some(path) => {
			let entry = vita.stat(path)?;
			if entry.is_dir {
				let entries = vita.list(path)?.into_iter();
				entries.map(|e| (path.join(&e.name).ok(), e.name.clone(), e)).collect()
			} else {
				vec![(Some(path.clone()), entry.name.clone(), entry)]
			}
		}
	};
	rows.sort_by_cached_key(|(_, name, _)| name.to_lowercase());
	if ctx.out.json {
		let row = |(path, _, e): &(Option<VitaPath>, String, Entry)| json!({ "path": path, "name": e.name, "is_dir": e.is_dir, "size": e.size, "modified": e.modified });
		return ctx.out.json(&rows.iter().map(row).collect::<Value>());
	}
	let mut text = String::new();
	for (_, name, e) in &rows {
		if long {
			let size = if e.is_dir { "-".into() } else { e.size.to_string() };
			let date = e.modified.map_or("-".into(), output::date);
			text += &format!("{size:>12}  {date:<16}  ");
		}
		let end = if e.is_dir && !name.ends_with(':') { "/" } else { "" };
		text += &format!("{}{end}\n", clean(name));
	}
	ctx.out.text(&text)?;
	for name in skipped {
		ctx.out.note(&format!("Only the console can use this name: {name}"));
	}
	Ok(())
}

pub fn cat(ctx: &Ctx, paths: &[VitaPath]) -> Result<()> {
	if let Some(path) = paths.iter().find(|p| private(p)) {
		return Err(secret(path));
	}
	let mut vita = ctx.connect()?;
	let mut to = output::contents();
	for path in paths {
		let entry = vita.stat(path)?;
		if entry.is_dir {
			return Err(Link::IsDirectory(path.to_string()).into());
		}
		vita.read(path, 0, entry.size, &mut to)?;
	}
	Ok(to.flush()?)
}

fn secret(path: &VitaPath) -> CliError {
	CliError::from(Link::NotAllowed(format!("{path} holds account or licence data")))
		.hint("vita get --private copies it; do not give the copy to anyone")
}

pub fn get(ctx: &Ctx, mut paths: Vec<String>, force: bool, all: bool) -> Result<()> {
	let named = paths.len() > 1 && paths.last().is_some_and(|p| remote(p).is_none());
	let local = named.then(|| paths.pop()).flatten().unwrap_or_else(|| ".".into());
	let from = paths
		.iter()
		.map(|p| VitaPath::parse(p))
		.collect::<Result<Vec<_>, _>>()?;
	if let Some(path) = from.iter().find(|p| !all && private(p)) {
		return Err(secret(path));
	}
	let into = Path::new(&local).is_dir();
	if !into && (from.len() > 1 || local.ends_with(['/', std::path::MAIN_SEPARATOR])) {
		return Err(CliError::new(
			code::NOT_FOUND,
			"not_found",
			format!("{local} is not a folder"),
		));
	}
	let local = PathBuf::from(local);
	let target = |p: &VitaPath| {
		if into {
			local.join(ops::local_name(p.name()))
		} else {
			local.clone()
		}
	};
	let plan: Vec<_> = from.iter().map(|p| (p, target(p))).collect();
	different(plan.iter().map(|(_, to)| to.display().to_string()))?;

	let mut vita = ctx.connect()?;
	stoppable(vita.as_mut())?;
	let options = DownloadOptions {
		overwrite: force,
		private: all,
	};
	let mut skipped = Vec::new();
	for (from, to) in &plan {
		let mut bar = ctx.out.bar(output::size);
		let left = ops::download_tree(vita.as_mut(), from, to, options, &mut |_, p| bar.update(p));
		drop(bar);
		skipped.extend(left.map_err(|e| CliError::from(e).hint_for("already_exists", FORCE))?);
		ctx.out.note(&format!("{from} -> {}", to.display()));
	}
	for path in &skipped {
		let why = match VitaPath::parse(path) {
			Ok(p) if private(&p) => "account and licence files need --private",
			_ => "no program on a computer can use this name",
		};
		ctx.out.note(&format!("Skipped {path}: {why}"));
	}
	if ctx.out.json {
		let copied = plan
			.iter()
			.map(|(from, to)| json!({ "from": from, "to": to.to_string_lossy() }));
		return ctx
			.out
			.json(&json!({ "copied": copied.collect::<Value>(), "skipped": skipped }));
	}
	Ok(())
}

/// Two sources must not become one file. Case does not count: it is one name on the console.
fn different(targets: impl Iterator<Item = String>) -> Result<()> {
	let mut seen = HashSet::new();
	for target in targets {
		if !seen.insert(target.to_lowercase()) {
			return Err(CliError::usage(format!("two of them would become {target}")));
		}
	}
	Ok(())
}

/// Read a target on the console, and tell whether it is a folder to put things into.
fn folder(vita: &mut dyn Vita, text: &str) -> Result<(VitaPath, bool)> {
	let path = VitaPath::parse(text)?;
	match vita.stat(&path) {
		Ok(entry) => Ok((path, entry.is_dir)),
		Err(Link::NotFound(_)) if !text.ends_with('/') => Ok((path, false)),
		Err(e) => Err(CliError::from(e).hint_for("not_found", &format!("create it first: vita mkdir {path}"))),
	}
}

/// With `--system`, ask before system files change and then allow it. Ordinary paths pass without a question.
pub(crate) fn allow(ctx: &Ctx, vita: &mut dyn Vita, system: bool, paths: &[&VitaPath], undo: &str) -> Result<()> {
	let paths: Vec<_> = paths.iter().filter(|p| system && protected(p)).collect();
	if paths.is_empty() {
		return Ok(());
	}
	let mut question = String::new();
	for path in &paths {
		question += &match check_change(path, Access::Normal) {
			Err(Link::NotAllowed(why)) if check_change(path, Access::System).is_ok() => format!("{why}.\n"),
			// Something goes into it.
			_ => format!("This changes system files in {path}.\n"),
		};
	}
	question += undo;
	if paths.iter().any(|p| p.rest().to_lowercase().starts_with("tai")) {
		question += "\nIf the console does not start afterwards: hold L while it starts, and no plugin is loaded.";
	}
	ctx.out.ask(&(question + "\nGo on?"))?;
	vita.set_access(Access::System);
	Ok(())
}

/// Check a path before anything is asked or changed.
pub(crate) fn permitted(path: &VitaPath, system: bool) -> Result<()> {
	let access = if system { Access::System } else { Access::Normal };
	check_change(path, access).map_err(|e| {
		let e = CliError::from(e);
		let lifted = check_change(path, Access::System).is_ok();
		if lifted { system_hint(e, system) } else { e }
	})
}

/// The next step after a refusal without `--system`.
fn system_hint(e: impl Into<CliError>, system: bool) -> CliError {
	let e = e.into();
	if system { e } else { e.hint_for("not_allowed", SYSTEM) }
}

pub fn put(ctx: &Ctx, local: &[PathBuf], to: &str, force: bool, system: bool) -> Result<()> {
	if let Some(path) = local.iter().find(|p| p.to_str().is_some_and(|p| remote(p).is_some())) {
		return Err(CliError::usage(format!("{} is on the console", path.display()))
			.hint("vita mv moves within the console; to copy, use vita get first"));
	}
	for path in local {
		fs::metadata(path).map_err(CliError::local(path))?;
	}
	VitaPath::parse(to)?;
	let mut vita = ctx.connect()?;
	let (to, into) = folder(vita.as_mut(), to)?;
	if !into && local.len() > 1 {
		return Err(Link::NotDirectory(to.to_string()).into());
	}
	let mut plan = Vec::new();
	for path in local {
		let target = if into { to.join(&name(path)?)? } else { to.clone() };
		plan.push((path, target));
	}
	different(plan.iter().map(|(_, to)| to.to_string()))?;

	if system {
		for (file, target) in plan.iter().flat_map(|(from, to)| configs(from, to)) {
			let config = fs::read(&file).map_err(CliError::local(&file))?;
			check(ctx, vita.as_mut(), &target, &config, force)?;
		}
	}
	let targets: Vec<_> = plan.iter().map(|(_, to)| to).collect();
	let undo = "To undo: a replaced file stays beside the new one as NAME.vita-old. Rename it back in VitaShell, or with \
	            vita mv --system --force.";
	allow(ctx, vita.as_mut(), system, &targets, undo)?;
	stoppable(vita.as_mut())?;
	let mut skipped = Vec::new();
	for (from, to) in &plan {
		let options = WriteOptions {
			// The answer to the question was about replacing them.
			overwrite: force || system && protected(to),
			..WriteOptions::default()
		};
		let mut bar = ctx.out.bar(output::size);
		let left = ops::upload_tree(vita.as_mut(), from, to, options, &mut |_, p| bar.update(p));
		drop(bar);
		let left = left.map_err(|e| {
			let missing = matches!(&e, Link::NotFound(_));
			let e = system_hint(e, system).hint_for("already_exists", FORCE);
			match to.parent().filter(|_| missing) {
				Some(parent) => e.hint(format!("create the folder first: vita mkdir {parent}")),
				None => e,
			}
		})?;
		skipped.extend(left);
		ctx.out.note(&format!("{} -> {to}", from.display()));
	}
	for path in &skipped {
		let why = "it is a link or a special file";
		ctx.out.note(&format!("Skipped {}: {why}", path.display()));
	}
	if ctx.out.json {
		let copied = plan
			.iter()
			.map(|(from, to)| json!({ "from": from.to_string_lossy(), "to": to }));
		let skipped: Value = skipped.iter().map(|p| p.to_string_lossy()).collect();
		return ctx
			.out
			.json(&json!({ "copied": copied.collect::<Value>(), "skipped": skipped }));
	}
	Ok(())
}

/// The name of a local path, also of `.` and `..`.
fn name(path: &Path) -> Result<String> {
	let whole = match path.file_name() {
		Some(_) => path.to_owned(),
		None => path.canonicalize().map_err(CliError::local(path))?,
	};
	let name = whole.file_name().and_then(|n| n.to_str()).map(str::to_owned);
	name.ok_or_else(|| CliError::usage(format!("{} has no name for the console; write one", path.display())))
}

/// The files of an upload that become a configuration of taiHEN: the upload itself, or one in a folder `tai`.
fn configs(from: &Path, to: &VitaPath) -> Vec<(PathBuf, VitaPath)> {
	let mut files = vec![(from.to_owned(), to.clone())];
	if to.rest().eq_ignore_ascii_case("tai") {
		let children = fs::read_dir(from).into_iter().flatten().flatten();
		files.extend(children.filter_map(|c| Some((c.path(), to.join(c.file_name().to_str()?).ok()?))));
	}
	files.retain(|(_, to)| is_config(to));
	files
}

/// Refuse a configuration with errors, because it can cost the user every plugin, and the connection too.
fn check(ctx: &Ctx, vita: &mut dyn Vita, target: &VitaPath, config: &[u8], force: bool) -> Result<()> {
	let found = vita_formats::tai::check_on(vita, target, config)?;
	if explain::broken(&found) && !force {
		let list: Vec<_> = found.iter().map(ToString::to_string).collect();
		return Err(CliError::new(
			code::FAILURE,
			"bad_config",
			format!(
				"{target} was not changed, because the new one has errors: {}",
				list.join("; ")
			),
		)
		.hint("correct the file; --force uses it as it is"));
	}
	for finding in &found {
		ctx.out.note(&format!("{target}: {finding}"));
	}
	Ok(())
}

pub fn rm(ctx: &Ctx, paths: &[VitaPath], recursive: bool, system: bool) -> Result<()> {
	let mut vita = ctx.connect()?;
	let (mut folders, mut count, mut bytes) = (Vec::new(), 0, 0);
	for path in paths {
		let is_dir = vita.stat(path)?.is_dir;
		permitted(path, system)?;
		if !is_dir {
			continue;
		}
		if recursive {
			let tree = ops::walk(vita.as_mut(), path)?;
			count += (tree.entries.len() + tree.skipped.len()) as u64;
			bytes += tree.entries.iter().map(|(_, e)| e.size).sum::<u64>();
			folders.push(path);
		} else if !(system && protected(path)) {
			return Err(CliError::from(Link::IsDirectory(path.to_string())).hint("-r deletes a folder"));
		}
	}
	if !folders.is_empty() {
		let names: Vec<_> = folders.iter().map(|p| p.as_str()).collect();
		ctx.out.ask(&format!(
			"Delete {}: {}, {}? There is no undo.",
			names.join(", "),
			output::entries(count),
			output::size(bytes)
		))?;
	}
	let undo = "There is no undo; vita get saves a copy first.";
	allow(ctx, vita.as_mut(), system, &paths.iter().collect::<Vec<_>>(), undo)?;
	stoppable(vita.as_mut())?;
	for path in paths {
		if folders.contains(&path) {
			let mut bar = ctx.out.bar(output::entries);
			ops::remove_tree(vita.as_mut(), path, &mut |_, p| bar.update(p))?;
		} else {
			vita.remove(path)?;
		}
		ctx.out.note(&format!("Deleted {path}"));
	}
	Ok(())
}

pub fn mkdir(ctx: &Ctx, paths: &[VitaPath], system: bool) -> Result<()> {
	let mut vita = ctx.connect()?;
	let undo = "To undo: vita rm --system deletes it again.";
	allow(ctx, vita.as_mut(), system, &paths.iter().collect::<Vec<_>>(), undo)?;
	for path in paths {
		ops::make_dirs(vita.as_mut(), path).map_err(|e| system_hint(e, system))?;
	}
	Ok(())
}

pub fn mv(ctx: &Ctx, from: &VitaPath, to: &str, force: bool, system: bool) -> Result<()> {
	let mut vita = ctx.connect()?;
	let vita = vita.as_mut();
	let source = vita.stat(from)?;
	// Another case of the same name is the same file, not a folder to move it into nor a file to replace.
	let same = |to: &VitaPath| to.as_str().to_lowercase() == from.as_str().to_lowercase();
	let (mut to, into) = folder(vita, to)?;
	if into && !same(&to) {
		to = to.join(from.name())?;
	}
	if system && is_config(&to) && !source.is_dir && !same(&to) {
		let mut config = Vec::new();
		vita.read(from, 0, source.size.min(explain::MAX_CONFIG), &mut config)?;
		check(ctx, vita, &to, &config, force)?;
	}
	permitted(from, system)?;
	permitted(&to, system)?;
	let undo = format!(
		"To undo: vita mv --system {to} {from}. A file that it replaces stays as {to}.vita-old, unless that is the one \
		 that moves."
	);
	allow(ctx, vita, system, &[from, &to], &undo)?;
	if force && !source.is_dir {
		vita.replace(from, &to)?;
	} else {
		vita.rename(from, &to)
			.map_err(|e| CliError::from(e).hint_for("already_exists", FORCE))?;
	}
	ctx.out.note(&format!("{from} -> {to}"));
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn tells_paths_of_the_console_from_local_ones() {
		for path in ["ux0:data/x", "/ur0:/tai", "UX0:", "grw0:a"] {
			assert!(matches!(remote(path), Some(Ok(_))), "{path}");
		}
		for path in ["os0:kernel", "host0:x", "ux0:../x"] {
			assert!(matches!(remote(path), Some(Err(_))), "{path}");
		}
		for path in ["data/x", "./ux0:x", r"C:\x", "a:b", "http://x", "dir/ux0:x", "é0:x"] {
			assert!(remote(path).is_none(), "{path}");
		}
	}
}
