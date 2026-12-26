//! What a module (`eboot.bin`, `.suprx`, `.skprx`) asks for: its permissions and its dangerous imports.
//!
//! The layouts are those of `self.h` and `sce-elf-defs.h` in the
//! [Vita toolchain](https://github.com/vitasdk/vita-toolchain) (MIT).

use std::io::{self, Read};

use flate2::read::ZlibDecoder;

use crate::{c_str, u16_at, u32_at};

/// Every header of a module lies in its first bytes.
const HEAD: u64 = 0x1000;
/// More than the code of any module: an application gets 365 MiB of memory at most.
const MAX_CODE: u64 = 128 << 20;
/// What the modules of one package may unpack to in all, or a file of a few KiB would keep the check busy for minutes.
pub(crate) const MAX_PACKAGE: u64 = 512 << 20;
/// More libraries than the console has.
const MAX_IMPORTS: usize = 4096;
/// The permissions of `vita-make-fself -s`.
const SAFE: u64 = 0x2F00_0000_0000_0002;
/// `vshIoMount` and `vshIoUmount` of `SceVshBridge`.
const MOUNT: [u32; 2] = [0x3C52_2C35, 0x35BC_26AC];

/// What a module can do.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Module {
	/// It asks for full access to the console.
	pub extended: bool,
	/// Its dangerous imports, or why they cannot be read.
	pub imports: Result<Imports, &'static str>,
}

/// The dangerous imports of a module.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Imports {
	/// It mounts and unmounts partitions, the firmware's too.
	pub mounts: bool,
	/// The library with which it controls the system.
	pub library: Option<&'static str>,
	/// It is part of the kernel once it is loaded.
	pub kernel: bool,
}

/// How a module starts.
pub(crate) const MAGIC: &[u8] = b"SCE\0";

/// Look at a module from its first byte on. What it unpacks to comes off `budget`.
pub(crate) fn inspect(mut reader: impl Read, budget: &mut u64) -> io::Result<Module> {
	let mut head = Vec::new();
	reader.by_ref().take(HEAD).read_to_end(&mut head)?;
	let place = Place::find(&head);
	if place.as_ref().is_some_and(|place| place.encryption == 1) {
		return Ok(Module {
			extended: false,
			imports: Err("it is encrypted"),
		});
	}
	let auth = u64_at(&head, 0x38).and_then(|at| u64_at(&head, usize::try_from(at).ok()?));
	Ok(Module {
		extended: auth != Some(SAFE),
		imports: match place {
			Some(place) => imports(&place, &head, reader, budget)?,
			None => Err("its header is damaged"),
		},
	})
}

fn imports(
	place: &Place,
	head: &[u8],
	reader: impl Read,
	budget: &mut u64,
) -> io::Result<Result<Imports, &'static str>> {
	if place.size > MAX_CODE {
		return Ok(Err("it is larger than any module of an application"));
	}
	let Some(left) = budget.checked_sub(place.offset.saturating_add(place.size)) else {
		return Ok(Err("the package holds more code than the console has memory"));
	};
	*budget = left;
	let start = usize::try_from(place.offset).unwrap_or(usize::MAX).min(head.len());
	let mut stored = head[start..].chain(reader);
	let gap = place.offset - start as u64;
	if io::copy(&mut stored.by_ref().take(gap), &mut io::sink())? != gap {
		return Ok(Err("it is cut short"));
	}
	// Compression makes nothing twice as large, but a stream can hold any number of empty blocks.
	let stored = stored.take(2 * place.size + 64);
	let mut code = Vec::new();
	if place.compression == 2 {
		if ZlibDecoder::new(stored)
			.take(place.size)
			.read_to_end(&mut code)
			.is_err()
		{
			return Ok(Err("its code is damaged"));
		}
	} else {
		stored.take(place.size).read_to_end(&mut code)?;
	}
	Ok(scan(&code, place.info, place.base).ok_or("its import table is damaged"))
}

/// Where the segment with the module's description is.
struct Place {
	/// In the file.
	offset: u64,
	/// Without compression.
	size: u64,
	compression: u64,
	encryption: u64,
	/// The address it is linked for.
	base: u32,
	/// The offset of the description in the segment.
	info: usize,
}

impl Place {
	fn find(head: &[u8]) -> Option<Self> {
		let at = |field| usize::try_from(u64_at(head, field)?).ok();
		let (elf, programs, segments) = (at(0x40)?, at(0x48)?, at(0x58)?);
		if head.get(elf..elf.checked_add(4)?)? != b"\x7FELF" {
			return None;
		}
		let entry = u32_at(head, elf.checked_add(24)?)?;
		// 0xFE00 is a module at a fixed address, which notes the description elsewhere.
		let fixed = u16_at(head, elf + 16)? == 0xFE00;
		let index = if fixed { 0 } else { (entry >> 30) as usize };
		let program = programs.checked_add(index * 32)?;
		let segment = segments.checked_add(index * 32)?;
		let field = |n: usize| u32_at(head, program.checked_add(n)?);
		Some(Self {
			offset: u64_at(head, segment)?,
			size: field(16)?.into(),
			compression: u64_at(head, segment.checked_add(16)?)?,
			encryption: u64_at(head, segment.checked_add(24)?)?,
			base: field(8)?,
			info: if fixed { field(12)? } else { entry & 0x3FFF_FFFF } as usize,
		})
	}
}

/// Walk the import tables. `None` if they do not fit the code.
fn scan(code: &[u8], info: usize, base: u32) -> Option<Imports> {
	let (mut at, end) = (
		u32_at(code, info.checked_add(44)?)? as usize,
		u32_at(code, info.checked_add(48)?)? as usize,
	);
	let pointer = |field| Some(u32_at(code, field)?.checked_sub(base)? as usize);
	let mut found = Imports::default();
	// Every import has a number of its own in the code. Tables that share them would take minutes to read.
	let mut numbers = code.len() / 4;
	for _ in 0..MAX_IMPORTS {
		if at >= end {
			return Some(found);
		}
		let size = usize::from(*code.get(at)?);
		let (name, functions) = match size {
			0x34 => (at + 20, at + 28),
			0x24 => (at + 16, at + 20),
			_ => return None,
		};
		let name = pointer(name)?;
		match c_str(code.get(name..code.len().min(name.checked_add(32)?))?).as_str() {
			"SceVshBridge" => {
				let count = usize::from(u16_at(code, at + 6)?);
				numbers = numbers.checked_sub(count)?;
				let table = pointer(functions)?;
				found.mounts |= (0..count)
					.map_while(|n| u32_at(code, table.checked_add(4 * n)?))
					.any(|nid| MOUNT.contains(&nid));
			}
			"ScePromoterUtil" => found.library = Some("ScePromoterUtil"),
			"SceShellSvc" => found.library = Some("SceShellSvc"),
			name => found.kernel |= name.ends_with("ForDriver") || name.ends_with("ForKernel"),
		}
		at += size;
	}
	None
}

fn u64_at(data: &[u8], at: usize) -> Option<u64> {
	let bytes = data.get(at..at.checked_add(8)?)?;
	Some(u64::from_le_bytes(bytes.try_into().ok()?))
}
