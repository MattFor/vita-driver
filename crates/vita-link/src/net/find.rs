//! VitaCompanion does not announce itself, so finding it means asking every address nearby.

use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use super::{Settings, Wait, exchange};

/// Connections at once: a whole /24, so that each address gets the full time. A console that saves power needs up to a
/// second for the first answer, and a lost first packet is sent again only after a second. macOS lets a program open only
/// 256 files.
const PARALLEL: usize = if cfg!(target_os = "macos") { 128 } else { 256 };

/// The default route, and where routers and hotspots (phone, NetworkManager, Windows, macOS) usually are.
const NEARBY: [Ipv4Addr; 9] = [
	Ipv4Addr::new(192, 0, 2, 1),
	Ipv4Addr::new(192, 168, 0, 1),
	Ipv4Addr::new(192, 168, 1, 1),
	Ipv4Addr::new(192, 168, 2, 1),
	Ipv4Addr::new(192, 168, 43, 1),
	Ipv4Addr::new(192, 168, 137, 1),
	Ipv4Addr::new(10, 0, 0, 1),
	Ipv4Addr::new(10, 42, 0, 1),
	Ipv4Addr::new(172, 16, 0, 1),
];

/// A console that answered.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Found {
	/// Its address, for [`super::Net::connect`].
	pub address: Ipv4Addr,
	/// VitaCompanion's version, e.g. `1.13`.
	pub companion: String,
}

/// Ask every address of this machine's own private networks for VitaCompanion, and return the answers after at most
/// `timeout`. Give it 8 s: so many questions at once slow a Wi-Fi down, and a console that answers in 0.1 s alone needed
/// up to 5 s.
///
/// This connects to port 1338 of up to 254 machines in each network, so call it only when the user asks for a search.
/// Only the 256 addresses around each own address are tried, and never a public one. A console that runs a long command
/// does not answer.
pub fn find(timeout: Duration) -> Vec<Found> {
	sweep(&neighbours(&own_addresses()), Settings::default().command_port, timeout)
}

/// This machine's addresses on the way to [`NEARBY`]. Connecting a UDP socket sends nothing: it only asks the system for
/// the route, which the standard library has no other call for.
fn own_addresses() -> Vec<Ipv4Addr> {
	let own = |to: Ipv4Addr| {
		let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
		socket.connect((to, 9)).ok()?;
		match socket.local_addr().ok()?.ip() {
			IpAddr::V4(ip) => Some(ip),
			IpAddr::V6(_) => None,
		}
	};
	NEARBY.into_iter().filter_map(own).collect()
}

/// The other hosts of the /24 around each private address.
fn neighbours(own: &[Ipv4Addr]) -> Vec<Ipv4Addr> {
	let mut hosts: Vec<_> = own
		.iter()
		.filter(|ip| ip.is_private())
		.flat_map(|ip| {
			let [a, b, c, _] = ip.octets();
			(1..=254).map(move |d| Ipv4Addr::new(a, b, c, d))
		})
		.filter(|ip| !own.contains(ip))
		.collect();
	hosts.sort_unstable();
	hosts.dedup();
	hosts
}

fn sweep(hosts: &[Ipv4Addr], port: u16, timeout: Duration) -> Vec<Found> {
	let end = Instant::now() + timeout;
	// Silent addresses use up their whole share, so every round of connections gets the same.
	let share = timeout / hosts.len().div_ceil(PARALLEL).max(1) as u32;
	let (queue, found) = (Mutex::new(hosts.iter()), Mutex::new(Vec::new()));
	let next = || queue.lock().ok()?.next().copied();
	let ask = || {
		while let Some(address) = next() {
			let limit = share.min(end.saturating_duration_since(Instant::now()));
			if limit.is_zero() {
				return;
			}
			let wait = Wait { limit, cancel: None };
			if let Ok(reply) = exchange((address, port).into(), "version", &wait)
				&& let Some(companion) = reply.trim().strip_prefix("vitacompanion ")
				&& let Ok(mut found) = found.lock()
			{
				found.push(Found {
					address,
					companion: companion.to_owned(),
				});
			}
		}
	};
	thread::scope(|s| {
		for _ in 0..PARALLEL.min(hosts.len()) {
			// With fewer threads the search only gets slower.
			let _ = thread::Builder::new().spawn_scoped(s, ask);
		}
	});
	let mut found = found.into_inner().unwrap_or_default();
	found.sort_unstable();
	found
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn stays_in_small_private_networks() {
		let own = [
			Ipv4Addr::new(192, 168, 1, 7),
			Ipv4Addr::new(192, 168, 1, 7),
			Ipv4Addr::new(10, 1, 2, 3),
			Ipv4Addr::new(8, 8, 8, 8),
			Ipv4Addr::new(100, 64, 0, 1),
			Ipv4Addr::LOCALHOST,
		];
		let hosts = neighbours(&own);
		assert_eq!(hosts.len(), 2 * 253);
		assert!(hosts.iter().all(|h| h.is_private() && !own.contains(h)));
	}

	#[cfg(feature = "sim")]
	#[test]
	fn finds_the_simulated_console() {
		use std::net::TcpListener;

		let server = crate::sim::net::Server::start(crate::sim::State::new()).unwrap();
		let hosts: Vec<_> = (1..=100).map(|d| Ipv4Addr::new(127, 0, 0, d)).collect();
		let found = sweep(&hosts, server.settings().command_port, Duration::from_secs(4));
		assert_eq!(
			found,
			[Found {
				address: Ipv4Addr::LOCALHOST,
				companion: "1.13".into()
			}]
		);

		// Something that accepts and says nothing costs no more than the time given.
		let silent = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
		let start = Instant::now();
		let port = silent.local_addr().unwrap().port();
		assert!(sweep(&[Ipv4Addr::LOCALHOST], port, Duration::from_millis(200)).is_empty());
		assert!(start.elapsed() < Duration::from_secs(5));
	}

	/// Review: one host that sends a byte now and then holds the search.
	#[test]
	fn a_dripping_host_does_not_hold_the_search() {
		use std::io::Write;
		use std::net::TcpListener;

		let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
		let port = l.local_addr().unwrap().port();
		thread::spawn(move || {
			let (mut s, _) = l.accept().unwrap();
			let start = Instant::now();
			while start.elapsed() < Duration::from_secs(4) && s.write_all(b"x").is_ok() {
				thread::sleep(Duration::from_millis(50));
			}
		});
		let start = Instant::now();
		sweep(&[Ipv4Addr::LOCALHOST], port, Duration::from_millis(300));
		assert!(
			start.elapsed() < Duration::from_secs(1),
			"asked for 0.3 s, took {:?}",
			start.elapsed()
		);
	}
}
