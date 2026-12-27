//! `vitad`, the daemon that owns the connection to a PlayStation Vita, and its client.
//!
//! VitaCompanion serves one program at a time over USB. The daemon holds that connection, mounts the console as a drive
//! and lets several programs use it by turns over a Unix socket.
//!
//! A program calls [`connect`] and gets a [`vita_link::Vita`]: through the daemon when it listens, else straight from
//! the console. On Windows there is no daemon, and it is always the console.
//!
//! ```no_run
//! let mut vita = vitad::connect(None)?;
//! let names = vita.list(&"ux0:data".parse()?)?.into_iter().map(|e| e.name);
//! println!("{}", names.collect::<Vec<_>>().join("\n"));
//! # Ok::<(), vita_link::Error>(())
//! ```
//!
//! With the default feature `daemon` the crate also holds the daemon itself, for the `vitad` program; that part is not
//! a stable API. Clients use `default-features = false`.

mod bus;
#[doc(hidden)]
pub mod proto;
#[cfg(feature = "sim")]
#[doc(hidden)]
pub mod sim;

#[cfg(unix)]
mod client;
#[cfg(all(unix, feature = "daemon"))]
#[doc(hidden)]
pub mod daemon;
#[cfg(unix)]
mod socket;

#[cfg(unix)]
pub use client::Client;
pub use proto::{ConsoleStatus, FailedUpload, Status};
use vita_link::{Cancel, Result, Vita};

/// Connect to a console: `None` is the only one on USB, else a serial device (`/dev/ttyACM0`, `COM3`) or a host name or
/// address for Wi-Fi.
///
/// It goes through the daemon when that listens, else to the console directly. A daemon that listens but fails is an
/// error, never a reason to go around it.
pub fn connect(target: Option<&str>) -> Result<Box<dyn Vita>> {
	connect_with(target, None)
}

/// The same, and [`vita_link::Error::Cancelled`] soon after `cancel` says so, while a console on USB does not answer.
pub fn connect_with(target: Option<&str>, cancel: Option<Cancel>) -> Result<Box<dyn Vita>> {
	let target = target.map(bus::spelling);
	#[cfg(unix)]
	if let Some(client) = Client::find(target.as_deref(), cancel.clone())? {
		return Ok(Box::new(client));
	}
	bus::direct(target.as_deref(), cancel)
}

/// What the daemon does at the moment; `None` when it does not run.
pub fn status() -> Result<Option<Status>> {
	#[cfg(unix)]
	return Client::status();
	#[cfg(not(unix))]
	Ok(None)
}
