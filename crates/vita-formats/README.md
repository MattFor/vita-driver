# vita-formats

PlayStation Vita file formats: read them, check them, explain them.

| Module  | Contents                                                                 |
|---------|--------------------------------------------------------------------------|
| `sfo`   | `PARAM.SFO`, the description of an application                           |
| `vpk`   | homebrew packages, and what is wrong or dangerous about one              |
| `dump`  | crash dumps (`psp2core-*.psp2dmp`), with functions and lines from an ELF |
| `tai`   | `config.txt` of taiHEN                                                   |
| `error` | the meaning of a `0x80xxxxxx` code                                       |

A damaged or hostile file is an `Error`, never a panic. The feature `install` adds what needs a console.

Part of [vita-driver](https://github.com/MattFor/vita-driver). Not affiliated with or endorsed by Sony.
