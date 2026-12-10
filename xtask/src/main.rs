//! Repository tooling, run as `cargo xtask <command>`.
//!
//! Its map:
//!
//! - `canary`: live confined provider session check and startup latency probe.
//! - `ci`: single job table, `.github/workflows/ci.yml` generator, and local CI runner.
//! - `deps`: workspace dependency boundary rules checked against `cargo metadata`.
//! - `docs`: agent documentation shape checks (`--check`) and per-path digests (`--about`).
//! - `packs`: bundled pack manifest, audit, and workflow verification.
//! - `phase`: milestone-scoped verification suites without wiping build caches.
//! - `quick`: diff-aware verification over the affected crate subgraph.
//! - `schema`: JSON Schema emission and freshness verification for public types.
//! - `smells`: source and prose smell ratchet over the repository tree.
//! - `web`: release `wasm32` browser bundle build and compressed weight verification.

mod canary;
mod ci;
mod deps;
mod docs;
mod packs;
mod phase;
mod quick;
mod schema;
mod smells;
mod web;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
    let outcome = match borrowed.as_slice() {
        ["canary", rest @ ..] => canary::run(rest),
        ["schema"] => schema::run(Mode::Write),
        ["schema", "--check"] => schema::run(Mode::Check),
        ["smells"] => smells::write(),
        ["smells", "--check"] => smells::check(),
        ["deps", "--check"] => deps::check(),
        ["docs", "--check"] => docs::check(),
        ["packs"] => packs::run(),
        ["docs", "--about", paths @ ..] => docs::about(
            &paths
                .iter()
                .map(|path| (*path).to_string())
                .collect::<Vec<_>>(),
        ),
        ["quick"] => quick::run(),
        ["web"] => web::run(),
        ["phase", id] => phase::run(id),
        ["ci", rest @ ..] => ci::run(rest),
        _ => Err(
            "usage: cargo xtask <canary --provider <name> [--bench <N>] | \
             schema [--check] | smells [--check] | deps --check | \
             docs <--check|--about [<paths>]> | packs | quick | phase <id> | \
             ci [--job <name>] [--write-workflow] [--clean]>"
                .to_string(),
        ),
    };
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("error: {message}");
            ExitCode::FAILURE
        }
    }
}

/// Whether a generator writes files in place or checks committed files for drift.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Write,
    Check,
}

/// The workspace root: parent directory of the `xtask` manifest.
pub(crate) fn workspace_root() -> Result<PathBuf, String> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "xtask must live directly under the workspace root".to_string())
}
