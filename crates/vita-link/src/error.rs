//! Errors of console operations.

/// Result alias for console operations.
pub type Result<T> = std::result::Result<T, Error>;

/// Everything a console operation can fail with. Variants are what a caller acts on; each maps to one errno in the
/// mounted drive. Messages name the path.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// The path or its parent folder does not exist.
	#[error("no such file or directory: {0}")]
	NotFound(String),
	/// The target already exists.
	#[error("already exists: {0}")]
	AlreadyExists(String),
	/// The folder is not empty.
	#[error("directory not empty: {0}")]
	NotEmpty(String),
	/// A file operation was given a folder.
	#[error("is a directory: {0}")]
	IsDirectory(String),
	/// A folder operation was given a file.
	#[error("not a directory: {0}")]
	NotDirectory(String),
	/// The path is malformed or too long for the console.
	#[error("invalid path: {0}")]
	InvalidPath(String),
	/// `from` and `to` of a rename are on different partitions.
	#[error("cannot rename across partitions: {0}")]
	CrossPartition(String),
	/// The partition is full.
	#[error("no space left on the console: {0}")]
	StorageFull(String),
	/// The library refused, to protect the console; nothing was sent. [`crate::Access::System`] lifts it for system
	/// files, nothing lifts it for the firmware partitions.
	#[error("not allowed: {0}")]
	NotAllowed(String),
	/// The console refused or failed; the text is its own.
	#[error("the console refused: {0}")]
	Refused(String),
	/// This VitaCompanion, or this transport, cannot do it.
	#[error("not supported: {0}")]
	Unsupported(String),
	/// Another program uses the console. Safe to retry.
	#[error("the console is busy: {0}")]
	Busy(String),
	/// The upload arrived damaged. The old file is untouched.
	#[error("the upload of {0} arrived damaged; the old file was kept")]
	Damaged(String),
	/// The caller's cancel check ended the operation.
	#[error("cancelled")]
	Cancelled,
	/// The console answered something the protocol does not allow.
	#[error("protocol error: {0}")]
	Protocol(String),
	/// The console did not answer in time.
	#[error("the console did not answer: {0}")]
	Timeout(String),
	/// No console, or it went away.
	#[error("no connection to the console: {0}")]
	Disconnected(String),
	/// The host may not open the USB port.
	#[error("no permission to open {0}")]
	PermissionDenied(String),
	/// A local file or socket failed.
	#[error(transparent)]
	Io(#[from] std::io::Error),
}

impl Error {
	/// The error for a negative `sceIo` result (`0x80010000 + errno`) on `path`.
	pub fn from_sce(code: i32, path: &str) -> Self {
		let path = path.to_owned();
		match code as u32 {
			0x8001_0002 => Self::NotFound(path),
			0x8001_0010 => Self::Busy(path),
			0x8001_0011 => Self::AlreadyExists(path),
			0x8001_0012 => Self::CrossPartition(path),
			0x8001_0014 => Self::NotDirectory(path),
			0x8001_0015 => Self::IsDirectory(path),
			0x8001_001C => Self::StorageFull(path),
			0x8001_005A => Self::NotEmpty(path),
			// VitaCompanion's own codes for its USB side.
			0x80AA_0001 => Self::Disconnected(path),
			0x80AA_0002 => Self::Timeout(path),
			c => Self::Refused(format!("{path} (0x{c:08X})")),
		}
	}
}
