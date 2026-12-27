//! The USB transport against the simulated console, which fails a test when the host breaks a rule.
#![cfg(feature = "sim")]
#![allow(clippy::unwrap_used)]

use std::io::{ErrorKind, Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use vita_link::command::{Command, UsbMode};
use vita_link::sim::usb::{Cable, Sim, memory};
use vita_link::sim::{State, code};
use vita_link::usb::{Pipe, Usb};
use vita_link::{Device, Error, Transport, Verify, Vita, VitaPath, WriteOptions};

/// Divides every time limit of both sides: 5 s become half a second.
const HASTE: u32 = 10;

fn address() -> String {
	static NEXT: AtomicU32 = AtomicU32::new(0);
	format!("test-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))
}

fn plug() -> (Usb, Sim, State, Cable) {
	let state = State::new();
	let (cable, sim) = memory(&state, HASTE);
	let usb = Usb::over(cable.host(), &address(), HASTE).unwrap();
	(usb, sim, state, cable)
}

fn bytes(n: usize) -> Vec<u8> {
	(0..n).map(|i| (i * 31 + i / 251) as u8).collect()
}

fn put(usb: &mut Usb, path: &str, data: &[u8]) -> vita_link::Result<()> {
	usb.put(path, data.len() as u64, &mut &data[..], &mut |_| {})
}

fn get(usb: &mut Usb, path: &str, offset: u64, len: u64) -> vita_link::Result<Vec<u8>> {
	let mut out = Vec::new();
	let n = usb.get(path, offset, len, &mut out)?;
	assert_eq!(n, out.len() as u64);
	Ok(out)
}

fn p(s: &str) -> VitaPath {
	VitaPath::parse(s).unwrap()
}

fn replace(d: &mut Device<Usb>, path: &str, data: &[u8]) -> vita_link::Result<()> {
	let options = WriteOptions {
		overwrite: true,
		verify: Verify::Contents,
	};
	d.write(&p(path), data.len() as u64, &mut &data[..], options, &mut |_| {})
}

/// A raw request for `path` with sequence number `sequence`.
fn request(op: u8, sequence: u8, size: u64, path: &str) -> [u8; 512] {
	let mut block = [0; 512];
	block[..4].copy_from_slice(b"VCU1");
	block[4] = sequence;
	block[8] = op;
	block[16..24].copy_from_slice(&size.to_le_bytes());
	block[32..32 + path.len()].copy_from_slice(path.as_bytes());
	block
}

#[test]
fn copies_every_size_both_ways() {
	let (mut usb, sim, state, _) = plug();
	for fragment in [0, 700] {
		sim.faults().fragment = fragment;
		for n in [
			0, 1, 32, 511, 512, 513, 5119, 5120, 5121, 10240, 15360, 61440, 65535, 65536, 65537, 200_000,
		] {
			let data = bytes(n);
			put(&mut usb, "ux0:data/a", &data).unwrap();
			assert_eq!(state.lock().read("ux0:data/a").unwrap(), data, "{n}");
			assert_eq!(usb.stat("ux0:data/a").unwrap().size, n as u64);
			assert_eq!(get(&mut usb, "ux0:data/a", 0, u64::MAX).unwrap(), data, "{n}");
		}
	}
	let data = bytes(200_000);
	sim.faults().fragment = 1;
	assert_eq!(get(&mut usb, "ux0:data/a", 0, 6000).unwrap(), data[..6000]);
	sim.faults().fragment = 0;
	for (offset, len) in [
		(0, 512),
		(1, 5120),
		(199_999, 5),
		(200_000, 5),
		(300_000, 5),
		(70_000, 65_536),
	] {
		let start = (offset as usize).min(data.len());
		let end = (start + len as usize).min(data.len());
		assert_eq!(get(&mut usb, "ux0:data/a", offset, len).unwrap(), data[start..end]);
	}
}

#[test]
fn tells_progress_and_takes_no_more_than_the_size() {
	let (mut usb, _sim, _, _) = plug();
	let data = bytes(150_000);
	let mut source = &data[..];
	let mut seen = Vec::new();
	usb.put("ux0:data/a", 140_000, &mut source, &mut |n| seen.push(n))
		.unwrap();
	assert_eq!(seen, [65_536, 131_072, 140_000]);
	assert_eq!(source.len(), 10_000);
}

#[test]
fn does_every_folder_operation() {
	let (mut usb, _sim, state, _) = plug();
	usb.mkdir("ux0:data/dir").unwrap();
	put(&mut usb, "ux0:data/dir/z a\u{3042}.txt", b"12345").unwrap();
	usb.mkdir("ux0:data/dir/sub").unwrap();
	let list = usb.list("ux0:data/dir").unwrap();
	let seen: Vec<_> = list.iter().map(|e| (e.name.as_str(), e.is_dir, e.size)).collect();
	assert_eq!(seen, [("sub", true, 0), ("z a\u{3042}.txt", false, 5)]);
	assert!(usb.list("ux0:data/dir/sub").unwrap().is_empty());
	assert!(usb.stat("ux0:").unwrap().is_dir);
	usb.rename("ux0:data/dir/sub", "ux0:data/sub").unwrap();
	usb.remove("ux0:data/sub").unwrap();

	assert!(matches!(usb.stat("ux0:none"), Err(Error::NotFound(p)) if p == "ux0:none"));
	assert!(matches!(usb.list("ux0:none"), Err(Error::NotFound(_))));
	assert!(matches!(get(&mut usb, "ux0:data", 0, 5), Err(Error::IsDirectory(_))));
	assert!(matches!(usb.remove("ux0:data/dir"), Err(Error::NotEmpty(_))));
	assert!(matches!(usb.mkdir("ux0:data/dir"), Err(Error::AlreadyExists(_))));
	assert!(matches!(
		put(&mut usb, "ux0:none/a", b"1"),
		Err(Error::NotFound(p)) if p == "ux0:none/a"
	));
	put(&mut usb, "ux0:data/b", b"").unwrap();
	assert!(matches!(
		usb.rename("ux0:data/b", "ux0:data/dir"),
		Err(Error::AlreadyExists(p)) if p == "ux0:data/dir"
	));

	let long = format!("ux0:data/{}", "x".repeat(471));
	assert!(matches!(usb.stat(&long), Err(Error::InvalidPath(_))));
	assert!(matches!(usb.stat(&long[..479]), Err(Error::NotFound(_))));
	assert!(matches!(usb.stat("ux0:a\0b"), Err(Error::InvalidPath(_))));

	for i in 0..900 {
		state
			.lock()
			.write(&format!("ux0:data/dir/file number {i}"), vec![0; i])
			.unwrap();
	}
	assert_eq!(usb.list("ux0:data/dir").unwrap().len(), 901);
}

#[test]
fn runs_commands() {
	let (mut usb, _sim, state, _) = plug();
	assert_eq!(usb.command("version", Duration::ZERO).unwrap(), "vitacompanion 1.13\n");
	assert!(usb.command("nonsense", Duration::ZERO).unwrap().starts_with("Error: "));
	let mut d = Device::new(usb);
	let info = d.info().unwrap();
	assert_eq!(
		(info.companion.as_str(), info.partitions.join(" ").as_str()),
		("1.13", "ux0 ur0")
	);
	// The link goes before the reply comes.
	d.run(&[Command::Usb(UsbMode::Off)]).unwrap();
	assert_eq!(state.lock().commands.last().unwrap(), "usb off");
	assert!(matches!(d.list(&p("ux0:")), Err(Error::Disconnected(_))));
}

#[test]
fn asks_again_after_a_lost_request_but_never_repeats_a_change() {
	let (mut usb, sim, state, _) = plug();
	put(&mut usb, "ux0:data/a", b"abc").unwrap();
	sim.faults().lose = 1;
	assert_eq!(usb.stat("ux0:data/a").unwrap().size, 3);
	sim.faults().lose = 1;
	assert_eq!(usb.list("ux0:data").unwrap().len(), 1);
	sim.faults().lose = 1;
	assert_eq!(get(&mut usb, "ux0:data/a", 1, 9).unwrap(), b"bc");

	sim.faults().lose = 1;
	assert!(matches!(usb.mkdir("ux0:data/dir"), Err(Error::Timeout(_))));
	// After an error the next request is a ping: it must not be the one that gets lost.
	usb.stat("ux0:").unwrap();
	sim.faults().lose = 1;
	assert!(matches!(put(&mut usb, "ux0:data/b", b"1"), Err(Error::Timeout(_))));
	usb.stat("ux0:").unwrap();
	sim.faults().lose = 1;
	assert!(matches!(
		usb.command("screen on", Duration::ZERO),
		Err(Error::Timeout(_))
	));
	assert!(state.lock().commands.is_empty());
	assert_eq!(usb.list("ux0:data").unwrap().len(), 1);
}

/// Pull the cable at many places of a replacement: the old contents always survive somewhere, and nothing hangs.
#[test]
fn survives_a_pulled_cable_at_any_byte() {
	let (old, new) = (bytes(3000), bytes(140_000));
	let mut done = 0;
	for step in 0..70 {
		let after = if step < 40 {
			step * 211
		} else {
			8000 + (step - 40) * 11_003
		};
		let (usb, sim, state, _) = plug();
		state.lock().write("ux0:data/a", old.clone()).unwrap();
		let mut d = Device::new(usb);
		sim.faults().pull_after = Some(after);
		let started = Instant::now();
		let result = replace(&mut d, "ux0:data/a", &new);
		assert!(started.elapsed() < Duration::from_secs(5));
		drop(sim);
		let c = state.lock();
		match result {
			Ok(()) => {
				assert_eq!(c.read("ux0:data/a").unwrap(), new);
				done += 1;
			}
			Err(Error::Disconnected(_)) => assert!(
				["ux0:data/a", "ux0:data/a.vita-old"]
					.iter()
					.any(|f| c.read(f) == Ok(&old[..]))
					|| c.read("ux0:data/a") == Ok(&new[..]),
				"{after}"
			),
			Err(e) => panic!("{after}: {e}"),
		}
	}
	assert!(done < 40, "{done} replacements ended before the cable was pulled");
}

#[test]
fn cancels_a_download_at_once_and_goes_on() {
	let (mut usb, _sim, state, _) = plug();
	let data = bytes(3_000_000);
	state.lock().write("ux0:data/a", data.clone()).unwrap();
	for after in [1, 2, 3, 50] {
		let calls = AtomicU32::new(0);
		usb.set_cancel(Some(Arc::new(move || calls.fetch_add(1, Ordering::Relaxed) >= after)));
		let mut out = Vec::new();
		assert!(matches!(
			usb.get("ux0:data/a", 0, u64::MAX, &mut out),
			Err(Error::Cancelled)
		));
		assert!(out.len() < 1_000_000);
		assert_eq!(out, data[..out.len()]);
		usb.set_cancel(None);
		assert_eq!(usb.stat("ux0:data/a").unwrap().size, 3_000_000);
	}
	usb.set_cancel(Some(Arc::new(|| true)));
	assert!(matches!(usb.mkdir("ux0:data/dir"), Err(Error::Cancelled)));
	usb.set_cancel(None);
	assert!(matches!(usb.stat("ux0:data/dir"), Err(Error::NotFound(_))));
}

struct Broken;

impl Write for Broken {
	fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
		Err(ErrorKind::StorageFull.into())
	}

	fn flush(&mut self) -> std::io::Result<()> {
		Ok(())
	}
}

#[test]
fn stops_a_download_that_cannot_be_stored() {
	let (mut usb, _sim, state, _) = plug();
	state.lock().write("ux0:data/a", bytes(100_000)).unwrap();
	assert!(matches!(
		usb.get("ux0:data/a", 0, u64::MAX, &mut Broken),
		Err(Error::Io(e)) if e.kind() == ErrorKind::StorageFull
	));
	assert_eq!(get(&mut usb, "ux0:data/a", 0, u64::MAX).unwrap().len(), 100_000);
}

/// Gives some bytes, then does something else once, then gives more.
struct Then<F>(usize, F);

impl<F: FnMut() -> std::io::Result<()>> Read for Then<F> {
	fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
		if self.0 == 0 {
			(self.1)()?;
			self.0 = usize::MAX;
		}
		let n = buf.len().min(self.0);
		buf[..n].fill(7);
		self.0 -= n;
		Ok(n)
	}
}

#[test]
fn ends_an_upload_by_silence() {
	let (mut usb, _sim, state, _) = plug();
	put(&mut usb, "ux0:data/a", b"old").unwrap();
	let check = |usb: &mut Usb| {
		assert_eq!(state.lock().read("ux0:data/a").unwrap(), b"old");
		assert_eq!(usb.list("ux0:data").unwrap().len(), 1);
	};
	let size = 200_000;

	let mut slow = Then(65_536, || {
		std::thread::sleep(Duration::from_millis(600));
		Ok(())
	});
	assert!(matches!(
		usb.put("ux0:data/a", size, &mut slow, &mut |_| {}),
		Err(Error::Timeout(why)) if why.contains("paused")
	));
	check(&mut usb);

	let mut failing = Then(131_072, || Err(ErrorKind::ConnectionReset.into()));
	assert!(matches!(
		usb.put("ux0:data/a", size, &mut failing, &mut |_| {}),
		Err(Error::Io(e)) if e.kind() == ErrorKind::ConnectionReset
	));
	check(&mut usb);

	assert!(matches!(
		usb.put("ux0:data/a", size, &mut &bytes(100_000)[..], &mut |_| {}),
		Err(Error::Io(e)) if e.kind() == ErrorKind::UnexpectedEof
	));
	check(&mut usb);

	let flag = Arc::new(AtomicU32::new(0));
	let seen = flag.clone();
	usb.set_cancel(Some(Arc::new(move || seen.load(Ordering::Relaxed) > 0)));
	let result = usb.put("ux0:data/a", size, &mut &bytes(200_000)[..], &mut |_| {
		flag.store(1, Ordering::Relaxed);
	});
	assert!(matches!(result, Err(Error::Cancelled)));
	usb.set_cancel(None);
	check(&mut usb);
}

#[test]
fn uploads_any_contents_and_stops_at_a_full_card() {
	let (mut usb, sim, state, _) = plug();
	put(&mut usb, "ux0:data/other", b"kept").unwrap();
	let block = request(7, 0, 0, "ux0:data/other");
	let file: Vec<u8> = block.iter().copied().cycle().take(400_000).collect();
	put(&mut usb, "ux0:data/a", &file).unwrap();
	assert_eq!(state.lock().read("ux0:data/a").unwrap(), file);
	usb.remove("ux0:data/a").unwrap();

	state.lock().free = 100_000;
	for disk in [0, 5, 30] {
		sim.faults().disk = Duration::from_millis(disk);
		let mut sent = 0;
		let result = usb.put("ux0:data/a", 400_000, &mut &file[..], &mut |n| sent = n);
		assert!(matches!(result, Err(Error::StorageFull(_))));
		assert!(sent < 400_000, "it went on sending after the error");
		assert_eq!(usb.list("ux0:data").unwrap().len(), 1);
		assert_eq!(state.lock().read("ux0:data/other").unwrap(), b"kept");
	}
}

/// The simulated console takes one whole transfer for a request.
#[test]
fn a_request_is_one_transfer() {
	let (_usb, _sim, state, cable) = plug();
	state.lock().write("ux0:data/other", vec![1]).unwrap();
	cable.host().write_all(&request(7, 0, 0, "ux0:data/other")).unwrap();
	std::thread::sleep(Duration::from_millis(200));
	assert_eq!(state.lock().read("ux0:data/other"), Err(code::ENOENT));
}

#[test]
fn takes_over_after_a_crash() {
	// In a download that nobody reads any more.
	let state = State::new();
	state.lock().write("ux0:data/a", bytes(300_000)).unwrap();
	let (cable, sim) = memory(&state, HASTE);
	cable.host().write_all(&request(2, 1, 0, "ux0:data/a")).unwrap();
	std::thread::sleep(Duration::from_millis(50));
	let mut usb = Usb::over(cable.host(), &address(), HASTE).unwrap();
	assert_eq!(get(&mut usb, "ux0:data/a", 0, u64::MAX).unwrap(), bytes(300_000));
	assert_eq!(sim.broken().len(), 1, "the first ping ends the old download");

	// In an upload of which only the end is missing: a ping now would complete it.
	let address = address();
	let source = &mut Then(65_536, || panic!("crash"));
	let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
		let mut usb = Usb::over(cable.host(), &address, HASTE).unwrap();
		let _ = usb.put("ux0:data/a", 65_536 + 512, source, &mut |_| {});
	}));
	assert!(crashed.is_err());
	let mut usb = Usb::over(cable.host(), &address, HASTE).unwrap();
	assert_eq!(get(&mut usb, "ux0:data/a", 0, u64::MAX).unwrap(), bytes(300_000));
	assert_eq!(usb.list("ux0:data").unwrap().len(), 1);
	// The mark of the crash is gone.
	drop(usb);
	let started = Instant::now();
	Usb::over(cable.host(), &address, HASTE).unwrap();
	assert!(started.elapsed() < Duration::from_millis(500));
}

#[test]
fn resumes_a_download_that_stalled() {
	let (mut usb, sim, state, _) = plug();
	let data = bytes(300_000);
	state.lock().write("ux0:data/a", data.clone()).unwrap();
	// In the reply, in the data, and before the extra byte at the very end.
	for (at, len) in [(10, 300_000), (100_000, 300_000), (32 + 5120, 5120)] {
		sim.faults().stall = Some((at, Duration::from_millis(2300)));
		assert_eq!(get(&mut usb, "ux0:data/a", 0, len).unwrap(), data[..len as usize]);
		// What the host sends to find out counts as a wrong acknowledgement.
		sim.broken();
	}
}

#[test]
fn notices_silent_zeros_and_a_full_card() {
	let (usb, sim, state, _) = plug();
	let mut d = Device::new(usb);
	replace(&mut d, "ux0:data/a", b"old").unwrap();
	sim.faults().unreadable_from = Some(70_000);
	assert!(matches!(
		replace(&mut d, "ux0:data/a", &bytes(80_000)),
		Err(Error::Damaged(_))
	));
	sim.faults().unreadable_from = None;
	state.lock().free = 100_000;
	assert!(matches!(
		replace(&mut d, "ux0:data/a", &bytes(200_000)),
		Err(Error::StorageFull(_))
	));
	assert_eq!(state.lock().read("ux0:data/a").unwrap(), b"old");
	assert_eq!(d.list(&p("ux0:data")).unwrap().len(), 1);
}

#[test]
fn gives_up_on_a_deaf_console() {
	let started = Instant::now();
	assert!(matches!(
		Usb::over(Cable::default().host(), &address(), 50),
		Err(Error::Disconnected(why)) if why.contains("does not answer")
	));
	assert!(started.elapsed() < Duration::from_secs(3));
}

/// A port that nobody reads, with room for so many bytes.
struct Unread {
	room: usize,
	unsent: Arc<AtomicUsize>,
	discards: Arc<AtomicUsize>,
}

impl Read for Unread {
	fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
		std::thread::sleep(Duration::from_millis(1));
		Err(ErrorKind::TimedOut.into())
	}
}

impl Write for Unread {
	fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
		if self.unsent.load(Ordering::Relaxed) + data.len() > self.room {
			std::thread::sleep(Duration::from_millis(1));
			return Err(ErrorKind::TimedOut.into());
		}
		self.unsent.fetch_add(data.len(), Ordering::Relaxed);
		Ok(data.len())
	}

	fn flush(&mut self) -> std::io::Result<()> {
		Ok(())
	}
}

impl Pipe for Unread {
	fn set_timeout(&mut self, _: Duration) -> std::io::Result<()> {
		Ok(())
	}

	fn discard_output(&mut self) {
		self.unsent.store(0, Ordering::Relaxed);
		self.discards.fetch_add(1, Ordering::Relaxed);
	}
}

/// A full port must not take the time of the next pings, and nothing may be left in it: Linux waits for that.
#[test]
fn gives_up_on_a_port_that_nobody_reads() {
	for room in [0, 1024] {
		let (unsent, discards) = <(Arc<AtomicUsize>, Arc<AtomicUsize>)>::default();
		let port = Unread {
			room,
			unsent: Arc::clone(&unsent),
			discards: Arc::clone(&discards),
		};
		assert!(matches!(
			Usb::over(Box::new(port), &address(), 10),
			Err(Error::Disconnected(why)) if why.contains("does not answer")
		));
		let discards = discards.load(Ordering::Relaxed);
		assert!(discards > 3, "{room}: only {discards} pings");
		assert_eq!(unsent.load(Ordering::Relaxed), 0, "{room}");
	}
}

/// A device that never stops sending.
struct Chatter;

impl Read for Chatter {
	fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
		std::thread::sleep(Duration::from_millis(1));
		buf.fill(b'x');
		Ok(buf.len())
	}
}

impl Write for Chatter {
	fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
		Ok(data.len())
	}

	fn flush(&mut self) -> std::io::Result<()> {
		Ok(())
	}
}

impl Pipe for Chatter {
	fn set_timeout(&mut self, _: Duration) -> std::io::Result<()> {
		Ok(())
	}
}

#[test]
fn gives_up_on_a_device_that_never_stops_sending() {
	let (done, wait) = std::sync::mpsc::channel();
	std::thread::spawn(move || {
		let _ = done.send(Usb::over(Box::new(Chatter), &address(), 100).map(drop));
	});
	let result = wait.recv_timeout(Duration::from_secs(3));
	assert!(matches!(result, Ok(Err(Error::Disconnected(_)))), "{result:?}");
}

/// The simulated console notices each rule that a host can break.
#[test]
fn the_simulated_console_is_strict() {
	let state = State::new();
	state.lock().write("ux0:data/a", bytes(6000)).unwrap();
	let (cable, sim) = memory(&state, HASTE);
	let mut host = cable.host();
	let mut ack = [0; 512];
	ack[..4].copy_from_slice(b"VCA1");
	let get = request(2, 1, 0, "ux0:data/a");
	let mut expect = |sent: &[&[u8]], rule: &str| {
		for data in sent {
			host.write_all(data).unwrap();
		}
		let end = Instant::now() + Duration::from_secs(3);
		let mut broken = Vec::new();
		while !broken.iter().any(|b: &String| b.contains(rule)) {
			assert!(Instant::now() < end, "{rule}: {broken:?}");
			// Reads late, so that the console sees what a host that does not read looks like.
			std::thread::sleep(Duration::from_millis(30));
			broken.extend(sim.broken());
			let _ = host.read(&mut [0; 9000]);
		}
		// Let an upload that is left open end.
		std::thread::sleep(Duration::from_millis(700));
		host.set_timeout(Duration::from_millis(50)).unwrap();
		while host.read(&mut [0; 9000]).is_ok() {}
		sim.broken();
	};
	expect(&[&get[..256], &get[256..]], "256 bytes that are no request");
	expect(&[&ack], "no request");
	expect(&[&get, &ack], "no acknowledgement");
	expect(&[&get, &ack, &ack, &ack], "no request");
	expect(&[&get, &ack[..100]], "100 bytes");
	expect(
		&[&request(5, 1, 0, "ux0:"), &request(5, 2, 0, "ux0:")],
		"read to its end",
	);
	expect(&[&get, &get], "instead of an acknowledgement");
	expect(
		&[&request(3, 2, 512, "ux0:data/b"), &[1; 512]],
		"before the console was ready",
	);
}
