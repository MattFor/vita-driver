//! A simulated console: files in memory, behind the same protocols as VitaCompanion.

mod memory;
pub mod net;
mod state;
pub mod usb;

pub use memory::Memory;
pub use state::{Console, Node, PICTURE, State, code};
