# Network

`vita_link::net` reaches VitaCompanion 1.13 over Wi-Fi. The console runs two servers: commands on TCP port 1338, and FTP
on TCP port 1337. The simulated console in `vita_link::sim::net` behaves as this page says.

> VitaCompanion has no login and no encryption. Any machine in the network can read, change and delete every file of the
> console, and other traffic can be read on the way. Use it only on a trusted network. USB is the safer way.

## Commands

- One connection carries one line, one reply and the end. The reply has no status: an error starts with `Error: `.
- Only a clean end makes a reply whole. A reset is an error.
- The console serves one connection at a time. During a long command it accepts others but does not answer. `Net::connect`
  reports that as `Busy`.
- A line holds at most 2304 commands (32 before 1.13). `max_command` stays below that, so `Device` splits longer chains.

## Files

- One FTP session, opened by the first file operation and closed with `QUIT`. The console has places for 8 clients, and a
  client that vanished can keep its place until Wi-Fi restarts.
- `TYPE I` comes first, because the console starts in ASCII mode and would change line ends.
- Paths are absolute, `/ux0:/data/file`. `CWD` is not used.
- For a transfer: `PASV`, open the data connection, then send the verb. The console accepts the data connection before it
  answers. The address in the `PASV` reply is ignored.
- `MLSD` lists a folder and `MLST` describes one path. `LIST` is not used: its sizes are wrong from 4 GiB.
- A range is `REST` and `RETR`. The console sends up to the end of the file, so the client closes early and accepts `426`.
- The console takes the end of the data connection for the end of the file, and answers `226` for a cut upload too. Every
  upload is therefore compared with `SIZE`. After a failure or a cancel the partial file is deleted. After a lost
  connection it stays as `NAME.vita-new` until the next write of that file.
- `450` means that the file or all 4 transfer slots are in use. The transfer is tried 3 more times within a second, then
  it is `Busy`.
- `426` after an upload means that the console could not write, or got no data for 15 s. The first is reported as a full
  card, because the console gives no reason. The second is a time-out.
- `550` has the same text for every reason. The client looks at the path, and its folder, to name the right one.
- A session that was quiet for 5 s is tried with `NOOP` first, and a lost one is opened again. A loss that the system
  did not report yet costs one operation, which ends with `Disconnected`. The next one works.

## Limits

- `REST` ends at 2 GiB. Reading a range that starts further in a file needs USB. Whole files of any size are fine.
- Every wait for the console ends after `Settings::timeout` (20 s) without data. The console itself gives up after 15 s.
  The answer to a whole upload gets up to 64 s more, because the system may still hold data that it did not send.
- Modification times are read as UTC. Whether the console sends UTC or its local time is not proven yet.
- VitaCompanion before 1.09 and VitaShell's own FTP server greet with `FTPVita`. Both are refused with advice: VitaShell
  has no `MLSD`, and the older VitaCompanion can hang.

## Search

VitaCompanion does not announce itself. `net::find(timeout)` asks each address of the machine's own private IPv4 networks
for `version` on port 1338, with at most 256 connections at once. A console that saves power needs up to a second for the
first answer.

- It runs only when a program calls it.
- It tries the 254 addresses around each own address, and never a public address. A VPN's own address counts too.
- The own addresses come from the routing table: a UDP socket is connected to the usual router addresses, which sends
  nothing. A second network with an unusual address can be missed. Enter the address by hand there.
- A console that runs a long command does not answer, so it is not found.
