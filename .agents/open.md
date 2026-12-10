# Open Work

### Workspace build and CI expansion
Paths: `Cargo.toml`, `xtask/src/ci.rs`, `xtask/src/phase.rs`
As core, execution, daemon, interface, and bridge crates enter the workspace, add each crate to `Cargo.toml`, update the crate table in `.agents/architecture.md`, expand `xtask/src/ci.rs` with platform test legs (`test-linux`, `test-macos-*`, `test-linux-container`, `windows-client`, `web`, `desktop`, `package`), and register stage checks in `xtask/src/phase.rs`.
