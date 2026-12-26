//! Who a request comes from, so that a wait for the console ends when that program is told to stop. FUSE's own
//! interrupt also comes for harmless signals such as a resized terminal, so the mount looks at `/proc` instead.

use std::cell::Cell;
use std::io::ErrorKind;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use vita_link::Cancel;

/// SIGHUP, SIGINT, SIGQUIT, SIGKILL and SIGTERM: closing a terminal, Ctrl+C, `kill`.
const STOP_SIGNALS: u64 = (1 << 0) | (1 << 1) | (1 << 2) | (1 << 8) | (1 << 14);

/// How often a running upload looks: each look reads `/proc`.
const EVERY: Duration = Duration::from_millis(100);

thread_local! {
	/// The thread that sent the request this thread serves; 0 for none.
	static PID: Cell<u32> = const { Cell::new(0) };
}

/// Record the sender of the request this thread serves now.
pub(crate) fn set(pid: u32) {
	PID.with(|p| p.set(pid));
}

/// Whether the sender of this thread's request was told to stop.
pub(crate) fn stopping() -> bool {
	told_to_stop(PID.with(Cell::get))
}

/// [`stopping`] for a transfer.
pub(crate) fn check() -> Cancel {
	let pid = PID.with(Cell::get);
	let looked = Mutex::new(Instant::now());
	Arc::new(move || {
		let mut looked = looked.lock().unwrap_or_else(PoisonError::into_inner);
		if looked.elapsed() < EVERY {
			return false;
		}
		*looked = Instant::now();
		told_to_stop(pid)
	})
}

/// Whether thread `pid` has a stop signal pending (it waits in our request, so nothing is delivered), or has ended:
/// a read-ahead of the kernel carries the pid of a reader that may be gone.
fn told_to_stop(pid: u32) -> bool {
	if pid == 0 {
		return false;
	}
	let status = match std::fs::read_to_string(format!("/proc/{pid}/status")) {
		Ok(s) => s,
		Err(e) => return e.kind() == ErrorKind::NotFound,
	};
	let field = |key: &str| status.lines().find_map(|l| l.strip_prefix(key)).map(str::trim);
	let mask = |key: &str| field(key).and_then(|v| u64::from_str_radix(v, 16).ok()).unwrap_or(0);
	field("State:").is_some_and(|s| s.starts_with(['Z', 'X']))
		|| (mask("SigPnd:") | mask("ShdPnd:")) & !mask("SigBlk:") & STOP_SIGNALS != 0
}

/// A stopped process: a signal sent to it stays pending, as for one that waits in a FUSE request.
#[cfg(test)]
pub(crate) struct Stopped(std::process::Child);

#[cfg(test)]
impl Stopped {
	pub(crate) fn new() -> Self {
		let s = Self(std::process::Command::new("sleep").arg("30").spawn().unwrap());
		s.kill("-STOP");
		s
	}

	pub(crate) fn pid(&self) -> u32 {
		self.0.id()
	}

	pub(crate) fn kill(&self, signal: &str) {
		let status = std::process::Command::new("kill")
			.args([signal, &self.pid().to_string()])
			.status();
		assert!(status.unwrap().success());
	}
}

#[cfg(test)]
impl Drop for Stopped {
	fn drop(&mut self) {
		let _ = self.0.kill();
		let _ = self.0.wait();
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn sees_a_pending_stop_signal_and_an_ended_sender() {
		let p = Stopped::new();
		assert!(!told_to_stop(p.pid()));
		p.kill("-WINCH");
		assert!(!told_to_stop(p.pid()), "only stop signals count");
		p.kill("-TERM");
		assert!(told_to_stop(p.pid()));
		let pid = p.pid();
		drop(p);
		assert!(told_to_stop(pid));
		assert!(!told_to_stop(0) && !told_to_stop(std::process::id()));
	}
}
