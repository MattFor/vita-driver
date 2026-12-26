//! With a real console on USB: `VITA_HW=1 cargo test -p vita-link --test hardware -- --ignored --nocapture`, or its
//! address for Wi-Fi: `VITA_HW=192.168.1.20`. It changes only `ux0:data/vita-driver-test`, which it creates and deletes.
#![allow(clippy::unwrap_used)]

use std::io::{Read, Write};
use std::time::{Duration, Instant};

use vita_link::net::Net;
use vita_link::usb::{Mode, Usb, ports};
use vita_link::{Device, Error, Verify, Vita, VitaPath, WriteOptions};

const ROOT: &str = "ux0:data/vita-driver-test";
/// Every name that this test uses. Anything else in the folder is not from here, and stops the test.
const FILES: [&str; 5] = ["small", "moved", "blocks", "big", "name \u{3042}.txt"];

/// The only way to a path here, so nothing outside the folder can be touched.
fn path(name: &str) -> VitaPath {
	assert!(FILES.contains(&name), "{name}");
	VitaPath::parse(&format!("{ROOT}/{name}")).unwrap()
}

fn root() -> VitaPath {
	VitaPath::parse(ROOT).unwrap()
}

/// Deletes the test folder at the end, also after a failed check.
struct Folder(Box<dyn Vita>);

impl Folder {
	fn clean(&mut self) -> vita_link::Result<()> {
		let entries = match self.0.list(&root()) {
			Err(Error::NotFound(_)) => return Ok(()),
			entries => entries?,
		};
		let ours = |name: &str| {
			let name = name.strip_suffix(".part").unwrap_or(name);
			let name = name.strip_suffix(".vita-new").unwrap_or(name);
			FILES.contains(&name.strip_suffix(".vita-old").unwrap_or(name))
		};
		if let Some(e) = entries.iter().find(|e| e.is_dir || !ours(&e.name)) {
			return Err(Error::NotAllowed(format!(
				"{ROOT}/{} is not from this test; look at it",
				e.name
			)));
		}
		for e in entries {
			self.0.remove(&root().join(&e.name)?)?;
		}
		self.0.remove(&root())
	}

	fn write(&mut self, name: &str, data: &[u8], verify: Verify) {
		let options = WriteOptions {
			overwrite: true,
			verify,
		};
		self.0
			.write(&path(name), data.len() as u64, &mut &data[..], options, &mut |_| {})
			.unwrap();
	}

	fn read(&mut self, name: &str, offset: u64, len: u64) -> Vec<u8> {
		let mut out = Vec::new();
		self.0.read(&path(name), offset, len, &mut out).unwrap();
		out
	}
}

impl Drop for Folder {
	fn drop(&mut self) {
		if let Err(e) = self.clean() {
			println!("{ROOT} was not deleted: {e}");
		}
	}
}

/// Counts and compares without holding the file.
struct Compare<R>(R);

impl<R: Read> Write for Compare<R> {
	fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
		let mut want = vec![0; data.len()];
		self.0.read_exact(&mut want)?;
		assert!(want == data, "the file came back different");
		Ok(data.len())
	}

	fn flush(&mut self) -> std::io::Result<()> {
		Ok(())
	}
}

fn pattern(len: u64) -> impl Read {
	struct Pattern(u64);
	impl Read for Pattern {
		fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
			for b in buf.iter_mut() {
				self.0 += 1;
				*b = (self.0 ^ (self.0 >> 8) ^ (self.0 >> 16)) as u8;
			}
			Ok(buf.len())
		}
	}
	Pattern(0).take(len)
}

fn speed(what: &str, bytes: u64, time: Duration) {
	println!(
		"{what}: {bytes} bytes in {time:.2?}, {:.1} MB/s",
		bytes as f64 / time.as_secs_f64() / 1e6
	);
}

fn connect(target: &str) -> Box<dyn Vita> {
	if target != "1" {
		return Box::new(Device::new(Net::connect(target).unwrap()));
	}
	let ports = ports().unwrap();
	println!("on USB: {ports:?}");
	let port = ports
		.iter()
		.find(|p| matches!(p.mode, Mode::Companion | Mode::Vitastream))
		.expect("a console with `usb on`");
	Box::new(Device::new(Usb::open(port).unwrap()))
}

#[test]
#[ignore = "needs a real console, and VITA_HW=1 or its address"]
fn works_with_a_real_console() {
	let Ok(target) = std::env::var("VITA_HW") else {
		return;
	};
	let started = Instant::now();
	let mut d = connect(&target);
	println!("opened in {:.2?}", started.elapsed());
	println!("{:#?}", d.info().unwrap());
	for name in ["ux0:", "ux0:data"] {
		let list = d.list(&VitaPath::parse(name).unwrap()).unwrap();
		println!("{name} has {} entries", list.len());
	}

	let mut f = Folder(d);
	f.clean().unwrap();
	f.0.mkdir(&root()).unwrap();
	println!("mkdir twice: {:?}", f.0.mkdir(&root()).unwrap_err());
	println!("a missing file: {:?}", f.0.stat(&path("small")).unwrap_err());

	// Each size around the borders of blocks, pieces and chunks.
	for len in [0, 1, 512, 5120, 5121, 65_536, 65_537] {
		let mut data = Vec::new();
		pattern(len).read_to_end(&mut data).unwrap();
		f.write("small", &data, Verify::Contents);
		assert_eq!(f.0.stat(&path("small")).unwrap().size, len);
		assert_eq!(f.read("small", 0, u64::MAX), data);
		assert_eq!(f.read("small", 5, 600), data[data.len().min(5)..data.len().min(605)]);
	}
	println!("a folder that is not empty: {:?}", f.0.remove(&root()).unwrap_err());
	println!(
		"a folder as a file: {:?}",
		f.0.read(&root(), 0, 1, &mut Vec::new()).unwrap_err()
	);

	f.0.rename(&path("small"), &path("moved")).unwrap();
	assert!(matches!(f.0.stat(&path("small")), Err(Error::NotFound(_))));
	f.write("name \u{3042}.txt", b"text", Verify::Contents);
	let mut names: Vec<_> = f.0.list(&root()).unwrap().into_iter().map(|e| e.name).collect();
	names.sort();
	assert_eq!(names, ["moved", "name \u{3042}.txt"]);

	// The link sends blocks that start with this in two transfers.
	let mut blocks = b"VCU1".to_vec();
	blocks.resize(512, 0);
	let blocks = blocks.repeat(200);
	f.write("blocks", &blocks, Verify::Contents);
	assert_eq!(f.read("blocks", 0, u64::MAX), blocks);

	const BIG: u64 = 32 << 20;
	let options = WriteOptions {
		overwrite: false,
		verify: Verify::Size,
	};
	let started = Instant::now();
	f.0.write(&path("big"), BIG, &mut pattern(BIG), options, &mut |_| {})
		.unwrap();
	speed("put", BIG, started.elapsed());
	let started = Instant::now();
	f.0.read(&path("big"), 0, BIG, &mut Compare(pattern(BIG))).unwrap();
	speed("get", BIG, started.elapsed());
	let started = Instant::now();
	for i in 0..100 {
		f.0.read(&path("big"), i * 300_000, 4096, &mut std::io::sink()).unwrap();
	}
	println!("a read of 4 KiB: {:.2?}", started.elapsed() / 100);

	f.clean().unwrap();
	assert!(matches!(f.0.stat(&root()), Err(Error::NotFound(_))));
}
