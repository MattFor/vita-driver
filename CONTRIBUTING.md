# Contributing

Only one real console has run this, over Wi-Fi, so a report from another helps as much as code. The issue forms ask for
what is needed.

## Building

Rust 1.88 or newer and a C compiler. `./install` builds and installs for the current user; for development:

```sh
cargo build
cargo test --workspace --all-features
```

The tests run against a simulated console (`vita_link::sim`), so they need no hardware. The feature `sim` puts it into
`vita` and `vitad` for their end-to-end tests, where `VITAD_SIM=1` uses it in place of USB. Release builds leave it
out. Without the features, the end-to-end tests do not run. The tests of the drive mount for real when `/dev/fuse` and
`fusermount3` (package `fuse3`) are usable, and are skipped otherwise.

A change to a protocol needs the same change in the simulated console and in [docs/protocol.md](docs/protocol.md) or
[docs/network.md](docs/network.md). [docs/design.md](docs/design.md) has the rules that every crate follows.

`crates/vita-formats/data/errors.txt` is generated: run `errors.py`, beside it, on a checkout of
[vita-headers](https://github.com/vitasdk/vita-headers).

## Before a pull request

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo clippy --workspace --all-targets --target x86_64-pc-windows-gnu -- -D warnings
cargo clippy --workspace --all-targets --target aarch64-apple-darwin -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --lib --all-features
scripts="install .github/bump-version packaging/licenses packaging/stage packaging/package"
shellcheck $scripts && shfmt -d -i 4 -ci -bn $scripts
npx prettier@3.9.6 --check .
cargo deny check
```

The runs for Windows and macOS need only the Rust target (`rustup target add`), no linker.

Commit messages: imperative, sentence case, no full stop, under 72 characters (`Retry a listing after a lost request`).
Put formatting-only changes in their own commit and user-visible changes under `## [Unreleased]` in `CHANGELOG.md`.

## Releasing

The library crates follow SemVer from 1.0.0: a change to a public item that breaks a caller needs a major version.

- Mark a new public enum, and a struct that may get fields, `#[non_exhaustive]`.
- Keep internals `pub(crate)`. A module that is public only for this workspace's programs and tests is `#[doc(hidden)]`.
- Before `release`, compare the API with crates.io (`cargo install --locked cargo-semver-checks` once). Pass the
  bump of the planned release: the version in `Cargo.toml` is still the old one.

```sh
cargo semver-checks --workspace --exclude vita-driver-cli --release-type minor
```

`release.yml` runs the same check and stops the release when it fails.

After a release, run `.github/recipe-checksums` and commit the recipes: they name the checksums of its files.

To rehearse a release, run `release.yml` by hand (Actions ▸ Release ▸ Run workflow): it builds everything and publishes
nothing.

## Hardware test

`vita-link` has a test for a real console, ignored by default:

```sh
VITA_HW=1 cargo test -p vita-link --test hardware -- --ignored --nocapture             # on USB
VITA_HW=192.168.1.20 cargo test -p vita-link --test hardware -- --ignored --nocapture  # on Wi-Fi
```

It needs VitaCompanion 1.13 or newer, and for USB its [USB mode on](docs/install.md#the-console).

- Only one program can use the port. Stop `vitad` first.
- It writes only to `ux0:data/vita-driver-test`, which it creates and deletes. Make a copy of the saves first anyway.
- Do not add tests that install packages, change system files or probe limits on a console. Put such cases in the
  simulated one.
