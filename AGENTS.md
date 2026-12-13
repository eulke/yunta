# Working in Yunta

Yunta runs YAML workflows over software repositories: declared criteria, judged by the engine, decide when work is done, and replay derives every state from the append-only event log.

## Where knowledge lives

A fact has one home. Read it there, and update it there in the commit that changes the behavior, at the first home below that can hold it; write nothing that code, tests, and `//!` already say.

1. A closed set (kinds, fields, keys, tools, rules): the type that defines it; never a list in prose.
2. A rule a test, a type, a dependency check, or a smell counter can hold: that check, failing with the fix. When code outside its owner can break the rule, the test doc says so in a last line: `Reached by:` followed by those paths.
3. How a module works, the alternative it rejects, how to add to it: its `//!`. One item or term: its `///`, with a "Not <what it is confused with>" sentence where confusion is likely. A trap at one line: a comment there.
4. What belongs to no single type, check, or module (how crates fit, product rules, non-goals, open work, cross-cutting traps): the file `.agents/README.md` names for it.
5. What users do and rely on: `docs/index.md` and the living manual under `docs/`, `README.md`, `SECURITY.md`, and `CONTRIBUTING.md`. Why something changed: the commit message.

Rewrite in place and delete what became false; git keeps history. Personal memory and scratch notes hold no rule another agent needs. If a sandbox refuses a write under `.agents/`, report `Knowledge: <file>, refused` instead of moving the note elsewhere.

## Commands

- Before editing a file, run `cargo xtask docs --about <files>`. It prints the module chain down to each file, whose `//!` you read first, plus every rule, trap, open item, and test recorded for those paths.
- Keep `RUSTC_WRAPPER=sccache` enabled and build incrementally. Never run blanket `cargo clean` mid-task; after merging a PR or when disk space is tight, reclaim workspace artifacts with `cargo clean --workspace` (and `cargo clean --manifest-path crates/desktop/Cargo.toml --workspace` when present) so third-party dependencies stay cached.
- Inner loop: `cargo nextest run -p <package> -E '<filter>'` (or `cargo test -p <package>`).
- Diff-aware subgraph check: `cargo xtask quick` runs `deps --check`, `nextest`, scoped `clippy`, and doc/smell checks over affected crates only.
- Stage verification: `cargo xtask phase <stage>` runs stage-scoped checks without clearing build caches.
- Full local CI parity: `cargo xtask ci` (or `cargo xtask ci --job <name>`). `.github/workflows/ci.yml` is generated from `xtask/src/ci.rs` via `cargo xtask ci --write-workflow`.
- Changed public schema types: run `cargo xtask schema` and commit the updated schema files.
- Stage paths by name; never use `git add -A` or `git stash`, because a checkout may hold unrelated uncommitted files.

## How to work

- When sources disagree, state how; keep facts, hypotheses, and choices apart.
- Let the domain shape the code: types that admit only valid states before branches, and the owner of each invariant found by tracing how data enters, persists, replays, and reaches a caller. Delete old paths when replacing them.
- Evidence must be able to disprove a change: reproduce bugs before fixing them, prove refactors preserve behavior, and measure performance against recorded baselines.

## Rules

- Code, YAML, tests, scripts, and CI never cite documentation by decision id, section sign, or doc filename; state the behavior and its reason directly. [smell doc_reference]
- Documentation, comments, UI text, and examples use English in the present tense, with no versioned incarnation labels. [smell spanish_prose_lines] [smell tense_markers] [smell version_words]
- Every numeric `const` carries a `///` line stating why it has that value. [smell numeric_const_without_reason]
- Workspace crate boundaries hold across core, execution, presentation, browser, and Windows client targets. [deps]
- Subprocess spawning stays inside the crate that owns the tool (`workspace`, `sandbox`, `providers`, `exec`, `server`, `client`, `cli`), and tests use injected clocks rather than wall-clock sleeps. [smell command_new_outside_owner] [smell sleep_in_tests]

## Before you finish

- When files changed: run `cargo xtask docs --about` (no paths) to inspect the diff, verify every rule and trap it prints, and ensure `cargo xtask quick`, `cargo xtask smells --check`, `cargo xtask docs --check`, and `cargo xtask deps --check` pass. Update the living manual in `docs/` in the same commit when user-visible behavior changes.
- End every report to a person with `Knowledge: <files>` or `Knowledge: none`.
