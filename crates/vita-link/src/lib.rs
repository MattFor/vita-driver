//! Files, commands and input on a PlayStation Vita that runs [VitaCompanion], over its USB serial port or Wi-Fi.
//!
//! [`Vita`] is what a program uses. [`Device`] implements it on any [`Transport`] and keeps the safety rules in one
//! place: which partitions exist for a host, which paths are system files, and how a file is replaced so that a cut
//! cable never costs the old copy.
//!
//! [VitaCompanion]: https://github.com/devnoname120/vitacompanion

pub mod command;
mod device;
mod error;
pub mod net;
pub mod ops;
pub mod path;
#[cfg(feature = "sim")]
pub mod sim;
mod transport;
mod types;
pub mod usb;

pub use command::{Command, TitleId};
pub use device::Device;
pub use error::{Error, Result};
pub use path::VitaPath;
pub use transport::Transport;
pub use types::{Access, Cancel, Entry, Info, Link, Progress, Verify, Vita, WriteOptions};
