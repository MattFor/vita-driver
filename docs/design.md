# Design

One library talks to VitaCompanion on the console. A daemon owns the connection and shares it. The mounted drive, the
command line, `vita-mcp` and `vita-desktop` use the same `Vita` trait, so none of them knows how the console is reached.

## Crates

| Crate             | Holds                                                                                                                                                   | Systems               |
|-------------------|---------------------------------------------------------------------------------------------------------------------------------------------------------|-----------------------|
| `vita-link`       | `Vita` trait, `Device` (safety rules), `Transport` with a USB and a network implementation, typed commands, paths; feature `sim`: the simulated console | Linux, macOS, Windows |
| `vita-formats`    | PARAM.SFO, VPK, crash dumps, `config.txt` checks, error codes; feature `install`: a package onto a `Vita`                                               | all                   |
| `vita-fs`         | FUSE drive over a `Vita`                                                                                                                                | Linux                 |
| `vitad`           | the daemon; without default features only its client                                                                                                    | Linux, macOS          |
| `vita-driver-cli` | the `vita` command                                                                                                                                      | Linux, macOS, Windows |

On Windows there is no daemon: a program opens the console itself. `vitad::connect()` hides the difference: the daemon
when it listens, else the console directly.

## Rules

- `vita_link::Device` is the only place that decides what may be changed. No other crate repeats or weakens a rule.
- The firmware partitions are not reachable. System files need `Access::System`, which only the `vita` command can ask
  for, with `--system`. The drive, `vita-mcp` and `vita-desktop` never do. To uninstall VitaShell needs it too.
- VitaCompanion replaces nothing atomically. `Device::write` uploads to `NAME.vita-new`, reads it back, moves the old file
  to `NAME.vita-old`, then moves the new one into place. `Device::replace` moves an existing file into place by the same
  steps. No other code writes to a final name.
- The next `Device::write` repairs a swap that was cut: it moves `NAME.vita-old` back first. It does not do that for a
  system file, because `NAME.vita-old` stays there as a backup. The error then names the backup. When both files exist, an
  application created its file anew after the cut: the leftover then moves to `NAME.vita-old-1`, so nothing is lost.
- `ops::download_tree` replaces a local file only with `overwrite`, also one that came during the download.
- A package is unpacked to `ux0:data/vita-install/ID` on the console: one folder for each title ID, so leftovers are easy
  to find. Another program can use the same folder. So directly before the installation, the names and sizes in it must
  match the package.
- Text of a caller never reaches the console's command parser: commands are the `Command` enum.
- Replies over USB stay short, as a limit of the driver: `Device::run` refuses `record stop`, and `help` in a chain.
- Every wait has a limit. No data of the console can panic a program: `unwrap` and `expect` are for tests.
- File data is streamed. Nothing holds a whole file in memory.
- Account and licence files (`path::private`) never reach a log or an agent.
- A change of a protocol changes the simulated console and `docs/protocol.md` too.

## Daemon

- `flock` on `$XDG_RUNTIME_DIR/vitad/vitad.lock`; a second daemon exits with status 3. Socket `vitad.sock` beside it, folder
  0700, socket 0600, peers of another user are refused. macOS has no `XDG_RUNTIME_DIR`: `$TMPDIR/vitad` instead.
  `vita_link::usb::runtime_folder` is the only place with this rule; the mark of an upload is there too.
- The folder goes at the end of the login session. A `vitad` whose socket is gone stops, so that it does not keep the
  console from the next one.
- `VITAD_SIM` means `vitad-sim` in place of `vitad`, and no drive without `--mount-dir`. A simulation never meets the
  daemon that has the user's console.
- The first message on a connection is `{"op":"hello","proto":1,"version":"x.y.z"}`. Another `proto` ends with an error that
  says which side to update.
- Frames: `u32` big-endian length, that many bytes of JSON, then file data as frames of at most 1 MiB with a final empty one.
- One operation at a time on a console. Small requests go before file transfers. A waiting client gets `Busy` after 3 s.
- A client has 4 s for each 64 KiB of an upload. VitaCompanion gives up after 5 s.
- A console that does not answer for 25 s counts as lost: the status tells why, requests fail at once, and the daemon tries
  to connect again.
- Inputs are let go when their client ends, before each upload (nothing can let go during one), and at each new connection:
  over Wi-Fi the console keeps them down when the connection ends.
- Control characters of a console's text never reach the log.
- Access is per connection and starts as `Normal`.

## Drive

- One mount for a console, partitions as top folders. A rename between them is `EXDEV`.
- Reads are ranges of 1 MiB with a small cache. Writes go to a file on disk and are uploaded on `flush` and `fsync`, so
  `close` reports a failed upload.
- Files on their way and failed uploads are in `spool` and `unsaved` below `$XDG_STATE_HOME/vita` (default
  `~/.local/state/vita`). Each can hold the only copy, so they are not in a cache folder.
- Listings answer for 3 s, and longer while the console is busy. Before a program opens or changes a file, the drive lists
  its folder again when the listing is old. A wrong size would cut the copy, or put appended text in the middle. When
  the kernel has another size, `open` answers `ESTALE` once: the kernel then asks for the size and opens the file again.
- A new file never replaces one that another program put on the console meanwhile: `close` gives `EEXIST`. A rename onto
  a file that the drive shows does replace it.
- A file that is deleted on the console while a program here writes to it comes back with the next upload.
- Open: a program that keeps its handle for writing sees its own copy, and not what others write to the file. Its next
  upload replaces theirs.
- A program that ends early leaves the part that it wrote, as on any disk.
- `chmod`, `chown` and times are accepted and ignored.
