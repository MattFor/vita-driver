# Using `vita`

`vita --help` lists every command, and `vita help COMMAND` its options.

A path with a partition is on the console: `ux0:data/save.bin`. Every other path is on the computer. A local file with
such a name is `./ux0:x`.

| Option             | Effect                                                                               |
|--------------------|--------------------------------------------------------------------------------------|
| `--target CONSOLE` | a serial device or a network address; needed for Wi-Fi, or when there are several    |
| `--json`           | print results as JSON, and errors as JSON on standard error; see [Scripts](#scripts) |
| `-y`, `--yes`      | answer every question with yes                                                       |

## Connection

| Command       | Effect                                                                  |
|---------------|-------------------------------------------------------------------------|
| `vita status` | the console, its partitions, the drive, the daemon, and what runs       |
| `vita doctor` | checks each step from the cable to the plugins, and tells what to do    |
| `vita find`   | looks for consoles in the computer's own private networks               |
| `vita usb`    | tells VitaCompanion's USB mode; `on`, `off`, `auto` and `manual` set it |

`vita doctor` changes nothing. It ends with status 1 when it finds a problem.

A file that was saved on the drive and did not reach the console stays on the computer. `vita status` lists it as
`Not uploaded`, with the place of the copy. Upload it with `vita put`, or delete the copy.

The drive behaves as a normal disk: when Ctrl+C ends a `cp` onto it, the part copied so far replaces the old file.
`vita put` keeps the old file.

`vita` uses the daemon when it runs, and opens the console itself when it does not. To let the daemon stay connected to a
console on Wi-Fi, write its address on a line of `~/.config/vitad/consoles`.

VitaCompanion has no password and no encryption. Use Wi-Fi only in a trusted network.

## Files

```sh
vita ls -l ux0:data
vita get ux0:data/save.bin              # into the current folder
vita get ux0:data/game backup/
vita put level.bin music ux0:data/game  # files and whole folders
vita mv ux0:data/a ux0:data/b
vita rm -r ux0:data/old                 # tells the number of entries, and asks
```

- `get`, `put` and `mv` keep existing files. `--force` replaces them.
- With `get` and `put`, a folder merges into an existing one of the same name.
- `put` uploads each file beside the old one and reads it back before it takes its place. A cut cable never costs the old
  file.
- `mv` works within a partition. To another one: `get`, `put`, then `rm`.
- `get` leaves out account and licence files. `--private` includes them. Do not give those copies to anyone.
- Windows keeps some names for devices. There `get` saves `con.txt` as `_con.txt`, and `nul` as `_nul`.
- Ctrl+C ends a transfer and removes the unfinished file. A second Ctrl+C ends the program at once.

### System files

Folders such as `ur0:tai`, `ux0:user` and `ux0:license` keep the console working, so a change needs `--system` and an
answer:

```sh
vita get ur0:tai/config.txt
vita put --system config.txt ur0:tai/config.txt
```

- `put` and `mv --force` leave the old file on the console as `config.txt.vita-old`. To undo:
  `vita mv --system --force ur0:tai/config.txt.vita-old ur0:tai/config.txt`.
- If the console does not start afterwards, hold L while it starts. No plugin is loaded then, and VitaShell can rename the
  old file.
- `put` and `mv` first check a new `config.txt` for taiHEN, and refuse one with errors. `--force` uses it anyway.
- `vita check-config FILE` checks a file on the computer. Without a file it checks the one that the console reads.
- Nothing changes the firmware partitions or the files of the boot loader.

## Applications

| Command                   | Effect                                                             |
|---------------------------|--------------------------------------------------------------------|
| `vita install FILE.vpk`   | shows what the package can do, asks, and installs it               |
| `vita apps`               | lists the title ID, version and name of each application on `ux0:` |
| `vita launch ID`          | starts one                                                         |
| `vita quit ID`            | ends one; `--all` ends every one                                   |
| `vita uninstall ID`       | asks, and removes one; VitaShell only with `--system`              |
| `vita crash [--elf FILE]` | explains the newest crash dump on the console, or a given one      |
| `vita error 0x80010002`   | explains an error code                                             |

`install` refuses a package that can brick the console. `--allow-dangerous` installs it. Use that only for a package
from a trusted author.

`crash` names functions and lines when `--elf` gives the ELF file of the same build. That is the unstripped file from the
linker, not `eboot.bin`. Lines need a build with `-g`.

## Input and screen

```sh
vita press down down cross        # one after the other
vita press l1+start --hold 500    # together, for half a second
vita touch 480 272                # pixels of the 960 x 544 screen
vita screenshot now.png
vita reboot
```

## Scripts

Without a terminal, a command with a question fails with status 2 unless `--yes` is given. `--json` gives results for
`status`, `doctor`, `find`, `ls`, `get`, `put`, `install`, `apps`, `screenshot`, `usb`, `crash`, `check-config` and
`error`. The other commands print no result: their exit status tells how it went. A wrong option is always plain text.

An error is one object: `{"error": {"kind": "not_found", "code": 6, "message": "...", "hint": null}}`.

| Status | Meaning                                                      |
|--------|--------------------------------------------------------------|
| 0      | success                                                      |
| 1      | failure; for `doctor` and `check-config`: something is wrong |
| 2      | wrong usage                                                  |
| 3      | no console found, or several without `--target`              |
| 4      | no permission to open the USB port                           |
| 5      | another program uses the console                             |
| 6      | no such file, folder or application                          |
| 7      | it exists already                                            |
| 8      | the console's storage is full                                |
| 9      | the connection was lost, or the console did not answer       |
| 10     | the answer to a question was no, or Ctrl+C                   |

`vita completions SHELL` prints a script for bash, zsh, fish, elvish or PowerShell. `vita man DIR` writes the man pages.
