//! What a `0x80xxxxxx` code of the console means.
//!
//! Names come from the [VitaSDK headers](https://github.com/vitasdk/vita-headers) (MIT); `data/errors.py` writes the
//! table. Many codes of system software are in no free source: for those only the facility is known.

use std::fmt;

/// One line per code: the code, the name and often an explanation. Comments start with `#`.
const TABLE: &str = include_str!("../data/errors.txt");

/// What is known about a code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Code {
	/// The code itself.
	pub code: u32,
	/// The part of the system it comes from, e.g. `kernel`.
	pub facility: Option<&'static str>,
	/// Its name, e.g. `SCE_KERNEL_ERROR_ILLEGAL_ADDR` or `ENOENT`.
	pub name: Option<&'static str>,
	/// What it means.
	pub meaning: Option<&'static str>,
}

/// Explain `code`. `None` for a number that is no error: bit 31 is not set.
///
/// ```
/// let code = vita_formats::error::describe(0x8001_001C).unwrap();
/// assert_eq!(code.to_string(), "0x8001001C (file or system call): ENOSPC: no space left on the device");
/// ```
pub fn describe(code: u32) -> Option<Code> {
	if code & 0x8000_0000 == 0 {
		return None;
	}
	let facility = (code >> 16) & 0xFFF;
	let listed = TABLE
		.lines()
		.filter_map(|line| line.split_once(' '))
		.find(|(hex, _)| u32::from_str_radix(hex, 16) == Ok(code))
		.map(|(_, rest)| rest.split_once(' ').unwrap_or((rest, "")));
	let errno = ERRNO
		.iter()
		.find(|(number, ..)| code & !0xFFFF == 0x8001_0000 && code & 0xFFFF == *number);
	let note = NOTES.iter().find(|(number, _)| *number == code).map(|(_, text)| *text);
	Some(Code {
		code,
		facility: FACILITIES
			.iter()
			.find(|(number, _)| *number == facility)
			.map(|(_, name)| *name),
		name: listed.map(|(name, _)| name).or(errno.map(|(_, name, _)| *name)),
		meaning: note
			.or(listed.map(|(_, text)| text).filter(|text| !text.is_empty()))
			.or(errno.map(|(.., text)| *text)),
	})
}

/// Read a code as people write it: `0x80010002`, `80010002`, or the negative number that a program prints.
pub fn parse(text: &str) -> Option<u32> {
	let text = text.trim();
	if text.starts_with('-') {
		return text.parse::<i32>().ok().map(i32::cast_unsigned);
	}
	let hex = text
		.strip_prefix("0x")
		.or_else(|| text.strip_prefix("0X"))
		.unwrap_or(text);
	// `from_str_radix` would also take a sign.
	if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
		return None;
	}
	u32::from_str_radix(hex, 16).ok()
}

impl fmt::Display for Code {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(
			f,
			"0x{:08X} ({})",
			self.code,
			self.facility.unwrap_or("unknown part of the system")
		)?;
		match (self.name, self.meaning) {
			(Some(name), Some(meaning)) => write!(f, ": {name}: {meaning}"),
			(Some(text), None) | (None, Some(text)) => write!(f, ": {text}"),
			(None, None) => f.write_str(": no name is known for this code"),
		}
	}
}

/// Codes that people meet when they install or start homebrew, and VitaCompanion's own.
const NOTES: [(u32, &str); 5] = [
	(
		0x8010_113D,
		"the package was refused; often a picture in sce_sys is not a PNG with an 8-bit palette",
	),
	(0x800F_0516, "a module is damaged or encrypted; build eboot.bin again"),
	(
		0x8080_000D,
		"the package was refused; its PARAM.SFO is probably damaged",
	),
	(0x80AA_0001, "the USB connection was closed"),
	(0x80AA_0002, "the USB connection timed out"),
];

const FACILITIES: [(u32, &str); 43] = [
	(0x000, "USB device"),
	(0x001, "file or system call"),
	(0x002, "kernel"),
	(0x00A, "crash dumps"),
	(0x00C, "registry"),
	(0x00F, "secure loader"),
	(0x010, "system software"),
	(0x011, "utilities"),
	(0x014, "encrypted file system"),
	(0x018, "updater"),
	(0x023, "ID storage"),
	(0x024, "USB"),
	(0x025, "clock and system controller"),
	(0x026, "audio input and output"),
	(0x029, "display"),
	(0x02B, "power"),
	(0x02E, "camera"),
	(0x02F, "Bluetooth"),
	(0x034, "buttons and sticks"),
	(0x035, "touch"),
	(0x036, "motion sensors"),
	(0x03D, "memory card"),
	(0x03E, "USB audio input"),
	(0x03F, "low-level hardware"),
	(0x041, "network"),
	(0x043, "HTTP and SSL"),
	(0x046, "fonts"),
	(0x04A, "NGS audio"),
	(0x04E, "voice"),
	(0x059, "fibers"),
	(0x05A, "module loader (sysmodule)"),
	(0x05B, "graphics (GXM)"),
	(0x05D, "textures (GXT)"),
	(0x062, "video decoder"),
	(0x063, "ATRAC audio"),
	(0x065, "JPEG encoder"),
	(0x06A, "AvPlayer"),
	(0x07F, "audio decoder"),
	(0x080, "application manager"),
	(0x086, "audio encoder"),
	(0x092, "JSON"),
	(0x0AA, "VitaCompanion"),
	(0x032, "SD card interface"),
];

/// `0x80010000 + errno`. The numbers are those of newlib, the C library of the VitaSDK.
const ERRNO: [(u32, &str, &str); 40] = [
	(1, "EPERM", "not permitted"),
	(2, "ENOENT", "no such file or folder"),
	(3, "ESRCH", "no such process"),
	(4, "EINTR", "interrupted"),
	(5, "EIO", "input or output error; the card may be damaged"),
	(6, "ENXIO", "no such device or address"),
	(7, "E2BIG", "too many arguments"),
	(8, "ENOEXEC", "not a program the console can run"),
	(9, "EBADF", "the file is not open"),
	(10, "ECHILD", "no child process"),
	(11, "EAGAIN", "not ready, try again"),
	(12, "ENOMEM", "out of memory"),
	(13, "EACCES", "permission denied"),
	(14, "EFAULT", "bad address"),
	(15, "ENOTBLK", "not a block device"),
	(16, "EBUSY", "in use"),
	(17, "EEXIST", "already exists"),
	(18, "EXDEV", "source and target are on different partitions"),
	(19, "ENODEV", "no such device; the partition is not mounted"),
	(20, "ENOTDIR", "not a folder"),
	(21, "EISDIR", "is a folder"),
	(22, "EINVAL", "invalid argument"),
	(23, "ENFILE", "too many open files on the console"),
	(24, "EMFILE", "too many open files in the application"),
	(25, "ENOTTY", "not possible on this device"),
	(26, "ETXTBSY", "the program is running"),
	(27, "EFBIG", "the file is too large"),
	(28, "ENOSPC", "no space left on the device"),
	(29, "ESPIPE", "cannot seek"),
	(30, "EROFS", "the partition is read-only"),
	(31, "EMLINK", "too many links"),
	(32, "EPIPE", "the other side closed the connection"),
	(33, "EDOM", "argument out of range"),
	(34, "ERANGE", "result out of range"),
	(48, "EUNSUP", "not supported"),
	(88, "ENOSYS", "not implemented"),
	(90, "ENOTEMPTY", "the folder is not empty"),
	(91, "ENAMETOOLONG", "the name is too long"),
	(95, "EOPNOTSUPP", "not supported"),
	(116, "ETIMEDOUT", "timed out"),
];
