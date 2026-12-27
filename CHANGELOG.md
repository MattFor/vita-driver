# Changelog

## [1.1.0] - 09:00 CET 27-12-2026

### Added

- For programs that use the libraries: `Usb::open_with` in `vita-link` and `connect_with` in `vitad`. They take a check
  that ends the wait for a console on USB that does not answer.

### Fixed

- `vita` and `vitad` on Linux: with a console on USB that does not answer, the end of the program took up to 30 s more.
  Now it takes less than a second.
- The wait for such a console is over after 25 s. Before, it could take 45 s.

## [1.0.1] - 00:14 CET 27-12-2026

### Fixed

- A leftover `NAME.vita-old` of a cut replace is kept as `NAME.vita-old-1`. Before, the next replace deleted it.
- `vita find` searches for 8 s in place of 3 s, because it often missed a console on Wi-Fi.
- When the connection breaks while a name changes only its capitals, the error now says under which name the file or
  folder is.

## [1.0.0] - 20:57 CET 26-12-2026

Tested on Linux. With one real console over Wi-Fi: files, input, screenshots and the drive. With a simulated one:
packages, the start of applications and USB. On macOS 15 and Windows 11, everything ran only with a simulated one.

### Added

- `vita`, a command for files, applications, input and screenshots on a PlayStation Vita that runs VitaCompanion 1.13
  or newer, over USB or Wi-Fi. For Linux, macOS and Windows.
- `vitad`, a daemon that holds the connection to the console and shares it with other programs. For Linux and macOS.
- On Linux, the console as a mounted drive. Changes that the console did not take are kept on the computer, and
  `vita status` lists them.
- Uploads that replace a file only after the new contents were read back from the console.
- Refusal of every change to the firmware partitions. Changes to other system files need `--system`.
- `vita install`, which shows what a VPK package can do before it asks, and refuses one that can brick the console
  without `--allow-dangerous`.
- `vita crash`, `vita check-config` and `vita error`, which explain crash dumps, taiHEN's `config.txt` and error codes.
- `vita doctor`, which checks the connection step by step and tells what to do next.
- The libraries `vita-link` (connection, files, commands), `vita-formats` (file formats) and `vita-fs` (the drive).
- An install script, a udev rule, and package recipes for Debian, Fedora, openSUSE, Arch, Void, Alpine and Nix.

[1.1.0]: https://github.com/MattFor/vita-driver/releases/tag/v1.1.0
[1.0.1]: https://github.com/MattFor/vita-driver/releases/tag/v1.0.1
[1.0.0]: https://github.com/MattFor/vita-driver/releases/tag/v1.0.0
