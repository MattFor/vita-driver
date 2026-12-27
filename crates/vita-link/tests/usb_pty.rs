//! The real serial port code, on a pseudo-terminal with the simulated console behind it.
#![cfg(all(feature = "sim", unix))]
#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use vita_link::sim::State;
use vita_link::sim::usb::pty;
use vita_link::usb::{Mode, Port, Usb};
use vita_link::{Cancel, Device, Error, Vita, VitaPath, WriteOptions};

fn port(path: &str) -> Port {
	Port {
		mode: Mode::Companion,
		path: Some(path.into()),
	}
}

#[test]
fn works_on_a_terminal_and_keeps_it_alone() {
	let state = State::new();
	// It starts with echo and line editing on, as a new serial port does.
	let (path, sim) = pty(&state, 1).unwrap();
	let mut d = Device::new(Usb::open(&port(&path)).unwrap());
	assert!(matches!(Usb::open(&port(&path)), Err(Error::Busy(_))));

	// Every byte value: a terminal that is not raw changes some.
	let data: Vec<u8> = (0..300_000_u32).map(|i| (i + i / 256) as u8).collect();
	let file = VitaPath::parse("ux0:data/a").unwrap();
	for fragment in [0, 900] {
		sim.faults().fragment = fragment;
		let options = WriteOptions {
			overwrite: true,
			..WriteOptions::default()
		};
		d.write(&file, data.len() as u64, &mut &data[..], options, &mut |_| {})
			.unwrap();
		let mut back = Vec::new();
		assert_eq!(d.read(&file, 0, u64::MAX, &mut back).unwrap(), 300_000);
		assert_eq!(back, data);
	}
	assert_eq!(d.list(&VitaPath::parse("ux0:data").unwrap()).unwrap().len(), 1);

	drop(sim);
	assert!(matches!(d.stat(&file), Err(Error::Disconnected(_))));
}

#[test]
fn explains_why_a_port_does_not_open() {
	assert!(matches!(Usb::open(&port("/dev/ttyVita0")), Err(Error::Disconnected(_))));
	for mode in [Mode::ContentManager, Mode::VitastreamOnly, Mode::Companion] {
		let port = Port { mode, path: None };
		assert!(matches!(Usb::open(&port), Err(Error::Disconnected(_))));
	}
}

#[test]
fn a_port_that_never_answers_can_be_left_at_once() {
	let (path, sim) = pty(&State::new(), 1).unwrap();
	sim.faults().lose = u32::MAX;
	let start = Instant::now();
	let cancel: Cancel = Arc::new(move || start.elapsed() > Duration::from_millis(300));
	let result = Usb::open_with(&port(&path), Some(cancel));
	assert!(matches!(result, Err(Error::Cancelled)));
	assert!(start.elapsed() < Duration::from_secs(1), "{:?}", start.elapsed());
}
