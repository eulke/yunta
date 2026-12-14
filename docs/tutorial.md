# Tutorial: From Repository Setup to Verified Pull Request

This walkthrough guides you through initializing Yunta in a repository, checking a workflow, running it through a local daemon, leaving inline notes on a plan review gate, and verifying the resulting receipt.

## 1. Initialize the repository

Preview the starter configuration without modifying disk, or write `.yunta/config.yaml` and install the bundled `starter` workflow pack (`yunta/fix` and `yunta/review`). Generated starter runners omit `model:` so each installed provider CLI selects its automatic default model, while setting `effort: low` on `triage` and `effort: medium` on `fixer`:

```sh
yunta init --dry-run
yunta init
yunta list
```

Check your local daemon health, pending migrations, OS confinement backend, installed providers, and configuration layers (`yunta doctor` exits `1` whenever configuration is invalid or uninitialized, no provider CLI is installed on `PATH`, or the sandbox backend is unavailable):

```sh
yunta doctor
yunta check --config
yunta provider status
yunta provider models
```

## 2. Run a starter workflow or create your own

Validate one of the bundled starter workflows directly, or create a custom workflow in `.yunta/workflows/` (pass `--global` to store it in `~/.yunta/workflows/`):

```sh
yunta check yunta/fix
yunta new ship --shape tasks
yunta check ship
yunta show ship
yunta graph ship --format mermaid
```

Use `--force` to perform a revision-checked overwrite of an existing workflow without a blind write.

## 3. Start a run and inspect status

Start a workflow run from the current repository base commit:

```sh
yunta run ship "Add global flag for workflow packs"
```

Inspect the run's route, waiting decisions, and token usage:

```sh
yunta status <run-id>
yunta list --runs --all
```

Pass `--json` to any command to receive the raw protocol view with no extra formatting.

## 4. Review a gate, leave notes, and decide

Read an open decision in full:

```sh
yunta decide <run-id>
```

Attach a note to a specific part or 1-based line passage (for example lines 4 through 6 of a task file) before answering:

```sh
yunta decide <run-id> --note 4-6@task:global-flag:crates/cli/src/pack.rs "Extract a named constant"
yunta decide <run-id> adjust --text "Tighten the helper before building"
```

When the gate reopens on the next round, `yunta decide <run-id>` shows the previous round's notes, each session's answer, and whether each referenced line stands or changed. Once ready, approve the gate:

```sh
yunta decide <run-id> approve
```

## 5. Sync forge state and verify the receipt

Poll the forge for pull request approvals on an external gate and verify the completed run receipt:

```sh
yunta sync <run-id>
yunta receipt <run-id>
yunta verify <run-id>
yunta stats <run-id>
```

## 6. Drive Yunta through MCP

Any MCP-compatible client can drive the exact same daemon protocol over stdio:

```sh
yunta mcp
```

Every non-internal protocol method is exposed as `<group>_<action>` (for example `run_start`, `decision_note`, `decision_resolve`, `workflow_check`), returning both structured JSON and Markdown prose rendered through `yunta-render`.
