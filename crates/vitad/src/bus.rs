//! Where consoles come from: USB and Wi-Fi, or the simulated one.

use vita_link::net::Net;
use vita_link::usb::{self, Usb};
use vita_link::{Cancel, Device, Error, Result, Vita};

/// Finds and opens consoles. Tests put a simulated one in its place.
pub trait Bus: Send + Sync {
	/// The addresses of the consoles on the cable that can be opened, e.g. `/dev/ttyACM0`.
	fn ports(&self) -> Result<Vec<String>>;

	/// Open the console at a serial device or network address. `cancel` ends the wait for a console on USB.
	fn open(&self, address: &str, cancel: Option<Cancel>) -> Result<Box<dyn Vita>>;

	/// Why [`Bus::ports`] is empty.
	fn missing(&self) -> Error {
		nothing()
	}
}

fn nothing() -> Error {
	Error::Disconnected("no console on USB; connect the cable, or name the console's address for Wi-Fi".into())
}

/// The computer's USB and network.
struct Real;

impl Bus for Real {
	fn ports(&self) -> Result<Vec<String>> {
		Ok(usb::ports()?.into_iter().filter_map(|p| p.path).collect())
	}

	fn open(&self, address: &str, cancel: Option<Cancel>) -> Result<Box<dyn Vita>> {
		if !is_serial(address) {
			return Ok(Box::new(Device::new(Net::connect(address)?)));
		}
		let port = usb::ports()?
			.into_iter()
			.find(|p| p.path.as_deref() == Some(address))
			.ok_or_else(|| not_there(address))?;
		Ok(Box::new(Device::new(Usb::open_with(&port, cancel)?)))
	}

	fn missing(&self) -> Error {
		// A console in another USB mode is there but has no port; opening it tells what to do.
		match usb::ports().map(|ports| ports.iter().find(|p| p.path.is_none()).map(Usb::open)) {
			Ok(Some(Err(e))) | Err(e) => e,
			_ => nothing(),
		}
	}
}

/// The error for a serial device that is no console.
pub(crate) fn not_there(address: &str) -> Error {
	Error::Disconnected(format!("{address} is not a console, or it is not connected"))
}

/// Whether an address is a serial device; every other one is on the network.
pub(crate) fn is_serial(address: &str) -> bool {
	let com = |a: &str| {
		a.get(..3).is_some_and(|c| c.eq_ignore_ascii_case("com"))
			&& a.len() > 3
			&& a[3..].bytes().all(|b| b.is_ascii_digit())
	};
	address.starts_with('/') || com(address)
}

/// The one spelling of a target: `com3` is `COM3`, and a link such as `/dev/vita` is the device it leads to.
pub(crate) fn spelling(target: &str) -> String {
	if target.starts_with('/') {
		std::fs::canonicalize(target)
			.ok()
			.and_then(|p| p.into_os_string().into_string().ok())
			.unwrap_or_else(|| target.to_owned())
	} else if is_serial(target) {
		target.to_ascii_uppercase()
	} else {
		target.trim().to_ascii_lowercase()
	}
}

/// The only console of `addresses`; `None` when there is none.
pub(crate) fn only(addresses: &[String]) -> Result<Option<&String>> {
	match addresses {
		[] => Ok(None),
		[one] => Ok(Some(one)),
		many => Err(Error::Disconnected(format!(
			"several consoles are connected ({}); name one",
			many.join(", ")
		))),
	}
}

/// Whether `VITAD_SIM` asks for the simulated console.
pub fn simulated() -> bool {
	std::env::var_os("VITAD_SIM").is_some()
}

/// The computer's own consoles. With `VITAD_SIM` set it is the simulated one, and never a real one: a test that asks for
/// it must not reach a console because of a build without the feature.
pub fn system() -> Result<Box<dyn Bus>> {
	if !simulated() {
		return Ok(Box::new(Real));
	}
	#[cfg(feature = "sim")]
	return Ok(Box::new(crate::sim::Sim::of_process()));
	#[cfg(not(feature = "sim"))]
	Err(Error::Unsupported(
		"VITAD_SIM is set, but this program was built without the simulated console".into(),
	))
}

/// Open a console without the daemon.
pub(crate) fn direct(target: Option<&str>, cancel: Option<Cancel>) -> Result<Box<dyn Vita>> {
	let bus = system()?;
	match target {
		Some(address) => bus.open(address, cancel),
		None => match only(&bus.ports()?)? {
			Some(address) => bus.open(address, cancel),
			None => Err(bus.missing()),
		},
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn tells_devices_from_hosts() {
		for a in ["/dev/ttyACM0", "/dev/cu.usbmodem1", "COM3", "com12"] {
			assert!(is_serial(a), "{a}");
		}
		for a in ["192.168.1.20", "vita.lan", "com", "company", "com3.lan", "é", "fe80::1"] {
			assert!(!is_serial(a), "{a}");
		}
		assert_eq!(spelling("com3"), "COM3");
		assert_eq!(spelling("Vita.lan"), "vita.lan");
		assert_eq!(spelling("/dev/no-such-port"), "/dev/no-such-port");
	}

	#[test]
	fn wants_a_name_when_there_are_several() {
		let two = ["/dev/ttyACM0".to_owned(), "/dev/ttyACM1".to_owned()];
		assert_eq!(only(&two[..0]).unwrap(), None);
		assert_eq!(only(&two[..1]).unwrap(), Some(&two[0]));
		assert!(only(&two).unwrap_err().to_string().contains("/dev/ttyACM1"));
	}
}
