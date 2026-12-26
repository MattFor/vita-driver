//! The safety rules, on top of any transport.

use std::io::{Read, Write};
use std::time::Duration;

use crate::command::{Command, MAX_WAIT};
use crate::error::{Error, Result};
use crate::path::{MAX_PATH, NEW_SUFFIX, OLD_SUFFIX, PARTITIONS, VitaPath, check_change, protected};
use crate::transport::Transport;
use crate::types::{Access, Cancel, Entry, Info, Link, Progress, Verify, Vita, WriteOptions};

/// A console on a [`Transport`].
pub struct Device<T> {
	transport: T,
	access: Access,
	cancel: Option<Cancel>,
}

impl<T: Transport> Device<T> {
	/// Use a connected transport.
	pub fn new(transport: T) -> Self {
		Self {
			transport,
			access: Access::Normal,
			cancel: None,
		}
	}

	/// The transport, for what only it can do.
	pub fn transport(&mut self) -> &mut T {
		&mut self.transport
	}

	fn find(&mut self, path: &str) -> Result<Option<Entry>> {
		match self.transport.stat(path) {
			Ok(e) => Ok(Some(e)),
			Err(Error::NotFound(_)) => Ok(None),
			Err(e) => Err(e),
		}
	}

	/// Run steps that must not stop half-way. A cancel that came before stays true, so it would stop the clean-up too.
	fn uncancelled<R>(&mut self, steps: impl FnOnce(&mut Self) -> R) -> R {
		self.transport.set_cancel(None);
		let result = steps(self);
		self.transport.set_cancel(self.cancel.clone());
		result
	}

	/// Both names of a rename share one USB request, and a swap must not find that out half-way.
	fn fits(&self, from: &str, to: &str) -> Result<()> {
		if self.transport.link() == Link::Usb && from.len() + to.len() + 1 > MAX_PATH {
			return Err(Error::InvalidPath(format!(
				"{from} and {to} are too long together to be renamed over USB"
			)));
		}
		Ok(())
	}

	/// Put the whole file `new` in the place of `target`. With `replace` that one steps aside to `old` first.
	fn swap(&mut self, target: &str, new: &str, old: &str, replace: bool, keep_old: bool) -> Result<()> {
		let mut free = Ok(());
		if replace {
			if self.find(old)?.is_some() {
				if keep_old {
					self.transport.remove(old)?;
				} else {
					self.save(old)?;
				}
			}
			free = self.transport.rename(target, old);
		}
		if let Err(e) = free.and_then(|()| self.transport.rename(new, target)) {
			if !replace {
				return Err(e);
			}
			// The console may have done a rename whose reply got lost.
			let whole = match self.find(target) {
				Ok(Some(_)) => true,
				Ok(None) => self.transport.rename(old, target).is_ok(),
				Err(_) => false,
			};
			return Err(if whole { e } else { aside(e, target, old) });
		}
		if replace && !keep_old {
			let _ = self.transport.remove(old);
		}
		Ok(())
	}

	/// Move the leftover of a swap that was cut to a free name. It can be the only good copy: an application may have
	/// created its file anew since.
	fn save(&mut self, old: &str) -> Result<()> {
		for number in 1..100 {
			let free = format!("{old}-{number}");
			if self.find(&free)?.is_none() {
				self.fits(old, &free)?;
				return self.transport.rename(old, &free);
			}
		}
		Err(Error::AlreadyExists(old.into()))
	}

	/// Compare the uploaded copy with what was sent.
	fn verify(&mut self, sent: Sum, copy: &str, contents: bool) -> Result<bool> {
		if self.transport.stat(copy)?.size != sent.bytes {
			return Ok(false);
		}
		if !contents || sent.bytes == 0 {
			return Ok(true);
		}
		let mut back = Sum::default();
		self.transport.get(copy, 0, sent.bytes, &mut back)?;
		Ok(back == sent)
	}
}

/// FNV-1a and the length: enough to notice damage, not a defence against an attacker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Sum {
	hash: u64,
	bytes: u64,
}

impl Default for Sum {
	fn default() -> Self {
		Self {
			hash: 0xCBF2_9CE4_8422_2325,
			bytes: 0,
		}
	}
}

impl Write for Sum {
	fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
		self.hash = data
			.iter()
			.fold(self.hash, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01B3));
		self.bytes += data.len() as u64;
		Ok(data.len())
	}

	fn flush(&mut self) -> std::io::Result<()> {
		Ok(())
	}
}

/// Text of the console without control characters, which could steer a terminal.
fn plain(text: &str) -> String {
	text.chars().filter(|c| !c.is_control()).collect()
}

/// Say in an error where the old copy of a file is: the user sees only that the file is gone.
fn aside(e: Error, target: &str, old: &str) -> Error {
	let note = |text: String| format!("{text}; if {target} is missing now, its old copy is {old}");
	match e {
		Error::NotFound(text) => Error::NotFound(note(text)),
		Error::AlreadyExists(text) => Error::AlreadyExists(note(text)),
		Error::StorageFull(text) => Error::StorageFull(note(text)),
		Error::Refused(text) => Error::Refused(note(text)),
		Error::Timeout(text) => Error::Timeout(note(text)),
		Error::Disconnected(text) => Error::Disconnected(note(text)),
		e => e,
	}
}

struct Tee<'a>(&'a mut dyn Read, Sum);

impl Read for Tee<'_> {
	fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
		let n = self.0.read(buf)?;
		self.1.write_all(&buf[..n])?;
		Ok(n)
	}
}

impl<T: Transport> Vita for Device<T> {
	fn info(&mut self) -> Result<Info> {
		let version = self.run(&[Command::Version])?;
		let help = self.run(&[Command::Help])?;
		let (mut partitions, mut why) = (Vec::new(), None);
		for p in PARTITIONS {
			match self.transport.stat(&format!("{p}:")) {
				Ok(_) => partitions.push(p.to_owned()),
				Err(e @ (Error::Disconnected(_) | Error::Timeout(_) | Error::Cancelled)) => return Err(e),
				// One without a card must not hide the others.
				Err(e) => {
					why.get_or_insert(e);
				}
			}
		}
		if let (true, Some(e)) = (partitions.is_empty(), why) {
			return Err(e);
		}
		Ok(Info {
			link: self.transport.link(),
			address: self.transport.address(),
			companion: plain(version.trim().trim_start_matches("vitacompanion").trim()),
			commands: help
				.lines()
				.skip(1)
				.filter_map(|l| l.split_whitespace().next())
				.map(str::to_owned)
				.collect(),
			partitions,
		})
	}

	fn list(&mut self, dir: &VitaPath) -> Result<Vec<Entry>> {
		let mut entries = self.transport.list(dir.as_str())?;
		entries.retain(|e| e.name != "." && e.name != "..");
		Ok(entries)
	}

	fn stat(&mut self, path: &VitaPath) -> Result<Entry> {
		let mut entry = match self.transport.stat(path.as_str()) {
			Err(e @ Error::NotFound(_)) if protected(path) => {
				let old = format!("{path}{OLD_SUFFIX}");
				let kept = matches!(self.find(&old), Ok(Some(_)));
				return Err(if kept { aside(e, path.as_str(), &old) } else { e });
			}
			entry => entry?,
		};
		entry.name = path.name().to_owned();
		Ok(entry)
	}

	fn read(&mut self, path: &VitaPath, offset: u64, len: u64, sink: &mut dyn Write) -> Result<u64> {
		// A length of 0 means "everything" to the console.
		if len == 0 {
			Ok(0)
		} else {
			self.transport.get(path.as_str(), offset, len, sink)
		}
	}

	fn write(
		&mut self,
		path: &VitaPath,
		size: u64,
		source: &mut dyn Read,
		options: WriteOptions,
		progress: &mut dyn FnMut(Progress),
	) -> Result<()> {
		check_change(path, self.access)?;
		let system = protected(path);
		let target = path.as_str();
		let (new, old) = (format!("{target}{NEW_SUFFIX}"), format!("{target}{OLD_SUFFIX}"));
		self.fits(target, &old)?;
		let mut current = self.find(target)?;
		let kept = current.is_none() && self.find(&old)?.is_some();
		// Beside a system file it is a backup, and the user may have deleted the file on purpose.
		if kept && !system {
			// An earlier swap stopped half-way: the old name holds the only copy.
			self.transport.rename(&old, target)?;
			current = self.find(target)?;
		}
		match &current {
			Some(e) if e.is_dir => return Err(Error::IsDirectory(path.to_string())),
			Some(_) if !options.overwrite => return Err(Error::AlreadyExists(path.to_string())),
			_ => {}
		}

		let mut source = Tee(source, Sum::default());
		let sent = self
			.transport
			.put(&new, size, &mut source, &mut |done| {
				progress(Progress { done, total: size })
			})
			.and_then(|()| self.verify(source.1, &new, system || options.verify == Verify::Contents))
			.and_then(|same| {
				if same && source.1.bytes == size {
					Ok(())
				} else {
					Err(Error::Damaged(path.to_string()))
				}
			});
		let done = self.uncancelled(|d| match sent {
			// The old copy of a system file stays as its backup.
			Ok(()) => d.swap(target, &new, &old, current.is_some(), system),
			Err(Error::Disconnected(e)) => Err(Error::Disconnected(e)),
			Err(e) => {
				let _ = d.transport.remove(&new);
				Err(e)
			}
		});
		done.map_err(|e| if kept && system { aside(e, target, &old) } else { e })
	}

	fn mkdir(&mut self, path: &VitaPath) -> Result<()> {
		check_change(path, self.access)?;
		self.transport.mkdir(path.as_str())
	}

	fn remove(&mut self, path: &VitaPath) -> Result<()> {
		check_change(path, self.access)?;
		self.transport.remove(path.as_str())
	}

	fn rename(&mut self, from: &VitaPath, to: &VitaPath) -> Result<()> {
		check_change(from, self.access)?;
		check_change(to, self.access)?;
		if from.partition() != to.partition() {
			return Err(Error::CrossPartition(format!("{from} to {to}")));
		}
		if from == to {
			return Ok(());
		}
		if from.as_str().to_lowercase() == to.as_str().to_lowercase() {
			// Not `NEW_SUFFIX`: the next write puts this one back, and would overwrite the other.
			let step = format!("{from}{OLD_SUFFIX}");
			if self.find(&step)?.is_some() {
				return Err(Error::AlreadyExists(step));
			}
			return self.uncancelled(|d| {
				let note = |e| aside(e, from.as_str(), &step);
				d.transport.rename(from.as_str(), &step).map_err(|e| match e {
					// The console may have done it, and only the reply got lost.
					Error::Timeout(_) | Error::Disconnected(_) => note(e),
					e => e,
				})?;
				d.transport
					.rename(&step, to.as_str())
					.map_err(|e| match d.transport.rename(&step, from.as_str()) {
						Ok(()) => e,
						Err(_) => note(e),
					})
			});
		}
		if to
			.as_str()
			.to_lowercase()
			.starts_with(&format!("{from}/").to_lowercase())
		{
			return Err(Error::InvalidPath(format!("{from} cannot move into itself")));
		}
		if self.find(to.as_str())?.is_some() {
			return Err(Error::AlreadyExists(to.to_string()));
		}
		self.transport.rename(from.as_str(), to.as_str())
	}

	fn replace(&mut self, from: &VitaPath, to: &VitaPath) -> Result<()> {
		check_change(from, self.access)?;
		check_change(to, self.access)?;
		let same = |a: &str, b: &str| a.to_lowercase() == b.to_lowercase();
		let (new, target) = (from.as_str(), to.as_str());
		let current = if from.partition() != to.partition() || same(new, target) {
			None
		} else {
			self.find(target)?
		};
		let Some(current) = current else {
			return self.rename(from, to);
		};
		if current.is_dir {
			return Err(Error::IsDirectory(to.to_string()));
		}
		if self.transport.stat(new)?.is_dir {
			return Err(Error::IsDirectory(from.to_string()));
		}
		let mut old = format!("{target}{OLD_SUFFIX}");
		let back = same(new, &old);
		if back {
			old = format!("{target}{NEW_SUFFIX}");
		}
		self.fits(target, &old)?;
		self.fits(new, target)?;
		self.uncancelled(|d| d.swap(target, new, &old, true, protected(to) && !back))
	}

	fn run(&mut self, commands: &[Command]) -> Result<String> {
		commands.iter().try_for_each(Command::check)?;
		for command in commands {
			// The console deletes the folder by itself, so no other rule sees that.
			if let Command::Uninstall(id) = command {
				check_change(&VitaPath::parse(&format!("ux0:app/{id}/eboot.bin"))?, self.access)?;
			}
		}
		if commands.iter().map(Command::takes).sum::<Duration>() > MAX_WAIT {
			return Err(Error::Unsupported("a chain that waits more than 60 s in all".into()));
		}
		// A limit of the driver: replies over USB stay short.
		if self.transport.link() == Link::Usb {
			if commands.contains(&Command::RecordStop) {
				return Err(Error::Unsupported("ending a recording over USB; use Wi-Fi".into()));
			}
			if commands.len() > 1 && commands.contains(&Command::Help) {
				return Err(Error::Unsupported("help in a chain over USB".into()));
			}
		}
		let mut lines: Vec<(String, Duration)> = Vec::new();
		for command in commands {
			let (text, takes) = (command.to_string(), command.takes() + command.patience());
			match lines.last_mut() {
				Some((line, wait)) if line.len() + 2 + text.len() <= self.transport.max_command() => {
					line.push_str("; ");
					line.push_str(&text);
					*wait += takes;
				}
				_ => lines.push((text, takes)),
			}
		}
		let mut reply = String::new();
		let result = lines.iter().try_for_each(|(line, wait)| {
			let text = self.transport.command(line, *wait)?;
			if let Some(error) = text.lines().find_map(|l| l.strip_prefix("Error: ")) {
				return Err(Error::Refused(plain(error.trim())));
			}
			reply.push_str(&text);
			Ok(())
		});
		// A held button outlives the connection.
		if result.is_err() && commands.iter().any(|c| matches!(c, Command::Press(_))) {
			let _ = self.uncancelled(|d| d.transport.command("release all", Duration::ZERO));
		}
		result.map(|()| reply)
	}

	fn set_access(&mut self, access: Access) {
		self.access = access;
	}

	fn set_cancel(&mut self, cancel: Option<Cancel>) {
		self.cancel.clone_from(&cancel);
		self.transport.set_cancel(cancel);
	}
}

#[cfg(feature = "sim")]
#[cfg(test)]
mod tests {
	use super::*;
	use crate::command::{Button, Input};
	use crate::sim::{Memory, State};

	fn p(s: &str) -> VitaPath {
		VitaPath::parse(s).unwrap()
	}

	fn device() -> (Device<Memory>, State) {
		let state = State::new();
		(Device::new(Memory::new(state.clone())), state)
	}

	fn put(d: &mut Device<Memory>, path: &str, data: &[u8], overwrite: bool) -> Result<()> {
		let options = WriteOptions {
			overwrite,
			..WriteOptions::default()
		};
		d.write(&p(path), data.len() as u64, &mut &data[..], options, &mut |_| {})
	}

	#[test]
	fn replaces_a_file_and_leaves_nothing_behind() {
		let (mut d, state) = device();
		put(&mut d, "ux0:data/a", b"one", false).unwrap();
		assert!(matches!(
			put(&mut d, "ux0:data/a", b"two", false),
			Err(Error::AlreadyExists(_))
		));
		put(&mut d, "ux0:data/a", b"two", true).unwrap();
		let c = state.lock();
		assert_eq!(c.read("ux0:data/a").unwrap(), b"two");
		assert_eq!(c.list("ux0:data").unwrap().len(), 1);
	}

	#[test]
	fn a_leftover_of_a_cut_swap_is_kept() {
		let (mut d, state) = device();
		put(&mut d, "ux0:data/a", b"good", false).unwrap();
		// The swap was cut, and then a game created its save anew.
		for text in [b"first", b"other"] {
			let good = state.lock().read("ux0:data/a").unwrap().to_vec();
			state.lock().write("ux0:data/a.vita-old", good).unwrap();
			put(&mut d, "ux0:data/a", text, true).unwrap();
		}
		let c = state.lock();
		assert_eq!(c.read("ux0:data/a"), Ok(&b"other"[..]));
		assert_eq!(c.read("ux0:data/a.vita-old-1"), Ok(&b"good"[..]));
		assert_eq!(c.read("ux0:data/a.vita-old-2"), Ok(&b"first"[..]));
		assert_eq!(c.list("ux0:data").unwrap().len(), 3);
	}

	#[test]
	fn keeps_the_old_file_whatever_fails() {
		for fail in 0..12 {
			for damage in [false, true] {
				let (mut d, state) = device();
				put(&mut d, "ux0:data/a", b"old", false).unwrap();
				d.transport().fail_after = Some(fail);
				d.transport().damage = damage;
				let result = put(&mut d, "ux0:data/a", b"new", true);
				d.transport().fail_after = None;
				d.transport().damage = false;
				let c = state.lock();
				let kept: Vec<_> = ["ux0:data/a", "ux0:data/a.vita-old"]
					.iter()
					.filter_map(|f| c.read(f).ok().map(<[u8]>::to_vec))
					.collect();
				assert!(
					kept.contains(&b"old".to_vec()) || c.read("ux0:data/a") == Ok(b"new"),
					"step {fail}: {result:?}"
				);
				if result.is_ok() {
					assert_eq!(c.read("ux0:data/a"), Ok(&b"new"[..]));
				}
				drop(c);
				// The next write repairs a swap that stopped half-way.
				put(&mut d, "ux0:data/a", b"next", true).unwrap();
				assert_eq!(state.lock().read("ux0:data/a"), Ok(&b"next"[..]));
			}
		}
	}

	#[test]
	fn a_cancel_never_costs_the_file() {
		use std::sync::Arc;
		use std::sync::atomic::{AtomicU32, Ordering};
		for after in 0..14 {
			let (mut d, state) = device();
			put(&mut d, "ux0:data/a", b"old", false).unwrap();
			let calls = AtomicU32::new(0);
			d.set_cancel(Some(Arc::new(move || calls.fetch_add(1, Ordering::Relaxed) >= after)));
			let result = put(&mut d, "ux0:data/a", b"new", true);
			let c = state.lock();
			let want: &[u8] = if result.is_ok() { b"new" } else { b"old" };
			assert_eq!(c.read("ux0:data/a"), Ok(want), "cancelled after {after}: {result:?}");
			assert_eq!(c.list("ux0:data").unwrap().len(), 1, "cancelled after {after}");
			drop(c);
			// The check stays set for later calls.
			assert!(result.is_ok() || matches!(d.stat(&p("ux0:data/a")), Err(Error::Cancelled)));
		}
	}

	#[test]
	fn notices_damage_and_a_full_card() {
		let (mut d, state) = device();
		d.transport().damage = true;
		assert!(matches!(
			put(&mut d, "ux0:data/a", b"abc", false),
			Err(Error::Damaged(_))
		));
		d.transport().damage = false;
		state.lock().free = 2;
		assert!(matches!(
			put(&mut d, "ux0:data/a", b"abc", false),
			Err(Error::StorageFull(_))
		));
		assert!(state.lock().list("ux0:data").unwrap().is_empty());
	}

	#[test]
	fn guards_and_backs_up_system_files() {
		let (mut d, state) = device();
		let config = "ur0:tai/config.txt";
		assert!(matches!(put(&mut d, config, b"x", true), Err(Error::NotAllowed(_))));
		assert!(matches!(d.remove(&p(config)), Err(Error::NotAllowed(_))));
		assert!(matches!(d.rename(&p(config), &p("ur0:x")), Err(Error::NotAllowed(_))));
		assert!(matches!(
			d.rename(&p("ux0:data"), &p("ux0:tai")),
			Err(Error::NotAllowed(_))
		));
		let before = state.lock().read(config).unwrap().to_vec();
		d.set_access(Access::System);
		put(&mut d, config, b"*main\n", true).unwrap();
		assert_eq!(state.lock().read("ur0:tai/config.txt.vita-old").unwrap(), before);
	}

	#[test]
	fn renames() {
		let (mut d, state) = device();
		put(&mut d, "ux0:data/a", b"1", false).unwrap();
		put(&mut d, "ux0:data/b", b"2", false).unwrap();
		assert!(matches!(
			d.rename(&p("ux0:data/a"), &p("ux0:data/b")),
			Err(Error::AlreadyExists(_))
		));
		assert!(matches!(
			d.rename(&p("ux0:data/a"), &p("ur0:a")),
			Err(Error::CrossPartition(_))
		));
		d.rename(&p("ux0:data/a"), &p("ux0:data/A")).unwrap();
		assert_eq!(state.lock().get("ux0:data/a").unwrap().path, "ux0:data/A");
	}

	#[test]
	fn a_folder_does_not_move_into_itself() {
		let (mut d, state) = device();
		d.mkdir(&p("ux0:data/saves")).unwrap();
		put(&mut d, "ux0:data/saves/1", b"x", false).unwrap();
		assert!(matches!(
			d.rename(&p("ux0:data/saves"), &p("ux0:data/Saves/old")),
			Err(Error::InvalidPath(_))
		));
		d.rename(&p("ux0:data/saves"), &p("ux0:data/saves2")).unwrap();
		assert!(state.lock().read("ux0:data/saves2/1").is_ok());
	}

	#[test]
	fn a_cut_change_of_case_leaves_a_file_that_the_next_write_finds() {
		for fail in 0..5 {
			let (mut d, state) = device();
			put(&mut d, "ux0:data/Save.bin", b"the only copy", false).unwrap();
			d.transport().fail_after = Some(fail);
			let result = d.rename(&p("ux0:data/Save.bin"), &p("ux0:data/save.bin"));
			d.transport().fail_after = None;
			let step = "ux0:data/Save.bin.vita-old";
			if state.lock().get(step).is_ok() {
				let error = result.unwrap_err().to_string();
				assert!(error.contains(step), "step {fail}: {error}");
			}
			let next = put(&mut d, "ux0:data/save.bin", b"another", false);
			assert!(matches!(next, Err(Error::AlreadyExists(_))), "step {fail}: {next:?}");
			assert_eq!(state.lock().read("ux0:data/save.bin"), Ok(&b"the only copy"[..]));
		}
	}

	#[test]
	fn replaces_by_another_file() {
		// Also the old copy itself: the user takes a change back.
		for from in ["ux0:data/b", "ux0:data/a.vita-old"] {
			for fail in 0..9 {
				let (mut d, state) = device();
				put(&mut d, "ux0:data/a", b"old", false).unwrap();
				state.lock().write(from, b"new".to_vec()).unwrap();
				d.transport().fail_after = Some(fail);
				let result = d.replace(&p(from), &p("ux0:data/a"));
				d.transport().fail_after = None;
				let left: Vec<_> = {
					let c = state.lock();
					let nodes = c.list("ux0:data").unwrap();
					nodes
						.iter()
						.map(|n| (n.path.clone(), n.data.clone().unwrap()))
						.collect()
				};
				let holds = |data: &[u8]| left.iter().any(|(_, d)| d == data);
				assert!(holds(b"new"), "{from}, step {fail}: {result:?}, {left:?}");
				if result.is_ok() {
					assert_eq!(state.lock().read("ux0:data/a"), Ok(&b"new"[..]));
				} else {
					assert!(holds(b"old"), "{from}, step {fail}: {left:?}");
				}
			}
		}
	}

	#[test]
	fn replaces_only_files_and_only_when_all_names_fit() {
		let (mut d, state) = device();
		let long = |c: &str| format!("ux0:data/{}", c.repeat(230));
		let (dir, a, b) = ("ux0:data/dir", "ux0:data/a", long("b"));
		d.mkdir(&p(dir)).unwrap();
		put(&mut d, a, b"1", false).unwrap();
		state.lock().write(&b, b"2".to_vec()).unwrap();
		assert!(matches!(d.replace(&p(a), &p(dir)), Err(Error::IsDirectory(_))));
		assert!(matches!(d.replace(&p(dir), &p(a)), Err(Error::IsDirectory(_))));
		assert!(matches!(d.replace(&p(a), &p("ur0:a")), Err(Error::CrossPartition(_))));
		// Over USB the step aside, `b` to `b.vita-old`, does not fit one request.
		assert!(matches!(d.replace(&p(a), &p(&b)), Err(Error::InvalidPath(_))));
		assert_eq!(state.lock().read(&b), Ok(&b"2"[..]));
		d.transport().link = Link::Net;
		d.replace(&p(a), &p(&b)).unwrap();
		assert_eq!(state.lock().read(&b), Ok(&b"1"[..]));
		// Without a file to replace it is a plain rename.
		d.replace(&p(&b), &p(a)).unwrap();
		d.replace(&p(a), &p("ux0:data/A")).unwrap();
		assert_eq!(state.lock().get(a).unwrap().path, "ux0:data/A");
	}

	#[test]
	fn a_system_file_is_never_without_a_way_back() {
		let (mut d, state) = device();
		let (config, old) = ("ur0:tai/config.txt", "ur0:tai/config.txt.vita-old");
		let before = state.lock().read(config).unwrap().to_vec();
		d.set_access(Access::System);
		put(&mut d, "ur0:tai/new.txt", b"*main\n", false).unwrap();
		d.replace(&p("ur0:tai/new.txt"), &p(config)).unwrap();
		assert_eq!(state.lock().read(old).unwrap(), before);
		// The way back leaves no second copy.
		d.replace(&p(old), &p(config)).unwrap();
		assert_eq!(state.lock().read(config).unwrap(), before);
		assert!(state.lock().read(old).is_err());

		// The user deletes the file: nothing brings its backup back unasked, but every error names it.
		put(&mut d, config, b"*main\n", true).unwrap();
		d.remove(&p(config)).unwrap();
		let names_old =
			|e: Error| assert!(matches!(&e, Error::NotFound(_) | Error::StorageFull(_)) && e.to_string().contains(old));
		names_old(d.stat(&p(config)).unwrap_err());
		state.lock().free = 0;
		names_old(put(&mut d, config, b"*KERNEL\n", false).unwrap_err());
		assert!(state.lock().read(config).is_err());
		state.lock().free = 1 << 20;
		put(&mut d, config, b"*KERNEL\n", false).unwrap();
		assert_eq!(state.lock().read(old).unwrap(), before);
	}

	#[test]
	fn runs_chains() {
		let (mut d, state) = device();
		let press = [
			Command::Press(Input::Button(Button::Cross)),
			Command::Wait(Duration::from_millis(80)),
			Command::Release(Input::Button(Button::Cross)),
		];
		d.run(&press).unwrap();
		assert_eq!(state.lock().commands, ["press cross; wait 80ms; release cross"]);
		assert!(matches!(d.run(&[Command::RecordStop]), Err(Error::Unsupported(_))));
		let long: Vec<_> = press.iter().cycle().take(90).cloned().collect();
		d.run(&long).unwrap();
		assert!(state.lock().commands.iter().all(|l| l.len() <= MAX_PATH));
		d.transport().fail_after = Some(0);
		assert!(d.run(&press).is_err());
		let info = d.info();
		assert!(info.is_err() || info.unwrap().partitions == ["ux0", "ur0"]);
	}

	#[test]
	fn keeps_the_file_manager_that_repairs_a_console() {
		let (mut d, state) = device();
		let chain = ["ABCD00001", "VITASHELL"].map(|id| Command::Uninstall(id.parse().unwrap()));
		let Err(Error::NotAllowed(why)) = d.run(&chain) else {
			panic!("not refused")
		};
		assert!(why.contains("is the file manager that repairs a console"), "{why}");
		assert!(state.lock().commands.is_empty());
		d.run(&chain[..1]).unwrap();
		d.set_access(Access::System);
		d.run(&chain[1..]).unwrap();
		assert_eq!(state.lock().commands, ["uninstall ABCD00001", "uninstall VITASHELL"]);
	}

	#[test]
	fn describes_the_console() {
		let (mut d, _) = device();
		let info = d.info().unwrap();
		assert_eq!(
			(info.companion.as_str(), info.partitions.join(" ").as_str()),
			("1.13", "ux0 ur0")
		);
		assert!(info.commands.iter().any(|c| c == "press"));
	}
}
