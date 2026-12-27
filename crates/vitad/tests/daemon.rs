//! Clients against a daemon in this process, on simulated consoles.

#![cfg(unix)]
#![allow(clippy::unwrap_used)]

mod common;

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use common::{REPLACE, Rig, USB, ms, p, soon};
use serde_json::json;
use vita_link::command::{Button, Input};
use vita_link::sim::State;
use vita_link::usb::Usb;
use vita_link::{Access, Cancel, Command, Device, Error, Link, Progress, Result, Vita, WriteOptions};
use vitad::Client;
#[cfg(target_os = "linux")]
use vitad::daemon::Drives;
use vitad::daemon::{Bus, Config, Daemon};

const MIB: usize = 1 << 20;
/// At 20 ms for each 64 KiB this takes over 6 s to read, and twice that to write and check.
const LONG: usize = 20 * MIB;
/// An operation on [`LONG`] that is over after this was ended, also on a busy computer.
const ENDED: Duration = Duration::from_secs(5);

/// Bytes that show a wrong offset.
fn bytes(len: usize) -> Vec<u8> {
	(0..len).map(|i| (i % 251) as u8 ^ (i >> 16) as u8).collect()
}

fn put(vita: &mut dyn Vita, path: &str, data: &[u8]) -> Result<()> {
	vita.write(&p(path), data.len() as u64, &mut &data[..], REPLACE, &mut |_| {})
}

fn press(button: Button) -> [Command; 1] {
	[Command::Press(Input::Button(button))]
}

#[test]
fn does_every_operation() {
	let rig = Rig::new(Duration::ZERO);
	let mut c = rig.client();
	let info = c.info().unwrap();
	assert_eq!((info.link, info.address.as_str()), (Link::Usb, USB));
	assert_eq!(info.partitions, ["ux0", "ur0"]);

	let data = bytes(5 * MIB / 2);
	let mut seen = Vec::new();
	let mut progress = |x: Progress| seen.push(x);
	c.write(
		&p("ux0:data/a"),
		data.len() as u64,
		&mut &data[..],
		WriteOptions::default(),
		&mut progress,
	)
	.unwrap();
	assert_eq!(
		seen.last().map(|x| (x.done, x.total)),
		Some((data.len() as u64, data.len() as u64))
	);
	assert_eq!(rig.state.lock().read("ux0:data/a").unwrap(), data);
	let stat = c.stat(&p("ux0:data/a")).unwrap();
	assert_eq!(
		(stat.name.as_str(), stat.is_dir, stat.size),
		("a", false, data.len() as u64)
	);

	for (offset, len) in [
		(0, u64::MAX),
		(3, 2 * MIB as u64),
		(MIB as u64, MIB as u64),
		(0, 0),
		(u64::MAX, 9),
	] {
		let mut got = Vec::new();
		let n = c.read(&p("ux0:data/a"), offset, len, &mut got).unwrap();
		let start = data.len().min(usize::try_from(offset).unwrap());
		let end = data.len().min(start.saturating_add(usize::try_from(len).unwrap()));
		assert!(got == data[start..end] && n as usize == got.len(), "{offset} {len}");
	}

	c.mkdir(&p("ux0:data/d")).unwrap();
	c.rename(&p("ux0:data/a"), &p("ux0:data/d/b")).unwrap();
	let names: Vec<_> = c.list(&p("ux0:data")).unwrap().into_iter().map(|e| e.name).collect();
	assert_eq!(names, ["d"]);
	assert!(matches!(c.remove(&p("ux0:data/d")), Err(Error::NotEmpty(_))));
	assert!(matches!(c.stat(&p("ux0:data/a")), Err(Error::NotFound(_))));
	assert!(matches!(
		c.rename(&p("ux0:data/d"), &p("ur0:d")),
		Err(Error::CrossPartition(_))
	));
	let none = WriteOptions::default();
	assert!(matches!(
		c.write(&p("ux0:data/d/b"), 1, &mut &b"x"[..], none, &mut |_| {}),
		Err(Error::AlreadyExists(_))
	));
	c.remove(&p("ux0:data/d/b")).unwrap();
	c.remove(&p("ux0:data/d")).unwrap();
	assert_eq!(c.run(&[Command::Version]).unwrap(), "vitacompanion 1.13\n");
	put(&mut c, "ux0:data/empty", b"").unwrap();
	assert_eq!(rig.state.lock().read("ux0:data/empty").unwrap(), b"");
}

#[test]
fn an_early_refusal_does_not_upset_the_connection() {
	let rig = Rig::new(Duration::ZERO);
	let mut c = rig.client();
	// More than the socket holds, so that the daemon must take the rest off it.
	let data = bytes(4 * MIB);
	assert!(matches!(
		put(&mut c, "ur0:tai/config.txt", &data),
		Err(Error::NotAllowed(_))
	));
	rig.state.lock().free = 5;
	assert!(matches!(put(&mut c, "ux0:data/a", &data), Err(Error::StorageFull(_))));
	assert_eq!(c.list(&p("ux0:data")).unwrap(), []);
}

#[test]
fn a_source_that_fails_leaves_the_old_file() {
	struct Broken(usize);
	impl Read for Broken {
		fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
			let n = self.0.min(buf.len());
			self.0 -= n;
			if n == 0 {
				Err(ErrorKind::PermissionDenied.into())
			} else {
				Ok(n)
			}
		}
	}
	let rig = Rig::new(Duration::ZERO);
	let mut c = rig.client();
	put(&mut c, "ux0:data/a", b"old").unwrap();
	let failed = c.write(&p("ux0:data/a"), MIB as u64, &mut Broken(300_000), REPLACE, &mut |_| {});
	assert!(matches!(failed, Err(Error::Io(e)) if e.kind() == ErrorKind::PermissionDenied));
	let short = c.write(&p("ux0:data/a"), 9, &mut &b"new"[..], REPLACE, &mut |_| {});
	assert!(matches!(short, Err(Error::Io(e)) if e.kind() == ErrorKind::UnexpectedEof));
	assert_eq!(rig.state.lock().read("ux0:data/a").unwrap(), b"old");
	assert_eq!(c.list(&p("ux0:data")).unwrap().len(), 1);
}

#[test]
fn system_access_is_for_one_connection() {
	let rig = Rig::new(Duration::ZERO);
	let (mut a, mut b) = (rig.client(), rig.client());
	a.set_access(Access::System);
	put(&mut a, "ur0:tai/config.txt", b"*main\n").unwrap();
	assert!(matches!(
		put(&mut b, "ur0:tai/config.txt", b""),
		Err(Error::NotAllowed(_))
	));
	a.set_access(Access::Normal);
	assert!(matches!(
		put(&mut a, "ur0:tai/config.txt", b""),
		Err(Error::NotAllowed(_))
	));
}

#[test]
fn without_a_daemon() {
	let dir = common::Dir::new();
	let socket = dir.0.join("vitad/vitad.sock");
	assert!(Client::open(&socket, None).unwrap().is_none());
	// The socket of a daemon that was killed.
	fs::create_dir(dir.0.join("vitad")).unwrap();
	drop(UnixListener::bind(&socket).unwrap());
	assert!(socket.exists());
	assert!(Client::open(&socket, None).unwrap().is_none());
	assert!(Client::status_at(&socket).unwrap().is_none());
	// Something that is not a socket is a fault, not a missing daemon.
	fs::remove_file(&socket).unwrap();
	std::os::unix::fs::symlink(&socket, &socket).unwrap();
	assert!(matches!(Client::open(&socket, None), Err(Error::Disconnected(_))));
}

#[test]
fn starts_over_a_stale_socket_and_only_once() {
	let mut rig = Rig::new(Duration::ZERO);
	rig.daemon = None;
	assert!(!rig.socket().exists());
	drop(UnixListener::bind(rig.socket()).unwrap());
	let start = || {
		Daemon::start(
			Config::new(rig.dir.0.join("vitad")),
			Box::new(vitad::sim::Sim::default()),
		)
	};
	let first = start().unwrap();
	let second = start().map(drop).unwrap_err();
	assert_eq!(second.kind(), ErrorKind::AddrInUse);
	assert!(second.to_string().contains(&std::process::id().to_string()), "{second}");
	assert_eq!(rig.status().consoles, []);
	drop(first);
	drop(start().unwrap());
}

#[test]
fn a_waiting_client_hears_what_runs() {
	let rig = Rig::with(ms(20), |c| c.wait = ms(300));
	let data = bytes(3 * MIB);
	thread::scope(|s| {
		s.spawn(|| put(&mut rig.client(), "ux0:data/big", &data).unwrap());
		soon("the upload runs", || rig.running() == "write ux0:data/big");
		let mut c = rig.client();
		let since = Instant::now();
		let Err(Error::Busy(text)) = c.stat(&p("ux0:data")) else {
			panic!("not busy")
		};
		assert!(text.contains("write ux0:data/big"), "{text}");
		assert!(since.elapsed() >= ms(300));
		// The client is not harmed by it.
		soon("the upload ends", || c.stat(&p("ux0:data")).is_ok());
	});
	assert_eq!(rig.state.lock().read("ux0:data/big").unwrap(), data);
}

#[test]
fn live_input_is_refused_at_once_during_an_upload() {
	let rig = Rig::new(ms(20));
	let data = bytes(3 * MIB);
	thread::scope(|s| {
		s.spawn(|| put(&mut rig.client(), "ux0:data/big", &data).unwrap());
		soon("the upload runs", || rig.running() == "write ux0:data/big");
		// It would wait 10 s for its turn, which is longer than the upload takes.
		let Err(Error::Busy(text)) = rig.client().run(&press(Button::Cross)) else {
			panic!("not busy")
		};
		assert!(text.contains("write ux0:data/big"), "{text}");
	});
	assert!(
		rig.commands().iter().all(|c| !c.contains("press")),
		"nothing comes late"
	);
}

#[test]
fn live_input_runs_between_the_ranges_of_a_read() {
	let rig = Rig::new(ms(5));
	let data = bytes(8 * MIB);
	rig.state.lock().write("ux0:data/big", data.clone()).unwrap();
	let reading = AtomicBool::new(true);
	thread::scope(|s| {
		s.spawn(|| {
			let mut got = Vec::new();
			rig.client().read(&p("ux0:data/big"), 0, u64::MAX, &mut got).unwrap();
			reading.store(false, Ordering::SeqCst);
			assert!(got == data);
		});
		soon("the read runs", || rig.running() == "read ux0:data/big");
		let mut c = rig.client();
		for button in [Button::Cross, Button::Circle, Button::Up] {
			c.run(&press(button)).unwrap();
			c.run(&[Command::Release(Input::Button(button))]).unwrap();
		}
		assert!(reading.load(Ordering::SeqCst), "the input waited for the whole file");
	});
	assert_eq!(rig.commands().iter().filter(|c| c.contains("press")).count(), 3);
}

#[test]
fn a_small_request_goes_before_a_waiting_transfer() {
	let rig = Rig::new(ms(1));
	rig.state.lock().write("ux0:data/a", bytes(MIB)).unwrap();
	let wait = |ms| Command::Wait(Duration::from_millis(ms));
	thread::scope(|s| {
		// Under a second: after that a waiting transfer goes first.
		s.spawn(|| rig.client().run(&[wait(800)]).unwrap());
		soon("the wait runs", || rig.running() == "run wait 800ms");
		let read = s.spawn(|| {
			rig.client()
				.read(&p("ux0:data/a"), 0, 1 << 20, &mut Vec::new())
				.unwrap();
			Instant::now()
		});
		soon("the read waits", || rig.status().consoles[0].waiting == 1);
		let small = s.spawn(|| {
			rig.client().run(&[Command::Version, wait(50)]).unwrap();
			Instant::now()
		});
		assert!(small.join().unwrap() < read.join().unwrap());
	});
}

#[test]
fn a_transfer_is_not_starved_by_small_requests() {
	let rig = Rig::with(ms(1), |c| c.wait = Duration::from_secs(4));
	let done = AtomicBool::new(false);
	thread::scope(|s| {
		for _ in 0..3 {
			s.spawn(|| {
				let mut c = rig.client();
				while !done.load(Ordering::SeqCst) {
					c.run(&[Command::Version, Command::Wait(ms(20))]).unwrap();
				}
			});
		}
		// The first one is of the connection itself.
		soon("they run", || rig.commands().len() > 7);
		let result = put(&mut rig.client(), "ux0:data/a", &bytes(MIB / 2));
		done.store(true, Ordering::SeqCst);
		result.unwrap();
	});
}

#[test]
fn a_cancel_ends_only_its_own_operation() {
	let rig = Rig::new(ms(20));
	let mut c = rig.client();
	put(&mut c, "ux0:data/a", b"old").unwrap();
	let data = bytes(LONG);
	for op in ["write", "read"] {
		rig.state.lock().write("ux0:data/big", data.clone()).unwrap();
		let stop = Arc::new(AtomicBool::new(false));
		let asks = Arc::clone(&stop);
		c.set_cancel(Some(Arc::new(move || asks.load(Ordering::SeqCst))));
		thread::scope(|s| {
			s.spawn(|| {
				soon("it runs", || rig.running().starts_with(op));
				stop.store(true, Ordering::SeqCst);
			});
			let since = Instant::now();
			let result = if op == "write" {
				put(&mut c, "ux0:data/a", &data)
			} else {
				c.read(&p("ux0:data/big"), 0, u64::MAX, &mut Vec::new()).map(drop)
			};
			assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
			assert!(since.elapsed() < ENDED, "{:?}", since.elapsed());
		});
		c.set_cancel(None);
		soon("the daemon cleans up", || {
			let names: Vec<_> = c.list(&p("ux0:data")).unwrap().into_iter().map(|e| e.name).collect();
			names == ["a", "big"]
		});
	}
	assert_eq!(rig.state.lock().read("ux0:data/a").unwrap(), b"old");
}

#[test]
fn a_client_that_dies_takes_only_its_own_operation_with_it() {
	let rig = Rig::new(ms(20));
	let mut raw = rig.raw().hello();
	raw.ask(&json!({"op": "use", "target": null}));
	let size = 8 * MIB;
	raw.send(
		json!({"op": "write", "path": "ux0:data/x", "size": size, "options": {"overwrite": false, "verify": "Size"}})
			.to_string()
			.as_bytes(),
	);
	raw.send(&bytes(MIB));
	soon("it runs", || rig.running() == "write ux0:data/x");
	let other = thread::scope(|s| {
		let other = s.spawn(|| put(&mut rig.client(), "ux0:data/y", b"mine"));
		soon("the other waits", || rig.status().consoles[0].waiting == 1);
		drop(raw);
		other.join().unwrap()
	});
	other.unwrap();
	let names: Vec<_> = rig
		.client()
		.list(&p("ux0:data"))
		.unwrap()
		.into_iter()
		.map(|e| e.name)
		.collect();
	assert_eq!(names, ["y"]);
}

/// Between two requests another client would find no file, or start a transfer that lasts for minutes.
#[test]
fn a_replacement_is_one_operation() {
	let rig = Rig::new(ms(1));
	for name in ["a", "b"] {
		rig.state.lock().write(&format!("ux0:data/{name}"), vec![1]).unwrap();
	}
	let done = AtomicBool::new(false);
	thread::scope(|s| {
		s.spawn(|| {
			let mut c = rig.client();
			for _ in 0..30 {
				c.replace(&p("ux0:data/b"), &p("ux0:data/a")).unwrap();
				put(&mut c, "ux0:data/b", &[2]).unwrap();
			}
			done.store(true, Ordering::Relaxed);
		});
		let mut c = rig.client();
		while !done.load(Ordering::Relaxed) {
			c.stat(&p("ux0:data/a")).unwrap();
		}
	});
	assert_eq!(rig.state.lock().read("ux0:data/a").unwrap(), [2]);
	assert_eq!(rig.state.lock().list("ux0:data").unwrap().len(), 2);
}

#[test]
fn a_waiting_request_dies_with_its_client() {
	let rig = Rig::new(ms(1));
	rig.state.lock().write("ux0:data/a", vec![1]).unwrap();
	thread::scope(|s| {
		s.spawn(|| rig.client().run(&[Command::Wait(ms(3000))]).unwrap());
		soon("the wait runs", || rig.running() == "run wait 3000ms");
		let mut raw = rig.raw().hello();
		raw.ask(&json!({"op": "use", "target": null}));
		raw.send(json!({"op": "remove", "path": "ux0:data/a"}).to_string().as_bytes());
		soon("it waits", || rig.status().consoles[0].waiting == 1);
		drop(raw);
		soon("it is out of the queue", || rig.status().consoles[0].waiting == 0);
		assert_eq!(rig.running(), "run wait 3000ms", "it left at once");
	});
	rig.client().stat(&p("ux0:data/a")).unwrap();
}

#[test]
fn releases_what_a_lost_client_holds() {
	let rig = Rig::new(Duration::ZERO);
	let (mut a, mut b) = (rig.client(), rig.client());
	a.run(&press(Button::Cross)).unwrap();
	a.run(&press(Button::Up)).unwrap();
	a.run(&[Command::Release(Input::Button(Button::Up))]).unwrap();
	b.run(&press(Button::Circle)).unwrap();
	drop(a);
	soon("only its own is released", || {
		rig.commands().last().is_some_and(|c| c == "release cross")
	});
	drop(b);
	soon("the last one releases all", || {
		rig.commands().last().is_some_and(|c| c == "release all")
	});
	let count = rig.commands().len();
	let mut c = rig.client();
	c.run(&press(Button::Cross)).unwrap();
	c.run(&[Command::ReleaseAll]).unwrap();
	drop(c);
	soon("it is gone", || rig.status().consoles[0].running.is_none());
	thread::sleep(ms(30));
	assert_eq!(
		rig.commands().len(),
		count + 2,
		"nothing was held: {:?}",
		rig.commands()
	);
}

#[test]
fn a_cancelled_client_releases_too_and_after_an_upload() {
	let rig = Rig::new(ms(20));
	let mut c = rig.client();
	c.run(&press(Button::Cross)).unwrap();
	let data = bytes(2 * MIB);
	thread::scope(|s| {
		s.spawn(|| put(&mut rig.client(), "ux0:data/big", &data).unwrap());
		soon("the upload runs", || rig.running() == "write ux0:data/big");
		c.set_cancel(Some(Arc::new(|| true)));
		assert!(matches!(c.stat(&p("ux0:data")), Err(Error::Cancelled)));
	});
	soon("the button goes up", || {
		rig.commands().last().is_some_and(|c| c == "release all")
	});
}

#[test]
fn unplug_in_the_middle_of_a_transfer_and_plug_in_again() {
	let rig = Rig::new(ms(20));
	let mut c = rig.client();
	put(&mut c, "ux0:data/a", b"old").unwrap();
	let data = bytes(LONG);
	for op in ["write", "read"] {
		rig.state.lock().write("ux0:data/big", data.clone()).unwrap();
		thread::scope(|s| {
			s.spawn(|| {
				soon("it runs", || rig.running().starts_with(op));
				rig.sim.unplug(USB);
			});
			let since = Instant::now();
			let result = if op == "write" {
				put(&mut c, "ux0:data/a", &data)
			} else {
				c.read(&p("ux0:data/big"), 0, u64::MAX, &mut Vec::new()).map(drop)
			};
			assert!(matches!(result, Err(Error::Disconnected(_))), "{result:?}");
			assert!(since.elapsed() < ENDED, "{:?}", since.elapsed());
		});
		soon("the console is gone", || rig.status().consoles.is_empty());
		assert!(matches!(c.stat(&p("ux0:data")), Err(Error::Disconnected(_))));
		assert!(matches!(Client::open(&rig.socket(), None), Err(Error::Disconnected(_))));
		rig.sim.plug(USB, &rig.state, ms(20));
		soon("the same client works again", || c.stat(&p("ux0:data")).is_ok());
	}
	assert_eq!(rig.state.lock().read("ux0:data/a").unwrap(), b"old");
}

#[test]
fn a_connection_that_breaks_is_opened_again() {
	let rig = Rig::new(Duration::ZERO);
	let mut c = rig.client();
	// The port stays, as after a hiccup of the USB stack: the old connection fails and a new one works.
	rig.sim.plug(USB, &rig.state, Duration::ZERO);
	assert!(matches!(c.stat(&p("ux0:data")), Err(Error::Disconnected(_))));
	c.stat(&p("ux0:data")).unwrap();
}

#[test]
fn a_long_operation_gives_signs_of_life() {
	let rig = Rig::new(ms(80));
	rig.state.lock().write("ux0:data/big", bytes(MIB)).unwrap();
	let ask = || {
		let mut raw = rig.raw().hello();
		raw.ask(&json!({"op": "use", "target": null}));
		raw.send(
			json!({"op": "read", "path": "ux0:data/big", "offset": 0, "len": MIB})
				.to_string()
				.as_bytes(),
		);
		raw
	};
	let mut first = ask();
	soon("it runs", || rig.running().starts_with("read"));
	let mut second = ask();
	// The first works for more than a second, and the second waits that long.
	assert_eq!(first.frame(), br#"{"alive":{}}"#);
	assert_eq!(second.frame(), br#"{"alive":{}}"#);
	assert_eq!(first.reply(), json!({"ok": null}));
	assert_eq!(second.reply(), json!({"ok": null}));
}

#[test]
fn a_client_that_takes_nothing_holds_nobody_up() {
	let rig = Rig::new(Duration::ZERO);
	rig.state.lock().write("ux0:data/big", bytes(MIB)).unwrap();
	let mut slow = rig.raw().hello();
	slow.ask(&json!({"op": "use", "target": null}));
	slow.send(
		json!({"op": "read", "path": "ux0:data/big", "offset": 0, "len": MIB})
			.to_string()
			.as_bytes(),
	);
	soon("its data is on the way", || !rig.running().starts_with("read"));
	let mut c = rig.client();
	let since = Instant::now();
	for _ in 0..20 {
		c.stat(&p("ux0:data")).unwrap();
	}
	assert!(since.elapsed() < Duration::from_secs(3), "{:?}", since.elapsed());
	assert_eq!(slow.reply(), json!({"ok": null}));
	assert_eq!(slow.frame(), bytes(MIB));
	assert_eq!(slow.frame(), b"");
}

#[test]
fn a_client_that_sends_nothing_loses_its_upload() {
	let rig = Rig::new(Duration::ZERO);
	let mut slow = rig.raw().hello();
	slow.ask(&json!({"op": "use", "target": null}));
	slow.send(
		json!({"op": "write", "path": "ux0:data/x", "size": 10, "options": {"overwrite": false, "verify": "Size"}})
			.to_string()
			.as_bytes(),
	);
	soon("it runs", || rig.running() == "write ux0:data/x");
	put(&mut rig.client(), "ux0:data/y", b"1").unwrap();
	let reply = slow.reply();
	assert!(
		reply["error"]["detail"].as_str().unwrap().contains("sent no data"),
		"{reply}"
	);
	assert!(slow.ended());
	assert_eq!(rig.client().list(&p("ux0:data")).unwrap().len(), 1);
}

#[test]
fn garbage_ends_only_its_own_connection() {
	let rig = Rig::new(Duration::ZERO);
	let mut c = rig.client();
	for bad in [
		&b"GET / HTTP/1.1\r\n\r\n"[..],
		&[0xFF; 64],
		&[0; 4],
		b"\0\0\0\x02{",
		b"\0\0\0\x02hi",
	] {
		let mut raw = rig.raw();
		let _ = raw.0.write_all(bad);
		if bad.len() < 6 {
			// The rest never comes; the end of the stream is as good as the time limit.
			raw.0.shutdown(std::net::Shutdown::Write).unwrap();
		}
		assert!(raw.ended(), "{bad:?}");
	}
	for bad in [
		"[]",
		"7",
		"{}",
		r#"{"op":"fly"}"#,
		r#"{"op":"read","path":"ux0:a"}"#,
		r#"{"op":"remove","path":"os0:x"}"#,
	] {
		let mut raw = rig.raw().hello();
		raw.send(bad.as_bytes());
		assert_eq!(raw.reply()["error"]["kind"], "Protocol", "{bad}");
		assert!(raw.ended(), "{bad}");
	}
	let mut raw = rig.raw().hello();
	raw.ask(&json!({"op": "use", "target": null}));
	let huge = raw.ask(&json!({"op": "read", "path": "ux0:data", "offset": 0, "len": u64::MAX}));
	assert_eq!(huge["error"]["kind"], "Protocol", "{huge}");
	raw.send(
		json!({"op": "write", "path": "ux0:data/x", "size": 1, "options": {"overwrite": false, "verify": "Size"}})
			.to_string()
			.as_bytes(),
	);
	raw.send(b"too long");
	assert_eq!(raw.reply()["error"]["kind"], "Io");
	assert!(raw.ended());
	assert_eq!(c.list(&p("ux0:data")).unwrap(), []);
}

#[test]
fn another_protocol_is_told_who_is_old() {
	let rig = Rig::new(Duration::ZERO);
	for (proto, old) in [(0, "update this program"), (2, "update vitad")] {
		let mut raw = rig.raw();
		let reply = raw.ask(&json!({"op": "hello", "proto": proto, "version": "9.9.9", "new": [1]}));
		let text = reply["error"]["detail"].as_str().unwrap();
		assert!(text.contains(old) && text.contains("9.9.9"), "{text}");
		assert!(raw.ended());
	}
	let mut raw = rig.raw();
	assert_eq!(raw.ask(&json!({"op": "status"}))["error"]["kind"], "Protocol");
}

#[test]
fn turns_away_too_many_clients() {
	let rig = Rig::new(Duration::ZERO);
	let mut all: Vec<_> = (0..64).map(|_| rig.raw().hello()).collect();
	assert!(matches!(Client::open(&rig.socket(), None), Err(Error::Busy(_))));
	all.truncate(60);
	soon("there is room again", || Client::open(&rig.socket(), None).is_ok());
}

#[test]
fn finds_the_console_that_is_meant() {
	let wifi = State::new();
	let rig = Rig::with(Duration::ZERO, |c| c.wifi = vec!["Vita.lan".into()]);
	let open = |target| Client::open(&rig.socket(), target).map(Option::unwrap);
	// Nothing answers there yet; the daemon tries again and again.
	assert!(matches!(open(Some("vita.lan")), Err(Error::Disconnected(_))));
	rig.sim.plug("vita.lan", &wifi, Duration::ZERO);
	soon("the console on Wi-Fi answers", || open(Some("vita.lan")).is_ok());
	assert_eq!(open(Some("vita.lan")).unwrap().info().unwrap().link, Link::Net);
	// The cable is meant when no console is named.
	assert_eq!(open(None).unwrap().info().unwrap().link, Link::Usb);
	rig.sim.unplug(USB);
	soon("the cable is out", || rig.status().consoles.len() == 1);
	assert_eq!(open(None).unwrap().info().unwrap().link, Link::Net);
	// One that is not in the configuration is connected when somebody asks, and forgotten when it does not answer.
	assert!(matches!(open(Some("10.0.0.9")), Err(Error::Disconnected(_))));
	soon("it is forgotten", || rig.status().consoles.len() == 1);
	rig.sim.plug("10.0.0.9", &State::new(), Duration::ZERO);
	open(Some("10.0.0.9")).unwrap();
	assert!(matches!(open(None), Err(Error::Disconnected(text)) if text.contains("10.0.0.9")));
	assert!(matches!(open(Some("/dev/ttyTEST7")), Err(Error::Disconnected(_))));
	for port in [USB, "/dev/ttyTEST1"] {
		rig.sim.plug(port, &State::new(), Duration::ZERO);
	}
	soon(
		"both are there",
		|| matches!(open(None), Err(Error::Disconnected(text)) if text.contains(USB) && text.contains("TEST1")),
	);
	open(Some("/dev/ttyTEST1")).unwrap();
}

#[test]
fn ends_although_clients_work() {
	let mut rig = Rig::new(ms(20));
	let mut c = rig.client();
	let socket = rig.socket();
	let daemon = rig.daemon.take();
	thread::scope(|s| {
		let work = s.spawn(move || {
			let result = put(&mut c, "ux0:data/big", &bytes(8 * MIB));
			(result, c.stat(&p("ux0:data")))
		});
		soon("it runs", || rig.running().starts_with("write"));
		let since = Instant::now();
		drop(daemon);
		assert!(since.elapsed() < Duration::from_secs(2), "{:?}", since.elapsed());
		let (upload, next) = work.join().unwrap();
		assert!(matches!(upload, Err(Error::Disconnected(_))), "{upload:?}");
		assert!(matches!(next, Err(Error::Disconnected(text)) if text.contains("stopped")));
	});
	assert!(!socket.exists());
	assert_eq!(
		rig.state.lock().list("ux0:data").unwrap().len(),
		0,
		"the half upload is gone"
	);
}

const WIFI: &str = "vita.lan";

fn wifi(rig: &Rig) -> Result<Client> {
	Client::open(&rig.socket(), Some(WIFI)).map(Option::unwrap)
}

/// Over Wi-Fi the console keeps a button down when the connection ends, so the next connection must let it go.
#[test]
fn a_new_connection_lets_go_of_every_input() {
	let console = State::new();
	let rig = Rig::with(Duration::ZERO, |c| c.wifi = vec![WIFI.into()]);
	rig.sim.plug(WIFI, &console, Duration::ZERO);
	soon("it answers", || wifi(&rig).is_ok());
	let (mut a, mut b) = (wifi(&rig).unwrap(), wifi(&rig).unwrap());
	a.run(&press(Button::Cross)).unwrap();
	// Another program is the first to see that the connection is gone.
	rig.sim.plug(WIFI, &console, Duration::ZERO);
	assert!(matches!(b.stat(&p("ux0:data")), Err(Error::Disconnected(_))));
	soon("it is connected again", || b.stat(&p("ux0:data")).is_ok());
	let commands = console.lock().commands.clone();
	let pressed = commands.iter().position(|c| c == "press cross").unwrap();
	assert!(commands[pressed..].contains(&"release all".into()), "{commands:?}");
}

/// Input is refused during an upload, a release too. So nothing may be down when it starts.
#[test]
fn an_upload_lets_go_of_every_input_first() {
	let rig = Rig::new(ms(20));
	let mut a = rig.client();
	a.run(&press(Button::Up)).unwrap();
	let before = rig.commands().len();
	thread::scope(|s| {
		s.spawn(|| put(&mut rig.client(), "ux0:data/big", &bytes(3 * MIB)).unwrap());
		soon("the upload runs", || rig.running() == "write ux0:data/big");
		soon("up is let go", || rig.commands()[before..] == ["release all"]);
		let release = a.run(&[Command::Release(Input::Button(Button::Up))]);
		assert!(matches!(release, Err(Error::Busy(_))), "{release:?}");
	});
	drop(a);
	put(&mut rig.client(), "ux0:data/small", b"1").unwrap();
	assert_eq!(rig.commands().len(), before + 1, "nothing is down any more");
}

/// Only the owner thread opens a connection again, so it must not wait for one in the mount.
#[cfg(target_os = "linux")]
#[test]
fn a_loss_during_the_mount_is_repaired() {
	let console = State::new();
	let rig = Rig::with(Duration::ZERO, |c| {
		(c.wait, c.wifi) = (ms(100), vec![WIFI.into()]);
		let base = c.folder.with_file_name("drives");
		// Many names that are taken make the mount start late, so that a client is faster.
		fs::create_dir_all(&base).unwrap();
		fs::write(base.join("PS Vita"), b"").unwrap();
		for n in 2..90 {
			fs::write(base.join(format!("PS Vita ({n})")), b"").unwrap();
		}
		c.drives = Some(Drives::below(base, Some(c.folder.with_file_name("state"))));
	});
	rig.sim.unplug(USB);
	let uploads = AtomicBool::new(false);
	thread::scope(|s| {
		// They ask at different moments, so that one of them comes right after the connection.
		for n in 0..30 {
			let (rig, uploads) = (&rig, &uploads);
			s.spawn(move || {
				let mut raw = rig.raw().hello();
				thread::sleep(ms(n * 50 / 30));
				while raw.ask(&json!({"op": "use", "target": WIFI})).get("ok").is_none() {
					thread::sleep(ms(1));
				}
				if uploads.swap(true, Ordering::SeqCst) {
					return;
				}
				raw.send(&write("ux0:data/x", 8 * MIB));
				for _ in 0..8 {
					// It ends early.
					let _ = raw.0.write_all(&(MIB as u32).to_be_bytes());
					let _ = raw.0.write_all(&vec![1; MIB]);
				}
				assert_eq!(raw.reply()["error"]["kind"], "Disconnected");
			});
		}
		thread::sleep(ms(200));
		rig.sim.plug(WIFI, &console, ms(20));
		soon("the upload runs", || rig.running() == "write ux0:data/x");
		thread::sleep(ms(300));
		rig.sim.plug(WIFI, &console, Duration::ZERO);
	});
	soon("it is connected again", || rig.status().consoles[0].info.is_some());
}

/// A daemon with one console that speaks the USB protocol. `haste` divides the time limits of both sides.
struct Cabled {
	_daemon: Daemon,
	console: vita_link::sim::usb::Sim,
	dir: common::Dir,
}

struct Cable(vita_link::sim::usb::Cable, u32);

impl Bus for Cable {
	fn ports(&self) -> Result<Vec<String>> {
		Ok(vec![USB.into()])
	}

	fn open(&self, address: &str, _: Option<Cancel>) -> Result<Box<dyn Vita>> {
		Ok(Box::new(Device::new(Usb::over(self.0.host(), address, self.1)?)))
	}
}

/// A port whose console never answers. Tells whether a try to connect began and ended.
struct Silent(Arc<AtomicBool>, Arc<AtomicBool>);

impl Bus for Silent {
	fn ports(&self) -> Result<Vec<String>> {
		Ok(vec![USB.into()])
	}

	fn open(&self, _: &str, cancel: Option<Cancel>) -> Result<Box<dyn Vita>> {
		self.0.store(true, Ordering::SeqCst);
		while !cancel.as_ref().unwrap()() {
			thread::sleep(ms(5));
		}
		self.1.store(true, Ordering::SeqCst);
		Err(Error::Cancelled)
	}
}

#[test]
fn a_port_that_never_answers_holds_neither_a_client_nor_the_end() {
	let dir = common::Dir::new();
	let (began, ended) = <(Arc<AtomicBool>, Arc<AtomicBool>)>::default();
	let bus = Silent(Arc::clone(&began), Arc::clone(&ended));
	let daemon = Daemon::start(Config::new(dir.0.join("vitad")), Box::new(bus)).unwrap();
	soon("it connects", || began.load(Ordering::SeqCst));
	let since = Instant::now();
	let cancel: Cancel = Arc::new(move || since.elapsed() > ms(50));
	let client = Client::open_with(&daemon.socket(), None, Some(cancel));
	assert!(matches!(client, Err(Error::Cancelled)));
	drop(daemon);
	assert!(ended.load(Ordering::SeqCst));
}

impl Cabled {
	fn new(haste: u32) -> Self {
		let dir = common::Dir::new();
		let (cable, console) = vita_link::sim::usb::memory(&State::new(), haste);
		let mut config = Config::new(dir.0.join("vitad"));
		(config.poll, config.pause, config.wait) = (ms(10), ms(30), config.wait / haste);
		let daemon = Daemon::start(config, Box::new(Cable(cable, haste))).unwrap();
		let this = Self {
			_daemon: daemon,
			console,
			dir,
		};
		soon("it is connected", || Client::open(&this.socket(), None).is_ok());
		this
	}

	fn socket(&self) -> PathBuf {
		self.dir.0.join("vitad/vitad.sock")
	}

	fn status(&self) -> vitad::ConsoleStatus {
		Client::status_at(&self.socket()).unwrap().unwrap().consoles.remove(0)
	}
}

/// The port of a console that sleeps can stay. To find out takes 25 s, so not every request may do it.
#[test]
fn a_console_that_stops_answering_is_lost() {
	let rig = Cabled::new(20);
	let mut c = Client::open(&rig.socket(), None).unwrap().unwrap();
	c.stat(&p("ux0:data")).unwrap();
	rig.console.faults().lose = u32::MAX;
	assert!(matches!(c.stat(&p("ux0:data")), Err(Error::Disconnected(_))));
	for _ in 0..4 {
		let since = Instant::now();
		assert!(c.stat(&p("ux0:data")).is_err());
		assert!(
			since.elapsed() < ms(1000),
			"it was waited for again: {:?}",
			since.elapsed()
		);
	}
	assert!(rig.status().problem.is_some());
	rig.console.faults().lose = 0;
	soon("it works again", || c.stat(&p("ux0:data")).is_ok());
}

fn write(path: &str, size: usize) -> Vec<u8> {
	json!({"op": "write", "path": path, "size": size, "options": {"overwrite": true, "verify": "Size"}})
		.to_string()
		.into()
}

/// The console gives up after 5 s without 64 KiB, however many bytes came.
#[test]
fn a_client_that_sends_a_byte_now_and_then_loses_its_upload() {
	let rig = Cabled::new(1);
	let mut slow = common::Raw(UnixStream::connect(rig.socket()).unwrap()).hello();
	slow.ask(&json!({"op": "use", "target": null}));
	slow.send(&write("ux0:data/x", MIB));
	slow.send(&bytes(MIB / 8));
	soon("it runs", || rig.status().running.is_some());
	let since = Instant::now();
	while rig.status().running.is_some() {
		assert!(since.elapsed() < Duration::from_secs(15), "it still has the console");
		// A frame of one byte.
		let _ = slow.0.write_all(&[0, 0, 0, 1, 1]);
		thread::sleep(ms(500));
	}
	Client::open(&rig.socket(), None)
		.unwrap()
		.unwrap()
		.stat(&p("ux0:data"))
		.unwrap();
}

#[test]
fn half_a_message_does_not_keep_the_console() {
	let rig = Rig::new(Duration::ZERO);
	let mut slow = rig.raw().hello();
	slow.ask(&json!({"op": "use", "target": null}));
	slow.send(&write("ux0:data/x", MIB));
	slow.0.write_all(&(MIB as u32).to_be_bytes()).unwrap();
	slow.0.write_all(b"some").unwrap();
	soon("it runs", || rig.running() == "write ux0:data/x");
	let since = Instant::now();
	soon("it ends", || rig.running().is_empty());
	assert!(since.elapsed() < Duration::from_secs(6), "{:?}", since.elapsed());
}

/// The runtime folder can go and come back while the daemon runs. What is there then belongs to another daemon.
#[test]
fn a_daemon_that_nobody_can_find_leaves_the_next_one_alone() {
	let mut rig = Rig::new(Duration::ZERO);
	let first = rig.daemon.take().unwrap();
	let reachable = first.reachable();
	assert!(reachable());
	fs::remove_dir_all(rig.dir.0.join("vitad")).unwrap();
	assert!(!reachable());
	let next = Daemon::start(
		Config::new(rig.dir.0.join("vitad")),
		Box::new(vitad::sim::Sim::default()),
	);
	rig.daemon = Some(next.unwrap());
	assert!(!reachable());
	let (done, wait) = std::sync::mpsc::channel();
	thread::spawn(move || {
		drop(first);
		done.send(()).unwrap();
	});
	wait.recv_timeout(Duration::from_secs(10)).expect("the first one ends");
	assert_eq!(rig.status().consoles, [], "the next one still listens");
}
