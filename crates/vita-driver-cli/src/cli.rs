//! The command line; completions and man pages are made from it.

use std::path::PathBuf;

use clap::{ArgAction, Args, Parser, Subcommand, ValueEnum};
use vita_link::command::{Button, UsbMode};
use vita_link::{TitleId, VitaPath};

const AFTER_HELP: &str = "\
A path with a partition is on the console (ux0:data/save.bin); every other path is on this computer.

Exit status:
   0  success
   1  failure; for doctor and check-config: something is wrong
   2  wrong usage
   3  no console found, or several without --target
   4  no permission to open the USB port
   5  another program uses the console
   6  no such file, folder or application
   7  it exists already (see --force)
   8  the console's storage is full
   9  the connection was lost, or the console did not answer
  10  the answer to a question was no, or Ctrl+C";

/// Files, applications, input and screenshots on a PlayStation Vita that runs VitaCompanion, over USB or Wi-Fi.
#[derive(Debug, Parser)]
#[command(
	name = "vita",
	version,
	after_help = AFTER_HELP,
	arg_required_else_help = true,
	propagate_version = true,
	max_term_width = 110
)]
pub struct Cli {
	#[command(flatten)]
	pub global: Global,
	#[command(subcommand)]
	pub command: Command,
}

/// Options of every command.
#[derive(Debug, Args)]
pub struct Global {
	/// The console, if there are several or it is on Wi-Fi: a serial device (/dev/ttyACM0, COM3), a host name or an address
	#[arg(short, long, global = true, value_name = "CONSOLE")]
	pub target: Option<String>,
	/// Print JSON on standard output, and an error as JSON on standard error
	#[arg(long, global = true)]
	pub json: bool,
	/// Answer every question with yes
	#[arg(short, long, global = true)]
	pub yes: bool,
}

/// Every command.
#[derive(Debug, Subcommand)]
pub enum Command {
	/// Show the console, its partitions, the daemon and the drive
	Status,

	/// Find out why the console does not connect, and what to do; changes nothing
	Doctor,

	/// Look for consoles in the local network
	///
	/// This asks port 1338 of every address in this computer's own private networks. No other command searches.
	Find,

	/// List a folder; without a path, the partitions
	Ls {
		/// Show the size and the date too; USB does not tell the date
		#[arg(short, long)]
		long: bool,
		/// List everything below the folder, with whole paths
		#[arg(short = 'R', long, requires = "path")]
		recursive: bool,
		/// A folder or file on the console
		path: Option<VitaPath>,
	},

	/// Print files of the console
	Cat {
		/// Files on the console
		#[arg(required = true, value_name = "PATH")]
		paths: Vec<VitaPath>,
	},

	/// Copy files and folders from the console
	Get {
		/// Paths on the console, then the local folder or the new name; without it, the current folder
		#[arg(required = true, value_name = "PATH")]
		paths: Vec<String>,
		/// Replace local files
		#[arg(short, long)]
		force: bool,
		/// Copy account and licence files too, which are skipped without it
		#[arg(long)]
		private: bool,
	},

	/// Copy files and folders to the console
	///
	/// Each file is uploaded beside the old one and checked before it takes its place.
	Put {
		/// Local files and folders
		#[arg(required = true, value_name = "LOCAL")]
		local: Vec<PathBuf>,
		/// A folder on the console, or the new name of a single file or folder
		#[arg(value_name = "PATH")]
		to: String,
		/// Replace files on the console; with --system, also upload a config.txt with errors
		#[arg(short, long)]
		force: bool,
		/// Change system files too, after a question; replaced ones stay beside the new ones as NAME.vita-old
		#[arg(long)]
		system: bool,
	},

	/// Delete files, and folders with -r
	Rm {
		/// Delete folders with everything in them, after a question; never one with system files
		#[arg(short, long, conflicts_with = "system")]
		recursive: bool,
		/// Delete a system file or an empty system folder, after a question
		#[arg(long)]
		system: bool,
		/// Paths on the console
		#[arg(required = true, value_name = "PATH")]
		paths: Vec<VitaPath>,
	},

	/// Create folders and the missing folders above them
	Mkdir {
		/// Create folders among the system files too, after a question
		#[arg(long)]
		system: bool,
		/// Paths on the console
		#[arg(required = true, value_name = "PATH")]
		paths: Vec<VitaPath>,
	},

	/// Move or rename a file or folder within a partition
	Mv {
		/// The path now
		from: VitaPath,
		/// An existing folder, or the new path
		to: String,
		/// Replace an existing file; with --system, also by a config.txt with errors
		#[arg(short, long)]
		force: bool,
		/// Move system files too, after a question
		#[arg(long)]
		system: bool,
	},

	/// Install a VPK package, after a question
	Install {
		/// A local .vpk file
		file: PathBuf,
		/// Install a package that can brick the console
		#[arg(long)]
		allow_dangerous: bool,
	},

	/// List the applications on ux0:
	Apps,

	/// Start an application
	Launch {
		/// Its title ID, e.g. ABCD00001
		#[arg(value_parser = title)]
		id: TitleId,
	},

	/// End an application; what it has not saved is lost
	Quit {
		/// Its title ID
		#[arg(value_parser = title, required_unless_present = "all")]
		id: Option<TitleId>,
		/// End every application
		#[arg(long, conflicts_with = "id")]
		all: bool,
	},

	/// Remove an application, after a question
	Uninstall {
		/// Its title ID
		#[arg(value_parser = title)]
		id: TitleId,
		/// Remove VitaShell too, the file manager that repairs a console
		#[arg(long)]
		system: bool,
	},

	/// Press buttons one after the other
	///
	/// The buttons: select, start, up, right, down, left, l1, r1, triangle, circle, cross, square, ps. The shoulder
	/// buttons of the console are l1 and r1; l2, r2, l3 and r3 are only on a pad.
	Press {
		/// Buttons; a plus holds some together, e.g. l1+start
		#[arg(required = true, value_name = "BUTTON", value_parser = chord)]
		buttons: Vec<Chord>,
		#[command(flatten)]
		hold: Hold,
	},

	/// Touch the screen
	Touch {
		/// Pixels from the left, as on a screenshot
		#[arg(value_parser = clap::value_parser!(u16).range(0..960))]
		x: u16,
		/// Pixels from the top
		#[arg(value_parser = clap::value_parser!(u16).range(0..544))]
		y: u16,
		#[command(flatten)]
		hold: Hold,
	},

	/// Take a screenshot and save it here; it stays in the console's gallery too
	Screenshot {
		/// The local file, or - for standard output; without it, the console's name for it
		file: Option<PathBuf>,
		/// Replace the file
		#[arg(short, long)]
		force: bool,
	},

	/// Restart the console, after a question
	Reboot,

	/// Show or change VitaCompanion's USB mode
	///
	/// While it is on, Content Manager and VitaShell cannot use the cable.
	Usb {
		/// auto and manual say whether it starts with the console, from the next start on
		#[arg(value_enum, default_value = "status")]
		mode: Usb,
	},

	/// Explain a crash dump: why it crashed, and where
	Crash {
		/// A dump, here or on the console; without it, the newest one on the console
		file: Option<String>,
		/// The unstripped ELF file of the same build, for functions and lines
		#[arg(long, value_name = "FILE")]
		elf: Option<PathBuf>,
	},

	/// Check taiHEN's config.txt
	CheckConfig {
		/// A file here or on the console; without it, the one that the console reads
		file: Option<String>,
	},

	/// Explain an error code of the console
	Error {
		/// e.g. 0x80010002, 80010002 or -2147418110
		#[arg(allow_negative_numbers = true)]
		code: String,
	},

	/// Print a script that completes this command in a shell
	Completions {
		/// The shell
		shell: clap_complete::Shell,
	},

	/// Write the man pages into a folder
	Man {
		/// An existing local folder
		dir: PathBuf,
	},
}

/// How long an input is held.
#[derive(Debug, Args)]
pub struct Hold {
	/// How long to hold, in milliseconds
	#[arg(
		long = "hold",
		value_name = "MS",
		default_value_t = 80,
		action = ArgAction::Set,
		value_parser = clap::value_parser!(u64).range(1..=60_000)
	)]
	pub ms: u64,
}

/// Buttons that are held together.
#[derive(Debug, Clone)]
pub struct Chord(pub Vec<Button>);

fn chord(text: &str) -> Result<Chord, vita_link::Error> {
	let buttons = text.split('+').map(|b| b.to_ascii_lowercase().parse());
	buttons.collect::<Result<_, _>>().map(Chord)
}

fn title(text: &str) -> Result<TitleId, vita_link::Error> {
	text.to_ascii_uppercase().parse()
}

/// The modes of `vita usb`.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Usb {
	/// Tell the state
	Status,
	/// Become a serial port now
	On,
	/// Give the cable back to Content Manager
	Off,
	/// Become a serial port at each start of the console
	Auto,
	/// Undo auto
	Manual,
}

impl From<Usb> for UsbMode {
	fn from(mode: Usb) -> Self {
		match mode {
			Usb::Status => Self::Status,
			Usb::On => Self::On,
			Usb::Off => Self::Off,
			Usb::Auto => Self::Auto,
			Usb::Manual => Self::Manual,
		}
	}
}
