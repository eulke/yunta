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
`.github/workflows/ci.yml` for the current CI checks.

## Releases

A release is a merged pull request that changes `version` under
`[workspace.package]` in `Cargo.toml`, the one version every crate takes. The
version moves by the rules of `docs/compatibility.md`. The same pull request
refreshes `Cargo.lock` with `cargo update --workspace`, which moves only the
workspace's own crates to the new version. CI builds with `--locked`, so a
pull request that skips the refresh fails. No crate is published to a
registry, since a release ships the binary.

On the pull request, `ci.yml` runs its checks and
`.github/workflows/release.yml` rehearses the release. It builds the binary
for each platform (Linux x86_64 and aarch64 as static musl binaries, macOS
x86_64 and aarch64), packages it, starts each one in a clean container or on
a fresh runner, and publishes nothing. Once the pull request merges,
`release.yml` on `main` finds no GitHub release `v<version>`. It runs
`ci.yml`, builds and starts every binary again, and only once all of that
passes publishes the GitHub release, each binary with `checksums.txt`, which
`install.sh` verifies before it installs one. The release creates its tag
`v<version>` at the merged commit. Then the workflow pushes the container
image to GHCR and installs the release with `install.sh` on Linux and on
macOS. A pushed tag releases nothing.

A release that fails before it is published is taken up again by re-running
the failed jobs, or by the next push to `main`, which finds the version still
unreleased. A failure after it is published, in the container image or the
install check, is retried by re-running that job, since the next push to
`main` finds the release and runs nothing.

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
