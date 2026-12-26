# vitad

Daemon that owns the connection to a PlayStation Vita, mounts it as a drive, and shares it with every program.

VitaCompanion serves one program at a time over USB. With the daemon, several programs use the console by turns. The
installer and the service files are in the [vita-driver repository](https://github.com/MattFor/vita-driver).

As a library, the crate is the client. It uses the daemon when it runs, and else the console directly:

```rust
let mut vita = vitad::connect(None)?;
let names = vita.list(&"ux0:data".parse()?)?.into_iter().map(|e| e.name);
println!("{}", names.collect::<Vec<_>>().join("\n"));
```

Clients use `default-features = false`. The daemon part is not a stable API.

Part of [vita-driver](https://github.com/MattFor/vita-driver). Not affiliated with or endorsed by Sony.
