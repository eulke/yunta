# Workflow Language, Contracts, and Event Store Reference

This reference documents the workflow YAML grammar, typed expression language, static check rules, session contract rules, and event store model currently implemented in `yunta-domain`, `yunta-contract`, and `yunta-store`.

## Workflow structure

A workflow file (`.yunta/workflows/<name>.yaml` or `packs/<name>/workflows/<name>.yaml`) declares `version: 1`, optional `description`, `inputs`, `outputs`, `defaults`, and a `nodes` map. Unknown keys and duplicate keys are rejected with exact line and column spans.

### Node kinds

| Kind | Role | Key fields |
|---|---|---|
| `agent` | Confined AI session (or parallel read-only `runners`) | `runner`/`runners`, `prompt`, `skills`, `context`, `outputs`, `permissions`, `scope`, `criteria`, `attempts`, `network`, `secrets`, `mcp`, `max_weighted_tokens` |
| `command` | Deterministic shell command or delivery `invariant` | `run` or `script`, `if_missing`, `context`, `outputs`, `invariant`, `permissions`, `scope`, `network`, `secrets` |
| `tasks` | Executes tasks from a `tasks` plan (or `plan: self`) | `plan`, `spec`, `runner`, `prompt`, `skills`, `context`, `concurrency`, `attempts` |
| `gate` | Human, recommended, start-pinned, or `external` decision | `message`, `options` (`id`, `label`, `to`, `max`, `requires`, `fits`), `shows`, `recommended_by`, `ask`, `external`, `expires`, `on_expiry`, `approvers` |
| `call` | Embeds another workflow with prefixed `NodePath` | `workflow`, `inputs`, `gates` |
| `pull_request` | Pushes branch and opens or updates a PR with its receipt | `title`, `draft`, `base` |

## Expressions

Conditions (`when`, `requires`, `fits`, skill/read conditions, and `criteria.expect`) use a closed statically typed grammar supporting `||`, `&&`, `!`, `==`, `!=`, `<`, `<=`, `>`, `>=`, and `in [...]`.

- **Types:** `bool`, `int`, `text`, `enum`, `paths`, `list<text>`, optional (`?`), and document types (`tasks`, `spec`, `findings`, `questions`, `recommendation`, `text`).
- **Functions:** `matches(paths, glob)`, `present(ref?)`, `coalesce(a?, ...)`, `count(x)`, `open(severity)`, `slug(s, n)`, `lower(s)`, `upper(s)`, `trim(s)`, `truncate(s, n)`, `replace(s, a, b)`, `regex_extract(s, re, grp)`, and `contains(list, item)`.
- **Three-valued `fits`:** Gate option `fits` expressions return `true`, `false`, or `not_yet_known`. Reopening moves strictly forward to the first later non-route option whose `fits` is not `false`; the final option of any gate using `fits` is an unconditional ceiling.

## Runner configuration (`model` and `effort`)

Each entry under `runners:` in `.yunta/config.yaml` declares a `provider`, an optional `model`, an optional `effort`, and an optional `fallback` list:

- **Automatic model selection:** Omitting `model:` or setting `model: auto` lets the provider CLI choose its automatic default model. Sessions record the concrete resolved model reported by the provider in the event log (`SessionOpened` and `SessionModelResolved`), `RunView`, and `Receipt`. When an organization policy sets a non-empty `models_allow` list, automatic runners fail closed (`policy_model_pin_required`) until an explicit allowed `model:` is pinned across all reachable runners, fallback chains, and called workflows.
- **Per-provider `effort` validation:** Built-in providers validate `effort:` statically during config parsing and workflow checks (`claude`: `low | medium | high | xhigh | max`; `codex`: `low | medium | high | xhigh | max | ultra`; `antigravity` / `agy`: `low | medium | high | xhigh`). Custom providers accept any non-empty trimmed effort string. Drivers forward `effort` to `--effort` (Claude), `turn/start` and `thread/resume` (Codex), and `session/set_config_option` for `thought_level` (ACP).

## Static checking (`check`)

`check` validates workflows before any session runs, enumerating up to 10,000 gate combinations and enforcing:

- `forward-acyclic`, `when-reads-earlier`, `reads-resolve`, `known-names`, `writers-have-scope`, `expr-type`
- `invariant-standalone`, `route-target-valid`, `route-target-builds`, `standby-ready`, `bounded-routes`
- `failure-routed` (derived directly from each `FailureKind`'s routing owner), `findings-are-settled`
- `fits-reads-on-route`, `fits-has-ceiling`, `external-options`, `expiry-option-exists`, `recommender-matches`, `menu-can-hold`
- `caps-declared`, `gate-combinations`, `pack-contents-listed`, and `--profile untrusted-safe` (`untrusted-safe`)

Try it directly on the bundled `fragua` pack:

```sh
cargo run -p yunta-domain --example check -- packs/fragua/workflows/fragua.yaml --config crates/domain/tests/fixtures/pack-config.yaml
cargo run -p yunta-domain --example walk -- packs/fragua/workflows/fragua.yaml --config crates/domain/tests/fixtures/pack-config.yaml --gate kind=bug --gate depth=quick
```

## Event log, fold, and SQLite store

- Every run transition is recorded in `events` ordered strictly by `(run_id, seq)` with a `PublicEvent` stream in `public_events`.
- `fold(RunState, &Event) -> RunState` handles every event variant explicitly without wildcards; `next(&RunState, &CheckedWorkflow) -> Vec<Step>` derives deterministic next steps with stable `StepId` values.
- `yunta-store` persists events in WAL-mode SQLite, updates derived `runs`, `decisions`, and `object_refs` tables in the same transaction, stores content-addressed objects under `objects/<aa>/<sha256>`, supports `VACUUM INTO` backups, refuses databases newer than the binary schema version, and rebuilds run-derived projections cleanly while preserving ingestion and merge-queue object roots.
- Public JSON Schemas live under `schemas/` and stay synchronized via `cargo xtask schema --check`.
