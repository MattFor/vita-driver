# vita-link

Files, commands and input on a modded PlayStation Vita that runs
[VitaCompanion](https://github.com/devnoname120/vitacompanion), over its USB serial port or Wi-Fi.

`Vita` is the trait that a program uses. `Device` implements it on any `Transport` and keeps the safety rules in one
place: which partitions exist, which paths are system files, and how a file is replaced without losing the old copy.

To share the console with other programs, use [vitad](https://crates.io/crates/vitad). The feature `sim` adds a
simulated console for tests.

Part of [vita-driver](https://github.com/MattFor/vita-driver). Not affiliated with or endorsed by Sony.
