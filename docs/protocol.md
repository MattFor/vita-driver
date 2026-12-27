# USB protocol

What VitaCompanion 1.13 really does on its USB serial port, from its source (`src/usb.c`, `kernel/usb.c`), with the rules
that `vita-link` follows. The simulated console (`vita_link::sim::usb`) does the same. Upstream's own description is
`docs/usb.md` in [VitaCompanion](https://github.com/devnoname120/vitacompanion).

## The port

| USB ID      | Console                                                  | Serial port |
|-------------|----------------------------------------------------------|-------------|
| `054c:1338` | VitaCompanion after `usb on`                             | interface 0 |
| `054c:1337` | vitastream 2.4 or newer, whose port VitaCompanion shares | interface 4 |
| `054c:1337` | vitastream, older or with `serial=off`                   | none        |
| `054c:04e4` | the stock mode for Content Manager, also after `usb off` | none        |

- It is a CDC ACM device. Linux, macOS and Windows 10 or newer have the driver. Speed, parity, DTR and RTS mean nothing.
- The port must be in raw mode before the first read. An echo reaches the console as a wrong acknowledgement.
- Only one program can use it. `vita-link` takes `TIOCEXCL` and a `flock`; Windows allows one handle anyway.
- Every console has the same USB serial number, so two consoles cannot be told apart by it.

## Request

All numbers are little-endian. The host sends one block of 512 bytes in one write:

| Offset | Size | Content                                                                        |
|--------|------|--------------------------------------------------------------------------------|
| 0      | 4    | `VCU1`                                                                         |
| 4      | 4    | sequence number; the reply repeats it                                          |
| 8      | 4    | operation                                                                      |
| 12     | 4    | 0                                                                              |
| 16     | 8    | size: the longest part to get (0 is all), or the exact size of a put           |
| 24     | 8    | offset, for a get                                                              |
| 32     | 480  | path or command, UTF-8, at most 479 bytes and a NUL; rename: `old NUL new NUL` |

The console ignores a transfer that is not exactly 512 bytes or does not start with `VCU1`, and says nothing.

## Reply

| Offset | Size | Content                            |
|--------|------|------------------------------------|
| 0      | 4    | `VCR1`                             |
| 4      | 4    | sequence number of the request     |
| 8      | 4    | result, signed; negative: an error |
| 12     | 4    | 0                                  |
| 16     | 8    | size of the data that follows      |
| 24     | 8    | 0                                  |

| Operation | Name    | Answer                                                                                  |
|-----------|---------|-----------------------------------------------------------------------------------------|
| 0         | ping    | the reply only                                                                          |
| 1         | command | text; a failed command still has result 0, and its text starts with `Error:`            |
| 2         | get     | the contents from `offset`; the size is what is left of the file, at most `size`        |
| 3         | put     | a first reply, then a last one, see below                                               |
| 4         | list    | lines of `d` or `f`, tab, size, tab, name; no times; the size of a folder means nothing |
| 5         | stat    | result 0: a file, and the reply's size is its size; result 1: a folder                  |
| 6         | mkdir   | the reply only; the parent must exist                                                   |
| 7         | delete  | the reply only; a file or an empty folder                                               |
| 8         | rename  | the reply only; within one partition                                                    |

Errors are the console's own: `0x80010000` + errno (`0x80010002` no such file, `0x80010011` exists, `0x8001001C` no
space), `0x80AA0001` not connected, `0x80AA0002` timeout, and -1 for the rest.

## Data from the console

1. After the reply come `size` bytes, in pieces of 5120 bytes; the last can be shorter.
2. The host answers each piece, the last one too, with a block of 512 bytes: `VCA1` and zeros. At most two pieces are on
   their way without an answer, because the serial driver of Windows drops what does not fit in its buffer.
3. When `size` is a multiple of 512 and not 0, one more byte follows. It is not part of the data.

Any other block instead of an acknowledgement, or 5 s without one, ends the stream. The host is not told: the data
just stops. That is also how a download is cancelled: `vita-link` sends one block of zeros. An idle console ignores it.

## Upload

1. The host sends the request and then nothing until the first reply. The console opens `PATH.part`.
2. The host sends the contents, with zeros up to a multiple of 512. There are no acknowledgements.
3. The console receives chunks of 64 KiB and writes each one. It then removes `PATH`, renames `PATH.part` to `PATH` and
   sends the last reply. An empty file gets both replies at once.

- 5 s without a whole chunk end the upload: the console deletes the part and replies `0x80AA0002`. Silence is the only
  way to cancel one.
- An error in the middle also comes as the last reply, while the host is still sending. `vita-link` looks for that reply
  between chunks and stops.

## Taking over a console

An earlier program may have died in any operation. `vita-link` does this when it opens the port, and after an error:

1. Only when an upload was cut: send nothing for 6 s. A request would become part of the file, and could complete it.
   While an upload runs, the file `vita-put-*` in the runtime folder tells the next program.
2. Read and drop everything until nothing comes for 200 ms.
3. Send a ping and wait 1.5 s for its reply. Without one, throw away what the port has not sent and start again at
   step 2, for up to 25 s: the console itself can wait 5 s for an acknowledgement and 15 s to send. Without a reply
   after that, the console counts as disconnected.

The first sequence number is random, so an old reply never fits a new request.

## Known defects of VitaCompanion 1.13

- **Lost requests** ([issue 34](https://github.com/devnoname120/vitacompanion/issues/34)). The console waits for a request
  1 s at a time and can lose one that arrives between two waits. `vita-link` asks again for ping, stat, list and get.
  A change that got no reply fails with a timeout, and may have happened.
- **A put is not atomic.** The old file is removed before the new one gets its name, and there is no checksum.
  `vita_link::Device::write` uploads to another name, reads it back and swaps the names.
- **Silent zeros.** When a file cannot be read to its announced size, the console sends zeros for the rest.
- **A deaf link.** During `wait` and other long commands nothing else is answered.
- **Missing operations.** There are no times, no free space, no list of partitions and no way to append or resume.
- `usb off`, `usb video` and `reboot` end the link, often before their reply. `vita-link` takes a missing one as success.
