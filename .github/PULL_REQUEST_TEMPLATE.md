## What and why

<!-- What the change does and the problem it solves. Link the issue if there is one. -->

## Checklist

- [ ] `cargo fmt --all --check` and the clippy runs in CONTRIBUTING.md pass
- [ ] `cargo test --workspace --all-features` passes, with tests for new behaviour
- [ ] Protocol changes are mirrored in the simulated console and in `docs/protocol.md` or `docs/network.md`
- [ ] The hardware test, if run, only touched `ux0:data/vita-driver-test` (say which console and firmware)
- [ ] User-visible changes noted under `## [Unreleased]` in `CHANGELOG.md`
