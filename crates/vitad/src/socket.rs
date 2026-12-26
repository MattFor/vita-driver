//! Where the socket is, and what both sides ask the system about it.

use std::fs;
use std::io;
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};

use crate::bus::simulated;

/// The daemon's folder. A simulation has another one, so that it never meets the daemon that has the user's console.
pub fn folder() -> Option<PathBuf> {
	let name = if simulated() { "vitad-sim" } else { "vitad" };
	Some(vita_link::usb::runtime_folder()?.join(name))
}

/// The socket in the daemon's folder.
pub fn socket(folder: &Path) -> PathBuf {
	folder.join("vitad.sock")
}

/// Which file is at `path`: another one in its place has another value for as long as the first is in use.
#[cfg(feature = "daemon")]
pub fn identity(path: &Path) -> Option<(u64, u64)> {
	fs::symlink_metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

/// Refuse a folder that another user can look into, or that lies in one where another user can replace it.
pub fn check_private(folder: &Path) -> io::Result<()> {
	let me = nix::unistd::getuid().as_raw();
	for (dir, others) in [(folder.parent().unwrap_or(folder), 0o022), (folder, 0o077)] {
		let meta = fs::symlink_metadata(dir)?;
		let mode = meta.mode() & 0o7777;
		if !meta.is_dir() || meta.uid() != me || mode & others != 0 {
			return Err(io::Error::new(
				io::ErrorKind::PermissionDenied,
				format!(
					"{} must be a folder of this user alone (chmod 700), but its owner is {} and its mode {mode:04o}",
					dir.display(),
					meta.uid()
				),
			));
		}
	}
	Ok(())
}

fn look(stream: &UnixStream, events: PollFlags, limit: PollTimeout) -> PollFlags {
	let mut fds = [PollFd::new(stream.as_fd(), events)];
	loop {
		match poll(&mut fds, limit) {
			Err(Errno::EINTR) => {}
			Err(_) => return PollFlags::POLLERR,
			Ok(_) => return fds[0].revents().unwrap_or(PollFlags::POLLERR),
		}
	}
}

/// Whether the other side closed the connection, although data of it may still wait here.
pub fn hung_up(stream: &UnixStream) -> bool {
	// Linux always tells; macOS only when it is asked.
	look(stream, PollFlags::POLLHUP, PollTimeout::ZERO)
		.intersects(PollFlags::POLLHUP | PollFlags::POLLERR | PollFlags::POLLNVAL)
}

/// Whether there is something to read, or the end of the stream.
pub fn readable(stream: &UnixStream) -> bool {
	!look(stream, PollFlags::POLLIN, PollTimeout::ZERO).is_empty()
}

/// Wait without a limit for something to read; an idle connection costs nothing that way.
#[cfg(feature = "daemon")]
pub fn wait_readable(stream: &UnixStream) {
	look(stream, PollFlags::POLLIN, PollTimeout::NONE);
}

/// The user at the other end.
#[cfg(feature = "daemon")]
pub fn peer_uid(stream: &UnixStream) -> nix::Result<u32> {
	#[cfg(target_os = "linux")]
	return nix::sys::socket::getsockopt(stream, nix::sys::socket::sockopt::PeerCredentials).map(|c| c.uid());
	#[cfg(not(target_os = "linux"))]
	nix::unistd::getpeereid(stream).map(|(uid, _)| uid.as_raw())
}

#[cfg(test)]
mod tests {
	use std::io::Write;
	use std::os::unix::fs::PermissionsExt;

	use super::*;

	#[test]
	fn sees_the_other_side_go() {
		let (a, mut b) = UnixStream::pair().unwrap();
		assert!(!hung_up(&a) && !readable(&a));
		b.write_all(b"x").unwrap();
		assert!(!hung_up(&a) && readable(&a));
		drop(b);
		assert!(hung_up(&a), "although a byte still waits");
	}

	#[test]
	fn wants_a_private_folder() {
		let base = std::env::temp_dir().join(format!("vitad-private-{}", std::process::id()));
		let dir = base.join("vitad");
		fs::create_dir_all(&dir).unwrap();
		let mode = |d: &Path, m| fs::set_permissions(d, fs::Permissions::from_mode(m)).unwrap();
		mode(&base, 0o700);
		mode(&dir, 0o700);
		check_private(&dir).unwrap();
		for (open, m) in [(&base, 0o770), (&dir, 0o750)] {
			mode(open, m);
			let e = check_private(&dir).unwrap_err().to_string();
			assert!(e.contains(&format!("{m:04o}")) && e.contains("chmod 700"), "{e}");
			mode(open, 0o700);
		}
		let link = base.join("link");
		std::os::unix::fs::symlink(&dir, &link).unwrap();
		assert!(check_private(&link).is_err());
		assert!(check_private(Path::new("/")).is_err());
		fs::remove_dir_all(&base).unwrap();
	}
}
