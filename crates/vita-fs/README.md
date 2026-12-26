# vita-fs

A PlayStation Vita as a mounted drive, over any `vita_link::Vita`. Linux only; needs `/dev/fuse` and `fusermount3`.

```rust
let mount = vita_fs::mount(vita, "/run/user/1000/vita/PSVita".as_ref(), vita_fs::MountOptions::default())?;
// ux0/, ur0/, ... are folders of the mount point until `mount` is dropped.
mount.unmount()?;
```

Each partition is a folder. System files are read-only. A file is uploaded when it is closed, and a file that the
console did not take is kept in a recovery folder.

The program [vitad](https://crates.io/crates/vitad) mounts the drive by itself.

Part of [vita-driver](https://github.com/MattFor/vita-driver). Not affiliated with or endorsed by Sony.
