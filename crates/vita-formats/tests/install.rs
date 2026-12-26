//! Installing a package on the simulated console.

#![allow(clippy::unwrap_used)]

mod common;

use std::io::Cursor;
use std::sync::Arc;

use common::{SAFE, UNSAFE};
use vita_formats::{Error, Level, Vpk, install, tai};
use vita_link::sim::{Memory, State};
use vita_link::{Device, Error as LinkError, Progress, Vita, VitaPath};

fn console() -> (Device<Memory>, State) {
	let state = State::new();
	(Device::new(Memory::new(state.clone())), state)
}

fn open(zip: Vec<u8>) -> Vpk<Cursor<Vec<u8>>> {
	Vpk::open(Cursor::new(zip)).unwrap()
}

fn game(eboot: &[u8]) -> Vpk<Cursor<Vec<u8>>> {
	open(common::vpk("ABCD00001", eboot))
}

fn quiet(_: &str, _: Progress) {}

/// Nothing of an installation is left outside `ux0:app`.
fn is_clean(state: &State) -> bool {
	state.lock().list("ux0:data").unwrap().is_empty()
}

#[test]
fn installs_and_replaces() {
	let (mut vita, state) = console();
	let first = common::module(SAFE, &[], false);
	let mut last = None;
	let vpk = game(&first);
	let id = install(&mut vita, &vpk, false, &mut |_, p| last = Some(p)).unwrap();
	assert_eq!(id.as_str(), "ABCD00001");
	assert_eq!(
		last,
		Some(Progress {
			done: vpk.size(),
			total: vpk.size()
		})
	);
	assert_eq!(state.lock().read("ux0:app/ABCD00001/eboot.bin").unwrap(), first);
	assert_eq!(
		state.lock().read("ux0:app/ABCD00001/data/level 1.TXT").unwrap().len(),
		3000
	);
	assert!(state.lock().list("ux0:app/ABCD00001/data/empty").unwrap().is_empty());
	assert!(is_clean(&state));

	// Unsafe homebrew is installed like any other, over the old version.
	let second = common::module(UNSAFE, &[], true);
	install(&mut vita, &game(&second), false, &mut quiet).unwrap();
	assert_eq!(state.lock().read("ux0:app/ABCD00001/eboot.bin").unwrap(), second);
	assert!(is_clean(&state));
}

#[test]
fn asks_before_a_dangerous_package() {
	let (mut vita, state) = console();
	let vpk = game(&common::module(SAFE, &[("SceVshBridge", &[0x3C52_2C35])], false));
	assert_eq!(vpk.findings()[0].level, Level::Danger);
	let refused = install(&mut vita, &vpk, false, &mut quiet);
	assert!(matches!(refused, Err(Error::Dangerous(_))));
	assert!(state.lock().commands.is_empty() && is_clean(&state));
	install(&mut vita, &vpk, true, &mut quiet).unwrap();
}

#[test]
fn refuses_what_is_no_application() {
	let (mut vita, state) = console();
	let vpk = open(common::zip(&[("eboot.bin", b"SCE\0")], false));
	let result = install(&mut vita, &vpk, true, &mut quiet);
	assert!(matches!(&result, Err(Error::NotInstallable(why)) if why.contains("param.sfo")));
	assert!(is_clean(&state));
}

#[test]
fn cleans_up_after_a_failure() {
	let vpk = game(&common::module(SAFE, &[], false));
	// A full card.
	let (mut vita, state) = console();
	state.lock().free = 1000;
	let result = install(&mut vita, &vpk, false, &mut quiet);
	assert!(
		matches!(result, Err(Error::Vita(LinkError::StorageFull(_)))),
		"{result:?}"
	);
	assert!(is_clean(&state));

	// A user who changes their mind.
	let (mut vita, state) = console();
	let watched = state.clone();
	vita.set_cancel(Some(Arc::new(move || {
		watched.lock().get("ux0:data/vita-install/ABCD00001/data").is_ok()
	})));
	let result = install(&mut vita, &vpk, false, &mut quiet);
	assert!(matches!(result, Err(Error::Vita(LinkError::Cancelled))));
	assert!(is_clean(&state));

	// A file that is damaged in the package.
	let sfo = common::app_sfo("ABCD00001");
	let eboot = common::module(SAFE, &[], false);
	// Far enough in the file that opening the package does not see it.
	let text = [&[b' '; 100][..], b"needle"].concat();
	let files: [(&str, &[u8]); 3] = [
		("eboot.bin", &eboot),
		("sce_sys/param.sfo", &sfo),
		("a-long-name.txt", &text),
	];
	let mut zip = common::zip(&files, true);
	let at = zip.windows(6).position(|w| w == b"needle").unwrap();
	zip[at] = b'N';
	let result = install(&mut vita, &open(zip), false, &mut quiet);
	assert!(
		matches!(&result, Err(Error::Invalid(why)) if why.contains("a-long-name.txt")),
		"{result:?}"
	);
	assert!(is_clean(&state));
}

#[test]
fn refuses_a_folder_that_another_installation_changed() {
	let vpk = game(&common::module(SAFE, &[], false));
	let total = vpk.size();
	let stage = "ux0:data/vita-install/ABCD00001";
	let file = format!("{stage}/data/level 1.TXT");
	for deleted in [true, false] {
		let (mut vita, state) = console();
		let refused = install(&mut vita, &vpk, false, &mut |_, p| {
			if p.done == total {
				let mut c = state.lock();
				// The other one deletes what an earlier installation left, or has sent another version so far.
				if deleted {
					c.remove(&file).unwrap();
				} else {
					c.write(&file, b"another".to_vec()).unwrap();
				}
			}
		});
		assert!(
			matches!(&refused, Err(Error::Vita(LinkError::Refused(why))) if why.contains("another program")),
			"{refused:?}"
		);
		assert!(state.lock().get("ux0:app/ABCD00001").is_err() && state.lock().commands.is_empty());
		install(&mut vita, &vpk, false, &mut quiet).unwrap();
	}
}

#[test]
fn starts_again_after_a_cut_cable() {
	let eboot = common::module(SAFE, &[], false);
	let vpk = game(&eboot);
	for step in 0..200 {
		let (mut vita, state) = console();
		// A file of an older version that is not in this one.
		{
			let mut c = state.lock();
			for dir in ["ux0:data/vita-install", "ux0:data/vita-install/ABCD00001"] {
				c.mkdir(dir).unwrap();
			}
			c.write("ux0:data/vita-install/ABCD00001/stale", vec![1]).unwrap();
		}
		vita.transport().fail_after = Some(step);
		let result = install(&mut vita, &vpk, false, &mut quiet);
		vita.transport().fail_after = None;
		let done = result.is_ok();
		install(&mut vita, &vpk, false, &mut quiet).unwrap();
		assert_eq!(state.lock().read("ux0:app/ABCD00001/eboot.bin").unwrap(), eboot);
		assert!(state.lock().get("ux0:app/ABCD00001/stale").is_err(), "step {step}");
		assert!(is_clean(&state), "step {step}");
		if done && step > 20 {
			return;
		}
	}
	panic!("200 steps are enough for this package");
}

#[test]
fn checks_a_config_against_the_console() {
	let (mut vita, state) = console();
	let target: VitaPath = "ur0:tai/config.txt".parse().unwrap();
	let config = b"*KERNEL\nur0:tai/none.skprx\n*main\nur0:tai/henkaku.suprx\nos0:x.suprx\n";
	state.lock().write("ur0:tai/henkaku.suprx", vec![1]).unwrap();
	let found = tai::check_on(&mut vita, &target, config).unwrap();
	let texts: Vec<_> = found.iter().map(|f| f.to_string()).collect();
	assert_eq!(found.len(), 2, "{texts:?}");
	assert_eq!(texts[0], "error: line 2: ur0:tai/none.skprx is not on the console");
	assert!(texts[1].contains("vitacompanion_kernel.skprx is gone from *KERNEL"));

	let mut c = state.lock();
	c.mkdir("ux0:tai").unwrap();
	c.write("ux0:tai/config.txt", vec![]).unwrap();
	drop(c);
	let found = tai::check_on(&mut vita, &target, config).unwrap();
	assert!(
		found
			.iter()
			.any(|f| f.text.contains("reads ux0:tai/config.txt instead"))
	);
}
