//! Installing a package on a console.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::io::{Read, Seek};

use vita_link::{Command, Error as LinkError, Progress, TitleId, Verify, Vita, VitaPath, WriteOptions, ops};

use crate::{Error, Level, Result, Vpk};

/// Where packages are extracted on the console before it takes them.
const STAGE: &str = "ux0:data/vita-install";

/// Install a package and return the application's title ID.
///
/// **An installed application of the same ID is replaced.** Show [`Vpk::findings`] to the user and ask before a call:
/// unsafe homebrew is installed like any other. Only a package with a [`Level::Danger`] finding needs
/// `allow_dangerous`, and that must be the user's own decision. End a running copy of the application first.
///
/// The files are extracted one by one to `ux0:data/vita-install/ID` on the console, which then installs that folder.
/// `progress` gets the current file and the bytes of the whole package. After a failure the folder is deleted, and a
/// cancel check ([`Vita::set_cancel`]) is removed for that. The folder stays when the connection is gone, or when the
/// console was told to install it and did not answer. The next installation of this application then deletes it.
pub fn install<R: Read + Seek>(
	vita: &mut dyn Vita,
	vpk: &Vpk<R>,
	allow_dangerous: bool,
	progress: &mut dyn FnMut(&str, Progress),
) -> Result<TitleId> {
	let texts = |level| {
		let found = vpk.findings().iter().filter(|f| f.level == level);
		found.map(|f| f.text.as_str()).collect::<Vec<_>>().join("; ")
	};
	let (errors, dangers) = (texts(Level::Error), texts(Level::Danger));
	let id = vpk.sfo().and_then(|sfo| sfo.title_id());
	let Some(id) = id.filter(|_| errors.is_empty()) else {
		return Err(Error::NotInstallable(errors));
	};
	if !dangers.is_empty() && !allow_dangerous {
		return Err(Error::Dangerous(dangers));
	}
	let id: TitleId = id.parse()?;
	let stage = VitaPath::parse(&format!("{STAGE}/{id}"))?;

	let extracted = extract(vita, vpk, &stage, progress).and_then(|()| check(vita, vpk, &stage));
	let sent = extracted.is_ok();
	let done = extracted.and_then(|()| promote(vita, &id, &stage));
	let unanswered = matches!(
		&done,
		Err(Error::Vita(
			LinkError::Timeout(_) | LinkError::Disconnected(_) | LinkError::Cancelled
		))
	);
	// Without an answer the console may be reading the folder at this moment.
	if !(sent && unanswered) {
		if done.is_err() {
			vita.set_cancel(None);
		}
		clear(vita, &stage);
	}
	done.map(|()| id)
}

/// Delete the extracted files. A failure here changes nothing for the caller: the next installation tries again.
fn clear(vita: &mut dyn Vita, stage: &VitaPath) {
	let _ = ops::remove_tree(vita, stage, &mut |_, _| {});
	if let Some(parent) = stage.parent() {
		let _ = vita.remove(&parent);
	}
}

fn extract<R: Read + Seek>(
	vita: &mut dyn Vita,
	vpk: &Vpk<R>,
	stage: &VitaPath,
	progress: &mut dyn FnMut(&str, Progress),
) -> Result<()> {
	// What an earlier installation left would become part of this application.
	match ops::remove_tree(vita, stage, &mut |_, _| {}) {
		Ok(_) | Err(LinkError::NotFound(_)) => {}
		Err(e) => return Err(e.into()),
	}
	let mut folders = BTreeMap::new();
	let mut files = Vec::new();
	for entry in vpk.entries() {
		let path = VitaPath::parse(&format!("{stage}/{}", entry.path()))?;
		let mut folder = if entry.is_dir() {
			Some(path.clone())
		} else {
			path.parent()
		};
		while let Some(path) = folder.filter(|f| f != stage) {
			folder = path.parent();
			folders.insert(path.as_str().to_lowercase(), path);
		}
		if !entry.is_dir() {
			files.push((entry, path));
		}
	}
	ops::make_dirs(vita, stage)?;
	// A folder sorts before what is in it.
	for folder in folders.values() {
		vita.mkdir(folder)?;
	}
	// The longest path first: if the connection cannot carry it, that shows before the rest is sent.
	files.sort_by_key(|(_, path)| Reverse(path.as_str().len()));
	let total = vpk.size();
	let mut before = 0;
	for (entry, path) in files {
		let options = WriteOptions {
			overwrite: false,
			// USB and TCP check what they carry, and reading everything back would double the time.
			verify: Verify::Size,
		};
		let mut source = vpk.read(entry)?;
		let mut report = |p: Progress| {
			let done = before + p.done;
			progress(entry.path(), Progress { done, total });
		};
		vita.write(&path, entry.size(), &mut source, options, &mut report)
			.map_err(|e| match e {
				LinkError::Io(e) => Error::Invalid(format!("{} in the package: {e}", entry.path())),
				e => e.into(),
			})?;
		before += entry.size();
	}
	Ok(())
}

/// Another program that installs the same application uses the same folder, and deletes what it finds there.
fn check<R: Read + Seek>(vita: &mut dyn Vita, vpk: &Vpk<R>, stage: &VitaPath) -> Result<()> {
	let mut files: BTreeMap<_, _> = vpk
		.entries()
		.iter()
		.filter(|e| !e.is_dir())
		.map(|e| (format!("{stage}/{}", e.path()).to_lowercase(), e.size()))
		.collect();
	let there = ops::walk(vita, stage)?;
	let same = there
		.entries
		.iter()
		.filter(|(_, e)| !e.is_dir)
		.all(|(path, e)| files.remove(&path.as_str().to_lowercase()) == Some(e.size));
	if same && files.is_empty() && there.skipped.is_empty() {
		return Ok(());
	}
	Err(LinkError::Refused(format!(
		"{stage} does not hold what was sent, so another program probably installs the same application. Nothing was \
		 installed; use one program, and try again"
	))
	.into())
}

fn promote(vita: &mut dyn Vita, id: &TitleId, stage: &VitaPath) -> Result<()> {
	vita.run(&[Command::Promote(stage.clone())]).map_err(|e| match e {
		LinkError::Timeout(_) => LinkError::Timeout(format!(
			"it may still be installing {id}; look at its home screen, and wait before the next try"
		)),
		e => e,
	})?;
	match vita.stat(&VitaPath::parse(&format!("ux0:app/{id}/eboot.bin"))?) {
		Ok(_) => Ok(()),
		Err(LinkError::NotFound(path)) => {
			Err(LinkError::Refused(format!("it reported {id} as installed, but {path} does not exist")).into())
		}
		Err(e @ (LinkError::Timeout(_) | LinkError::Disconnected(_) | LinkError::Cancelled)) => Err(e.into()),
		// The application is probably there, so this must not read as a refusal.
		Err(e) => Err(LinkError::Timeout(format!(
			"it reported {id} as installed, but the check of that failed ({e}); look at its home screen"
		))
		.into()),
	}
}
