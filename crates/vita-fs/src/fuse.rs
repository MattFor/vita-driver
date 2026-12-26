//! [`fuser::Filesystem`] over [`Core`]: unpacks requests and packs replies.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use fuser::{
	AccessFlags, CopyFileRangeFlags, Errno, FallocateFlags, FileAttr, FileHandle, FileType, Filesystem, FopenFlags,
	Generation, INodeNo, KernelConfig, LockOwner, Mode, OpenAccMode, OpenFlags, Owner, RenameFlags, ReplyAttr,
	ReplyCopyFileRange, ReplyCreate, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyLseek, ReplyOpen,
	ReplyStatfs, ReplyStatx, ReplyWrite, ReplyXattr, Request, RequestId, SecurityContext, SetAttr, StatxMask, Whence,
	WriteFlags, XattrFlags,
};
use log::warn;

use crate::caller;
use crate::core::{Attr, Core};

/// Block size that `stat` and `statfs` report.
const BLOCK: u32 = 4096;
/// Blocks that `statfs` reports as free: 1 TiB. The console tells no free space, and a file manager copies nothing to a
/// full drive. A full card shows as `ENOSPC` when the file is closed.
const FREE: u64 = (1 << 40) / BLOCK as u64;

pub(crate) struct Fuse {
	pub(crate) core: Arc<Core>,
	/// The process that opened each file handle. A program started meanwhile closes its inherited copy, and the kernel
	/// flushes then too: only the opener's own close may upload a half-written file.
	openers: Arc<Mutex<HashMap<u64, u32>>>,
	uid: u32,
	gid: u32,
}

impl Fuse {
	pub(crate) fn new(core: Arc<Core>, (uid, gid): (u32, u32)) -> Self {
		Self {
			core,
			openers: Arc::default(),
			uid,
			gid,
		}
	}

	fn ttl(&self) -> Duration {
		self.core.ttl()
	}

	/// Serve a request that may wait for the console on a thread of its own, so that requests the cache answers never
	/// queue behind slow ones.
	fn detached(&self, req: &Request, job: impl FnOnce(&Core) + Send + 'static) {
		serve(Arc::clone(&self.core), req.pid(), job);
	}

	fn entry(&self, req: &Request, reply: ReplyEntry, job: impl FnOnce(&Core) -> Result<Attr, i32> + Send + 'static) {
		let (ttl, owner) = (self.ttl(), (self.uid, self.gid));
		self.detached(req, move |core| match job(core) {
			Ok(a) => reply.entry(&ttl, &attr(&a, owner), Generation(0)),
			Err(e) => reply.error(errno(e)),
		});
	}

	fn done(&self, req: &Request, reply: ReplyEmpty, job: impl FnOnce(&Core) -> Result<(), i32> + Send + 'static) {
		self.detached(req, move |core| match job(core) {
			Ok(()) => reply.ok(),
			Err(e) => reply.error(errno(e)),
		});
	}
}

fn serve(core: Arc<Core>, pid: u32, job: impl FnOnce(&Core) + Send + 'static) {
	let slot = Arc::new((core, Mutex::new(Some(job))));
	let theirs = Arc::clone(&slot);
	let spawned = std::thread::Builder::new()
		.name("vita-fs-wait".into())
		.spawn(move || run(&theirs, pid));
	if let Err(e) = spawned {
		warn!("cannot start a thread for a request ({e}); serving it on a FUSE thread");
		run(&slot, pid);
	}
}

fn run<J: FnOnce(&Core)>((core, slot): &(Arc<Core>, Mutex<Option<J>>), pid: u32) {
	caller::set(pid);
	if let Some(job) = lock(slot).take() {
		job(core);
	}
}

fn errno(e: i32) -> Errno {
	Errno::from_i32(e)
}

/// The process of the thread that sent a request; `None` outside our PID namespace, and for a zombie, which closes
/// nothing any more.
fn process(pid: u32) -> Option<u32> {
	let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
	let field = |name| status.lines().find_map(|l| l.strip_prefix(name)).map(str::trim);
	// A program whose main thread has ended is in state Z too, but has other threads.
	if field("State:")?.starts_with('Z') && field("Threads:")? == "1" {
		return None;
	}
	field("Tgid:")?.parse().ok()
}

fn attr(a: &Attr, (uid, gid): (u32, u32)) -> FileAttr {
	let (kind, perm) = if a.is_dir {
		(FileType::Directory, 0o755)
	} else {
		(FileType::RegularFile, 0o644)
	};
	FileAttr {
		ino: INodeNo(a.ino),
		size: a.size,
		blocks: a.size.div_ceil(512),
		atime: a.time,
		mtime: a.time,
		ctime: a.time,
		crtime: a.time,
		kind,
		perm: if a.read_only { perm & 0o555 } else { perm },
		nlink: 1,
		uid,
		gid,
		rdev: 0,
		blksize: BLOCK,
		flags: 0,
	}
}

impl Filesystem for Fuse {
	fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> io::Result<()> {
		// The kernel allows 1 MiB at most for a user's own mount.
		let _ = config.set_max_write(1 << 20);
		Ok(())
	}

	/// The last user of a detached mount left.
	fn destroy(&self) {
		self.core.rescue();
	}

	/// A wait looks at its sender's signals itself (see [`caller`]).
	fn interrupt(&self, _req: &Request, _request: RequestId) -> Result<(), Errno> {
		Err(Errno::ENOSYS)
	}

	fn lookup(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
		let name = name.to_owned();
		self.entry(req, reply, move |core| core.lookup(parent.0, &name));
	}

	fn getattr(&self, req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
		let (ttl, owner) = (self.ttl(), (self.uid, self.gid));
		self.detached(req, move |core| match core.getattr(ino.0) {
			Ok(a) => reply.attr(&ttl, &attr(&a, owner)),
			Err(e) => reply.error(errno(e)),
		});
	}

	/// The kernel uses `getattr` then.
	fn statx(&self, _req: &Request, _ino: INodeNo, _fh: Option<FileHandle>, _mask: StatxMask, reply: ReplyStatx) {
		reply.error(Errno::ENOSYS);
	}

	/// Only the size: the console stores no modes, owners or times of ours, and `cp -p` or `tar` must not fail.
	fn setattr(
		&self,
		req: &Request,
		ino: INodeNo,
		changes: SetAttr,
		_fh: Option<FileHandle>,
		_kill_suid_gid: bool,
		reply: ReplyAttr,
	) {
		let (ttl, owner) = (self.ttl(), (self.uid, self.gid));
		self.detached(req, move |core| {
			let cut = changes.size.map_or(Ok(()), |size| core.truncate(ino.0, size));
			match cut.and_then(|()| core.getattr(ino.0)) {
				Ok(a) => reply.attr(&ttl, &attr(&a, owner)),
				Err(e) => reply.error(errno(e)),
			}
		});
	}

	fn mknod(
		&self,
		req: &Request,
		parent: INodeNo,
		name: &OsStr,
		kind: FileType,
		_mode: Mode,
		_umask: Mode,
		_rdev: u32,
		_owner: Owner,
		_security_contexts: &[SecurityContext<'_>],
		reply: ReplyEntry,
	) {
		if kind != FileType::RegularFile {
			return reply.error(Errno::EPERM);
		}
		let name = name.to_owned();
		self.entry(req, reply, move |core| {
			let (attr, fh) = core.create(parent.0, &name, true, false)?;
			let saved = core.flush(fh);
			core.release(fh);
			saved.map(|()| attr)
		});
	}

	fn mkdir(
		&self,
		req: &Request,
		parent: INodeNo,
		name: &OsStr,
		_mode: Mode,
		_umask: Mode,
		_owner: Owner,
		_security_contexts: &[SecurityContext<'_>],
		reply: ReplyEntry,
	) {
		let name = name.to_owned();
		self.entry(req, reply, move |core| core.mkdir(parent.0, &name));
	}

	fn unlink(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
		let name = name.to_owned();
		self.done(req, reply, move |core| core.remove(parent.0, &name, false));
	}

	fn rmdir(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
		let name = name.to_owned();
		self.done(req, reply, move |core| core.remove(parent.0, &name, true));
	}

	fn symlink(
		&self,
		_req: &Request,
		_parent: INodeNo,
		_name: &OsStr,
		_target: &Path,
		_owner: Owner,
		_security_contexts: &[SecurityContext<'_>],
		reply: ReplyEntry,
	) {
		reply.error(Errno::EPERM);
	}

	fn rename(
		&self,
		req: &Request,
		parent: INodeNo,
		name: &OsStr,
		newparent: INodeNo,
		newname: &OsStr,
		flags: RenameFlags,
		_owner: Option<Owner>,
		reply: ReplyEmpty,
	) {
		if !(flags - RenameFlags::RENAME_NOREPLACE).is_empty() {
			return reply.error(Errno::EINVAL);
		}
		let keep = flags.contains(RenameFlags::RENAME_NOREPLACE);
		let (name, newname) = (name.to_owned(), newname.to_owned());
		self.done(req, reply, move |core| {
			core.rename(parent.0, &name, newparent.0, &newname, keep)
		});
	}

	fn link(&self, _req: &Request, _ino: INodeNo, _newparent: INodeNo, _newname: &OsStr, reply: ReplyEntry) {
		reply.error(Errno::EPERM);
	}

	fn open(&self, req: &Request, ino: INodeNo, flags: OpenFlags, _kill_suid_gid: bool, reply: ReplyOpen) {
		// GIO, so every GTK file manager, opens each file this way to guess its type, which would fetch the start of all
		// of them. On EACCES it goes by the name. Backup programs that use the flag try again without it.
		if flags.0 & libc::O_NOATIME != 0 && self.core.unread(ino.0) {
			return reply.error(Errno::EACCES);
		}
		let (openers, pid) = (Arc::clone(&self.openers), req.pid());
		self.detached(req, move |core| {
			match core.open(ino.0, flags.acc_mode() != OpenAccMode::O_RDONLY) {
				Ok(fh) => {
					opened(&openers, pid, fh);
					reply.opened(FileHandle(fh), FopenFlags::empty());
				}
				Err(e) => reply.error(errno(e)),
			}
		});
	}

	fn read(
		&self,
		req: &Request,
		_ino: INodeNo,
		fh: FileHandle,
		offset: u64,
		size: u32,
		_flags: OpenFlags,
		_lock_owner: Option<LockOwner>,
		reply: ReplyData,
	) {
		self.detached(req, move |core| match core.read(fh.0, offset, size) {
			Ok(data) => {
				reply.data(&data);
				core.read_ahead(fh.0, offset, size);
			}
			Err(e) => reply.error(errno(e)),
		});
	}

	fn write(
		&self,
		req: &Request,
		_ino: INodeNo,
		fh: FileHandle,
		offset: u64,
		data: &[u8],
		_write_flags: WriteFlags,
		flags: OpenFlags,
		_lock_owner: Option<LockOwner>,
		reply: ReplyWrite,
	) {
		let data = data.to_vec();
		let append = flags.0 & libc::O_APPEND != 0;
		self.detached(req, move |core| {
			let written = if append {
				core.append(fh.0, &data)
			} else {
				core.write(fh.0, offset, &data)
			};
			match written {
				Ok(n) => reply.written(n),
				Err(e) => reply.error(errno(e)),
			}
		});
	}

	fn flush(&self, req: &Request, _ino: INodeNo, fh: FileHandle, _lock_owner: LockOwner, reply: ReplyEmpty) {
		let opener = lock(&self.openers).get(&fh.0).copied();
		// Nobody hears of a failure when the opener has ended.
		if opener.is_some_and(|o| process(req.pid()).is_some_and(|p| p != o) && process(o).is_some()) {
			// The opener's close uploads, or the release.
			return reply.ok();
		}
		self.done(req, reply, move |core| core.close(fh.0));
	}

	fn release(
		&self,
		_req: &Request,
		_ino: INodeNo,
		fh: FileHandle,
		_flags: OpenFlags,
		_lock_owner: Option<LockOwner>,
		_flush: bool,
		reply: ReplyEmpty,
	) {
		lock(&self.openers).remove(&fh.0);
		// Saves changes that nobody else will, so no signal ends it.
		serve(Arc::clone(&self.core), 0, move |core| {
			core.release(fh.0);
			reply.ok();
		});
	}

	fn fsync(&self, req: &Request, _ino: INodeNo, fh: FileHandle, _datasync: bool, reply: ReplyEmpty) {
		self.done(req, reply, move |core| core.flush(fh.0));
	}

	fn opendir(&self, req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
		self.detached(req, move |core| match core.opendir(ino.0) {
			Ok(fh) => reply.opened(FileHandle(fh), FopenFlags::empty()),
			Err(e) => reply.error(errno(e)),
		});
	}

	fn readdir(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, offset: u64, mut reply: ReplyDirectory) {
		let listed = self.core.readdir(fh.0, offset, |ino, next, is_dir, name| {
			let kind = if is_dir {
				FileType::Directory
			} else {
				FileType::RegularFile
			};
			reply.add(INodeNo(ino), next, kind, name)
		});
		match listed {
			Ok(()) => reply.ok(),
			Err(e) => reply.error(errno(e)),
		}
	}

	fn releasedir(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, _flags: OpenFlags, reply: ReplyEmpty) {
		self.core.releasedir(fh.0);
		reply.ok();
	}

	fn fsyncdir(&self, _req: &Request, _ino: INodeNo, _fh: FileHandle, _datasync: bool, reply: ReplyEmpty) {
		reply.ok();
	}

	/// Never asks the console: programs call it all the time, also while the console is gone.
	fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
		reply.statfs(FREE, FREE, FREE, 0, 0, BLOCK, 255, BLOCK);
	}

	fn access(&self, _req: &Request, ino: INodeNo, mask: AccessFlags, reply: ReplyEmpty) {
		if mask.contains(AccessFlags::W_OK)
			&& let Err(e) = self.core.writable(ino.0)
		{
			return reply.error(errno(e));
		}
		reply.ok();
	}

	fn create(
		&self,
		req: &Request,
		parent: INodeNo,
		name: &OsStr,
		_mode: Mode,
		_umask: Mode,
		flags: OpenFlags,
		_kill_suid_gid: bool,
		_owner: Owner,
		_security_contexts: &[SecurityContext<'_>],
		reply: ReplyCreate,
	) {
		let (exclusive, truncate) = (flags.0 & libc::O_EXCL != 0, flags.0 & libc::O_TRUNC != 0);
		let (name, openers, pid) = (name.to_owned(), Arc::clone(&self.openers), req.pid());
		let (ttl, owner) = (self.ttl(), (self.uid, self.gid));
		self.detached(req, move |core| {
			match core.create(parent.0, &name, exclusive, truncate) {
				Ok((a, fh)) => {
					opened(&openers, pid, fh);
					reply.created(
						&ttl,
						&attr(&a, owner),
						Generation(0),
						FileHandle(fh),
						FopenFlags::empty(),
					);
				}
				Err(e) => reply.error(errno(e)),
			}
		});
	}

	// What the drive does not have. On ENOSYS the kernel does not ask again, and does the work itself where it can;
	// fuser's own answers log a warning each.

	fn setxattr(
		&self,
		_req: &Request,
		_ino: INodeNo,
		_name: &OsStr,
		_value: &[u8],
		_flags: XattrFlags,
		_position: u32,
		_kill_sgid: bool,
		reply: ReplyEmpty,
	) {
		reply.error(Errno::ENOSYS);
	}

	fn getxattr(&self, _req: &Request, _ino: INodeNo, _name: &OsStr, _size: u32, reply: ReplyXattr) {
		reply.error(Errno::ENOSYS);
	}

	fn listxattr(&self, _req: &Request, _ino: INodeNo, _size: u32, reply: ReplyXattr) {
		reply.error(Errno::ENOSYS);
	}

	fn removexattr(&self, _req: &Request, _ino: INodeNo, _name: &OsStr, reply: ReplyEmpty) {
		reply.error(Errno::ENOSYS);
	}

	fn fallocate(
		&self,
		_req: &Request,
		_ino: INodeNo,
		_fh: FileHandle,
		_offset: u64,
		_length: u64,
		_mode: FallocateFlags,
		reply: ReplyEmpty,
	) {
		reply.error(Errno::ENOSYS);
	}

	fn lseek(&self, _req: &Request, _ino: INodeNo, _fh: FileHandle, _offset: u64, _whence: Whence, reply: ReplyLseek) {
		reply.error(Errno::ENOSYS);
	}

	fn copy_file_range(
		&self,
		_req: &Request,
		_ino_in: INodeNo,
		_fh_in: FileHandle,
		_offset_in: u64,
		_ino_out: INodeNo,
		_fh_out: FileHandle,
		_offset_out: u64,
		_len: u64,
		_flags: CopyFileRangeFlags,
		reply: ReplyCopyFileRange,
	) {
		reply.error(Errno::ENOSYS);
	}

	fn tmpfile(
		&self,
		_req: &Request,
		_parent: INodeNo,
		_mode: Mode,
		_umask: Mode,
		_flags: OpenFlags,
		_kill_suid_gid: bool,
		_owner: Owner,
		_security_contexts: &[SecurityContext<'_>],
		reply: ReplyCreate,
	) {
		reply.error(Errno::ENOSYS);
	}
}

fn opened(openers: &Mutex<HashMap<u64, u32>>, pid: u32, fh: u64) {
	if let Some(p) = process(pid) {
		lock(openers).insert(fh, p);
	}
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
	m.lock().unwrap_or_else(PoisonError::into_inner)
}
