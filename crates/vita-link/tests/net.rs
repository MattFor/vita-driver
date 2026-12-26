//! The network transport against the simulated console.
#![cfg(feature = "sim")]
#![allow(clippy::unwrap_used)]

use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use vita_link::command::{Button, Input};
use vita_link::net::{Net, Settings};
use vita_link::sim::State;
use vita_link::sim::net::Server;
use vita_link::{Command, Device, Error, Link, Result, Transport, Verify, Vita, VitaPath, WriteOptions};

const HERE: &str = "127.0.0.1";

fn console() -> (Server, State) {
	let state = State::new();
	(Server::start(state.clone()).unwrap(), state)
}

fn net(server: &Server) -> Net {
	Net::connect_with(HERE, server.settings()).unwrap()
}

fn p(s: &str) -> VitaPath {
	VitaPath::parse(s).unwrap()
}

fn put(t: &mut Net, path: &str, data: &[u8]) -> Result<()> {
	t.put(path, data.len() as u64, &mut &data[..], &mut |_| {})
}

fn get(t: &mut Net, path: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
	let mut out = Vec::new();
	let n = t.get(path, offset, len, &mut out)?;
	assert_eq!(n, out.len() as u64);
	Ok(out)
}

/// Bytes that ASCII mode would change.
fn sample(len: usize) -> Vec<u8> {
	(0..len)
		.map(|i| match i % 7 {
			0 => b'\n',
			1 => b'\r',
			3 => b'\0',
			_ => (i / 7) as u8,
		})
		.collect()
}

fn wait_for_no_clients(server: &Server) {
	let start = Instant::now();
	while server.clients() > 0 && start.elapsed() < Duration::from_secs(10) {
		thread::sleep(Duration::from_millis(2));
	}
	assert_eq!(server.clients(), 0);
}

#[test]
fn device_works_over_the_network() {
	let (server, state) = console();
	let mut d = Device::new(net(&server));
	let info = d.info().unwrap();
	assert_eq!((info.link, info.address.as_str()), (Link::Net, HERE));
	assert_eq!((info.companion.as_str(), info.partitions.len()), ("1.13", 2));

	let file = p("ux0:data/a b.bin");
	let overwrite = WriteOptions {
		overwrite: true,
		verify: Verify::Contents,
	};
	for len in [0, 1, 200_000, 3_000_000] {
		let data = sample(len);
		let mut last = 0;
		d.write(&file, len as u64, &mut &data[..], overwrite, &mut |p| last = p.done)
			.unwrap();
		assert_eq!(last, len as u64);
		assert!(state.lock().read(file.as_str()).unwrap() == data);
		assert_eq!(d.list(&p("ux0:data")).unwrap().len(), 1);
		let mut back = Vec::new();
		assert_eq!(d.read(&file, 0, u64::MAX, &mut back).unwrap(), len as u64);
		assert!(back == data);
	}

	let entry = d.stat(&file).unwrap();
	assert_eq!(
		(entry.name.as_str(), entry.is_dir, entry.size),
		("a b.bin", false, 3_000_000)
	);
	assert_eq!(entry.modified, Some(state.lock().get(file.as_str()).unwrap().modified));
	assert_eq!(d.stat(&p("ux0:")).unwrap().name, "ux0");
	assert!(d.list(&p("ur0:")).unwrap().iter().any(|e| e.name == "tai" && e.is_dir));

	d.mkdir(&p("ux0:data/dir")).unwrap();
	d.rename(&file, &p("ux0:data/dir/c")).unwrap();
	assert!(matches!(d.remove(&p("ux0:data/dir")), Err(Error::NotEmpty(_))));
	d.remove(&p("ux0:data/dir/c")).unwrap();
	d.remove(&p("ux0:data/dir")).unwrap();
	assert!(d.list(&p("ux0:data")).unwrap().is_empty());
}

#[test]
fn one_binary_session_does_everything_and_says_goodbye() {
	let (server, _) = console();
	let mut t = net(&server);
	put(&mut t, "ux0:data/a", &sample(100_000)).unwrap();
	get(&mut t, "ux0:data/a", 5, 10).unwrap();
	t.list("ux0:data").unwrap();
	drop(t);
	wait_for_no_clients(&server);
	let log = server.ftp_log();
	assert_eq!((log[0].as_str(), log.last().unwrap().as_str()), ("TYPE I", "QUIT"));
	assert_eq!(log.iter().filter(|l| l.starts_with("TYPE")).count(), 1);
	assert!(
		!log.iter().any(|l| l.starts_with("LIST") || l.starts_with("CWD")),
		"{log:?}"
	);
}

#[test]
fn reads_ranges() {
	let (server, state) = console();
	let data = sample(5_000_000);
	state.lock().write("ux0:data/big", data.clone()).unwrap();
	let mut t = net(&server);
	for (offset, len) in [
		(0, 10),
		(1, 1),
		(999_999, 1_048_576),
		(4_999_990, 10),
		(4_999_990, 100),
		(5_000_000, 5),
		(9_000_000, 5),
	] {
		let want = &data[offset.min(data.len())..(offset + len).min(data.len())];
		let part = get(&mut t, "ux0:data/big", offset as u64, len as u64).unwrap();
		assert!(part == want, "{offset}+{len}");
	}
	assert!(matches!(
		get(&mut t, "ux0:data/big", 1 << 31, 1),
		Err(Error::Unsupported(_))
	));
	let log = server.ftp_log();
	assert_eq!(
		log.iter().filter(|l| l.starts_with("TYPE")).count(),
		1,
		"an early end keeps the session"
	);
}

#[test]
fn names_the_reason_of_a_refusal() {
	let (server, _) = console();
	let mut t = net(&server);
	put(&mut t, "ux0:data/file", b"x").unwrap();
	t.mkdir("ux0:data/dir").unwrap();

	let not_found = |r: Result<()>, path: &str| match r {
		Err(Error::NotFound(p)) => assert_eq!(p, path),
		r => panic!("{path}: {r:?}"),
	};
	not_found(t.stat("ux0:data/no").map(drop), "ux0:data/no");
	not_found(t.list("ux0:data/no").map(drop), "ux0:data/no");
	not_found(get(&mut t, "ux0:data/no", 0, 1).map(drop), "ux0:data/no");
	not_found(t.remove("ux0:data/no"), "ux0:data/no");
	not_found(t.rename("ux0:data/no", "ux0:data/b"), "ux0:data/no");
	not_found(t.mkdir("ux0:no/dir"), "ux0:no");
	not_found(put(&mut t, "ux0:no/a", b"x"), "ux0:no");
	not_found(t.rename("ux0:data/file", "ux0:no/a"), "ux0:no");
	not_found(t.stat("uma0:").map(drop), "uma0:");

	assert!(matches!(t.list("ux0:data/file"), Err(Error::NotDirectory(_))));
	assert!(matches!(t.mkdir("ux0:data/file/x"), Err(Error::NotDirectory(_))));
	assert!(matches!(get(&mut t, "ux0:data/dir", 0, 1), Err(Error::IsDirectory(_))));
	assert!(matches!(put(&mut t, "ux0:data/dir", b"x"), Err(Error::IsDirectory(_))));
	assert!(matches!(t.mkdir("ux0:data/dir"), Err(Error::AlreadyExists(_))));
	assert!(matches!(
		t.rename("ux0:data/file", "ux0:data/dir"),
		Err(Error::AlreadyExists(_))
	));
	assert!(matches!(
		t.rename("ux0:data/file", "ur0:file"),
		Err(Error::CrossPartition(_))
	));
	assert!(matches!(
		t.stat("ux0:data/a\r\nDELE /ux0:/data/file"),
		Err(Error::InvalidPath(_))
	));

	server.faults().replies = vec![
		("DELE", "550 Could not delete the file."),
		("RETR", "550 File not found."),
		("MLSD", "502 Sorry, command not implemented. :("),
	];
	assert!(matches!(t.remove("ux0:data/file"), Err(Error::Refused(_))));
	assert!(matches!(get(&mut t, "ux0:data/file", 0, 1), Err(Error::Refused(_))));
	assert!(matches!(t.list("ux0:data"), Err(Error::Unsupported(_))));
	assert_eq!(get(&mut t, "ux0:data/file", 0, 9).unwrap(), b"x");
}

#[test]
fn a_cut_upload_never_passes() {
	let (server, state) = console();
	let mut d = Device::new(net(&server));
	let options = WriteOptions {
		overwrite: true,
		verify: Verify::Size,
	};
	let file = p("ux0:data/a");
	d.write(&file, 3, &mut &b"old"[..], options, &mut |_| {}).unwrap();
	let data = sample(300_000);
	for cut in [0, 1, 299_999] {
		server.faults().cut = Some(cut);
		let result = d.write(&file, data.len() as u64, &mut &data[..], options, &mut |_| {});
		assert!(result.is_err(), "cut at {cut}");
		server.faults().cut = None;
		let c = state.lock();
		assert_eq!(c.read("ux0:data/a"), Ok(&b"old"[..]));
		assert_eq!(c.list("ux0:data").unwrap().len(), 1, "a part stayed");
	}
	// Without the second look that `Device` takes.
	server.faults().cut = Some(5);
	assert!(matches!(
		put(d.transport(), "ux0:data/b", b"0123456789"),
		Err(Error::Damaged(_))
	));
	server.faults().cut = None;
	// The source is shorter than it said.
	let short = d.transport().put("ux0:data/b", 10, &mut &b"short"[..], &mut |_| {});
	assert!(matches!(short, Err(Error::Io(_))), "{short:?}");
	assert!(state.lock().get("ux0:data/b").is_err());
	d.write(&file, data.len() as u64, &mut &data[..], options, &mut |_| {})
		.unwrap();
}

#[test]
fn a_cut_download_is_an_error() {
	let (server, state) = console();
	state.lock().write("ux0:data/a", sample(300_000)).unwrap();
	let mut t = net(&server);
	server.faults().cut = Some(100_000);
	assert!(matches!(get(&mut t, "ux0:data/a", 0, 300_000), Err(Error::Refused(_))));
	server.faults().cut = Some(5);
	assert!(t.list("ux0:").is_err());
	server.faults().cut = None;
	assert_eq!(get(&mut t, "ux0:data/a", 0, 300_000).unwrap().len(), 300_000);
}

#[test]
fn a_stall_ends_in_time() {
	let (server, state) = console();
	state.lock().write("ux0:data/a", sample(300_000)).unwrap();
	let settings = Settings {
		timeout: Duration::from_secs(1),
		..server.settings()
	};
	// Only the stall is about the short limit, so a slow machine gets more than one try to connect.
	let mut t = (0..20).find_map(|_| Net::connect_with(HERE, settings).ok()).unwrap();
	server.faults().stall = Some(1000);
	let start = Instant::now();
	assert!(matches!(get(&mut t, "ux0:data/a", 0, 300_000), Err(Error::Timeout(_))));
	assert!(matches!(
		put(&mut t, "ux0:data/b", &sample(20_000_000)),
		Err(Error::Timeout(_))
	));
	assert!(
		start.elapsed() < Duration::from_secs(14),
		"sooner than the console's own 15 s"
	);
	server.faults().stall = None;
	let mut t = net(&server);
	assert_eq!(get(&mut t, "ux0:data/a", 0, 300_000).unwrap().len(), 300_000);
}

#[test]
fn a_busy_console_gets_a_few_tries() {
	let (server, _) = console();
	let mut t = net(&server);
	let busy = ("STOR", "450 Transfer slot unavailable; retry later.");
	server.faults().replies = vec![busy; 2];
	put(&mut t, "ux0:data/a", b"x").unwrap();
	server.faults().replies = vec![busy; 100];
	assert!(matches!(put(&mut t, "ux0:data/a", b"x"), Err(Error::Busy(_))));
	assert!(server.faults().replies.len() >= 90);
	server.faults().replies.clear();
	assert_eq!(get(&mut t, "ux0:data/a", 0, 9).unwrap(), b"x");

	// The console takes 8 clients.
	let mut others: Vec<_> = (0..7)
		.map(|_| TcpStream::connect((HERE, server.settings().ftp_port)).unwrap())
		.collect();
	for o in &mut others {
		o.read_exact(&mut [0; 4]).unwrap();
	}
	let mut late = net(&server);
	assert!(matches!(late.stat("ux0:"), Err(Error::Busy(_))));
	t.stat("ux0:").unwrap();
}

struct Count(Arc<AtomicU64>);

impl Write for Count {
	fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
		self.0.fetch_add(data.len() as u64, Ordering::Relaxed);
		Ok(data.len())
	}

	fn flush(&mut self) -> std::io::Result<()> {
		Ok(())
	}
}

#[test]
fn four_transfers_fill_the_console() {
	let (server, state) = console();
	state.lock().write("ux0:data/a", sample(1000)).unwrap();
	server.faults().stall = Some(10);
	let (got, stop) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
	let mut late = net(&server);
	thread::scope(|s| {
		for _ in 0..4 {
			let (mut t, mut sink, stop) = (net(&server), Count(got.clone()), stop.clone());
			t.set_cancel(Some(Arc::new(move || stop.load(Ordering::Relaxed) > 0)));
			s.spawn(move || assert!(matches!(t.get("ux0:data/a", 0, 1000, &mut sink), Err(Error::Cancelled))));
		}
		let start = Instant::now();
		while got.load(Ordering::Relaxed) < 40 && start.elapsed() < Duration::from_secs(10) {
			thread::sleep(Duration::from_millis(2));
		}
		server.faults().stall = None;
		let reading = put(&mut late, "ux0:data/a", b"x");
		let full = put(&mut late, "ux0:data/b", b"x");
		stop.store(1, Ordering::Relaxed);
		assert!(
			matches!(&reading, Err(Error::Busy(why)) if why.contains("File busy")),
			"{reading:?}"
		);
		assert!(
			matches!(&full, Err(Error::Busy(why)) if why.contains("slot")),
			"{full:?}"
		);
	});
	assert_eq!(state.lock().read("ux0:data/a").unwrap().len(), 1000);
	put(&mut late, "ux0:data/a", b"x").unwrap();
}

#[test]
fn a_full_card_is_told_and_left_clean() {
	let (server, state) = console();
	state.lock().free = 100_000;
	let mut t = net(&server);
	let result = put(&mut t, "ux0:data/a", &sample(10_000_000));
	assert!(matches!(result, Err(Error::StorageFull(_))), "{result:?}");
	assert!(state.lock().get("ux0:data/a").is_err());
	put(&mut t, "ux0:data/a", &sample(1000)).unwrap();
}

#[test]
fn a_cancel_stops_a_transfer_and_cleans_up() {
	let (server, state) = console();
	let data = sample(8_000_000);
	state.lock().write("ux0:data/a", data.clone()).unwrap();
	let mut t = net(&server);
	let done = Arc::new(AtomicU64::new(0));
	let seen = done.clone();
	t.set_cancel(Some(Arc::new(move || seen.load(Ordering::Relaxed) > 0)));
	let result = t.put("ux0:data/b", data.len() as u64, &mut &data[..], &mut |n| {
		done.store(n, Ordering::Relaxed);
	});
	assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
	assert!(done.load(Ordering::Relaxed) < data.len() as u64);
	assert!(state.lock().get("ux0:data/b").is_err());
	assert!(matches!(t.stat("ux0:"), Err(Error::Cancelled)));
	assert!(matches!(t.command("version", Duration::ZERO), Err(Error::Cancelled)));

	done.store(0, Ordering::Relaxed);
	let result = t.get("ux0:data/a", 0, u64::MAX, &mut Count(done.clone()));
	assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
	t.set_cancel(None);
	assert!(get(&mut t, "ux0:data/a", 0, u64::MAX).unwrap() == data);
}

#[test]
fn a_lost_session_is_opened_again() {
	let (server, _) = console();
	let mut t = net(&server);
	put(&mut t, "ux0:data/a", b"x").unwrap();
	// The system may tell the client late. Then one operation fails, and the next one works.
	let unnoticed = (0..6).any(|n| {
		server.disconnect();
		thread::sleep(Duration::from_millis(50 << n));
		let first = get(&mut t, "ux0:data/a", 0, 9);
		assert!(matches!(&first, Ok(_) | Err(Error::Disconnected(_))), "{first:?}");
		assert_eq!(get(&mut t, "ux0:data/a", 0, 9).unwrap(), b"x");
		first.is_ok()
	});
	assert!(unnoticed, "a loss that the client knows of costs nothing");

	let settings = server.settings();
	drop(server);
	// The end of the session may arrive a moment later.
	let _ = t.stat("ux0:");
	assert!(matches!(t.stat("ux0:"), Err(Error::Disconnected(_))));
	assert!(matches!(
		Net::connect_with(HERE, settings).map(drop),
		Err(Error::Disconnected(_))
	));
}

#[test]
fn runs_commands() {
	let (server, state) = console();
	let mut d = Device::new(net(&server));
	let tap = [
		Command::Press(Input::Button(Button::Cross)),
		Command::Wait(Duration::from_millis(80)),
		Command::Release(Input::Button(Button::Cross)),
	];
	assert_eq!(d.run(&tap).unwrap(), "Input pressed.\nWaited.\nInput released.\n");
	assert_eq!(
		state.lock().commands.last().unwrap(),
		"press cross; wait 80ms; release cross"
	);

	server.faults().reset = true;
	assert!(matches!(d.run(&[Command::Version]), Err(Error::Disconnected(_))));
	server.faults().reset = false;
	d.run(&[Command::Version]).unwrap();
}

#[test]
fn a_blocked_command_port_is_busy() {
	let (server, _) = console();
	// The console takes one client at a time, and this one says nothing.
	let blocker = TcpStream::connect((HERE, server.settings().command_port)).unwrap();
	let settings = Settings {
		timeout: Duration::from_millis(300),
		..server.settings()
	};
	assert!(matches!(
		Net::connect_with(HERE, settings).map(drop),
		Err(Error::Busy(_))
	));
	drop(blocker);
	net(&server);
}

#[test]
fn tells_what_else_is_there() {
	let connect = |settings| Net::connect_with(HERE, settings).map(drop).unwrap_err();
	let unsupported = |e: Error, hint: &str| {
		assert!(matches!(&e, Error::Unsupported(why) if why.contains(hint)), "{e}");
	};
	let closed = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
		.unwrap()
		.local_addr()
		.unwrap()
		.port();

	let (server, _) = console();
	let no_commands = Settings {
		command_port: closed,
		..server.settings()
	};
	assert!(connect(no_commands).to_string().contains("no commands"));

	server.faults().old = true;
	unsupported(connect(no_commands), "install VitaCompanion");
	unsupported(connect(server.settings()), "1.06");

	// VitaShell holds the FTP port while VitaCompanion takes commands.
	server.faults().old = false;
	let mut t = net(&server);
	server.faults().old = true;
	unsupported(t.stat("ux0:").unwrap_err(), "close FTP in VitaShell");

	let other = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
	let port = other.local_addr().unwrap().port();
	let web = thread::spawn(move || {
		let (mut s, _) = other.accept().unwrap();
		s.read_exact(&mut [0; 8]).unwrap();
		s.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").unwrap();
	});
	let e = connect(Settings {
		command_port: port,
		..server.settings()
	});
	assert!(matches!(e, Error::Protocol(_)), "{e}");
	web.join().unwrap();
	assert!(matches!(Net::connect("::1").map(drop), Err(Error::Disconnected(_))));
}
