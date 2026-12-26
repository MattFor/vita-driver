//! A daemon with simulated consoles in a folder of its own.

#![allow(dead_code)]

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use vita_link::sim::State;
use vita_link::{VitaPath, WriteOptions};
use vitad::Client;
use vitad::daemon::{Config, Daemon};
use vitad::sim::Sim;

pub const USB: &str = "/dev/ttyTEST0";

pub fn p(path: &str) -> VitaPath {
	path.parse().unwrap()
}

pub fn ms(n: u64) -> Duration {
	Duration::from_millis(n)
}

pub const REPLACE: WriteOptions = WriteOptions {
	overwrite: true,
	verify: vita_link::Verify::Contents,
};

/// Wait for something that another thread brings about.
#[track_caller]
pub fn soon(what: &str, mut done: impl FnMut() -> bool) {
	let since = Instant::now();
	while !done() {
		assert!(since.elapsed() < Duration::from_secs(20), "{what}");
		thread::sleep(ms(5));
	}
}

/// A private folder that is removed at the end.
pub struct Dir(pub PathBuf);

impl Dir {
	pub fn new() -> Self {
		static COUNT: AtomicU32 = AtomicU32::new(0);
		let n = COUNT.fetch_add(1, Ordering::Relaxed);
		let dir = std::env::temp_dir().join(format!("vitad-{}-{n}", std::process::id()));
		fs::create_dir_all(&dir).unwrap();
		fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
		Self(dir)
	}
}

impl Drop for Dir {
	fn drop(&mut self) {
		let _ = fs::remove_dir_all(&self.0);
	}
}

pub struct Rig {
	pub daemon: Option<Daemon>,
	pub sim: Sim,
	pub state: State,
	pub dir: Dir,
}

impl Rig {
	/// A daemon with one console on USB that takes `pace` for each 64 KiB.
	pub fn new(pace: Duration) -> Self {
		Self::with(pace, |_| {})
	}

	pub fn with(pace: Duration, change: impl FnOnce(&mut Config)) -> Self {
		let (dir, sim, state) = (Dir::new(), Sim::default(), State::new());
		sim.plug(USB, &state, pace);
		let mut config = Config::new(dir.0.join("vitad"));
		(config.wait, config.poll, config.pause) = (Duration::from_secs(10), ms(10), ms(30));
		change(&mut config);
		let daemon = Daemon::start(config, Box::new(sim.clone())).unwrap();
		Self {
			daemon: Some(daemon),
			sim,
			state,
			dir,
		}
	}

	pub fn socket(&self) -> PathBuf {
		self.dir.0.join("vitad/vitad.sock")
	}

	pub fn client(&self) -> Client {
		Client::open(&self.socket(), None).unwrap().unwrap()
	}

	pub fn status(&self) -> vitad::Status {
		Client::status_at(&self.socket()).unwrap().unwrap()
	}

	/// The operation that runs on the only console.
	pub fn running(&self) -> String {
		let status = self.status();
		status
			.consoles
			.first()
			.and_then(|c| c.running.clone())
			.unwrap_or_default()
	}

	pub fn commands(&self) -> Vec<String> {
		self.state.lock().commands.clone()
	}

	pub fn raw(&self) -> Raw {
		let stream = UnixStream::connect(self.socket()).unwrap();
		stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
		Raw(stream)
	}
}

/// A client that says what it wants.
pub struct Raw(pub UnixStream);

impl Raw {
	pub fn send(&mut self, data: &[u8]) {
		self.0.write_all(&(data.len() as u32).to_be_bytes()).unwrap();
		self.0.write_all(data).unwrap();
	}

	pub fn ask(&mut self, request: &Value) -> Value {
		self.send(request.to_string().as_bytes());
		self.reply()
	}

	/// The next message that is not a sign of life.
	pub fn reply(&mut self) -> Value {
		loop {
			let reply: Value = serde_json::from_slice(&self.frame()).unwrap();
			if reply.get("alive").is_none() && reply.get("progress").is_none() {
				return reply;
			}
		}
	}

	pub fn frame(&mut self) -> Vec<u8> {
		let mut len = [0; 4];
		self.0.read_exact(&mut len).unwrap();
		let mut data = vec![0; u32::from_be_bytes(len) as usize];
		self.0.read_exact(&mut data).unwrap();
		data
	}

	/// Whether the daemon closed the connection, after whatever it still said.
	pub fn ended(&mut self) -> bool {
		self.0.read_to_end(&mut Vec::new()).is_ok_and(|_| true) || !vitad_alive(&self.0)
	}

	pub fn hello(mut self) -> Self {
		let reply = self.ask(&json!({"op": "hello", "proto": 1, "version": "0.0.0"}));
		assert_eq!(reply["ok"]["proto"], 1, "{reply}");
		self
	}
}

/// A reset is an end as well: the daemon closed a connection with data that it did not read.
fn vitad_alive(stream: &UnixStream) -> bool {
	stream.take_error().is_ok_and(|e| e.is_none()) && (&*stream).write(&[0]).is_ok()
}
