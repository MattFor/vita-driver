//! VitaCompanion's commands as data, so that no text of a caller ever reaches the console's parser.

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use crate::error::{Error, Result};
use crate::path::VitaPath;

/// An application's ID: nine upper-case letters and digits.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(try_from = "String", into = "String"))]
pub struct TitleId(String);

impl TitleId {
	/// The ID as text.
	pub fn as_str(&self) -> &str {
		&self.0
	}
}

impl TryFrom<String> for TitleId {
	type Error = Error;

	fn try_from(text: String) -> Result<Self> {
		text.parse()
	}
}

impl From<TitleId> for String {
	fn from(id: TitleId) -> Self {
		id.0
	}
}

impl fmt::Display for TitleId {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&self.0)
	}
}

impl FromStr for TitleId {
	type Err = Error;

	fn from_str(s: &str) -> Result<Self> {
		if s.len() == 9 && s.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()) {
			Ok(Self(s.to_owned()))
		} else {
			Err(Error::InvalidPath(format!(
				"{s:?} is not a title ID: nine upper-case letters and digits, like ABCD00001"
			)))
		}
	}
}

macro_rules! buttons {
	($($(#[$doc:meta])* $name:ident = $text:literal,)*) => {
		/// A button. The console's own shoulder buttons are [`Button::L1`] and [`Button::R1`].
		#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
		#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
		pub enum Button { $($(#[$doc])* $name,)* }

		impl Button {
			/// Every button.
			pub const ALL: &[Button] = &[$(Button::$name,)*];

			/// Its name in VitaCompanion.
			pub fn name(self) -> &'static str {
				match self { $(Button::$name => $text,)* }
			}
		}
	};
}

buttons! {
	/// Select.
	Select = "select",
	/// Start.
	Start = "start",
	/// D-pad up.
	Up = "up",
	/// D-pad right.
	Right = "right",
	/// D-pad down.
	Down = "down",
	/// D-pad left.
	Left = "left",
	/// The left shoulder button of the console.
	L1 = "l1",
	/// The right shoulder button of the console.
	R1 = "r1",
	/// Only a pad has it.
	L2 = "l2",
	/// Only a pad has it.
	R2 = "r2",
	/// Only a pad has it.
	L3 = "l3",
	/// Only a pad has it.
	R3 = "r3",
	/// Triangle.
	Triangle = "triangle",
	/// Circle.
	Circle = "circle",
	/// Cross.
	Cross = "cross",
	/// Square.
	Square = "square",
	/// PS (home).
	Ps = "ps",
}

impl FromStr for Button {
	type Err = Error;

	fn from_str(s: &str) -> Result<Self> {
		Self::ALL.iter().copied().find(|b| b.name() == s).ok_or_else(|| {
			let all: Vec<_> = Self::ALL.iter().map(|b| b.name()).collect();
			Error::Unsupported(format!("button {s:?}; the buttons are {}", all.join(", ")))
		})
	}
}

/// Left or right.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Side {
	/// Left.
	Left,
	/// Right.
	Right,
}

/// The front or the rear touch panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Panel {
	/// The screen.
	Front,
	/// The back.
	Rear,
}

/// One input the console can hold down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Input {
	/// A button.
	Button(Button),
	/// A stick at x and y; 128 is the centre, 0 is left and up.
	Stick(Side, u8, u8),
	/// A finger (slot 0 to 3) at x 0 to 1919 and y 0 to 1087: twice the screen's pixels.
	Touch(Panel, u8, u16, u16),
}

/// What `usb` does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum UsbMode {
	/// Become a serial port now.
	On,
	/// Give USB back to Content Manager.
	Off,
	/// Become a serial port 15 s after each start.
	Auto,
	/// Undo [`UsbMode::Auto`].
	Manual,
	/// Load vitastream and share its port.
	Video,
	/// Only tell the state.
	Status,
}

/// One command.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Command {
	/// List the commands.
	Help,
	/// Tell VitaCompanion's version.
	Version,
	/// Start an application. The console answers `Launched.` for an unknown ID too, and then shows a dialog: check
	/// that `ux0:app/ID` exists first.
	Launch(TitleId),
	/// End one application; unsaved data is lost.
	Quit(TitleId),
	/// End every application; unsaved data is lost.
	QuitAll,
	/// Restart the console.
	Reboot,
	/// The power button's job: `false` locks the console and stops the application.
	Screen(bool),
	/// The panel's light only; the application runs on.
	Panel(bool),
	/// Whether the console stays awake; `None` asks.
	NoSleep(Option<bool>),
	/// Save a screenshot into the console's gallery. No picture comes back.
	Screenshot,
	/// Install the application extracted in a folder; the console takes the folder away.
	Promote(VitaPath),
	/// Remove an application.
	Uninstall(TitleId),
	/// Pause before the next command.
	Wait(Duration),
	/// Hold an input down until it is released.
	Press(Input),
	/// Let an input go.
	Release(Input),
	/// Let every input go.
	ReleaseAll,
	/// Record the user's input.
	RecordStart,
	/// End the recording and return it as commands.
	RecordStop,
	/// Change or tell the USB mode.
	Usb(UsbMode),
}

/// The longest single [`Command::Wait`]: a wait cannot be cancelled and blocks every other user of the console.
pub const MAX_WAIT: Duration = Duration::from_secs(60);

impl Command {
	/// Check what the type cannot: ranges, and paths that VitaCompanion's parser would split.
	pub fn check(&self) -> Result<()> {
		match self {
			Self::Wait(d) if *d > MAX_WAIT => Err(Error::Unsupported("a wait of more than 60 s".into())),
			Self::Promote(p) if p.as_str().contains([' ', ';', '\t']) => Err(Error::InvalidPath(format!(
				"{p}: the console cannot install from a path with a space or a semicolon"
			))),
			Self::Press(Input::Touch(_, slot, x, y)) if *slot > 3 || *x > 1919 || *y > 1087 => Err(Error::Unsupported(
				format!("touch slot {slot} at {x},{y}; slots are 0 to 3, x 0 to 1919, y 0 to 1087"),
			)),
			_ => Ok(()),
		}
	}

	/// How long the console may need for it, on top of [`Command::takes`] and a normal answer time.
	pub fn patience(&self) -> Duration {
		match self {
			Self::Promote(_) | Self::Uninstall(_) => Duration::from_secs(600),
			Self::Launch(_) => Duration::from_secs(10),
			_ => Duration::ZERO,
		}
	}

	/// How long the console itself takes for it, at least.
	pub fn takes(&self) -> Duration {
		match self {
			Self::Wait(d) => *d,
			_ => Duration::ZERO,
		}
	}
}

impl fmt::Display for Input {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Button(b) => f.write_str(b.name()),
			Self::Stick(side, ..) => f.write_str(match side {
				Side::Left => "left-stick",
				Side::Right => "right-stick",
			}),
			Self::Touch(panel, slot, ..) => {
				write!(
					f,
					"{} {slot}",
					if *panel == Panel::Front {
						"front-touch"
					} else {
						"rear-touch"
					}
				)
			}
		}
	}
}

impl fmt::Display for Command {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		let on = |b: &bool| if *b { "on" } else { "off" };
		match self {
			Self::Help => f.write_str("help"),
			Self::Version => f.write_str("version"),
			Self::Launch(id) => write!(f, "launch {id}"),
			Self::Quit(id) => write!(f, "quit {id}"),
			Self::QuitAll => f.write_str("quit all"),
			Self::Reboot => f.write_str("reboot"),
			Self::Screen(b) => write!(f, "screen {}", on(b)),
			Self::Panel(b) => write!(f, "panel {}", on(b)),
			Self::NoSleep(Some(b)) => write!(f, "nosleep {}", on(b)),
			Self::NoSleep(None) => f.write_str("nosleep status"),
			Self::Screenshot => f.write_str("screenshot"),
			Self::Promote(p) => write!(f, "promote {p}"),
			Self::Uninstall(id) => write!(f, "uninstall {id}"),
			Self::Wait(d) => write!(f, "wait {}ms", d.as_millis()),
			Self::Press(i @ Input::Stick(_, x, y)) => write!(f, "press {i} {x} {y}"),
			Self::Press(i @ Input::Touch(_, _, x, y)) => write!(f, "press {i} {x} {y}"),
			Self::Press(i) => write!(f, "press {i}"),
			Self::Release(i) => write!(f, "release {i}"),
			Self::ReleaseAll => f.write_str("release all"),
			Self::RecordStart => f.write_str("record start"),
			Self::RecordStop => f.write_str("record stop"),
			Self::Usb(m) => write!(
				f,
				"usb {}",
				match m {
					UsbMode::On => "on",
					UsbMode::Off => "off",
					UsbMode::Auto => "auto",
					UsbMode::Manual => "manual",
					UsbMode::Video => "video",
					UsbMode::Status => "status",
				}
			),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn writes_the_console_grammar() {
		let id: TitleId = "ABCD00001".parse().unwrap();
		let cases = [
			(Command::Launch(id), "launch ABCD00001"),
			(Command::Press(Input::Button(Button::Cross)), "press cross"),
			(
				Command::Press(Input::Stick(Side::Left, 0, 128)),
				"press left-stick 0 128",
			),
			(Command::Release(Input::Stick(Side::Left, 0, 128)), "release left-stick"),
			(
				Command::Press(Input::Touch(Panel::Front, 0, 960, 544)),
				"press front-touch 0 960 544",
			),
			(
				Command::Release(Input::Touch(Panel::Rear, 1, 0, 0)),
				"release rear-touch 1",
			),
			(Command::Wait(Duration::from_millis(80)), "wait 80ms"),
			(Command::NoSleep(None), "nosleep status"),
		];
		for (command, text) in cases {
			assert_eq!(command.to_string(), text);
		}
	}

	#[test]
	fn refuses_injection_and_ranges() {
		for id in ["abcd00001", "ABCD0001", "AB;reboot", "ABCD 0001"] {
			assert!(id.parse::<TitleId>().is_err(), "{id}");
		}
		assert!(Command::Promote("ux0:data/a;reboot".parse().unwrap()).check().is_err());
		assert!(Command::Press(Input::Touch(Panel::Front, 0, 1920, 0)).check().is_err());
		assert!(Command::Wait(Duration::from_secs(61)).check().is_err());
		assert!("l".parse::<Button>().is_err());
	}
}
