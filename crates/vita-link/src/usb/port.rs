//! Finding the console on USB, and its serial port.

use std::io::ErrorKind;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use futures_core::Stream;
use nusb::hotplug::{HotplugEvent, HotplugWatch};
use nusb::{DeviceInfo, MaybeFuture};
use serial2::SerialPort;

use super::Pipe;
use crate::error::{Error, Result};

const SONY: u16 = 0x054C;

/// What a console on USB is doing. Only the first two have a serial port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
	/// VitaCompanion after `usb on`.
	Companion,
	/// vitastream, whose serial port VitaCompanion shares.
	Vitastream,
	/// vitastream without a serial port: older than 2.4, its build for OBS, or `serial=off`.
	VitastreamOnly,
	/// The stock mode for Content Manager. `usb on` has to be sent over Wi-Fi first.
	ContentManager,
}

/// A console on USB.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Port {
	/// What it is doing.
	pub mode: Mode,
	/// The serial device: `/dev/ttyACM0`, `/dev/cu.usbmodemVCOMPUSB1` or `COM3`. `None` when the mode has none, and for
	/// a moment after the cable was plugged in.
	pub path: Option<String>,
}

/// The consoles on USB. Opens none of them, so it is safe while another program uses one.
pub fn ports() -> Result<Vec<Port>> {
	let devices = nusb::list_devices()
		.wait()
		.map_err(|e| std::io::Error::other(format!("the USB devices cannot be listed: {e}")))?;
	Ok(devices.filter_map(|d| console(&d)).collect())
}

fn console(device: &DeviceInfo) -> Option<Port> {
	let serial = |i: &nusb::InterfaceInfo| i.interface_number() == 4 && i.class() == 2;
	let (mode, interface) = match (device.vendor_id(), device.product_id()) {
		(SONY, 0x1338) => (Mode::Companion, Some(0)),
		(SONY, 0x1337) if device.interfaces().any(serial) => (Mode::Vitastream, Some(4)),
		(SONY, 0x1337) => (Mode::VitastreamOnly, None),
		(SONY, 0x04E4) => (Mode::ContentManager, None),
		_ => return None,
	};
	Some(Port {
		mode,
		path: interface.and_then(|i| tty(device, i)),
	})
}

/// The serial device of an interface.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn tty(device: &DeviceInfo, interface: u8) -> Option<String> {
	let device = device.sysfs_path();
	let folder = format!("{}:1.{interface}/tty", device.file_name()?.to_str()?);
	let tty = std::fs::read_dir(device.join(folder)).ok()?.flatten().next()?;
	Some(format!("/dev/{}", tty.file_name().to_str()?))
}

/// The serial device of an interface. macOS names it after the serial number, which is the same on every console.
#[cfg(target_os = "macos")]
fn tty(_: &DeviceInfo, interface: u8) -> Option<String> {
	let serial = if interface == 0 { "VCOMPUSB" } else { "vitastream" };
	std::fs::read_dir("/dev")
		.ok()?
		.flatten()
		.filter_map(|f| f.file_name().into_string().ok())
		.find(|n| n.starts_with("cu.usbmodem") && n.contains(serial))
		.map(|n| format!("/dev/{n}"))
}

/// The serial device of an interface. The registry keeps ports that are gone, so it must be a present one too.
#[cfg(windows)]
fn tty(device: &DeviceInfo, interface: u8) -> Option<String> {
	let part = if interface == 0 { "" } else { "&MI_04" };
	let key = format!(
		r"SYSTEM\CurrentControlSet\Enum\USB\VID_054C&PID_{:04X}{part}",
		device.product_id()
	);
	let key = windows_registry::LOCAL_MACHINE.open(key).ok()?;
	let present = SerialPort::available_ports().ok()?;
	key.keys()
		.ok()?
		.filter_map(|k| {
			let parameters = key.open(format!(r"{k}\Device Parameters")).ok()?;
			parameters.get_string("PortName").ok()
		})
		.find(|name| present.iter().any(|p| p.as_os_str() == name.as_str()))
}

/// Tells when a console may have come or gone.
pub struct Watch(HotplugWatch);

/// Watch for plugging and unplugging.
pub fn watch() -> Result<Watch> {
	let watch = nusb::watch_devices().map_err(|e| std::io::Error::other(format!("USB cannot be watched: {e}")))?;
	Ok(Watch(watch))
}

struct Unpark(Thread);

impl Wake for Unpark {
	fn wake(self: Arc<Self>) {
		self.0.unpark();
	}
}

impl Watch {
	/// Wait at most `limit` for a change, and tell whether there was one. Then ask [`ports`]; the serial device and its
	/// permissions can come a moment after the change.
	pub fn changed(&mut self, limit: Duration) -> bool {
		let end = Instant::now() + limit;
		let waker = Waker::from(Arc::new(Unpark(thread::current())));
		let mut context = Context::from_waker(&waker);
		loop {
			match Pin::new(&mut self.0).poll_next(&mut context) {
				Poll::Ready(Some(HotplugEvent::Connected(d))) if d.vendor_id() != SONY => continue,
				Poll::Ready(Some(_)) => return true,
				Poll::Ready(None) | Poll::Pending => {}
			}
			let left = end.saturating_duration_since(Instant::now());
			if left.is_zero() {
				return false;
			}
			thread::park_timeout(left);
		}
	}
}

/// Open a serial device for this program alone, in raw mode.
pub(super) fn serial(path: &str) -> Result<Box<dyn Pipe>> {
	// The speed means nothing on USB. serial2 sets raw mode before anything can be read: with echo on, the console would
	// get its own data back as wrong acknowledgements.
	let port = SerialPort::open(path, 115_200).map_err(|e| match e.kind() {
		ErrorKind::NotFound => Error::Disconnected(format!("{path} does not exist")),
		// Windows says this when another program has the port open.
		ErrorKind::PermissionDenied if cfg!(windows) => Error::Busy(format!("another program uses {path}")),
		ErrorKind::PermissionDenied => {
			Error::PermissionDenied(format!("{path}; the udev rule 70-ps-vita.rules allows it"))
		}
		ErrorKind::ResourceBusy => Error::Busy(format!("another program uses {path}")),
		_ => Error::Disconnected(format!("{path}: {e}")),
	})?;
	#[cfg(unix)]
	{
		use rustix::fs::{FlockOperation, flock};
		// The lock settles a race between two of our programs, and holds against root, whom TIOCEXCL does not stop.
		if flock(&port, FlockOperation::NonBlockingLockExclusive) == Err(rustix::io::Errno::WOULDBLOCK) {
			return Err(Error::Busy(format!("another program uses {path}")));
		}
		rustix::termios::ioctl_tiocexcl(&port).map_err(std::io::Error::from)?;
	}
	Ok(Box::new(port))
}

impl Pipe for SerialPort {
	fn set_timeout(&mut self, limit: Duration) -> std::io::Result<()> {
		self.set_read_timeout(limit)?;
		self.set_write_timeout(limit)
	}

	fn discard_output(&mut self) {
		let _ = self.discard_output_buffer();
	}
}

#[cfg(test)]
#[cfg(target_os = "linux")]
mod tests {
	use super::*;
	use std::fs::{create_dir_all, remove_dir_all, write};

	/// What `ports` makes of a device as Linux shows it in `/sys`, with the interfaces (number, class).
	fn found(product: &str, interfaces: &[(u8, &str)], tty: Option<u8>) -> Option<(Mode, Option<String>)> {
		let root = std::env::temp_dir().join(format!(
			"vita-link-{}-{product}-{}",
			std::process::id(),
			interfaces.len()
		));
		let device = root.join("3-2.1");
		create_dir_all(&device).unwrap();
		for (name, value) in [
			("busnum", "3"),
			("devnum", "7"),
			("idVendor", "054c"),
			("idProduct", product),
			("bcdDevice", "0101"),
			("version", " 2.00"),
			("bDeviceClass", "02"),
			("bDeviceSubClass", "00"),
			("bDeviceProtocol", "00"),
		] {
			write(device.join(name), format!("{value}\n")).unwrap();
		}
		for (number, class) in interfaces {
			let interface = device.join(format!("3-2.1:1.{number}"));
			create_dir_all(&interface).unwrap();
			for (name, value) in [
				("bInterfaceNumber", format!("{number:02x}")),
				("bInterfaceClass", (*class).into()),
				("bInterfaceSubClass", "02".into()),
				("bInterfaceProtocol", "00".into()),
			] {
				write(interface.join(name), format!("{value}\n")).unwrap();
			}
			if tty == Some(*number) {
				create_dir_all(interface.join("tty/ttyACM3")).unwrap();
			}
		}
		let port = console(&DeviceInfo::from_sysfs_path(&device).unwrap());
		remove_dir_all(&root).unwrap();
		port.map(|p| (p.mode, p.path))
	}

	#[test]
	fn tells_the_modes_of_a_console_apart() {
		let acm = Some("/dev/ttyACM3".to_owned());
		let own = [(0, "02"), (1, "0a")];
		assert_eq!(found("1338", &own, Some(0)), Some((Mode::Companion, acm.clone())));
		assert_eq!(found("1338", &own, None), Some((Mode::Companion, None)));
		let stream = [(0, "0e"), (1, "0e"), (2, "01"), (3, "01"), (4, "02"), (5, "0a")];
		assert_eq!(found("1337", &stream, Some(4)), Some((Mode::Vitastream, acm)));
		assert_eq!(found("1337", &stream[..4], None), Some((Mode::VitastreamOnly, None)));
		assert_eq!(found("04e4", &[(0, "06")], None), Some((Mode::ContentManager, None)));
		assert_eq!(found("09cc", &[(0, "03")], None), None);
	}
}
