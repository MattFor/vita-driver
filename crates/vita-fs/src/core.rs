//! The drive without FUSE: the tree, the listing and block caches, open files, and how file operations become
//! operations of [`Vita`]. Errors are errno values.
//!
//! Locking: a request takes its turn on the console first, then the state. The state is only held for bookkeeping,
//! never during a transfer, so what the caches can answer never waits for the console.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use log::{debug, info, warn};
use vita_link::path::{MAX_PATH, protected};
use vita_link::{Entry, Error, Vita, VitaPath, WriteOptions};

use crate::spool::{Spool, Store};
use crate::{caller, names};

/// An errno value.
pub(crate) type Errno = i32;

type Result<T> = std::result::Result<T, Errno>;

/// Inode of the mount's root, which holds the partitions.
pub(crate) const ROOT: u64 = 1;

/// How often a waiting request looks whether its sender was told to stop.
const STOP_POLL: Duration = Duration::from_millis(250);
/// How often a request tries again while another program uses the console.
const BUSY_RETRY: Duration = Duration::from_millis(100);

/// Times and sizes, as fields so that tests can shorten them.
#[derive(Clone, Debug)]
pub(crate) struct Limits {
	/// How long a listing answers for a folder.
	pub(crate) ttl: Duration,
	/// The same for the list of partitions, which takes several requests.
	pub(crate) root_ttl: Duration,
	/// How long a listing waits for the console before the last one answers.
	pub(crate) meta_wait: Duration,
	/// How long listings then answer from the cache without asking.
	pub(crate) back_off: Duration,
	/// How long a read or change tries again while another program uses the console.
	pub(crate) busy_wait: Duration,
	/// The same for an upload, which may hold the only copy.
	pub(crate) save_wait: Duration,
	/// Bytes of one read from the console.
	pub(crate) block: u64,
	/// Blocks kept in memory.
	pub(crate) blocks: usize,
	/// The largest file that is fetched to change a part of it.
	pub(crate) partial: u64,
	/// Bytes that uploads leave free on this computer.
	pub(crate) reserve: u64,
}

impl Default for Limits {
	fn default() -> Self {
		Self {
			ttl: Duration::from_secs(3),
			root_ttl: Duration::from_secs(60),
			meta_wait: Duration::from_secs(2),
			back_off: Duration::from_secs(30),
			busy_wait: Duration::from_secs(30),
			save_wait: Duration::from_secs(600),
			block: 1 << 20,
			blocks: 16,
			partial: 256 << 20,
			reserve: 256 << 20,
		}
	}
}

/// The errno for an error of the console: the only place that decides it.
pub(crate) fn errno(e: &Error) -> Errno {
	match e {
		Error::NotFound(_) => libc::ENOENT,
		Error::AlreadyExists(_) => libc::EEXIST,
		Error::NotEmpty(_) => libc::ENOTEMPTY,
		Error::IsDirectory(_) => libc::EISDIR,
		Error::NotDirectory(_) => libc::ENOTDIR,
		Error::InvalidPath(_) => libc::EINVAL,
		Error::CrossPartition(_) => libc::EXDEV,
		Error::StorageFull(_) => libc::ENOSPC,
		Error::NotAllowed(_) => libc::EROFS,
		Error::Refused(_) => libc::EPERM,
		Error::Unsupported(_) => libc::EOPNOTSUPP,
		Error::Busy(_) => libc::EBUSY,
		Error::Cancelled => libc::EINTR,
		Error::Timeout(_) => libc::ETIMEDOUT,
		Error::PermissionDenied(_) => libc::EACCES,
		Error::Io(e) if e.kind() == io::ErrorKind::StorageFull => libc::ENOSPC,
		// Damaged, Protocol, Disconnected, and what a later version adds.
		_ => libc::EIO,
	}
}

/// Log a failed operation and return its errno.
fn failed(what: &str, path: &VitaPath, e: &Error) -> Errno {
	match errno(e) {
		n @ (libc::ENOENT | libc::EEXIST | libc::ENOTEMPTY | libc::EBUSY | libc::EINTR | libc::EROFS) => {
			debug!("{what} {path}: {e}");
			n
		}
		n => {
			warn!("{what} {path}: {e}");
			n
		}
	}
}

/// The errno for a failure on this computer.
fn local(e: io::Error) -> Errno {
	errno(&Error::Io(e))
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
	m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a request does with the console; the order is the order in which waiting requests are served.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Class {
	/// A listing: waits only shortly, since the last one can answer.
	Meta,
	/// A read, a change or an upload.
	Work,
	/// Fetching what a sequential reader asks for next.
	Ahead,
}

/// The requests that wait for the console.
#[derive(Default)]
struct Line {
	busy: bool,
	next: u64,
	waiting: BTreeSet<(Class, u64)>,
	/// When the console last did not answer, and the errno of that.
	lost: Option<(Instant, Errno)>,
}

/// The console, held for one request.
struct Turn<'a> {
	core: &'a Core,
	vita: MutexGuard<'a, Box<dyn Vita>>,
	until: Instant,
}

impl Drop for Turn<'_> {
	fn drop(&mut self) {
		lock(&self.core.line).busy = false;
		self.core.moved.notify_all();
	}
}

impl Turn<'_> {
	/// Do one operation, again while another program uses the console.
	fn run<R>(&mut self, mut op: impl FnMut(&mut dyn Vita) -> vita_link::Result<R>) -> vita_link::Result<R> {
		loop {
			let result = op(&mut **self.vita);
			match &result {
				Err(Error::Busy(_)) if self.patient() => std::thread::sleep(BUSY_RETRY),
				Err(e @ (Error::Disconnected(_) | Error::Timeout(_))) => {
					lock(&self.core.line).lost = Some((Instant::now(), errno(e)));
					return result;
				}
				_ => return result,
			}
		}
	}

	fn patient(&self) -> bool {
		Instant::now() < self.until && !caller::stopping() && !self.core.ended.load(Ordering::Relaxed)
	}
}

/// Where a file's contents belong.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Home {
	/// On the console: it listed the file, or took our upload.
	Console,
	/// A new file that is not uploaded yet. It exists while it is open.
	Pending,
	/// Never on the console (see [`names::local`]).
	Local,
}

struct Node {
	parent: u64,
	name: String,
	is_dir: bool,
	home: Home,
	/// Made here, and not uploaded yet: a file of that name on the console is another program's.
	new: bool,
	/// Size on the console; the local copy's size wins.
	size: u64,
	/// The size that the kernel was last told.
	told: u64,
	/// The time shown: the console's, else when this mount first saw or last wrote the entry.
	time: SystemTime,
	/// The time in the last listing.
	modified: Option<i64>,
	/// Written since the last listing. The time shown then stays, so that editors see no change by another program.
	ours: bool,
	/// In its parent's listing. A deleted node lives on while it is open.
	linked: bool,
	children: BTreeMap<String, u64>,
	/// When the console last listed the children.
	listed: Option<Instant>,
	/// That listing is out of date. It still answers while the console is busy.
	stale: bool,
	/// Open handles.
	open: u32,
	/// Open handles that may write.
	writers: u32,
	/// The contents on this computer: from the first write until the file is closed.
	spool: Option<Spool>,
	/// The console does not have the contents of `spool`.
	dirty: bool,
	/// Counts the changes of `spool`, so that an upload knows whether it sent the last one.
	version: u64,
	/// The last upload failed and nothing changed since.
	failed: bool,
	/// A write did not fit on this computer: the contents have a hole, and must not replace a whole file.
	broken: bool,
}

impl Node {
	fn new(parent: u64, name: &str, is_dir: bool, home: Home) -> Self {
		Self {
			parent,
			name: name.to_owned(),
			is_dir,
			home,
			new: home != Home::Console,
			size: 0,
			told: 0,
			time: SystemTime::now(),
			modified: None,
			ours: false,
			linked: true,
			children: BTreeMap::new(),
			listed: None,
			stale: false,
			open: 0,
			writers: 0,
			spool: None,
			dirty: false,
			version: 0,
			failed: false,
			broken: false,
		}
	}

	fn size(&self) -> u64 {
		self.spool.as_ref().map_or(self.size, |s| s.len)
	}

	/// Whether the contents exist only on this computer and matter.
	fn unsaved(&self) -> bool {
		self.dirty || self.home == Home::Local && !names::litter(&self.name)
	}

	/// Record a change of `spool`.
	fn changed(&mut self) {
		self.version += 1;
		self.failed = false;
		self.time = SystemTime::now();
		self.dirty = self.home != Home::Local;
	}

	/// Take over what the console listed; whether the file changed there.
	fn refresh(&mut self, e: &Entry) -> bool {
		let changed = self.size != e.size || self.modified != e.modified;
		if self.modified != e.modified && !self.ours {
			self.time = time(e.modified).unwrap_or(self.time);
		}
		self.home = Home::Console;
		self.size = e.size;
		self.modified = e.modified;
		self.ours = false;
		changed
	}
}

fn time(modified: Option<i64>) -> Option<SystemTime> {
	let since = Duration::from_secs(u64::try_from(modified?).ok()?);
	SystemTime::UNIX_EPOCH.checked_add(since)
}

struct Handle {
	ino: u64,
	write: bool,
	/// The block last read, and the one last fetched ahead.
	block: u64,
	ahead: u64,
	/// One of its copies was closed.
	closed: bool,
}

/// What `stat` shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Attr {
	pub(crate) ino: u64,
	pub(crate) is_dir: bool,
	pub(crate) size: u64,
	pub(crate) time: SystemTime,
	/// A system file, or a folder that takes no new entries.
	pub(crate) read_only: bool,
}

/// One entry of an open folder.
struct Item {
	ino: u64,
	is_dir: bool,
	name: String,
}

struct Block {
	ino: u64,
	index: u64,
	at: Instant,
	data: Arc<Vec<u8>>,
}

#[derive(Default)]
struct State {
	nodes: HashMap<u64, Node>,
	handles: HashMap<u64, Handle>,
	dirs: HashMap<u64, Vec<Item>>,
	/// Least recently used first.
	blocks: VecDeque<Block>,
	next_ino: u64,
	next_fh: u64,
	/// Until then listings answer from the cache: the console was busy or silent.
	back_off: Option<Instant>,
}

impl State {
	fn node(&self, ino: u64) -> Result<&Node> {
		self.nodes.get(&ino).ok_or(libc::ENOENT)
	}

	fn node_mut(&mut self, ino: u64) -> Result<&mut Node> {
		self.nodes.get_mut(&ino).ok_or(libc::ENOENT)
	}

	fn handle(&self, fh: u64) -> Result<&Handle> {
		self.handles.get(&fh).ok_or(libc::EBADF)
	}

	/// Ask the console again before the next answer about this folder.
	fn stale(&mut self, dir: u64) {
		if let Some(n) = self.nodes.get_mut(&dir) {
			n.stale = true;
		}
	}

	fn parent(&self, ino: u64) -> u64 {
		self.nodes.get(&ino).map_or(ROOT, |n| n.parent)
	}

	/// Path on the console of anything but the root.
	fn path(&self, ino: u64) -> Result<VitaPath> {
		let mut parts = Vec::new();
		let mut at = ino;
		while at != ROOT {
			let n = self.nodes.get(&at).filter(|n| n.linked).ok_or(libc::ENOENT)?;
			parts.push(n.name.as_str());
			at = n.parent;
		}
		let partition = parts.pop().ok_or(libc::EROFS)?;
		parts.reverse();
		let text = format!("{partition}:{}", parts.join("/"));
		if text.len() > MAX_PATH {
			return Err(libc::ENAMETOOLONG);
		}
		VitaPath::parse(&text).map_err(|e| errno(&e))
	}

	/// Where the recovery folder keeps an entry; `None` for a deleted one. A renamed folder can make a path too long
	/// for the console, which must not lose the contents.
	fn recovery_path(&self, ino: u64) -> Option<VitaPath> {
		match self.path(ino) {
			Err(libc::ENOENT) => None,
			path => path
				.or_else(|_| VitaPath::parse(&format!("ux0:{}", self.nodes[&ino].name)))
				.ok(),
		}
	}

	/// The path of a new entry, when it may exist.
	fn target(&self, dir: u64, name: &OsStr) -> Result<VitaPath> {
		let name = name.to_str().ok_or(libc::EINVAL)?;
		let dir = self.path(dir)?;
		if names::refused(name) {
			return Err(libc::EPERM);
		}
		if dir.as_str().len() + 1 + name.len() > MAX_PATH {
			return Err(libc::ENAMETOOLONG);
		}
		let path = dir.join(name).map_err(|e| errno(&e))?;
		if protected(&path) { Err(libc::EROFS) } else { Ok(path) }
	}

	/// Whether the console refuses changes of this file, or new entries in this folder.
	fn read_only(&self, ino: u64) -> bool {
		if ino == ROOT {
			return true;
		}
		let Ok(path) = self.path(ino) else { return false };
		if self.nodes.get(&ino).is_some_and(|n| n.is_dir) {
			path.join("x").is_ok_and(|p| protected(&p))
		} else {
			protected(&path)
		}
	}

	fn attr(&mut self, ino: u64) -> Result<Attr> {
		let read_only = self.read_only(ino);
		let n = self.node_mut(ino)?;
		n.told = n.size();
		Ok(Attr {
			ino,
			is_dir: n.is_dir,
			size: n.told,
			time: n.time,
			read_only,
		})
	}

	fn is_within(&self, mut ino: u64, ancestor: u64) -> bool {
		while ino != ancestor && ino != ROOT {
			ino = self.parent(ino);
		}
		ino == ancestor
	}

	fn child(&self, dir: u64, name: &str) -> Option<u64> {
		self.nodes.get(&dir)?.children.get(name).copied()
	}

	/// Whether an entry of `dir` other than `except` is `name` in another letter case, which the console takes for
	/// the same file.
	fn twin(&self, dir: u64, name: &str, except: u64) -> bool {
		let folded = name.to_lowercase();
		self.nodes.get(&dir).is_some_and(|d| {
			d.children
				.iter()
				.any(|(n, &ino)| ino != except && n != name && n.to_lowercase() == folded)
		})
	}

	fn insert(&mut self, node: Node) -> u64 {
		let ino = self.next_ino;
		self.next_ino += 1;
		self.nodes.insert(ino, node);
		ino
	}

	/// Add a node to its folder.
	fn add(&mut self, node: Node) -> u64 {
		let (parent, name) = (node.parent, node.name.clone());
		let ino = self.insert(node);
		if let Some(p) = self.nodes.get_mut(&parent) {
			p.children.insert(name, ino);
		}
		ino
	}

	fn open(&mut self, ino: u64, write: bool, ttl: Duration) -> Result<u64> {
		let n = self.node_mut(ino)?;
		n.open += 1;
		n.writers += u32::from(write);
		// Without a time over USB, a change by another program does not show.
		self.blocks.retain(|b| b.ino != ino || b.at.elapsed() < ttl);
		let fh = self.next_fh;
		self.next_fh += 1;
		self.handles.insert(
			fh,
			Handle {
				ino,
				write,
				block: 0,
				ahead: 0,
				closed: false,
			},
		);
		Ok(fh)
	}

	/// Take a node out of its folder.
	fn leave(&mut self, ino: u64) {
		let Some(n) = self.nodes.get(&ino) else { return };
		let (parent, name) = (n.parent, n.name.clone());
		if let Some(p) = self.nodes.get_mut(&parent)
			&& p.children.get(&name) == Some(&ino)
		{
			p.children.remove(&name);
		}
	}

	fn unlink(&mut self, ino: u64) {
		self.leave(ino);
		self.detach(ino);
	}

	/// Mark a node and everything below it as deleted, and forget what no handle holds.
	fn detach(&mut self, ino: u64) {
		let Some(n) = self.nodes.get_mut(&ino) else { return };
		n.linked = false;
		let children = std::mem::take(&mut n.children);
		if n.open == 0 {
			self.nodes.remove(&ino);
		}
		for c in children.into_values() {
			self.detach(c);
		}
	}

	fn move_node(&mut self, ino: u64, parent: u64, name: &str) {
		self.leave(ino);
		if let Some(n) = self.nodes.get_mut(&ino) {
			n.parent = parent;
			n.name = name.to_owned();
		}
		if let Some(p) = self.nodes.get_mut(&parent) {
			p.children.insert(name.to_owned(), ino);
		}
	}

	/// Whether something at or below `ino` exists only on this computer, or may at the next write.
	fn holds_unsaved(&self, ino: u64) -> bool {
		self.nodes.get(&ino).is_some_and(|n| {
			let writable = n.writers > 0 && n.spool.is_some();
			writable || n.unsaved() || n.children.values().any(|&c| self.holds_unsaved(c))
		})
	}

	/// Replace the children of `dir` by a new listing. Known entries keep their inode numbers.
	fn merge(&mut self, dir: u64, entries: Vec<Entry>) {
		let Some(d) = self.nodes.get_mut(&dir) else { return };
		let mut old = std::mem::take(&mut d.children);
		let mut children = BTreeMap::new();
		for e in entries {
			if !names::listable(&e.name) || children.contains_key(&e.name) {
				continue;
			}
			let known = old
				.get(&e.name)
				.and_then(|ino| Some((*ino, self.nodes.get_mut(ino)?)))
				.filter(|(_, n)| n.is_dir == e.is_dir || n.home == Home::Local);
			let ino = match known {
				Some((ino, n)) => {
					if n.home != Home::Local && n.refresh(&e) {
						self.blocks.retain(|b| b.ino != ino);
					}
					old.remove(&e.name);
					ino
				}
				None => {
					let mut n = Node::new(dir, &e.name, e.is_dir, Home::Console);
					n.refresh(&e);
					self.insert(n)
				}
			};
			children.insert(e.name, ino);
		}
		for (name, ino) in old {
			let ours = self.nodes.get(&ino).is_some_and(|n| n.home != Home::Console);
			if !ours && !self.holds_unsaved(ino) {
				self.detach(ino);
				continue;
			}
			// Deleted on the console while it is written here: the upload makes it again.
			if let Some(n) = self.nodes.get_mut(&ino).filter(|n| !ours && !n.is_dir) {
				n.home = Home::Pending;
			}
			children.entry(name).or_insert(ino);
		}
		if let Some(d) = self.nodes.get_mut(&dir) {
			d.children = children;
			d.listed = Some(Instant::now());
			d.stale = false;
		}
	}

	fn needs_upload(&self, ino: u64) -> bool {
		self.nodes.get(&ino).is_some_and(|n| n.dirty && n.linked)
	}

	/// The console took version `version` of the contents, `len` bytes.
	fn saved(&mut self, ino: u64, len: u64, version: u64) {
		self.blocks.retain(|b| b.ino != ino);
		let Some(n) = self.nodes.get_mut(&ino) else { return };
		n.home = Home::Console;
		n.new = false;
		n.size = len;
		n.time = SystemTime::now();
		n.ours = true;
		n.failed = false;
		n.dirty = n.version != version;
		if let Some(s) = n.spool.as_mut().filter(|_| !n.dirty) {
			s.kept = false;
		}
		if n.open == 0 && !n.dirty {
			n.spool = None;
		}
	}

	/// A handle closed. Returns contents that did not reach the console, for the recovery folder.
	fn close(&mut self, ino: u64) -> Option<(VitaPath, Spool)> {
		let path = self.recovery_path(ino);
		let n = self.nodes.get_mut(&ino)?;
		n.open = n.open.saturating_sub(1);
		if n.writers == 0 && !n.dirty && n.home == Home::Console {
			// A reader that stays open must not hide what other programs write from now on.
			n.spool = None;
		}
		if n.open > 0 {
			return None;
		}
		if !n.linked {
			self.nodes.remove(&ino);
			return None;
		}
		if n.home == Home::Local {
			return None;
		}
		let (spool, dirty) = (n.spool.take(), std::mem::take(&mut n.dirty));
		let (parent, pending) = (n.parent, n.home == Home::Pending);
		if pending {
			self.unlink(ino);
		}
		if !dirty {
			return None;
		}
		self.stale(parent);
		Some((path?, spool?))
	}

	fn block(&mut self, ino: u64, index: u64) -> Option<Arc<Vec<u8>>> {
		let i = self.blocks.iter().position(|b| b.ino == ino && b.index == index)?;
		let block = self.blocks.remove(i)?;
		let data = Arc::clone(&block.data);
		self.blocks.push_back(block);
		Some(data)
	}
}

/// The entries of the mount's root.
fn roots(partitions: Vec<String>) -> Vec<Entry> {
	let entry = |name| Entry {
		name,
		is_dir: true,
		size: 0,
		modified: None,
	};
	partitions.into_iter().map(entry).collect()
}

/// An upload's source: exactly `len` bytes, with zeros where the file became shorter meanwhile. Whoever cut it uploads
/// it again.
struct Source {
	file: Arc<File>,
	at: u64,
	len: u64,
}

impl Read for Source {
	fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
		let want = buf.len().min((self.len - self.at).try_into().unwrap_or(usize::MAX));
		let buf = &mut buf[..want];
		let mut n = self.file.read_at(buf, self.at)?;
		if n == 0 {
			buf.fill(0);
			n = want;
		}
		self.at += n as u64;
		Ok(n)
	}
}

/// The drive.
pub(crate) struct Core {
	vita: Mutex<Box<dyn Vita>>,
	line: Mutex<Line>,
	/// Someone left `line`.
	moved: Condvar,
	state: Mutex<State>,
	pub(crate) store: Arc<Store>,
	pub(crate) limits: Limits,
	/// The mount is gone: nothing tries again any more.
	ended: AtomicBool,
}

impl Core {
	/// `partitions` are those of [`vita_link::Info`].
	pub(crate) fn new(vita: Box<dyn Vita>, partitions: Vec<String>, store: Store, limits: Limits) -> Self {
		let mut state = State {
			next_ino: ROOT + 1,
			next_fh: 1,
			..State::default()
		};
		state.nodes.insert(ROOT, Node::new(ROOT, "", true, Home::Console));
		state.merge(ROOT, roots(partitions));
		Self {
			vita: Mutex::new(vita),
			line: Mutex::default(),
			moved: Condvar::new(),
			state: Mutex::new(state),
			store: Arc::new(store),
			limits,
			ended: AtomicBool::new(false),
		}
	}

	fn state(&self) -> MutexGuard<'_, State> {
		lock(&self.state)
	}

	/// Wait for a turn on the console. What is in front takes a bounded time each; a listing gives up earlier. `busy`
	/// is how long the operations then try again while another program uses the console.
	fn turn(&self, class: Class, busy: Duration) -> Result<Turn<'_>> {
		let arrived = Instant::now();
		let mut looked = arrived;
		let mut waited = false;
		let mut line = lock(&self.line);
		let me = (class, line.next);
		line.next += 1;
		line.waiting.insert(me);
		let refused = loop {
			if !line.busy && line.waiting.first() == Some(&me) {
				if waited && caller::stopping() {
					break Some(libc::EINTR);
				}
				// Whoever waited while the console went away does not wait for it once more.
				break line.lost.filter(|(at, _)| *at >= arrived).map(|(_, e)| e);
			}
			let wait = if class == Class::Meta {
				self.limits.meta_wait.saturating_sub(arrived.elapsed())
			} else {
				STOP_POLL
			};
			if wait.is_zero() {
				break Some(libc::EBUSY);
			}
			line = self
				.moved
				.wait_timeout(line, wait.min(STOP_POLL))
				.unwrap_or_else(PoisonError::into_inner)
				.0;
			waited = true;
			if looked.elapsed() >= STOP_POLL {
				looked = Instant::now();
				if caller::stopping() {
					break Some(libc::EINTR);
				}
			}
		};
		line.waiting.remove(&me);
		if let Some(e) = refused {
			drop(line);
			self.moved.notify_all();
			return Err(e);
		}
		line.busy = true;
		drop(line);
		Ok(Turn {
			core: self,
			vita: lock(&self.vita),
			until: Instant::now() + busy,
		})
	}

	fn work(&self) -> Result<Turn<'_>> {
		self.turn(Class::Work, self.limits.busy_wait)
	}

	fn fresh(&self, st: &State, dir: u64) -> bool {
		let ttl = if dir == ROOT {
			self.limits.root_ttl
		} else {
			self.limits.ttl
		};
		let listed = st.nodes.get(&dir).filter(|n| !n.stale).and_then(|n| n.listed);
		listed.is_some_and(|t| t.elapsed() < ttl)
	}

	/// List a folder again unless its listing is fresh.
	fn list(&self, turn: &mut Turn<'_>, dir: u64) -> Result<()> {
		let path = {
			let st = self.state();
			if !st.node(dir)?.is_dir {
				return Err(libc::ENOTDIR);
			}
			if self.fresh(&st, dir) {
				return Ok(());
			}
			if dir == ROOT { None } else { Some(st.path(dir)?) }
		};
		let Some(path) = path else {
			let info = turn.run(|v| v.info()).map_err(|e| {
				warn!("the console's partitions: {e}");
				errno(&e)
			})?;
			self.state().merge(ROOT, roots(info.partitions));
			return Ok(());
		};
		match turn.run(|v| v.list(&path)) {
			Ok(entries) => {
				self.state().merge(dir, entries);
				Ok(())
			}
			Err(e) => {
				if matches!(e, Error::NotFound(_) | Error::NotDirectory(_)) {
					let mut st = self.state();
					let parent = st.parent(dir);
					st.stale(parent);
				}
				Err(failed("list", &path, &e))
			}
		}
	}

	/// Before a file's size decides what is copied or cut: list its folder again unless that is fresh.
	fn renew(&self, ino: u64) -> Result<()> {
		let parent = {
			let st = self.state();
			let n = st.node(ino)?;
			if n.home != Home::Console || n.spool.is_some() || !n.linked || self.fresh(&st, n.parent) {
				return Ok(());
			}
			n.parent
		};
		let mut turn = self.work()?;
		self.list(&mut turn, parent)
	}

	/// How long the kernel may keep an answer: not at all while old listings answer for a busy console.
	pub(crate) fn ttl(&self) -> Duration {
		if self.state().back_off.is_some_and(|t| Instant::now() < t) {
			Duration::ZERO
		} else {
			self.limits.ttl
		}
	}

	/// Run `f` once folder `dir` is listed: at once when the listing is fresh, and on the last one when the console is
	/// busy or silent.
	fn listed<R>(&self, dir: u64, f: impl FnOnce(&mut State) -> Result<R>) -> Result<R> {
		{
			let mut st = self.state();
			let known = st.node(dir)?.listed.is_some();
			if self.fresh(&st, dir) || known && st.back_off.is_some_and(|t| Instant::now() < t) {
				return f(&mut st);
			}
		}
		let listed = self
			.turn(Class::Meta, Duration::ZERO)
			.and_then(|mut turn| self.list(&mut turn, dir));
		let mut st = self.state();
		match listed {
			Ok(()) => st.back_off = None,
			Err(e @ (libc::EBUSY | libc::ETIMEDOUT)) => {
				st.back_off = Some(Instant::now() + self.limits.back_off);
				if st.node(dir)?.listed.is_none() {
					return Err(e);
				}
			}
			Err(e) => return Err(e),
		}
		f(&mut st)
	}

	/// One block of a file on the console.
	fn block(&self, ino: u64, index: u64, class: Class) -> Result<Arc<Vec<u8>>> {
		if let Some(b) = self.state().block(ino, index) {
			return Ok(b);
		}
		let busy = if class == Class::Ahead {
			Duration::ZERO
		} else {
			self.limits.busy_wait
		};
		let mut turn = self.turn(class, busy)?;
		let (path, start, want) = {
			let mut st = self.state();
			// Fetched for another reader meanwhile.
			if let Some(b) = st.block(ino, index) {
				return Ok(b);
			}
			let start = index.saturating_mul(self.limits.block);
			let want = st.node(ino)?.size.saturating_sub(start).min(self.limits.block);
			(st.path(ino)?, start, want)
		};
		let mut data = Vec::new();
		let result = turn.run(|v| {
			data.clear();
			v.read(&path, start, want, &mut data)
		});
		let mut st = self.state();
		let error = match result {
			Ok(_) if data.len() as u64 == want => {
				let data = Arc::new(data);
				if st.blocks.len() >= self.limits.blocks {
					st.blocks.pop_front();
				}
				st.blocks.push_back(Block {
					ino,
					index,
					at: Instant::now(),
					data: Arc::clone(&data),
				});
				return Ok(data);
			}
			Ok(_) => {
				warn!("{path} is shorter than the console listed it");
				libc::EIO
			}
			Err(e) => failed("read", &path, &e),
		};
		let parent = st.parent(ino);
		st.stale(parent);
		Err(error)
	}

	/// The contents of a file on this computer, fetched first when they are not here. Only the first `keep` bytes
	/// matter to the caller.
	fn spooled(&self, ino: u64, keep: u64) -> Result<Arc<File>> {
		self.renew(ino)?;
		let (path, size) = {
			let mut st = self.state();
			let ttl = self.limits.ttl;
			if st.node(ino)?.spool.is_none() {
				st.blocks.retain(|b| b.ino != ino || b.at.elapsed() < ttl);
			}
			let n = st.node(ino)?;
			if let Some(s) = &n.spool {
				return Ok(Arc::clone(&s.file));
			}
			(st.path(ino)?, n.size)
		};
		let keep = keep.min(size);
		if keep > self.limits.partial {
			warn!("{path} is too large to change a part of it on the console: copy it here, change it, copy it back");
			return Err(libc::EFBIG);
		}
		self.store.room(keep).map_err(local)?;
		let mut spool = self.store.create(path.name()).map_err(local)?;
		while spool.len < keep {
			if caller::stopping() {
				return Err(libc::EINTR);
			}
			let block = self.block(ino, spool.len / self.limits.block, Class::Work)?;
			let part = &block[..block.len().min((keep - spool.len) as usize)];
			if part.is_empty() {
				return Err(libc::EIO);
			}
			spool.file.write_all_at(part, spool.len).map_err(local)?;
			spool.len += part.len() as u64;
		}
		let mut st = self.state();
		let n = st.node_mut(ino)?;
		if n.size != size {
			warn!("{path} changed on the console while it was fetched");
			return Err(libc::EIO);
		}
		Ok(Arc::clone(&n.spool.get_or_insert(spool).file))
	}

	/// Upload `len` bytes of `file` as `path`. A `new` file replaces none.
	fn send(&self, turn: &mut Turn<'_>, path: &VitaPath, file: &Arc<File>, len: u64, new: bool) -> Result<()> {
		if new {
			// Not `overwrite: false`: a save after a cut swap must not be refused for the old file, which comes back.
			match turn.run(|v| v.stat(path)) {
				Err(Error::NotFound(_)) => {}
				Err(e) => return Err(failed("save", path, &e)),
				Ok(_) => return Err(failed("save", path, &Error::AlreadyExists(path.to_string()))),
			}
		}
		let result = turn.run(|v| {
			let mut source = Source {
				file: Arc::clone(file),
				at: 0,
				len,
			};
			let options = WriteOptions {
				overwrite: true,
				..WriteOptions::default()
			};
			v.set_cancel(Some(caller::check()));
			let result = v.write(path, len, &mut source, options, &mut |_| {});
			v.set_cancel(None);
			result
		});
		result.map_err(|e| failed("save", path, &e))?;
		info!("saved {path} ({len} bytes)");
		self.store.forget(path, file, len);
		Ok(())
	}

	/// Upload a changed file.
	fn save(&self, ino: u64) -> Result<()> {
		let mut turn = self.turn(Class::Work, self.limits.save_wait)?;
		let (path, file, len, version, new) = {
			let st = self.state();
			if !st.needs_upload(ino) {
				return Ok(());
			}
			let n = st.node(ino)?;
			if n.broken {
				return Err(libc::ENOSPC);
			}
			let spool = n.spool.as_ref().ok_or(libc::EIO)?;
			(st.path(ino)?, Arc::clone(&spool.file), spool.len, n.version, n.new)
		};
		let result = self.send(&mut turn, &path, &file, len, new);
		let mut st = self.state();
		if result.is_ok() {
			st.saved(ino, len, version);
		} else {
			let parent = st.parent(ino);
			st.stale(parent);
			if let Ok(n) = st.node_mut(ino) {
				n.failed = n.version == version;
			}
		}
		result
	}

	pub(crate) fn lookup(&self, parent: u64, name: &OsStr) -> Result<Attr> {
		let name = name.to_str().ok_or(libc::ENOENT)?;
		self.listed(parent, |st| st.attr(st.child(parent, name).ok_or(libc::ENOENT)?))
	}

	pub(crate) fn getattr(&self, ino: u64) -> Result<Attr> {
		let parent = {
			let mut st = self.state();
			let n = st.node(ino)?;
			let known = ino == ROOT || n.home != Home::Console || n.spool.is_some() || !n.linked;
			if known || self.fresh(&st, n.parent) {
				return st.attr(ino);
			}
			n.parent
		};
		self.listed(parent, |st| st.attr(ino))
	}

	/// Whether `access` allows writing.
	pub(crate) fn writable(&self, ino: u64) -> Result<()> {
		if self.state().read_only(ino) {
			Err(libc::EROFS)
		} else {
			Ok(())
		}
	}

	pub(crate) fn truncate(&self, ino: u64, size: u64) -> Result<()> {
		let earlier = {
			let st = self.state();
			let n = st.node(ino)?;
			if n.is_dir {
				return Err(libc::EISDIR);
			}
			n.dirty
		};
		self.writable(ino)?;
		let file = self.spooled(ino, size)?;
		let len = self.state().node(ino)?.size();
		self.store.room(size.saturating_sub(len)).map_err(local)?;
		file.set_len(size).map_err(local)?;
		{
			let mut st = self.state();
			let n = st.node_mut(ino)?;
			if let Some(s) = &mut n.spool {
				s.len = size;
			}
			n.broken &= size > 0;
			n.changed();
			// The writer uploads when it closes the file.
			if n.writers > 0 || n.home == Home::Local {
				return Ok(());
			}
		}
		let result = self.save(ino);
		let mut st = self.state();
		if let Ok(n) = st.node_mut(ino)
			&& result.is_err()
			&& n.writers == 0
			&& !earlier
		{
			// Readers go on with the console's copy.
			n.dirty = false;
			n.spool = None;
		}
		result
	}

	/// Whether opening this file to look at its first bytes would fetch them from the console.
	pub(crate) fn unread(&self, ino: u64) -> bool {
		let mut st = self.state();
		let remote = st.nodes.get(&ino).is_some_and(|n| !n.is_dir && n.spool.is_none());
		remote && st.block(ino, 0).is_none()
	}

	pub(crate) fn open(&self, ino: u64, write: bool) -> Result<u64> {
		self.renew(ino)?;
		let mut st = self.state();
		if st.node(ino)?.is_dir {
			return Err(libc::EISDIR);
		}
		if write && st.read_only(ino) {
			return Err(libc::EROFS);
		}
		let n = st.node_mut(ino)?;
		if n.spool.is_none() && n.told != n.size {
			// `sendfile` ends at the size that the kernel has. On ESTALE the kernel looks the file up again, and opens it.
			n.told = n.size;
			return Err(libc::ESTALE);
		}
		st.open(ino, write, self.limits.ttl)
	}

	/// Create and open a file. It reaches the console when it is closed.
	pub(crate) fn create(&self, parent: u64, name: &OsStr, exclusive: bool, truncate: bool) -> Result<(Attr, u64)> {
		if !self.fresh(&self.state(), parent) {
			let mut turn = self.work()?;
			self.list(&mut turn, parent)?;
		}
		let (ino, fh) = {
			let mut st = self.state();
			let path = st.target(parent, name)?;
			let name = path.name();
			if st.twin(parent, name, 0) {
				return Err(libc::EEXIST);
			}
			if let Some(ino) = st.child(parent, name) {
				if exclusive {
					return Err(libc::EEXIST);
				}
				if st.node(ino)?.is_dir {
					return Err(libc::EISDIR);
				}
				(ino, st.open(ino, true, self.limits.ttl)?)
			} else {
				let home = if names::local(name) { Home::Local } else { Home::Pending };
				let mut node = Node::new(parent, name, false, home);
				node.spool = Some(self.store.create(name).map_err(local)?);
				node.dirty = home == Home::Pending;
				let ino = st.add(node);
				let fh = st.open(ino, true, self.limits.ttl)?;
				return Ok((st.attr(ino)?, fh));
			}
		};
		if truncate && let Err(e) = self.truncate(ino, 0) {
			self.release(fh);
			return Err(e);
		}
		let attr = self.state().attr(ino)?;
		Ok((attr, fh))
	}

	pub(crate) fn read(&self, fh: u64, offset: u64, size: u32) -> Result<Vec<u8>> {
		let (ino, end, file) = {
			let st = self.state();
			let ino = st.handle(fh)?.ino;
			let n = st.node(ino)?;
			let end = n.size().min(offset.saturating_add(size.into()));
			(ino, end, n.spool.as_ref().map(|s| Arc::clone(&s.file)))
		};
		let mut out = Vec::new();
		if let Some(file) = file {
			out.resize(end.saturating_sub(offset) as usize, 0);
			let mut n = 0;
			while n < out.len() {
				match file.read_at(&mut out[n..], offset + n as u64).map_err(local)? {
					0 => break,
					more => n += more,
				}
			}
			out.truncate(n);
			return Ok(out);
		}
		let mut at = offset;
		while at < end {
			let block = self.block(ino, at / self.limits.block, Class::Work)?;
			let from = (at % self.limits.block) as usize;
			let to = block.len().min(from + (end - at) as usize);
			let part = block.get(from..to).unwrap_or_default();
			if part.is_empty() {
				break;
			}
			out.extend_from_slice(part);
			at += part.len() as u64;
		}
		Ok(out)
	}

	/// Fetch the next block for a reader that goes from one to the next. Runs after the reader has its answer.
	pub(crate) fn read_ahead(&self, fh: u64, offset: u64, size: u32) {
		let (ino, next) = {
			let mut st = self.state();
			let Some(h) = st.handles.get_mut(&fh) else { return };
			let index = offset.saturating_add(size.into()).saturating_sub(1) / self.limits.block;
			let sequential = index == h.block + 1;
			h.block = index;
			if !sequential || h.ahead == index + 1 {
				return;
			}
			h.ahead = index + 1;
			let ino = h.ino;
			let more = |n: &Node| n.spool.is_none() && (index + 1).saturating_mul(self.limits.block) < n.size;
			if !st.nodes.get(&ino).is_some_and(more) {
				return;
			}
			(ino, index + 1)
		};
		// The reader asks itself when this fails.
		let _ = self.block(ino, next, Class::Ahead);
	}

	pub(crate) fn write(&self, fh: u64, offset: u64, bytes: &[u8]) -> Result<u32> {
		let written = u32::try_from(bytes.len()).map_err(|_| libc::EINVAL)?;
		let end = offset.checked_add(written.into()).ok_or(libc::EFBIG)?;
		let ino = {
			let st = self.state();
			let h = st.handle(fh)?;
			if !h.write {
				return Err(libc::EBADF);
			}
			h.ino
		};
		let file = self.spooled(ino, u64::MAX)?;
		let len = self.state().node(ino)?.size();
		let room = self.store.room(end.saturating_sub(len));
		let written_here = room.and_then(|()| file.write_all_at(bytes, offset));
		let mut st = self.state();
		let n = st.node_mut(ino)?;
		if let Err(e) = written_here {
			n.broken = n.dirty;
			return Err(local(e));
		}
		if let Some(s) = &mut n.spool {
			s.len = s.len.max(end);
		}
		n.changed();
		Ok(written)
	}

	/// A write to a file opened with `O_APPEND`: the kernel leaves the place to the file system.
	pub(crate) fn append(&self, fh: u64, bytes: &[u8]) -> Result<u32> {
		let ino = self.state().handle(fh)?.ino;
		self.spooled(ino, u64::MAX)?;
		let end = self.state().node(ino)?.size();
		self.write(fh, end, bytes)
	}

	/// `close` of one copy of a handle.
	pub(crate) fn close(&self, fh: u64) -> Result<()> {
		if self.emptied(fh) { Ok(()) } else { self.flush(fh) }
	}

	/// Upload what a writer changed and report how that went.
	pub(crate) fn flush(&self, fh: u64) -> Result<()> {
		let ino = {
			let st = self.state();
			let h = st.handle(fh)?;
			if !h.write || !st.needs_upload(h.ino) {
				return Ok(());
			}
			h.ino
		};
		self.save(ino)
	}

	/// Whether this is the first close of a file that was only emptied. For `COMMAND > FILE` a shell closes one of two
	/// handles before the command writes; the old file stays until the next close, or the release.
	fn emptied(&self, fh: u64) -> bool {
		let mut st = self.state();
		let Ok(ino) = st.handle(fh).map(|h| h.ino) else {
			return false;
		};
		let empty = st
			.node(ino)
			.is_ok_and(|n| n.home == Home::Console && n.dirty && n.size > 0 && n.size() == 0);
		let first = st
			.handles
			.get_mut(&fh)
			.is_some_and(|h| !std::mem::replace(&mut h.closed, true));
		empty && first
	}

	/// The last close of a handle. Uploads what no `flush` did (writes through `mmap`), and keeps what the console
	/// did not take. The kernel sends it late: a next writer may have cut the file by then, and uploads it itself.
	pub(crate) fn release(&self, fh: u64) {
		let (ino, upload) = {
			let mut st = self.state();
			let Some(h) = st.handles.remove(&fh) else { return };
			let mut last = false;
			if let Some(n) = st.nodes.get_mut(&h.ino).filter(|_| h.write) {
				n.writers = n.writers.saturating_sub(1);
				last = n.writers == 0 && !n.failed;
			}
			(h.ino, last && st.needs_upload(h.ino))
		};
		if upload {
			// A failure is logged, and the contents go to the recovery folder below.
			let _ = self.save(ino);
		}
		let lost = self.state().close(ino);
		if let Some((path, mut spool)) = lost {
			self.store.keep(&path, &mut spool);
		}
	}

	pub(crate) fn opendir(&self, ino: u64) -> Result<u64> {
		self.listed(ino, |st| {
			let n = st.node(ino)?;
			let item = |ino, is_dir, name: &str| Item {
				ino,
				is_dir,
				name: name.to_owned(),
			};
			let mut items = vec![item(ino, true, "."), item(n.parent, true, "..")];
			items.extend(
				n.children
					.iter()
					.filter_map(|(name, &c)| Some(item(c, st.nodes.get(&c)?.is_dir, name))),
			);
			let fh = st.next_fh;
			st.next_fh += 1;
			st.dirs.insert(fh, items);
			Ok(fh)
		})
	}

	/// Entries of an open folder from `offset` on: inode, next offset, folder, name. `add` returns `true` when the
	/// reply is full.
	pub(crate) fn readdir(
		&self,
		fh: u64,
		offset: u64,
		mut add: impl FnMut(u64, u64, bool, &str) -> bool,
	) -> Result<()> {
		let st = self.state();
		let items = st.dirs.get(&fh).ok_or(libc::EBADF)?;
		let skip = usize::try_from(offset).unwrap_or(usize::MAX);
		for (i, item) in items.iter().enumerate().skip(skip) {
			if add(item.ino, i as u64 + 1, item.is_dir, &item.name) {
				break;
			}
		}
		Ok(())
	}

	pub(crate) fn releasedir(&self, fh: u64) {
		self.state().dirs.remove(&fh);
	}

	pub(crate) fn mkdir(&self, parent: u64, name: &OsStr) -> Result<Attr> {
		let mut turn = self.work()?;
		self.list(&mut turn, parent)?;
		let path = {
			let st = self.state();
			let path = st.target(parent, name)?;
			if st.child(parent, path.name()).is_some() || st.twin(parent, path.name(), 0) {
				return Err(libc::EEXIST);
			}
			path
		};
		let result = turn.run(|v| v.mkdir(&path));
		let mut st = self.state();
		if let Err(e) = result {
			st.stale(parent);
			return Err(failed("create folder", &path, &e));
		}
		let mut node = Node::new(parent, path.name(), true, Home::Console);
		node.listed = Some(Instant::now());
		let ino = st.add(node);
		st.attr(ino)
	}

	/// Delete a file, or with `dir` an empty folder.
	pub(crate) fn remove(&self, parent: u64, name: &OsStr, dir: bool) -> Result<()> {
		let name = name.to_str().ok_or(libc::ENOENT)?;
		let mut turn = self.work()?;
		self.list(&mut turn, parent)?;
		let ino = {
			let mut st = self.state();
			let ino = st.child(parent, name).ok_or(libc::ENOENT)?;
			let n = st.node(ino)?;
			match (n.is_dir, dir) {
				(true, false) => return Err(libc::EISDIR),
				(false, true) => return Err(libc::ENOTDIR),
				_ => {}
			}
			if n.home != Home::Console {
				st.unlink(ino);
				return Ok(());
			}
			ino
		};
		if dir {
			self.empty(&mut turn, ino)?;
		}
		let path = self.state().path(ino)?;
		let result = turn.run(|v| v.remove(&path));
		let mut st = self.state();
		if let Err(e) = result {
			st.stale(parent);
			st.stale(ino);
			return Err(failed("delete", &path, &e));
		}
		st.unlink(ino);
		Ok(())
	}

	/// Fail unless a folder is empty, temporary files here counted.
	fn empty(&self, turn: &mut Turn<'_>, dir: u64) -> Result<()> {
		self.list(turn, dir)?;
		if self.state().node(dir)?.children.is_empty() {
			Ok(())
		} else {
			Err(libc::ENOTEMPTY)
		}
	}

	pub(crate) fn rename(
		&self,
		parent: u64,
		name: &OsStr,
		new_parent: u64,
		new_name: &OsStr,
		no_replace: bool,
	) -> Result<()> {
		{
			let st = self.state();
			if st.path(parent)?.partition() != st.path(new_parent)?.partition() {
				return Err(libc::EXDEV);
			}
		}
		let mut turn = self.work()?;
		self.list(&mut turn, parent)?;
		self.list(&mut turn, new_parent)?;
		let (src, dst, to) = {
			let st = self.state();
			let src = name.to_str().and_then(|n| st.child(parent, n)).ok_or(libc::ENOENT)?;
			let to = st.target(new_parent, new_name)?;
			let dst = st.child(new_parent, to.name());
			if dst == Some(src) {
				return Ok(());
			}
			if no_replace && dst.is_some() || st.twin(new_parent, to.name(), src) {
				return Err(libc::EEXIST);
			}
			(src, dst, to)
		};
		let is_dir = self.state().node(src)?.is_dir;
		let result = if is_dir {
			self.rename_dir(&mut turn, src, dst, new_parent, &to)
		} else {
			self.rename_file(&mut turn, src, dst, &to)
		};
		let mut st = self.state();
		match result {
			Ok(()) => {
				if let Some(dst) = dst {
					st.unlink(dst);
				}
				st.move_node(src, new_parent, to.name());
			}
			Err(_) => {
				st.stale(parent);
				st.stale(new_parent);
			}
		}
		result
	}

	fn rename_dir(&self, turn: &mut Turn<'_>, src: u64, dst: Option<u64>, parent: u64, to: &VitaPath) -> Result<()> {
		let from = {
			let st = self.state();
			if st.is_within(parent, src) {
				return Err(libc::EINVAL);
			}
			if let Some(d) = dst
				&& !st.node(d)?.is_dir
			{
				return Err(libc::ENOTDIR);
			}
			st.path(src)?
		};
		// A folder may take the place of an empty one, which the console does not do by itself.
		if let Some(d) = dst {
			self.empty(turn, d)?;
			turn.run(|v| v.remove(to)).map_err(|e| failed("delete", to, &e))?;
		}
		turn.run(|v| v.rename(&from, to))
			.map_err(|e| failed("rename", &from, &e))
	}

	fn rename_file(&self, turn: &mut Turn<'_>, src: u64, dst: Option<u64>, to: &VitaPath) -> Result<()> {
		let (home, replaced, mut new) = {
			let st = self.state();
			let dst = dst.map(|d| st.node(d)).transpose()?;
			if dst.is_some_and(|d| d.is_dir) {
				return Err(libc::EISDIR);
			}
			(st.node(src)?.home, dst.map(|d| d.home), dst.is_none_or(|d| d.new))
		};
		match home {
			// Uploaded later, under the new name.
			Home::Pending => {
				self.state().node_mut(src)?.new = new;
				Ok(())
			}
			Home::Local if names::local(to.name()) && replaced != Some(Home::Console) => Ok(()),
			// The usual end of a save or a download.
			Home::Local => loop {
				let (file, len, version) = {
					let st = self.state();
					let n = st.node(src)?;
					let spool = n.spool.as_ref().ok_or(libc::EIO)?;
					(Arc::clone(&spool.file), spool.len, n.version)
				};
				turn.until = Instant::now() + self.limits.save_wait;
				self.send(turn, to, &file, len, new)?;
				new = false;
				let mut st = self.state();
				// A writer that closed meanwhile had nothing to upload yet, and nobody else will.
				if st.node(src).is_ok_and(|n| n.version != version && n.writers == 0) {
					continue;
				}
				st.saved(src, len, version);
				return Ok(());
			},
			Home::Console => {
				let from = self.state().path(src)?;
				let result = turn.run(|v| {
					if replaced == Some(Home::Console) {
						v.replace(&from, to)
					} else {
						v.rename(&from, to)
					}
				});
				result.map_err(|e| failed("rename", &from, &e))
			}
		}
	}

	/// The mount ends: move what exists only on this computer to the recovery folder. Open files go on.
	pub(crate) fn rescue(&self) {
		self.ended.store(true, Ordering::Relaxed);
		let mut st = self.state();
		let unsaved: Vec<_> = st
			.nodes
			.iter()
			.filter(|(_, n)| n.unsaved())
			.filter_map(|(&ino, _)| Some((ino, st.recovery_path(ino)?)))
			.collect();
		for (ino, path) in unsaved {
			if let Some(spool) = st.nodes.get_mut(&ino).and_then(|n| n.spool.as_mut()) {
				self.store.keep(&path, spool);
			}
		}
	}
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
