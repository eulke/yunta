# Contributing to Yunta

[AGENTS.md](AGENTS.md) is the map a coding agent reads before changing
Yunta, with the engineering principles a contributor shares. Codex and Claude
Code (2.1.277 or later) read it on their own. A `CLAUDE.md` or `CLAUDE.local.md`
of your own, here or in a directory above, makes Claude Code read that instead,
unless its **Project instructions** setting is `claude-md-and-agents-md`. This
page lists local commands and contribution logistics.

## Building and testing

```bash
cargo build --workspace
cargo test --workspace                 # the whole suite runs against the mock adapter
cargo nextest run --profile ci         # the suite as CI runs it, its test binaries side by side
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
cargo run -p yunta -- test             # the repository's own workflow cases
cargo xtask schema                     # regenerates crates/core/schemas/ after a change to a document type
cargo run -p xtask -- smells --check   # no smell count rose above the baseline or the merge base's
cargo run -p xtask -- smells           # lowers the baseline to what the tree counts; refuses a rise
cargo run -p xtask -- docs --check     # the agent docs and the map hold their shapes
cargo run -p xtask -- docs --about <files>   # what the agent docs record about those files
```

A golden test compares a surface's whole output with a file under the crate's
`goldens/`, one per case and environment, escapes written as `␛`. When a change
means to change what a surface prints, write the new files and review them in
the diff:

```bash
YUNTA_BLESS=1 cargo test -p yunta-surco -p yunta-render -p yunta -p yunta-engine
git diff -- 'crates/*/goldens'
```

The toolchain is pinned in `rust-toolchain.toml`. See
`.github/workflows/ci.yml` for the current CI checks; its `ok` job passes only
when every other job does, so it is the one check a branch rule requires.
The rule also requires a pull request to be up to date with `main`, so the
tree its checks passed on is the tree that merges: update a pull request
that fell behind, and its checks run again.
CI runs the suite with [cargo-nextest](https://nexte.st) under the `ci`
profile of `.config/nextest.toml`, which runs every test once, with no retry,
and kills one that hangs. A job GitHub gives no runner is not a result: it is
cancelled after fifteen minutes in the queue with no step run, and
`.github/workflows/retry.yml` runs such a run's failed jobs again, up to
eight attempts. A job that ran and failed is never run again. Security
advisories are not checked on a pull request, since one arrives by date
rather than by a change: `.github/workflows/audit.yml` checks them every day
and before every release.

## Releases

A release is a merged pull request that changes `version` under
`[workspace.package]` in `Cargo.toml`, the one version every crate takes. The
version moves by the rules of `docs/compatibility.md`. The same pull request
refreshes `Cargo.lock` with `cargo update --workspace`, which moves only the
workspace's own crates to the new version. CI builds with `--locked`, so a
pull request that skips the refresh fails. No crate is published to a
registry, since a release ships the binary.

Every push to `main` runs `.github/workflows/release.yml`. When it finds no
GitHub release `v<version>`, the same run does the rest. `ci.yml`'s `package`
job, the one recipe that builds a release binary, builds each platform's
binary (Linux x86_64 and aarch64 as static musl binaries, each on a runner of
its own architecture, and macOS x86_64 and aarch64, both on the arm64 macOS
runner), starts each one in a clean container or on the runner, and runs
the repository's workflows and every pack's cases with it. The run also checks
the dependencies against the security advisories. It runs no lint and no
test: the pull request that merged passed them on the same tree, which the
branch rule holds it to. Only once all of that passes
does it publish the GitHub release: those same archives, with `checksums.txt`,
which `install.sh` verifies before it installs one, and a build provenance
attestation for each archive. The release creates its tag `v<version>` at the
merged commit. Then the workflow pushes the container image to GHCR, starts
the pushed image on an amd64 and an arm64 runner, and installs the release
with `install.sh` on Linux and on macOS. A pushed tag releases nothing.

A push that publishes nothing runs CI on `main` only when it changed the
lockfile, a manifest or the toolchain: only `main` saves a build cache, and
that run saves the ones every pull request restores. Any other push ends at
the release workflow's `plan` job.

A release that fails before it is published is taken up again by re-running
the failed jobs, or by the next push to `main`, which finds the version still
unreleased. A failure after it is published, in the container image, its
start or the install check, is retried by re-running that job, since the next
push to `main` finds the release and publishes nothing.

The workflows name no repository: the image and the install check take the
repository that runs them, and `install.sh` reads `YUNTA_REPOSITORY`. A
scratch repository holding this tree rehearses a release with the same
workflows, unchanged.

## Where a rule came from

A rule stands in the code that holds it, and why it changed is in the commit
that changed it. The design records the project kept before that, mostly in
Spanish, are in git: `archive/design-corpus` holds them as they stood before
Surco's crate, `git log -- docs/design` finds the records that crate added,
`archive/design-fates` holds them beside the table of where each of their rules
went, and `archive/improve-ux` holds, one by one, the commits of the engine's
rebuild that its merge squashed into one.

## Pull requests

Keep a pull request focused on one topic. Explain what changed, why, and what
evidence supports it. Use conventional commit messages and resolve CI
failures before merging.

## Reporting a security issue

Report vulnerabilities privately, as described in `SECURITY.md`.
