# Installing

## Requirements

- On the console: [VitaCompanion](https://github.com/devnoname120/vitacompanion) 1.13 or newer.
- On Linux: `fuse3` (for `fusermount3`) for the drive, and the udev rule that `./install` offers.
- To build: Rust 1.88 or newer and a C compiler (`cc`), which Rust uses as its linker.

## Linux

From a checkout:

```sh
./install
```

It builds `vita` and `vitad`, installs them into `~/.local/bin` (set `PREFIX` for another place), and starts `vitad` at
each login: an XDG autostart entry, plus a systemd user unit when systemd is the init. It asks before it installs the
udev rule with `sudo`. It never overwrites a file that it did not install.

| Option          | Effect                                            |
|-----------------|---------------------------------------------------|
| `--bin-dir DIR` | install the programs in `DIR`, and build nothing  |
| `--no-udev`     | leave the udev rule out                           |
| `--uninstall`   | stop `vitad` and remove what the script installed |

With a per-user runit folder, such as Void's `runsvdir` over `~/service`, copy the service:
`cp -R packaging/runit/vitad ~/service/`.

sway and other window managers that ignore XDG autostart need a line in their own configuration. For sway:
`exec ~/.local/bin/vitad`.

## macOS and Windows

```sh
cargo install --path crates/vita-driver-cli
```

On macOS, `cargo install --path crates/vitad` adds the daemon. The drive is only for Linux, and Windows has no daemon:
there `vita` opens the console itself.

Both systems were tried only with the simulated console, not with a real one: macOS 15 on an Intel processor, and
Windows 11 with the GNU toolchain of Rust.

## The console

VitaCompanion loads into the console's home screen and needs about 1.4 MiB of its 50 MiB. With many other plugins under
`*main` in `ur0:tai/config.txt`, that memory can run out: file transfers fail, and parts of the home screen may be
missing. Then take plugins that are not needed out of `*main`, and restart. If the console does not start correctly,
hold L while it starts: that skips the plugins in this file.

While VitaCompanion runs, the console does not go to sleep on its own. The power button still works.

VitaCompanion's USB mode is off at first. Turn it on once, in one of these ways:

- Over Wi-Fi: `vita find` shows the address, then `vita --target ADDRESS usb auto`.
- In VitaShell: create the empty file `ur0:tai/vitacompanion_usb.txt`.

Then restart the console. The mode starts 15 s after each start of the console. While it is on, Content Manager and
VitaShell cannot use the cable. `vita usb manual` undoes it.

If the console runs vitastream with `serial=off`, do not turn the USB mode on: VitaCompanion would take the cable from
it, and the picture ends.

`vita doctor` checks each step, and tells the next one.

## Access to the USB port

[`packaging/udev/70-ps-vita.rules`](../packaging/udev/70-ps-vita.rules) lets the user at this computer open the
console's serial port, and no one else. It also keeps ModemManager away from the port. systemd-logind or elogind applies
it. Without either of them, add the user to the group of the port, often `dialout` or `uucp`, and log in again.

To install the rule by hand:

```sh
sudo install -Dm644 packaging/udev/70-ps-vita.rules /etc/udev/rules.d/70-ps-vita.rules
sudo udevadm control --reload
sudo udevadm trigger --subsystem-match=tty --sysname-match='ttyACM*'
```

## Removal

```sh
./install --uninstall
```

It stops the `vitad` that it installed and removes the files in its list,
`~/.local/share/vita-driver/install-manifest`. It asks before it removes the udev rule, and keeps a file that changed
since.
