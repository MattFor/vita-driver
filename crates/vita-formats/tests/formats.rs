//! Every format against small files that `common` writes.

#![allow(clippy::unwrap_used)]

mod common;

use std::io::{Cursor, Read};

use common::{CODE, LINKED, SAFE, UNSAFE};
use vita_formats::dump::{Dump, Origin, Symbols};
use vita_formats::sfo::Value;
use vita_formats::vpk::is_archive;
use vita_formats::{Error, Finding, Level, Sfo, Vpk, check_module, error, tai};

fn open(zip: Vec<u8>) -> vita_formats::Result<Vpk<Cursor<Vec<u8>>>> {
	Vpk::open(Cursor::new(zip))
}

fn has(found: &[Finding], level: Level, text: &str) -> bool {
	found.iter().any(|f| f.level == level && f.text.contains(text))
}

#[test]
fn reads_an_sfo() {
	let sfo = Sfo::parse(&common::app_sfo("ABCD00001")).unwrap();
	assert_eq!(sfo.title().as_deref(), Some("A Game"));
	assert_eq!((sfo.title_id(), sfo.version()), (Some("ABCD00001"), Some("01.02")));
	assert_eq!((sfo.content_id(), sfo.get("CATEGORY")), (None, None));
	assert_eq!(sfo.entries().len(), 3);

	let mut number = common::sfo(&[("ATTRIBUTE", "abc")]);
	number[23] = 4;
	assert_eq!(
		Sfo::parse(&number).unwrap().get("ATTRIBUTE"),
		Some(&Value::Number(u32::from_le_bytes(*b"abc\0")))
	);
	assert_eq!(Sfo::parse(&common::app_sfo("../../../")).unwrap().title_id(), None);
	assert!(Sfo::read(std::io::repeat(0)).is_err());
}

#[test]
fn reads_a_text_with_a_wrong_length() {
	let mut data = common::sfo(&[("TITLE", "A Game")]);
	data[24..28].copy_from_slice(&1_u32.to_le_bytes());
	assert_eq!(Sfo::parse(&data).unwrap().title().as_deref(), Some("A Game"));
	// Without room for more, the length counts.
	data[28..32].copy_from_slice(&1_u32.to_le_bytes());
	assert_eq!(Sfo::parse(&data).unwrap().title().as_deref(), Some("A"));
}

#[test]
fn refuses_an_sfo_that_repeats_its_data() {
	// Every entry claims the same large value: by its length, or by its room without a NUL.
	for (length, room) in [(60_000_u32, 1_u32), (0, 60_000)] {
		let mut data = common::sfo(&vec![("K", ""); 1000]);
		let values = data.len() - 1000;
		data[values..].fill(b'x');
		data.resize(values + 60_000, b'x');
		for row in 0..1000 {
			for (at, field) in [(4, length), (8, room), (12, 0)] {
				common::put(&mut data, 20 + 16 * row + at, &field.to_le_bytes());
			}
		}
		assert!(Sfo::parse(&data).unwrap_err().to_string().contains("overlap"));
	}
}

#[test]
fn opens_a_package() {
	for stored in [false, true] {
		let sfo = common::app_sfo("ABCD00001");
		let eboot = common::module(SAFE, &[("SceLibKernel", &[1, 2])], !stored);
		let files: [(&str, &[u8]); 4] = [
			("EBOOT.BIN", &eboot),
			("sce_sys/param.sfo", &sfo),
			("sce_sys/icon0.png", &common::png(3)),
			("empty/", b""),
		];
		let vpk = open(common::zip(&files, stored)).unwrap();
		assert_eq!(vpk.findings(), []);
		assert_eq!(vpk.sfo().unwrap().title_id(), Some("ABCD00001"));
		assert_eq!(vpk.entries().len(), 4);
		assert_eq!(vpk.size(), (eboot.len() + sfo.len() + 100) as u64);
		let entry = vpk.find("eboot.bin").unwrap();
		let mut data = Vec::new();
		vpk.read(entry).unwrap().read_to_end(&mut data).unwrap();
		assert_eq!(data, eboot);
		assert!(vpk.entries()[3].is_dir() && vpk.entries()[3].path() == "empty");
	}
}

#[test]
fn warns_about_a_package() {
	let vpk = open(common::zip(&[("readme.txt", b"hi")], false)).unwrap();
	assert!(has(vpk.findings(), Level::Error, "param.sfo is missing"));
	assert!(has(vpk.findings(), Level::Error, "eboot.bin is missing"));

	let bad = common::app_sfo("../../../");
	let files: [(&str, &[u8]); 3] = [
		("eboot.bin", b"MZ"),
		("sce_sys/param.sfo", &bad),
		("sce_sys/pic0.png", &common::png(2)),
	];
	let vpk = open(common::zip(&files, false)).unwrap();
	assert!(has(vpk.findings(), Level::Error, "title ID \"../../../\""));
	assert!(has(vpk.findings(), Level::Error, "no SCE header"));
	assert!(has(
		vpk.findings(),
		Level::Warning,
		"no PNG with an 8-bit palette: \"sce_sys/pic0.png\"."
	));

	let vpk = open(common::vpk("NPXS10015", &common::module(SAFE, &[], false))).unwrap();
	assert!(has(vpk.findings(), Level::Warning, "NPXS10015 belongs to"));
}

#[test]
fn finds_dangerous_modules() {
	for compressed in [false, true] {
		let check = |auth, imports: &[(&str, &[u32])]| {
			let eboot = common::module(auth, imports, compressed);
			let found = open(common::vpk("ABCD00001", &eboot)).unwrap().findings().to_vec();
			assert_eq!(
				check_module("eboot.bin", &eboot[..]).unwrap(),
				found,
				"alone as in a package"
			);
			found
		};
		assert_eq!(
			check(SAFE, &[("SceVshBridge", &[5]), ("SceIofilemgr", &[0x3C52_2C35])]),
			[]
		);
		let found = check(UNSAFE, &[]);
		assert!(found.len() == 1 && has(&found, Level::Warning, "full access to the console for \"eboot.bin\"."));
		// Extended permissions are bit 0 for HENkaku, so 3 has them too.
		assert!(has(&check(UNSAFE | 2, &[]), Level::Warning, "unsafe homebrew"));
		let found = check(SAFE, &[("ScePromoterUtil", &[1])]);
		assert!(found.len() == 1 && has(&found, Level::Warning, "ScePromoterUtil"));
		let found = check(SAFE, &[("SceSysmemForDriver", &[1])]);
		assert!(found.len() == 1 && has(&found, Level::Warning, "is a kernel plugin"));
		for nid in [0x3C52_2C35, 0x35BC_26AC] {
			let found = check(UNSAFE, &[("SceLibKernel", &[1]), ("SceVshBridge", &[1, nid])]);
			assert_eq!(found[0].level, Level::Danger, "the worst first");
			assert!(found[0].text.contains("brick"));
		}
	}
	for other in [&b""[..], b"SC", b"\x89PNG and more"] {
		assert_eq!(check_module("x.bin", other).unwrap(), []);
	}
	// A plugin inside the package counts like the program itself.
	let sfo = common::app_sfo("ABCD00001");
	let files: [(&str, &[u8]); 3] = [
		("eboot.bin", &common::module(SAFE, &[], false)),
		("sce_sys/param.sfo", &sfo),
		(
			"x.bin",
			&common::module(SAFE, &[("SceVshBridge", &[0x3C52_2C35])], true),
		),
	];
	let vpk = open(common::zip(&files, false)).unwrap();
	assert!(has(vpk.findings(), Level::Danger, "\"x.bin\" can remount"));

	let mut encrypted = common::module(UNSAFE, &[], false);
	encrypted[0x138] = 1;
	let found = open(common::vpk("ABCD00001", &encrypted)).unwrap().findings().to_vec();
	assert!(found.len() == 1 && has(&found, Level::Warning, "it is encrypted"));
}

/// A module of a few KiB can claim, and unpack to, any size.
#[test]
fn limits_the_work_of_a_check() {
	let mut large = common::module(SAFE, &[("SceVshBridge", &[1])], false);
	common::put(&mut large, 0xE0 + 16, &(128_u32 << 20).to_le_bytes());
	let sfo = common::app_sfo("ABCD00001");
	let mut files = vec![("eboot.bin", &large[..]), ("sce_sys/param.sfo", &sfo)];
	files.extend(["a", "b"].map(|name| (name, &large[..])));
	assert_eq!(open(common::zip(&files, false)).unwrap().findings(), []);
	files.push(("c", &large));
	let vpk = open(common::zip(&files, false)).unwrap();
	assert!(vpk.findings().len() == 1 && has(vpk.findings(), Level::Warning, "\"c\" cannot be checked"));

	// More functions than the code has room for.
	let mut greedy = common::module(SAFE, &[("SceVshBridge", &[1])], false);
	common::put(&mut greedy, 0x1000 + 0x80 + 6, &u16::MAX.to_le_bytes());
	let found = check_module("x.suprx", &greedy[..]).unwrap();
	assert!(has(&found, Level::Warning, "its import table is damaged"));
}

#[test]
fn recognises_an_archive() {
	let zip = common::zip(&[("a", b"x")], false);
	let behind = [&b"any program"[..], &zip].concat();
	let damaged = [&b"any program"[..], &zip[zip.len() - 22..]].concat();
	for archive in [zip, behind, damaged] {
		assert!(is_archive(Cursor::new(archive)).unwrap());
	}
	for other in [Vec::new(), common::png(3), common::module(SAFE, &[], false)] {
		assert!(!is_archive(Cursor::new(other)).unwrap());
	}
}

#[test]
fn refuses_hostile_archives() {
	for name in [
		"../x",
		"/x",
		"a/../../x",
		"C:/x",
		"a\\b",
		"a//b",
		"tai./x",
		"a\nb",
		"\u{1b}[2J",
	] {
		let result = open(common::zip(&[(name, b"x")], false));
		assert!(matches!(result, Err(Error::Invalid(_))), "{name:?}");
		let text = result.err().unwrap().to_string();
		assert!(!text.contains(char::is_control), "{text:?}");
	}
	for names in [["Data/a", "data/A"], ["a", "a/b"], ["x/A/c", "x/a"], ["same", "same"]] {
		let files = names.map(|n| (n, &b"x"[..]));
		assert!(open(common::zip(&files, false)).is_err(), "{names:?}");
	}
	assert!(open(common::zip(&[("Data/", b""), ("data/", b""), ("data/a", b"x")], false)).is_ok());
	assert!(open(b"not a zip".to_vec()).is_err());
	assert!(open(Vec::new()).is_err());
}

#[test]
fn does_not_believe_sizes_and_checksums() {
	let good = common::zip(&[("a.txt", &b"text ".repeat(100))], false);
	// The sizes and the CRC of the central directory: the last `PK\x01\x02`.
	let at = good.windows(4).rposition(|w| w == b"PK\x01\x02").unwrap();
	for (field, value) in [(24, 0x7FFF_FFFF), (20, 0x7FFF_FFFF)] {
		let mut bad = good.clone();
		common::put(&mut bad, at + field, &u32::to_le_bytes(value));
		let e = open(bad).err().unwrap().to_string();
		assert!(e.contains("sizes that cannot be true"), "{e}");
	}
	for (field, value) in [(24, 499), (24, 501), (16, 0)] {
		let mut bad = good.clone();
		common::put(&mut bad, at + field, &u32::to_le_bytes(value));
		let vpk = open(bad).unwrap();
		let entry = &vpk.entries()[0];
		let mut data = Vec::new();
		assert!(vpk.read(entry).unwrap().read_to_end(&mut data).is_err(), "{field}");
		assert!(data.len() as u64 <= entry.size());
	}
	// A link, by its Unix mode.
	let mut link = good;
	link[at + 5] = 3;
	common::put(&mut link, at + 38, &(0o120_777_u32 << 16).to_le_bytes());
	assert!(open(link).err().unwrap().to_string().contains("symbolic link"));
}

#[test]
fn reads_a_dump() {
	let core = common::core();
	for file in [common::gzip(&core), core] {
		let dump = Dump::read(Cursor::new(file)).unwrap();
		assert_eq!((dump.threads.len(), dump.modules.len()), (2, 2));
		assert_eq!(dump.threads[1].name, "worker [2J");
		let crashed: Vec<_> = dump.crashed().collect();
		assert_eq!(crashed.len(), 1);
		let thread = crashed[0];
		assert!(thread.reason().starts_with("data abort"));
		let registers = thread.registers.as_ref().unwrap();
		assert_eq!(
			(registers.r[0], registers.cpsr, registers.data_fault),
			(0xDEAD, 0x30, 0x1F0)
		);
		assert_eq!(thread.stack, [7, CODE + 0x309, 0x8200_0010, 0xE000_0021, CODE + 0x2000]);
		let calls: Vec<_> = dump
			.calls(thread, None)
			.iter()
			.map(|c| (c.origin, c.location.module.name.clone(), c.location.offset))
			.collect();
		assert_eq!(
			calls,
			[
				(Origin::Pc, "game.elf".into(), 0x104),
				(Origin::Lr, "game.elf".into(), 0x204),
				(Origin::Stack(4), "game.elf".into(), 0x308),
				(Origin::Stack(12), "SceLibKernel".into(), 0x20),
			]
		);
		let report = dump.report(None);
		assert!(
			report.contains("Address: 0x000001F0") && report.contains("game.elf@1+0x104"),
			"{report}"
		);
	}
}

#[test]
fn explains_a_dump_it_cannot_read() {
	let text = |data: Vec<u8>| Dump::read(Cursor::new(data)).unwrap_err().to_string();
	assert!(text(b"SCECAF\0\0".to_vec()).contains("encrypted"));
	assert!(text(b"hello".to_vec()).contains("not a crash dump"));
	let core = common::core();
	assert!(text(core[..0x300].to_vec()).contains("cut short"));
	// Without the memory the registers are still worth reading.
	let dump = Dump::read(Cursor::new(&core[..core.len() - 0x114])).unwrap();
	let thread = dump.crashed().next().unwrap();
	assert!(thread.stack.is_empty() && thread.registers.is_some());
	assert!(dump.report(None).contains("does not hold the stack"));
}

/// Any application can write a dump, and threads x stack words x modules is a lot of work for a small file.
#[test]
fn limits_the_work_of_a_report() {
	let read = |threads, modules, segments| Dump::read(Cursor::new(crowd(threads, modules, segments)));
	assert!(read(1024, 1024, 1).is_ok());
	for (threads, modules, segments) in [(1025, 1, 1), (1, 1025, 1), (1, 1, 17)] {
		let e = read(threads, modules, segments).unwrap_err().to_string();
		assert!(e.contains("has more"), "{e}");
	}
	let report = read(100, 1, 1).unwrap().report(None);
	assert!(report.len() < 80 << 10, "{} bytes", report.len());
	assert!(report.contains("rest of the stack is left out") && report.ends_with("more threads crashed.\n"));
}

/// A core file in which every thread crashed and every word of its stack is an address in every module.
fn crowd(threads: u32, modules: u32, segments: u32) -> Vec<u8> {
	const STACK: u32 = 0x8300_0000;
	let entry = |size: u32, fields: &[(usize, u32)]| {
		let mut e = vec![0; size as usize];
		for (at, value) in fields {
			common::put(&mut e, *at, &value.to_le_bytes());
		}
		e
	};
	let list = |count: u32| [1_u32.to_le_bytes(), count.to_le_bytes()].concat();
	let (mut info, mut registers, mut loaded) = (list(threads), list(threads), list(modules));
	for n in 0..threads {
		info.extend(entry(0xA0, &[(0, 0xA0), (4, n + 1), (0x74, 0x3_0004)]));
		registers.extend(entry(0x178, &[(0, 0x178), (4, n + 1), (8 + 4 * 13, STACK + 4096 * n)]));
	}
	for _ in 0..modules {
		loaded.extend(entry(0x50, &[(0x4C, segments)]));
		for _ in 0..segments {
			loaded.extend(entry(0x14, &[(4, 5), (12, u32::MAX)]));
		}
		loaded.extend([0; 0x10]);
	}
	let mut notes = Vec::new();
	for (name, data) in [
		("THREAD_INFO\0", info),
		("THREAD_REG_INFO\0", registers),
		("MODULE_INFO\0", loaded),
	] {
		notes.extend(
			[name.len() as u32, data.len() as u32, 0]
				.iter()
				.flat_map(|n| n.to_le_bytes()),
		);
		notes.extend(name.bytes());
		notes.extend(data);
	}
	let stacks = vec![1; 4096 * threads as usize];
	let mut head = vec![0; 0x200];
	common::put(&mut head, 0, b"\x7FELF\x01\x01\x01");
	common::put(&mut head, 28, &52_u32.to_le_bytes());
	common::put(&mut head, 44, &2_u16.to_le_bytes());
	let stacks_at = 0x200 + notes.len() as u32;
	let parts = [
		[4, 0x200, 0, 0, notes.len() as u32],
		[1, stacks_at, STACK, 0, stacks.len() as u32],
	];
	for (at, part) in [52, 84].into_iter().zip(parts) {
		let part: Vec<u8> = part.iter().flat_map(|n| n.to_le_bytes()).collect();
		common::put(&mut head, at, &part);
	}
	[head, notes, stacks].concat()
}

#[test]
fn names_functions_and_lines() {
	let dump = Dump::read(Cursor::new(common::core())).unwrap();
	let thread = dump.crashed().next().unwrap();
	let line = |symbols: &Symbols, n: usize| {
		let call = dump.calls(thread, Some(symbols)).swap_remove(n);
		call.frames
			.into_iter()
			.map(|f| {
				(
					f.function.unwrap_or_default(),
					f.file.unwrap_or_default(),
					f.line.unwrap_or_default(),
				)
			})
			.next()
	};

	// Line 10 starts at 0x100, line 20 at 0x200, line 30 at 0x204: the call before 0x204 belongs to line 20.
	let symbols = Symbols::parse(&elf(true)).unwrap();
	assert_eq!(
		line(&symbols, 0),
		Some(("game::run()".into(), "src/main.cpp".into(), 10))
	);
	assert_eq!(
		line(&symbols, 1),
		Some(("game::run()".into(), "src/main.cpp".into(), 20))
	);
	assert!(dump.report(Some(&symbols)).contains("game::run() (src/main.cpp:10)"));
	assert_eq!(line(&symbols, 3), None, "a module of the system");

	// Without `-g` the names are still there.
	let symbols = Symbols::parse(&elf(false)).unwrap();
	assert_eq!(line(&symbols, 0), Some(("game::run()".into(), String::new(), 0)));

	assert!(Symbols::parse(b"\x7FELF").is_err() && Symbols::parse(&common::core()).is_err());
}

/// An unstripped ELF file with one function, `game::run()`, from 0x100 to 0x300.
fn elf(debug: bool) -> Vec<u8> {
	use gimli::write::{Address, AttributeValue, DwarfUnit, EndianVec, LineProgram, LineString, Sections};
	use gimli::{Encoding, Format, LineEncoding, LittleEndian};

	let mut sections: Vec<(String, u32, Vec<u8>)> = Vec::new();
	if debug {
		let encoding = Encoding {
			format: Format::Dwarf32,
			version: 4,
			address_size: 4,
		};
		let mut dwarf = DwarfUnit::new(encoding);
		let mut lines = LineProgram::new(
			encoding,
			LineEncoding::default(),
			LineString::String(b"/build".to_vec()),
			None,
			LineString::String(b"src/main.cpp".to_vec()),
			None,
		);
		let file = lines.add_file(
			LineString::String(b"src/main.cpp".to_vec()),
			lines.default_directory(),
			None,
		);
		lines.begin_sequence(Some(Address::Constant(u64::from(LINKED) + 0x100)));
		for (offset, line) in [(0, 10), (0x100, 20), (0x104, 30)] {
			lines.row().address_offset = offset;
			lines.row().file = file;
			lines.row().line = line;
			lines.generate_row();
		}
		lines.end_sequence(0x200);
		dwarf.unit.line_program = lines;
		let root = dwarf.unit.root();
		let run = dwarf.unit.add(root, gimli::DW_TAG_subprogram);
		for (id, name) in [(root, &b"src/main.cpp"[..]), (run, b"_ZN4game3runEv")] {
			let entry = dwarf.unit.get_mut(id);
			let kind = if id == root {
				gimli::DW_AT_name
			} else {
				gimli::DW_AT_linkage_name
			};
			entry.set(kind, AttributeValue::String(name.to_vec()));
			entry.set(
				gimli::DW_AT_low_pc,
				AttributeValue::Address(Address::Constant(u64::from(LINKED) + 0x100)),
			);
			entry.set(gimli::DW_AT_high_pc, AttributeValue::Udata(0x200));
		}
		let mut out = Sections::new(EndianVec::new(LittleEndian));
		dwarf.write(&mut out).unwrap();
		out.for_each(|id, data| {
			sections.push((id.name().to_owned(), 1, data.slice().to_vec()));
			Ok::<(), gimli::write::Error>(())
		})
		.unwrap();
	}
	let mut symbols = vec![0; 16];
	for field in [1, LINKED + 0x101, 0x200] {
		symbols.extend(u32::to_le_bytes(field));
	}
	// A global function in section 1.
	symbols.extend([0x12, 0, 1, 0]);
	sections.push((".symtab".into(), 2, symbols));
	sections.push((".strtab".into(), 3, b"\0_ZN4game3runEv\0".to_vec()));

	let mut names = vec![0];
	let mut headers = vec![0; 40];
	let mut out = vec![0; 0x100];
	let strtab = sections.len() as u32;
	for (name, kind, data) in &sections {
		let link = if *kind == 2 { strtab } else { 0 };
		let entry = if *kind == 2 { 16 } else { 0 };
		let row = [
			names.len() as u32,
			*kind,
			0,
			0,
			out.len() as u32,
			data.len() as u32,
			link,
			1,
			1,
			entry,
		];
		headers.extend(row.iter().flat_map(|v| v.to_le_bytes()));
		names.extend(name.bytes().chain([0]));
		out.extend(data);
	}
	let row = [
		names.len() as u32,
		3,
		0,
		0,
		out.len() as u32,
		names.len() as u32 + 10,
		0,
		0,
		1,
		0,
	];
	headers.extend(row.iter().flat_map(|v| v.to_le_bytes()));
	names.extend(b".shstrtab\0");
	out.extend(names);
	out.resize(out.len().next_multiple_of(4), 0);

	let table = out.len() as u32;
	out.extend(headers);
	common::put(&mut out, 0, b"\x7FELF\x01\x01\x01");
	for (at, value) in [
		(16, 2),
		(18, 40),
		(42, 32),
		(44, 1),
		(46, 40),
		(48, sections.len() + 2),
		(50, sections.len() + 1),
	] {
		common::put(&mut out, at, &(value as u16).to_le_bytes());
	}
	common::put(&mut out, 20, &1_u32.to_le_bytes());
	common::put(&mut out, 28, &52_u32.to_le_bytes());
	common::put(&mut out, 32, &table.to_le_bytes());
	// One loaded segment with code.
	for (n, field) in [1, 0, LINKED, LINKED, 0x100, 0x1000, 5, 0x1000].iter().enumerate() {
		common::put(&mut out, 52 + 4 * n, &u32::to_le_bytes(*field));
	}
	out
}

const DEFAULT: &str = "*KERNEL\n# henkaku.skprx is hard-coded to load and is not listed here\n*main\n\
	# main is a special titleid for SceShell\nur0:tai/henkaku.suprx\n*NPXS10015\nur0:tai/henkaku.suprx\n\
	*NPXS10016\nur0:tai/henkaku.suprx\n";

#[test]
fn accepts_a_good_config() {
	assert_eq!(tai::check(DEFAULT.as_bytes()), []);
	assert_eq!(tai::check(DEFAULT.replace('\n', "\r\n").as_bytes()), []);
	let plugins = tai::plugins(DEFAULT.as_bytes());
	assert_eq!(plugins.len(), 3);
	assert_eq!((plugins[0].line, plugins[0].section.as_str()), (5, "main"));
}

#[test]
fn finds_every_fault_of_a_config() {
	let long = format!("*main\n#{}\nur0:tai/a.suprx\n", "x".repeat(255));
	let full = format!("*main\nur0:a.suprx\n{}", "#\n".repeat(2039));
	assert_eq!(full.len(), 4096);
	let cases: [(&str, Level, Option<usize>, &str); 24] = [
		("\u{FEFF}*main\nur0:a.suprx", Level::Error, Some(1), "byte order mark"),
		(&long, Level::Error, Some(2), "256 bytes"),
		("*main\nur0:a\0.suprx", Level::Error, Some(2), "NUL"),
		("ur0:a.suprx\n*main", Level::Error, Some(1), "above the first section"),
		("*kernel\nur0:a.skprx", Level::Error, Some(1), "write *KERNEL"),
		("*MAIN", Level::Error, Some(1), "write *main"),
		("*pcse00000", Level::Error, Some(1), "write *PCSE00000"),
		("*", Level::Error, Some(1), "without a name"),
		("* main # shell", Level::Error, Some(1), "comment on a line of its own"),
		(
			"*main\nur0:a.suprx # x",
			Level::Error,
			Some(2),
			"comment on a line of its own",
		),
		("*main\nur0:a.txt", Level::Error, Some(2), "is not a plugin"),
		("*KERNEL\nur0:a.suprx", Level::Error, Some(2), "is a user plugin"),
		("*ALL\nur0:a.skprx", Level::Error, Some(2), "is a kernel plugin"),
		("*main\n/ur0/a.suprx", Level::Error, Some(2), "write the path like"),
		("*main\nur0:tai\\a.suprx", Level::Error, Some(2), "write the path like"),
		("*main\ntai/a.suprx", Level::Error, Some(2), "has no partition"),
		("*main\nur1:a.suprx", Level::Error, Some(2), "no partition ur1:"),
		("*KERNEL\nux0:a.skprx", Level::Warning, Some(2), "is not on ur0:"),
		(
			"*main\nur0:a.suprx\n*ALL\nUR0:/A.suprx",
			Level::Warning,
			Some(4),
			"loads twice",
		),
		(
			"*KERNEL\nur0:storagemgr.skprx\nur0:yamt.skprx",
			Level::Warning,
			Some(3),
			"storagemgr and yamt",
		),
		(
			"*!ALL\nur0:a.suprx\n*main\nur0:b.suprx",
			Level::Warning,
			Some(3),
			"*main is never read",
		),
		("*PCSE0000\nur0:a.suprx", Level::Warning, Some(1), "is not KERNEL"),
		(&full, Level::Warning, None, "multiple of 4096"),
		("# nothing\n", Level::Warning, None, "loads no plugin"),
	];
	for (config, level, line, text) in cases {
		let found = tai::check(config.as_bytes());
		assert!(
			found
				.iter()
				.any(|f| f.level == level && f.line == line && f.text.contains(text)),
			"{config:?}: {found:?}"
		);
	}
	assert!(has(&tai::check(b"*main\n\xFF\xFE"), Level::Error, "UTF-8"));
	assert!(has(&tai::check(&vec![b'a'; 2 << 20]), Level::Error, "1 MiB"));
	assert!(
		tai::plugins(long.as_bytes()).is_empty(),
		"taiHEN stops at the long line"
	);
	assert_eq!(tai::plugins(b"*!main\rur0:a.suprx").len(), 1);
}

#[test]
fn notices_what_a_config_loses() {
	assert_eq!(tai::compare(DEFAULT.as_bytes(), DEFAULT.as_bytes()), []);
	let found = tai::compare(DEFAULT.as_bytes(), b"*main\n");
	assert_eq!(found.len(), 3);
	assert!(has(&found, Level::Error, "gone from *main"));
	let old = b"*KERNEL\nur0:tai/vitacompanion_kernel.skprx\n";
	let found = tai::compare(old, b"*main\nur0:tai/x.suprx\n");
	assert!(has(&found, Level::Warning, "cannot reach the console"));
	assert!(has(&found, Level::Warning, "kernel plugins"));
	// Another spelling of the same path is no loss.
	assert_eq!(tai::compare(old, b"*KERNEL\nUR0:/tai/vitacompanion_kernel.skprx"), []);
}

#[test]
fn explains_error_codes() {
	let text = |code| error::describe(code).unwrap().to_string();
	assert_eq!(
		text(0x8001_0002),
		"0x80010002 (file or system call): ENOENT: no such file or folder"
	);
	assert_eq!(text(0x8002_0006), "0x80020006 (kernel): SCE_KERNEL_ERROR_ILLEGAL_ADDR");
	assert!(text(0x805A_1001).ends_with("SCE_SYSMODULE_ERROR_UNLOADED: Module is not loaded"));
	assert!(text(0x8010_113D).contains("8-bit palette"));
	assert_eq!(
		text(0x8FFF_1234),
		"0x8FFF1234 (unknown part of the system): no name is known for this code"
	);
	assert_eq!(error::describe(0), None);
	assert_eq!(error::describe(0x7FFF_FFFF), None);
	for spelling in ["0x80010002", "80010002", "0X80010002", " -2147418110 "] {
		assert_eq!(error::parse(spelling), Some(0x8001_0002), "{spelling}");
	}
	for spelling in ["", "0x", "+80010002", "0x-1", "080010002000", "code", "-9999999999"] {
		assert_eq!(error::parse(spelling), None, "{spelling}");
	}
}

/// Whatever the bytes: an error or a result, no panic, no runaway.
#[test]
fn survives_damaged_files() {
	common::torture(&common::app_sfo("ABCD00001"), 4000, |data| {
		let _ = Sfo::parse(data).map(|s| (s.title(), s.version().map(str::len)));
	});
	common::torture(DEFAULT.as_bytes(), 4000, |data| {
		let (_, _) = (tai::check(data), tai::compare(DEFAULT.as_bytes(), data));
	});
	let read_all = |data: &[u8]| {
		if let Ok(vpk) = Vpk::open(Cursor::new(data)) {
			for entry in vpk.entries() {
				let mut out = Vec::new();
				let _ = vpk.read(entry).map(|mut r| r.read_to_end(&mut out));
				assert!(out.len() as u64 <= entry.size());
			}
		}
	};
	let eboot = common::module(UNSAFE, &[("SceVshBridge", &[1, 2])], true);
	common::torture(&common::vpk("ABCD00001", &eboot), 1500, read_all);
	// Stored, so that the changes reach the module and not only the compression around it.
	for packed in [false, true] {
		let eboot = common::module(UNSAFE, &[("SceVshBridge", &[1, 2])], packed);
		common::torture(&eboot, 700, |data| {
			let _ = open(common::zip(&[("eboot.bin", data)], true)).map(|vpk| vpk.findings().len());
		});
	}
	let symbols = Symbols::parse(&elf(true)).unwrap();
	let core = common::core();
	common::torture(&core, 3000, |data| {
		let _ = Dump::read(Cursor::new(data)).map(|d| d.report(Some(&symbols)));
	});
	common::torture(&common::gzip(&core), 1000, |data| {
		let _ = Dump::read(Cursor::new(data)).map(|d| d.report(None));
	});
	let dump = Dump::read(Cursor::new(core)).unwrap();
	common::torture(&elf(true), 3000, |data| {
		let _ = Symbols::parse(data).map(|s| dump.report(Some(&s)));
	});
}
