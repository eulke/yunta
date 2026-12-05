//! The subcommands of `yunta pack`, as the command line names them. Each one
//! that acts on installed packs takes `--global`, which turns it from this
//! project's packs to the user's, read by every project.

use clap::Subcommand;
use yunta_core::PackRef;

#[derive(Subcommand)]
pub(super) enum PackAction {
    /// Vendor a pack to `.yunta/packs/<publisher>/<name>/` (with
    /// `--global`, the state root's `packs/<publisher>/<name>/`), and lock
    /// it. `<source>` is a git URL, `host/publisher/name` shorthand,
    /// `.tar.gz` or `.tgz` archive URL or local file path, or an unpacked
    /// local directory. Git and archive sources take `//<directory>` where
    /// the pack stands below the root, and git sources take `@<ref>` (tag,
    /// branch or commit-ish).
    Add {
        /// Installs it among the user's packs, read by every project, instead
        /// of in this project.
        #[arg(long)]
        global: bool,
        source: String,
        /// Confirms installing a pack that ships executors (executable
        /// code, not just declarative YAML), required whenever the
        /// pack's `declares.executors` is non-empty; review the audit
        /// this command prints first.
        #[arg(long)]
        yes: bool,
        /// Runs the pack's own test cases (`.yunta/tests/`, against the
        /// mock adapter) once it is installed. Without it nothing of the
        /// pack executes during `add`: the audit is read, not run.
        #[arg(long)]
        run_tests: bool,
    },
    /// Update an installed pack to a new ref or from a new source.
    Update {
        /// Acts on the user's packs, read by every project, instead of this
        /// project's.
        #[arg(long)]
        global: bool,
        /// `publisher/name`.
        pack: PackRef,
        /// Target git ref (tag, branch or commit-ish) for git-installed packs.
        r#ref: Option<String>,
        /// Relocated git source, `.tar.gz`/`.tgz` archive or local directory.
        #[arg(long, value_name = "source")]
        from: Option<String>,
        /// Confirms updating to a version that declares executors, the same
        /// gate as `add`: a new version is where new executable code first
        /// appears. `permissions.packs.executors: deny` refuses
        /// regardless; `allow` skips the confirmation.
        #[arg(long)]
        yes: bool,
    },
    /// Scaffold a new pack at `./<name>`: a manifest, one verified
    /// workflow, a self-test config and case, and a README. It is checked
    /// and tested on creation, so the scaffold passes from the first command.
    New {
        /// `publisher/name`.
        pack: PackRef,
    },
    /// Remove a pack's vendored directory and its lock entry.
    Remove {
        /// Acts on the user's packs, read by every project, instead of this
        /// project's.
        #[arg(long)]
        global: bool,
        /// `publisher/name`.
        pack: PackRef,
    },
    /// List every locked pack, verifying its vendored content against
    /// the lock.
    List {
        /// Lists the user's packs, read by every project, instead of this
        /// project's.
        #[arg(long)]
        global: bool,
    },
    /// Full static inventory of an installed pack: every
    /// command, context source, per-node permission, required agent,
    /// mcp server, executor, and each workflow's full prompt text,
    /// plus whether the pack ships tests and whether they pass.
    /// `add` runs this automatically before vendoring; this is the
    /// on-demand form.
    Audit {
        /// Acts on the user's packs, read by every project, instead of this
        /// project's.
        #[arg(long)]
        global: bool,
        /// `publisher/name`.
        pack: PackRef,
    },
}
