# Vita Driver

[![CI](https://github.com/MattFor/vita-driver/actions/workflows/ci.yml/badge.svg)](https://github.com/MattFor/vita-driver/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/vita-driver-cli.svg)](https://crates.io/crates/vita-driver-cli)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![|](https://img.shields.io/badge/-6e7681?style=flat)
[![Discord](https://img.shields.io/badge/Discord-5865F2?logo=discord&logoColor=white)](https://discord.gg/T2yNra8A9x)
[![Ko-fi](https://img.shields.io/badge/Ko--fi-FF5E5B?logo=kofi&logoColor=white)](https://ko-fi.com/mattfor)

Drive, command line and daemon for a modded PlayStation Vita, over USB or Wi-Fi.

![The command vita solves the first level of Baba Is You on a real PS Vita: each command in the terminal presses a button of the console](docs/images/level.webp)

Commands with examples: [vita.mattfor.com](https://vita.mattfor.com/command-line/)

**Tried on one real console, from Linux over Wi-Fi: files, input, screenshots, the drive and the start of applications.**
Packages and USB ran only with a simulated console. Keep a copy of every important file.

## Features

- On Linux the console shows up as a drive in the file manager, with its partitions as folders.
- `vita` copies files both ways, installs VPK packages, starts applications, presses buttons and takes screenshots.
  `--json` and fixed exit codes suit scripts.
- A new file is read back before it replaces the old one, so a cut cable does not cost the old file.
- The firmware partitions are out of reach. Other system files change only with `--system` and a yes.
- `vita crash` explains a crash dump, `vita check-config` finds mistakes in taiHEN's `config.txt`.
- The daemon `vitad` holds the connection, so the drive, `vita` and other programs can use the console by turns.

PlayStation and PS Vita are trademarks of [Sony Interactive Entertainment](https://sonyinteractive.com/en/) Inc. This project is not affiliated with or
endorsed by Sony.

## Requirements

- On the console: taiHEN and the plugin [VitaCompanion](https://github.com/devnoname120/vitacompanion) 1.13 or newer.
  Its USB mode is off by default. [Turn it on once](docs/install.md#the-console), or use Wi-Fi.
- On the computer: Linux, with `fuse3` for the drive. On macOS and Windows, `vita` ran only with a simulated console.
- Rust 1.88 or newer and a C compiler (`cc`) to build.

## Install

```sh
git clone https://github.com/MattFor/vita-driver
cd vita-driver
./install
```

It builds `vita` and `vitad`, installs them into `~/.local/bin` and starts `vitad` at login. It asks before it adds the
udev rule that opens the console's USB port to the user at the computer. Options, macOS and Windows:
[docs/install.md](docs/install.md). [packaging](packaging) has recipes for Arch, Void, Alpine and Nix.

## Usage

```sh
vita doctor                             # checks each step from the cable to the plugins
vita status                             # the console, its partitions, the drive, what runs
vita get ux0:data/save.bin              # into the current folder
vita put level.bin ux0:data/
vita install game.vpk                   # shows what the package can do, then asks
vita launch ABCD00001
vita screenshot now.png
```

VitaCompanion has no password and no encryption: use Wi-Fi only in a trusted network.

Every command: [docs/usage.md](docs/usage.md). How it works: [design](docs/design.md),
[USB protocol](docs/protocol.md), [network](docs/network.md).

## Building

```sh
cargo build --release --locked
cargo test --workspace --all-features
```

The tests need no console. [CONTRIBUTING.md](CONTRIBUTING.md) has the lint commands and the hardware test.

## Removal

`./install --uninstall` stops `vitad` and removes what the installer put in place. It asks before it removes the udev
rule.

## Contributing

Reports from real consoles help most at the moment; see [CONTRIBUTING.md](CONTRIBUTING.md).

## License

MIT, see [LICENSE](LICENSE). By [MattFor](https://github.com/MattFor).

[VitaCompanion](https://github.com/devnoname120/vitacompanion) (MIT) does the work on the console and is not part of this repo. The names of the error codes come from
[vita-headers](https://github.com/vitasdk/vita-headers) (MIT). The checks of packages follow the file layouts of
[vita-toolchain](https://github.com/vitasdk/vita-toolchain) (MIT), and those of `config.txt` follow
[taihen-parser](https://github.com/DaveeFTW/taihen-parser) (MIT).
