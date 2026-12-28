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
//! - `prices`: built-in copy of the public price list, downloaded and written, or checked for its form.
//! - `quick`: diff-aware verification over the affected crate subgraph.
//! - `schema`: JSON Schema emission and freshness verification for public types.
//! - `sdk`: deterministic TypeScript 7 protocol SDK generation and drift check.
//! - `smells`: source and prose smell ratchet over the repository tree.
//! - `tokens`: deterministic Surco design-token export (`surco.css`, `surco.ts`, `surco.tokens.json`).
//! - `web`: release `wasm32` browser bundle and lazy `domain-wasm` build with compressed weight verification.

mod canary;
mod ci;
mod deps;
mod docs;
mod packs;
mod phase;
mod prices;
mod quick;
mod schema;
mod sdk;
mod smells;
mod tokens;
mod web;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{ArgGroup, Args, Parser, Subcommand};

/// Repository automation commands for Yunta (`cargo xtask <command>`).
#[derive(Debug, Parser)]
#[command(name = "xtask", about = "Repository automation for Yunta")]
struct XtaskCli {
    #[command(subcommand)]
    command: XtaskCommand,
}

#[derive(Debug, Subcommand)]
enum XtaskCommand {
    /// Run a live confined provider canary session or startup latency benchmark.
    Canary(canary::CanaryArgs),
    /// Generate or verify committed JSON Schemas for public types.
    Schema {
        /// Fail if committed schemas drift from public types instead of writing.
        #[arg(long)]
        check: bool,
    },
    /// Generate or verify the TypeScript 7 protocol SDK (`web/src/protocol/generated.ts`).
    Sdk {
        /// Fail if the generated TypeScript SDK drifts from `methods.json`.
        #[arg(long)]
        check: bool,
    },
    /// Generate or verify exported Surco design tokens under `web/src/tokens/`.
    Tokens {
        /// Fail if committed token bundles drift from `surco-tokens`.
        #[arg(long)]
        check: bool,
    },
    /// Download the public price list into the built-in copy, or verify the form of that copy.
    Prices {
        /// Fail if the committed copy is not as this command writes it, without a connection.
        #[arg(long)]
        check: bool,
    },
    /// Update or verify `xtask/smells.baseline` counters.
    Smells {
        /// Fail on any smell counter rise instead of updating the baseline.
        #[arg(long)]
        check: bool,
    },
    /// Verify workspace dependency boundary rules via `cargo metadata`.
    Deps {
        /// Check all crate dependency boundary rules.
        #[arg(long, required = true)]
        check: bool,
    },
    /// Verify agent docs structure (`--check`) or print per-path digests (`--about`).
    Docs(DocsArgs),
    /// Validate bundled workflow packs under `packs/`.
    Packs,
    /// Run diff-aware verification over the affected crate subgraph.
    Quick,
    /// Build release `wasm32` web bundle and lazy `domain-wasm` verifying compressed size ceilings.
    Web {
        /// Build only `crates/domain-wasm` bindings into `web/src/wasm`.
        #[arg(long)]
        domain_wasm: bool,
    },
    /// Run stage-scoped verification suites without wiping build caches.
    Phase {
        /// Stage identifier (`base`, `domain`, `sandbox`, `engine`, `tui`, `server`, `organizations`, `web`, `knowledge`, `ingestion`, `factory`, `environments`, `cluster`, `desktop`, or `all`).
        id: String,
    },
    /// Run local CI parity jobs or generate `.github/workflows/ci.yml`.
    Ci(ci::CiArgs),
}

#[derive(Debug, Args)]
#[command(group(
    ArgGroup::new("docs_mode")
        .required(true)
        .multiple(false)
        .args(["check", "about"])
))]
struct DocsArgs {
    /// Verify `.agents/` docs, crate table, crate maps, and living manual structure.
    #[arg(long)]
    check: bool,
    /// Print recorded module chain, rules, traps, and tests for the given paths (or git diff).
    #[arg(long, num_args = 0.., value_name = "PATH")]
    about: Option<Vec<String>>,
}

fn main() -> ExitCode {
    let cli = XtaskCli::parse();
    let outcome = match cli.command {
        XtaskCommand::Canary(args) => canary::run(&args),
        XtaskCommand::Schema { check } => {
            schema::run(if check { Mode::Check } else { Mode::Write })
        }
        XtaskCommand::Sdk { check } => sdk::run(if check { Mode::Check } else { Mode::Write }),
        XtaskCommand::Tokens { check } => {
            tokens::run(if check { Mode::Check } else { Mode::Write })
        }
        XtaskCommand::Prices { check } => {
            prices::run(if check { Mode::Check } else { Mode::Write })
        }
        XtaskCommand::Smells { check } => {
            if check {
                smells::check()
            } else {
                smells::write()
            }
        }
        XtaskCommand::Deps { check: _ } => deps::check(),
        XtaskCommand::Docs(args) => {
            if args.check {
                docs::check()
            } else {
                docs::about(args.about.as_deref().unwrap_or(&[]))
            }
        }
        XtaskCommand::Packs => packs::run(),
        XtaskCommand::Quick => quick::run(),
        XtaskCommand::Web { domain_wasm } => {
            if domain_wasm {
                workspace_root().and_then(|root| web::build_domain_wasm(&root))
            } else {
                web::run()
            }
        }
        XtaskCommand::Phase { id } => phase::run(&id),
        XtaskCommand::Ci(args) => ci::run(&args),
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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn xtask_cli_passes_debug_assert_and_parses_all_subcommands() {
        XtaskCli::command().debug_assert();

        // `docs --check`, `docs --about` (0 paths), and `docs --about <paths...>`.
        match XtaskCli::try_parse_from(["xtask", "docs", "--check"])
            .unwrap()
            .command
        {
            XtaskCommand::Docs(args) => {
                assert!(args.check);
                assert!(args.about.is_none());
            }
            other => panic!("unexpected command: {other:?}"),
        }
        match XtaskCli::try_parse_from(["xtask", "docs", "--about"])
            .unwrap()
            .command
        {
            XtaskCommand::Docs(args) => {
                assert!(!args.check);
                assert_eq!(args.about, Some(Vec::new()));
            }
            other => panic!("unexpected command: {other:?}"),
        }
        match XtaskCli::try_parse_from(["xtask", "docs", "--about", "a.rs", "b.rs"])
            .unwrap()
            .command
        {
            XtaskCommand::Docs(args) => {
                assert_eq!(
                    args.about,
                    Some(vec!["a.rs".to_string(), "b.rs".to_string()])
                );
            }
            other => panic!("unexpected command: {other:?}"),
        }
        assert!(XtaskCli::try_parse_from(["xtask", "docs"]).is_err());
        assert!(XtaskCli::try_parse_from(["xtask", "docs", "--check", "--about"]).is_err());

        // `ci`, `canary`, `deps`, `phase`.
        match XtaskCli::try_parse_from(["xtask", "ci", "--job", "lint", "--clean"])
            .unwrap()
            .command
        {
            XtaskCommand::Ci(args) => {
                assert_eq!(args.job.as_deref(), Some("lint"));
                assert!(args.clean);
                assert!(!args.write_workflow);
            }
            other => panic!("unexpected command: {other:?}"),
        }
        assert!(XtaskCli::try_parse_from(["xtask", "ci", "--write-workflow", "--check"]).is_err());
        match XtaskCli::try_parse_from(["xtask", "canary", "--provider", "claude", "--bench", "3"])
            .unwrap()
            .command
        {
            XtaskCommand::Canary(args) => {
                assert_eq!(args.provider, "claude");
                assert_eq!(args.bench, Some(3));
            }
            other => panic!("unexpected command: {other:?}"),
        }
        assert!(XtaskCli::try_parse_from(["xtask", "deps"]).is_err());
        assert!(XtaskCli::try_parse_from(["xtask", "deps", "--check"]).is_ok());
        assert!(XtaskCli::try_parse_from(["xtask", "phase", "base"]).is_ok());
    }
}
