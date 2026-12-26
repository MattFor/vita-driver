//! Silent, slow, wrong and hostile servers on the network.
#![cfg(feature = "sim")]
#![allow(clippy::unwrap_used)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use vita_link::net::{Net, Settings};
use vita_link::ops::{self, DownloadOptions};
use vita_link::sim::State;
use vita_link::sim::net::Server;
use vita_link::{Device, Error, Transport, Vita, VitaPath};

const HERE: &str = "127.0.0.1";

fn listen() -> (TcpListener, u16) {
	let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
	let port = l.local_addr().unwrap().port();
	(l, port)
}

/// An FTP server that says what `answer` says; `None` is silence. `listing` goes out for `MLSD`, and an upload is
/// accepted but never read.
fn ftp(listing: Vec<u8>, answer: impl Fn(&str) -> Option<String> + Send + 'static) -> u16 {
	let (listener, port) = listen();
	thread::spawn(move || {
		for mut control in listener.incoming().flatten() {
			let _ = control.write_all(b"220 VitaCompanion Server ready.\r\n");
			let mut data: Option<TcpListener> = None;
			let mut kept = Vec::new();
			for line in BufReader::new(control.try_clone().unwrap())
				.lines()
				.map_while(Result::ok)
			{
				let verb = line.split(' ').next().unwrap_or_default().to_owned();
				let reply = match verb.as_str() {
					"TYPE" | "NOOP" => Some("200 ok".to_owned()),
					"PASV" => {
						let (l, p) = listen();
						data = Some(l);
						Some(format!("227 Entering Passive Mode (0,0,0,0,{},{})", p >> 8, p & 255))
					}
					"MLSD" => {
						let (mut d, _) = data.take().unwrap().accept().unwrap();
						let _ = control.write_all(b"150 go\r\n");
						let _ = d.write_all(&listing);
						Some("226 done".into())
					}
					"STOR" => {
						kept.push(data.take().unwrap().accept().unwrap().0);
						Some("150 go".into())
					}
					_ => answer(&line),
				};
				if let Some(reply) = reply
					&& control.write_all(format!("{reply}\r\n").as_bytes()).is_err()
				{
					break;
				}
			}
		}
	});
	port
}

fn console() -> (Server, State) {
	let state = State::new();
	(Server::start(state.clone()).unwrap(), state)
}

/// The simulated command port with another FTP server.
fn with_ftp(server: &Server, ftp_port: u16, timeout: Duration) -> Net {
	let settings = Settings {
		ftp_port,
		timeout,
		..server.settings()
	};
	(0..20).find_map(|_| Net::connect_with(HERE, settings).ok()).unwrap()
}

/// The console goes silent in the middle of an upload and the user gives up. The time limit is 1 s.
#[test]
fn a_cancel_of_a_silent_upload_ends_soon() {
	let (server, _) = console();
	let mut t = with_ftp(&server, ftp(vec![], |_| None), Duration::from_secs(1));
	let (tell, done) = mpsc::channel();
	thread::spawn(move || {
		let data = vec![7; 32 << 20];
		let start = Instant::now();
		// Pressed half a second after the start.
		t.set_cancel(Some(Arc::new(move || start.elapsed() > Duration::from_millis(500))));
		let result = t.put("ux0:data/a", data.len() as u64, &mut &data[..], &mut |_| {});
		let _ = tell.send((result, start.elapsed()));
	});
	let (result, took) = done
		.recv_timeout(Duration::from_secs(8))
		.expect("still not back 8 s after a cancel, with a limit of 1 s");
	assert!(matches!(result, Err(Error::Cancelled)), "{result:?} after {took:?}");
}

/// Nothing arrives for longer than the console's 15 s, because Wi-Fi was away. The card has 1 GiB free.
#[test]
fn a_pause_in_an_upload_is_no_full_card() {
	struct Pause(u32);
	impl Read for Pause {
		fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
			self.0 += 1;
			if self.0 == 3 {
				thread::sleep(Duration::from_secs(16));
			}
			buf.fill(1);
			Ok(buf.len())
		}
	}
	let (server, state) = console();
	assert_eq!(state.lock().free >> 20, 1023);
	let mut t = Net::connect_with(HERE, server.settings()).unwrap();
	let result = t.put("ux0:data/a", 1 << 20, &mut Pause(0), &mut |_| {});
	assert!(!matches!(result, Err(Error::StorageFull(_))), "{result:?}");
}

/// "Cancelled" must not be said of a change that the console made.
#[test]
fn a_cancelled_change_did_not_happen() {
	let mut wrong = Vec::new();
	for after in 0..60 {
		let (server, state) = console();
		state.lock().write("ux0:data/a", b"x".to_vec()).unwrap();
		let mut t = Net::connect_with(HERE, server.settings()).unwrap();
		t.stat("ux0:").unwrap();
		let calls = AtomicU32::new(0);
		t.set_cancel(Some(Arc::new(move || calls.fetch_add(1, Ordering::Relaxed) >= after)));
		let result = t.rename("ux0:data/a", "ux0:data/b");
		thread::sleep(Duration::from_millis(20));
		if matches!(result, Err(Error::Cancelled)) && state.lock().get("ux0:data/b").is_ok() {
			wrong.push(after);
		}
	}
	assert!(
		wrong.is_empty(),
		"renamed, but reported as cancelled; cancelled at check {wrong:?}"
	);
}

/// A server on the command port that sends a byte every 50 ms for 4 s and never ends a line.
fn drip() -> u16 {
	let (l, port) = listen();
	thread::spawn(move || {
		for mut s in l.incoming().flatten() {
			let start = Instant::now();
			while start.elapsed() < Duration::from_secs(4) && s.write_all(b"x").is_ok() {
				thread::sleep(Duration::from_millis(50));
			}
		}
	});
	port
}

/// The limit is for the whole reply, not for each byte.
#[test]
fn a_reply_that_drips_ends_in_time() {
	let settings = Settings {
		command_port: drip(),
		timeout: Duration::from_millis(300),
		..Settings::default()
	};
	let start = Instant::now();
	let _ = Net::connect_with(HERE, settings).map(drop);
	assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
}

/// Nothing answers at all: a console that sleeps. A full queue makes Linux drop the connection request.
#[cfg(target_os = "linux")]
#[test]
fn an_absent_console_costs_one_wait() {
	let silent = || {
		let (l, port) = listen();
		let address = l.local_addr().unwrap();
		let mut queue = Vec::new();
		while let Ok(s) = TcpStream::connect_timeout(&address, Duration::from_millis(300)) {
			queue.push(s);
		}
		(l, port, queue)
	};
	let (commands, files) = (silent(), silent());
	let settings = Settings {
		command_port: commands.1,
		ftp_port: files.1,
		..Settings::default()
	};
	let start = Instant::now();
	let result = Net::connect_with(HERE, settings).map(drop);
	assert!(
		start.elapsed() < Duration::from_secs(7),
		"{result:?} after {:?}",
		start.elapsed()
	);
}

/// One line too many must not put every later answer one place back.
#[test]
fn a_surplus_answer_is_not_the_next_one() {
	let (server, state) = console();
	server.faults().replies = vec![("TYPE", "200 Type set to I.\r\n200 And again.")];
	let mut t = Net::connect_with(HERE, server.settings()).unwrap();
	let made = t.mkdir("ux0:no/dir");
	assert!(state.lock().get("ux0:no/dir").is_err());
	let there: Vec<_> = (0..4).map(|_| t.stat("ux0:data").is_ok()).collect();
	assert!(
		made.is_err(),
		"a folder that does not exist was made; is ux0:data there? {there:?}"
	);
}

/// Sizes from the network may be anything.
#[test]
fn huge_sizes_do_not_panic() {
	let (server, _) = console();
	let big = format!("type=file;size={0}; a\r\ntype=file;size={0}; b\r\n", u64::MAX);
	let port = ftp(big.into_bytes(), |line| {
		line.starts_with("MLST")
			.then(|| "250-x\r\n type=dir; x\r\n250 End.".into())
	});
	let mut d = Device::new(with_ftp(&server, port, Duration::from_secs(2)));
	let to = std::env::temp_dir().join(format!("v-net-{}", std::process::id()));
	let from = VitaPath::parse("ux0:data").unwrap();
	let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
		ops::download_tree(&mut d, &from, &to, DownloadOptions::default(), &mut |_, _| {})
	}));
	let _ = std::fs::remove_dir_all(&to);
	assert!(result.is_ok(), "a listing made the program panic");
}

/// VitaShell holds the FTP port: every partition is refused with advice, which `info` must pass on.
#[test]
fn info_tells_why_no_partition_answers() {
	let (server, _) = console();
	let mut d = Device::new(Net::connect_with(HERE, server.settings()).unwrap());
	server.faults().old = true;
	let why = d.transport().stat("ux0:").unwrap_err();
	assert!(why.to_string().contains("close FTP in VitaShell"));
	let info = d.info();
	assert!(
		info.is_err(),
		"no partitions and no reason: {:?}",
		info.unwrap().partitions
	);

	// The same when other programs hold the 8 places.
	server.faults().old = false;
	let _others: Vec<_> = (0..8)
		.map(|_| {
			let mut s = TcpStream::connect((HERE, server.settings().ftp_port)).unwrap();
			s.read_exact(&mut [0; 4]).unwrap();
			s
		})
		.collect();
	let info = d.info();
	assert!(
		info.is_err(),
		"no partitions and no reason: {:?}",
		info.unwrap().partitions
	);
}

/// A real console without memory for a client accepts, and closes without a greeting.
#[test]
fn a_file_server_that_closes_at_once_is_explained() {
	let (server, _) = console();
	let (closes, port) = listen();
	thread::spawn(move || closes.incoming().for_each(drop));
	let mut d = Device::new(with_ftp(&server, port, Duration::from_secs(2)));
	let error = d.info().unwrap_err();
	assert!(matches!(error, Error::Disconnected(_)));
	assert!(error.to_string().contains("out of memory"), "{error}");
}

/// One partition with an odd answer does not hide the others.
#[test]
fn info_goes_on_after_an_odd_partition() {
	let (server, _) = console();
	let port = ftp(vec![], |line| {
		Some(if line.ends_with("ur0:") {
			"250-x\r\n type=dir; x\r\n250 End.".into()
		} else {
			"450 busy".into()
		})
	});
	let mut d = Device::new(with_ftp(&server, port, Duration::from_secs(2)));
	assert_eq!(d.info().unwrap().partitions, ["ur0"]);
}

/// An answer that comes after the limit is not taken for the next one.
#[test]
fn a_late_answer_is_dropped() {
	let (server, _) = console();
	let first = AtomicBool::new(true);
	let port = ftp(vec![], move |line| {
		if first.swap(false, Ordering::Relaxed) {
			thread::sleep(Duration::from_millis(1500));
		}
		Some(format!("250-x\r\n type=file;size={}; x\r\n250 End.", line.len()))
	});
	let mut t = with_ftp(&server, port, Duration::from_secs(1));
	assert!(matches!(t.stat("ux0:data/long name"), Err(Error::Timeout(_))));
	thread::sleep(Duration::from_secs(1));
	assert_eq!(t.stat("ux0:a").unwrap().size, "MLST /ux0:/a".len() as u64);
}
