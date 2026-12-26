//! Crash dumps: `ux0:data/psp2core-*.psp2dmp`, an ELF core file in a gzip stream.
//!
//! A dump holds the memory of the application, so it can hold private data.

use std::fmt::Write as _;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::sync::Arc;

use flate2::read::GzDecoder;
use gimli::{EndianArcSlice, LittleEndian};
use object::elf::FileHeader32;
use object::read::elf::{ElfFile, FileHeader, ProgramHeader};
use object::{Object, ObjectSection, ObjectSymbol, SymbolKind};

use crate::{Error, Result, c_str, one_line, u16_at, u32_at};

/// More than a console has memory.
const MAX_SIZE: u64 = 1 << 30;
/// The most notes that are read. Real ones have a few hundred KiB.
const MAX_NOTES: u64 = 16 << 20;
/// Bytes of the stack that are kept of a crashed thread.
const STACK: u32 = 4096;
/// The most threads, modules and segments of a module that are believed. Real dumps have some hundred modules with up
/// to four segments.
const MAX_THREADS: usize = 1024;
const MAX_MODULES: usize = 1024;
const MAX_SEGMENTS: usize = 16;
/// Crashed threads in a report, and its length in bytes: every word of every stack can name a place in the code.
const MAX_CRASHED: usize = 8;
const MAX_REPORT: usize = 64 << 10;

const LOAD: u32 = 1;
const NOTE: u32 = 4;

/// A parsed crash dump.
///
/// ```no_run
/// use vita_formats::dump::{Dump, Symbols};
///
/// let dump = Dump::read(std::fs::File::open("psp2core-1766000000-0x0000abcdef-eboot.bin.psp2dmp")?)?;
/// let symbols = Symbols::parse(&std::fs::read("game.elf")?)?;
/// print!("{}", dump.report(Some(&symbols)));
/// # Ok::<(), vita_formats::Error>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dump {
	/// Every thread of the application.
	pub threads: Vec<Thread>,
	/// Every loaded module.
	pub modules: Vec<Module>,
}

/// A thread at the moment of the crash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thread {
	/// Its ID.
	pub id: u32,
	/// Its name.
	pub name: String,
	/// Its state; [`Thread::status_text`] explains it.
	pub status: u16,
	/// Why it stopped; 0 if it did not crash. [`Thread::reason`] explains it.
	pub stop: u32,
	/// Where it was.
	pub pc: u32,
	/// Its registers.
	pub registers: Option<Registers>,
	/// The words from the stack pointer on, at most 1024. Only for a crashed thread, and only what the dump holds.
	pub stack: Vec<u32>,
}

/// The registers of a thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registers {
	/// r0 to r12, sp, lr and pc.
	pub r: [u32; 16],
	/// The status register.
	pub cpsr: u32,
	/// The address of the data that could not be read or written, for a data abort.
	pub data_fault: u32,
	/// The address of the code that could not be fetched, for a prefetch abort.
	pub code_fault: u32,
}

/// A module of the application or the system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Module {
	/// Its name, e.g. `game.elf` or `SceLibKernel`.
	pub name: String,
	/// The number that identifies this build of it.
	pub nid: u32,
	/// Its parts in memory.
	pub segments: Vec<Segment>,
}

/// A part of a module in memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Segment {
	/// Whether it holds code.
	pub code: bool,
	/// Its first address.
	pub start: u32,
	/// Its length in bytes.
	pub size: u32,
}

/// An address as a place in a module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Location<'a> {
	/// The module.
	pub module: &'a Module,
	/// The segment, from 1.
	pub segment: usize,
	/// Bytes from the start of the segment.
	pub offset: u32,
}

/// How a [`Call`] was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
	/// The instruction that crashed.
	Pc,
	/// The link register: the caller, unless the function has called another one since.
	Lr,
	/// A word on the stack, this many bytes above the stack pointer. It may be left over from an earlier call.
	Stack(usize),
}

/// Code that a crashed thread was in, or probably came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call<'a> {
	/// How it was found.
	pub origin: Origin,
	/// The address.
	pub address: u32,
	/// The place of the address.
	pub location: Location<'a>,
	/// The source, the innermost inlined function first. Empty without symbols, and for modules of the system.
	pub frames: Vec<Frame>,
}

/// A place in the source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
	/// The function.
	pub function: Option<String>,
	/// The source file, as the compiler wrote it.
	pub file: Option<String>,
	/// The line.
	pub line: Option<u32>,
}

impl Thread {
	/// Whether it crashed.
	pub fn crashed(&self) -> bool {
		self.stop != 0
	}

	/// Why it stopped.
	pub fn reason(&self) -> &'static str {
		match self.stop {
			0 => "did not crash",
			0x1_0005 => "the application ended itself",
			0x1_0006 => "stack overflow",
			0x2_0001..=0x2_0004 => "breakpoint or watchpoint",
			0x3_0002 => "undefined instruction",
			0x3_0003 => "prefetch abort: jump to an address without code",
			0x3_0004 => "data abort: access to an address without memory",
			0x4_0001 => "floating point exception (VFP)",
			0x4_0002 => "floating point exception (NEON)",
			0x6_0080 => "division by zero",
			0x7_0000..=0x7_FFFF => "crash of the graphics processor",
			0x8_0000..=0x8_00FF => "error the system could not handle",
			_ => "unknown reason",
		}
	}

	/// Its state in words.
	pub fn status_text(&self) -> &'static str {
		match self.status {
			0x01 => "running",
			0x02 => "ready",
			0x04 => "standby",
			0x08 => "waiting",
			0x10 => "dormant",
			0x20 => "deleted",
			0x40 => "dead",
			0x80 => "stagnant",
			_ => "unknown state",
		}
	}
}

impl Dump {
	/// Read a dump, compressed or not. The memory in it is skipped, except for the stack of a crashed thread.
	pub fn read<R: Read + Seek>(mut reader: R) -> Result<Self> {
		let mut stream = Stream::open(&mut reader)?;
		let segments = stream.segments()?;
		let mut dump = Self {
			threads: Vec::new(),
			modules: Vec::new(),
		};
		let mut registers = Vec::new();
		let mut left = MAX_NOTES;
		for segment in segments.iter().filter(|s| s.kind == NOTE) {
			let size = u64::from(segment.size);
			left = left.checked_sub(size).ok_or_else(|| invalid("has too many notes"))?;
			let notes = stream.read(segment.offset.into(), size)?;
			if (notes.len() as u64) < size {
				return Err(invalid(
					"is cut short; the console still writes it, or stopped before the end",
				));
			}
			dump.notes(&notes, &mut registers)?;
		}
		drop(stream);
		if dump.threads.is_empty() {
			return Err(invalid("has no threads"));
		}
		for (id, found) in registers {
			if let Some(thread) = dump.threads.iter_mut().find(|t| t.id == id) {
				thread.registers = Some(found);
			}
		}

		// A second pass over the file: only now is it known which memory is a stack.
		let mut stacks: Vec<_> = dump
			.threads
			.iter_mut()
			.filter(|t| t.crashed())
			.filter_map(|thread| {
				let sp = thread.registers.as_ref()?.r[13] & !3;
				let segment = segments
					.iter()
					.find(|s| s.kind == LOAD && sp >= s.address && sp - s.address < s.size)?;
				let at = sp - segment.address;
				Some((
					u64::from(segment.offset) + u64::from(at),
					STACK.min(segment.size - at),
					&mut thread.stack,
				))
			})
			.collect();
		stacks.sort_by_key(|(at, ..)| *at);
		if !stacks.is_empty() {
			let mut stream = Stream::open(&mut reader)?;
			for (at, size, stack) in stacks {
				// A dump that ends early still has its registers.
				let Ok(data) = stream.read(at, size.into()) else {
					break;
				};
				*stack = data
					.as_chunks()
					.0
					.iter()
					.map(|word| u32::from_le_bytes(*word))
					.collect();
			}
		}
		Ok(dump)
	}

	fn notes(&mut self, mut data: &[u8], registers: &mut Vec<(u32, Registers)>) -> Result<()> {
		while data.len() >= 12 {
			let field = |at| u32_at(data, at).unwrap_or_default() as usize;
			let (name_len, len) = (field(0), field(4));
			let name = data.get(12..).and_then(|d| d.get(..name_len));
			let start = name_len.checked_next_multiple_of(4).and_then(|n| n.checked_add(12));
			let end = start.and_then(|s| s.checked_add(len));
			let (Some(name), Some(start), Some(end)) = (name, start, end) else {
				return Err(invalid("has a damaged note"));
			};
			let list = data
				.get(start..end)
				.ok_or_else(|| invalid("has a note that does not end"))?;
			match c_str(name).as_str() {
				"THREAD_INFO" => {
					for entry in entries(list, 0xA0)? {
						if self.threads.len() == MAX_THREADS {
							return Err(invalid("has more threads than an application can have"));
						}
						self.threads.push(Thread {
							id: word(entry, 4),
							name: one_line(&c_str(&entry[8..40])),
							status: u16_at(entry, 0x30).unwrap_or_default(),
							stop: word(entry, 0x74),
							pc: word(entry, 0x9C),
							registers: None,
							stack: Vec::new(),
						});
					}
				}
				"THREAD_REG_INFO" => {
					for entry in entries(list, 0x178)? {
						registers.push((
							word(entry, 4),
							Registers {
								r: std::array::from_fn(|n| word(entry, 8 + 4 * n)),
								cpsr: word(entry, 0x48),
								code_fault: word(entry, 0x16C),
								data_fault: word(entry, 0x174),
							},
						));
					}
				}
				"MODULE_INFO" => self.modules(list)?,
				_ => {}
			}
			data = end
				.checked_next_multiple_of(4)
				.and_then(|next| data.get(next..))
				.unwrap_or_default();
		}
		Ok(())
	}

	/// The entries have no size of their own: a head, the segments and a foot.
	fn modules(&mut self, list: &[u8]) -> Result<()> {
		let count = word(list, 4);
		let mut rest = list.get(8..).unwrap_or_default();
		for _ in 0..count {
			let parts = u32_at(rest, 0x4C).ok_or_else(|| invalid("has a module that does not end"))? as usize;
			if parts > MAX_SEGMENTS || self.modules.len() == MAX_MODULES {
				return Err(invalid("has more modules than a console can load"));
			}
			let entry = rest
				.get(..0x60 + 0x14 * parts)
				.ok_or_else(|| invalid("has a module that does not end"))?;
			self.modules.push(Module {
				name: one_line(&c_str(&entry[0x24..0x40])),
				nid: word(entry, 0x48),
				segments: entry[0x50..]
					.as_chunks::<0x14>()
					.0
					.iter()
					.take(parts)
					.map(|s| Segment {
						code: word(s, 4) & 0xF == 5,
						start: word(s, 8),
						size: word(s, 12),
					})
					.collect(),
			});
			rest = &rest[entry.len()..];
		}
		Ok(())
	}

	/// The threads that crashed. A dump of an application that hangs can have none.
	pub fn crashed(&self) -> impl Iterator<Item = &Thread> {
		self.threads.iter().filter(|t| t.crashed())
	}

	/// The module that `address` is in.
	pub fn locate(&self, address: u32) -> Option<Location<'_>> {
		self.modules.iter().find_map(|module| {
			let inside = |s: &Segment| address >= s.start && address - s.start < s.size;
			let segment = module.segments.iter().position(inside)?;
			Some(Location {
				module,
				segment: segment + 1,
				offset: address - module.segments[segment].start,
			})
		})
	}

	/// Where a thread was, and every word on its stack that points into code: the calls that led there, mixed with old
	/// ones that the stack still holds.
	pub fn calls(&self, thread: &Thread, symbols: Option<&Symbols>) -> Vec<Call<'_>> {
		let registers = thread.registers.as_ref();
		let stack = thread.stack.iter().enumerate();
		[(Origin::Pc, registers.map_or(thread.pc, |r| r.r[15]))]
			.into_iter()
			.chain(registers.map(|r| (Origin::Lr, r.r[14])))
			.chain(stack.map(|(n, word)| (Origin::Stack(4 * n), *word)))
			.filter_map(|(origin, address)| {
				// Bit 0 only says that the code is Thumb.
				let place = address & !1;
				let location = self.locate(place)?;
				if !location.module.segments[location.segment - 1].code {
					return None;
				}
				// A return address is behind the call, which can be the last instruction of a line.
				let back = if origin == Origin::Pc { 0 } else { 2 };
				Some(Call {
					origin,
					address,
					location,
					frames: symbols.map_or_else(Vec::new, |s| s.frames(&location, back)),
				})
			})
			.collect()
	}

	/// The crash as text for a person: the reason, the registers and the calls. At most 8 threads and about 64 KiB.
	pub fn report(&self, symbols: Option<&Symbols>) -> String {
		let mut out = String::new();
		let _ = self.write_report(&mut out, symbols);
		out
	}

	fn write_report(&self, out: &mut String, symbols: Option<&Symbols>) -> std::fmt::Result {
		if self.crashed().next().is_none() {
			writeln!(out, "No thread crashed. The application may have hung.")?;
		}
		for (n, thread) in self.crashed().enumerate() {
			if n == MAX_CRASHED || out.len() > MAX_REPORT {
				return writeln!(out, "{} more threads crashed.", self.crashed().count() - n);
			}
			writeln!(
				out,
				"Thread {:?} (0x{:08X}, {}): {} (0x{:X})",
				thread.name,
				thread.id,
				thread.status_text(),
				thread.reason(),
				thread.stop
			)?;
			if let Some(registers) = &thread.registers {
				match thread.stop {
					0x3_0003 => writeln!(out, "Address: 0x{:08X}", registers.code_fault)?,
					0x3_0004 => writeln!(out, "Address: 0x{:08X}", registers.data_fault)?,
					_ => {}
				}
				for (n, value) in registers.r.iter().enumerate() {
					let name = match n {
						13 => "sp".into(),
						14 => "lr".into(),
						15 => "pc".into(),
						_ => format!("r{n}"),
					};
					let end = if n % 4 == 3 { "\n" } else { "  " };
					write!(out, "{name:>4} {value:08X}{end}")?;
				}
			}
			writeln!(out, "Code (stack lines may be old calls):")?;
			for call in self.calls(thread, symbols) {
				if out.len() > MAX_REPORT {
					writeln!(out, "The rest of the stack is left out.")?;
					break;
				}
				let origin = match call.origin {
					Origin::Pc => "pc".into(),
					Origin::Lr => "lr".into(),
					Origin::Stack(at) => format!("sp+0x{at:X}"),
				};
				let at = call.location;
				write!(
					out,
					"{origin:>9} {:08X} {}@{}+0x{:X}",
					call.address, at.module.name, at.segment, at.offset
				)?;
				for (n, frame) in call.frames.iter().enumerate() {
					let before = if n == 0 { "  " } else { " inlined in " };
					write!(out, "{before}{}", frame.function.as_deref().unwrap_or("?"))?;
					if let Some(file) = &frame.file {
						write!(out, " ({file}:{})", frame.line.unwrap_or_default())?;
					}
				}
				out.push('\n');
			}
			if thread.stack.is_empty() {
				writeln!(out, "The dump does not hold the stack of this thread.")?;
			}
		}
		Ok(())
	}
}

/// The entries of a list whose entries tell their own size.
fn entries(list: &[u8], least: usize) -> Result<Vec<&[u8]>> {
	let mut rest = list.get(8..).unwrap_or_default();
	let mut found = Vec::new();
	for _ in 0..word(list, 4) {
		let size = u32_at(rest, 0).unwrap_or_default() as usize;
		let entry = rest
			.get(..size)
			.filter(|_| size >= least)
			.ok_or_else(|| invalid("has a thread that does not end"))?;
		found.push(entry);
		rest = &rest[size..];
	}
	Ok(found)
}

/// A field of an entry whose length is checked.
fn word(data: &[u8], at: usize) -> u32 {
	u32_at(data, at).unwrap_or_default()
}

fn invalid(why: &str) -> Error {
	Error::Invalid(format!("the crash dump {why}"))
}

/// A program header.
struct Part {
	kind: u32,
	offset: u32,
	address: u32,
	size: u32,
}

/// The file as a stream that only goes forward, because it is compressed.
struct Stream<'a> {
	reader: Box<dyn Read + 'a>,
	at: u64,
}

impl<'a> Stream<'a> {
	fn open<R: Read + Seek>(reader: &'a mut R) -> Result<Self> {
		reader.seek(SeekFrom::Start(0))?;
		let mut magic = Vec::new();
		reader.by_ref().take(6).read_to_end(&mut magic)?;
		reader.seek(SeekFrom::Start(0))?;
		let reader = BufReader::new(reader);
		let reader: Box<dyn Read> = if magic.starts_with(&[0x1F, 0x8B]) {
			Box::new(GzDecoder::new(reader))
		} else if magic.starts_with(b"\x7FELF") {
			Box::new(reader)
		} else if magic == b"SCECAF" {
			return Err(invalid("is encrypted, as the system does for its own applications"));
		} else {
			return Err(Error::Invalid("this is not a crash dump (psp2dmp)".into()));
		};
		Ok(Self { reader, at: 0 })
	}

	/// Up to `len` bytes at `offset`, which must not be before the end of the last read. Fewer if the file ends.
	fn read(&mut self, offset: u64, len: u64) -> Result<Vec<u8>> {
		let gap = offset
			.checked_sub(self.at)
			.ok_or_else(|| invalid("has parts that overlap"))?;
		if offset.saturating_add(len) > MAX_SIZE {
			return Err(invalid("is larger than the memory of a console"));
		}
		let cut = |e: io::Error| match e.kind() {
			io::ErrorKind::UnexpectedEof | io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData => {
				invalid("is damaged or cut short")
			}
			_ => e.into(),
		};
		self.at += io::copy(&mut self.reader.by_ref().take(gap), &mut io::sink()).map_err(cut)?;
		let mut data = Vec::new();
		// What came before an error is good.
		if let Err(e) = self.reader.by_ref().take(len).read_to_end(&mut data)
			&& data.is_empty()
		{
			return Err(cut(e));
		}
		self.at += data.len() as u64;
		Ok(data)
	}

	/// The program headers, in the order of the file.
	fn segments(&mut self) -> Result<Vec<Part>> {
		let head = self.read(0, 52)?;
		// 32-bit, little-endian.
		if head.len() < 52 || !head.starts_with(b"\x7FELF\x01\x01") {
			return Err(invalid("is not a 32-bit ELF file"));
		}
		let (table, count) = (word(&head, 28), u16_at(&head, 44).unwrap_or_default());
		let table = self.read(table.into(), u64::from(count) * 32)?;
		let mut parts: Vec<_> = table
			.as_chunks::<32>()
			.0
			.iter()
			.map(|p| Part {
				kind: word(p, 0),
				offset: word(p, 4),
				address: word(p, 8),
				size: word(p, 16),
			})
			.collect();
		if parts.len() < count.into() {
			return Err(invalid("is cut short"));
		}
		parts.sort_by_key(|p| p.offset);
		Ok(parts)
	}
}

type Bytes = EndianArcSlice<LittleEndian>;

/// The functions and lines of an application, from the ELF file of its build (`game.elf`, not `eboot.bin` or the
/// `.velf`). Lines need a build with `-g`.
pub struct Symbols {
	lines: addr2line::Context<Bytes>,
	/// Address, end and name of every function.
	functions: Vec<(u32, u32, String)>,
	/// Where the code is linked, and its size.
	code: (u32, u32),
}

impl Symbols {
	/// Parse the bytes of an ELF file.
	pub fn parse(elf: &[u8]) -> Result<Self> {
		let bad = |e: &dyn std::fmt::Display| Error::Invalid(format!("the ELF file cannot be read: {e}"));
		let file = ElfFile::<FileHeader32<object::LittleEndian>>::parse(elf).map_err(|e| bad(&e))?;
		let endian = object::LittleEndian;
		let code = file
			.elf_header()
			.program_headers(endian, elf)
			.map_err(|e| bad(&e))?
			.iter()
			.find(|p| p.p_type(endian) == object::elf::PT_LOAD && p.p_flags(endian).contains(object::elf::PF_X))
			.map(|p| (p.p_vaddr(endian), p.p_memsz(endian)))
			.ok_or_else(|| bad(&"it has no code"))?;
		let section = |id: gimli::SectionId| -> Result<Bytes> {
			let data = match file.section_by_name(id.name()) {
				// Without the feature for it, compressed data is an error here and not garbage.
				Some(section) => section.uncompressed_data().map_err(|e| bad(&e))?,
				None => Default::default(),
			};
			Ok(EndianArcSlice::new(Arc::from(&*data), LittleEndian))
		};
		let dwarf = gimli::Dwarf::load(section)?;
		let lines = addr2line::Context::from_dwarf(dwarf).map_err(|e| bad(&e))?;
		let mut functions: Vec<_> = file
			.symbols()
			.filter(|s| s.kind() == SymbolKind::Text && s.size() > 0)
			.filter_map(|s| {
				let start = u32::try_from(s.address()).ok()? & !1;
				let end = start.checked_add(u32::try_from(s.size()).ok()?)?;
				Some((start, end, s.name().ok()?.to_owned()))
			})
			.collect();
		functions.sort_unstable();
		if functions.is_empty() && file.section_by_name(".debug_info").is_none() {
			return Err(bad(
				&"it has no symbols; take the .elf from before vita-elf-create and strip",
			));
		}
		Ok(Self { lines, functions, code })
	}

	/// The source of a place, `back` bytes earlier. Empty if the place is not in the application's code.
	fn frames(&self, at: &Location<'_>, back: u32) -> Vec<Frame> {
		// Homebrew keeps the name of its ELF file; the modules of the system are other files.
		if at.segment != 1 || !at.module.name.to_ascii_lowercase().ends_with(".elf") || at.offset >= self.code.1 {
			return Vec::new();
		}
		let address = self.code.0.wrapping_add(at.offset.saturating_sub(back));
		let mut found = Vec::new();
		if let Ok(mut frames) = self.lines.find_frames(address.into()).skip_all_loads() {
			while let Ok(Some(frame)) = frames.next() {
				let place = frame.location.as_ref();
				found.push(Frame {
					function: frame
						.function
						.as_ref()
						.and_then(|f| f.demangle().ok().map(|name| one_line(&name))),
					file: place.and_then(|l| l.file).map(one_line),
					line: place.and_then(|l| l.line),
				});
			}
		}
		if found.iter().all(|f| f.function.is_none())
			&& let Some(name) = self.function(address)
		{
			match found.first_mut() {
				Some(frame) => frame.function = Some(name),
				None => found.push(Frame {
					function: Some(name),
					file: None,
					line: None,
				}),
			}
		}
		found
	}

	fn function(&self, address: u32) -> Option<String> {
		let next = self.functions.partition_point(|(start, ..)| *start <= address);
		let (_, end, name) = self.functions.get(next.checked_sub(1)?)?;
		(address < *end).then(|| one_line(&addr2line::demangle_auto(name.into(), None)))
	}
}
