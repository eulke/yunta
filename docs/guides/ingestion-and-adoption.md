# Bidirectional Ingestion, Untrusted Safety, and Gradual Adoption

Yunta ingests work items from GitHub Issues, Jira Issues, and custom tools through a single normalized `WorkItemEnvelope` (`ingestion.submit`), protects repositories against untrusted external reporters, verifies signed pack lockfiles, and enforces gradual adoption ceilings.

## Normalized ingestion and deduplication

External bridges submit normalized `WorkItemEnvelope` payloads carrying:

- `source` (`github`, `jira`, `sentry`, `datadog`, `snyk`, `zendesk`, `schedule`)
- `external_id` and canonical deduplication `fingerprint` (`github:<owner>/<repo>#<number>`, `jira:<site_id>:<issue_key>`)
- `idempotency_key`, target `(project_id, workflow, priority)` (optionally resolved by `server.ingestion.routing` rules with `input_map`), `trigger_actor`, `content_trust`, and normalized `payload`

Every submission checks the `incidents` table atomically inside a transaction. Repeat webhooks while a run is active or within the cooldown window increment `occurrence_count` and return `deduplicated: true` with the existing `run_id` instead of spawning duplicate runs.

Submit an envelope directly from CLI or MCP:

```sh
yunta ingest submit ./work-item.json
```

## GitHub and Jira bridges with delegated approvals

- **`yunta-bridge-github`** ingests labeled Issues (`ai-ready`) or `/yunta run` comments via `ingestion.submit`, classifies `ContentTrust` from `author_association` (`MEMBER` / `OWNER` -> `internal`; all others -> `external_untrusted`), ignores bot-authored events and bridge markers to prevent webhook loops, and renders PR status comments via `yunta-render` + `surco-markdown`.
- **`yunta-bridge-jira`** verifies Jira HMAC-SHA256 webhook signatures or HS256 JWT tokens, ignores `bot_account_id` and bridge markers, classifies `ContentTrust` from Jira `accountType` and org groups, converts rendered status comments to Atlassian Document Format (ADF) + Markdown with configured Jira transitions (`in_review`, `done`, `needs_human`), and relays `/yunta decide|note|say` commands.
- **Delegated approvals:** When `policy.trusted_identity_mapping: true` is enabled, `bridge_relay` calls include `delegated_actor` (`provider`, `external_account_id`, `webhook_event_id`). The server checks `delegated_approvals` against replay, resolves the immutable `identity_mappings` entry to an `oidc_subject` (refusing unmapped external accounts with `forbidden`), enforces `no_self_approval` against that subject, and records `actor.relayed_by` in the event log.

## Untrusted input safety (`--profile untrusted-safe`)

External untrusted items follow `policy.untrusted_mode`:

- **`gate_before_any_agent`** *(default)*: prepends a synthetic `ask: always` human gate (`approve-run` / `close`) before any agent session opens.
- **`untrusted_safe_workflow`**: permits only allowlisted workflows passing static verification:

```sh
yunta check my-workflow --profile untrusted-safe
```

The `untrusted-safe` checker proves that every path to a privileged node passes through a non-external `ask: always` human gate (closing parallel-branch bypasses) and rejects `command`, `tasks`, `pull_request`, `call`, `permissions: edit`, non-`none` `network`, `secrets`, `mcp`, `knowledge_rag`, `environment`, `context: [{ command }]`, and `hooks` before that gate.

## Signed packs and gradual adoption levels

- **Signed `packs.lock`:** Setting `policy.packs_require_signature: true` and configuring `packs_publisher_keys` verifies canonical Ed25519 signatures on every project and global locked pack during `yunta pack audit`, `run.start`, and `ingestion.submit`. The bundled `packs/bugfix-repro` pack demonstrates a test-first reproduction workflow.
- **Adoption levels:** Each `(project_id, pack_ref)` starts at Level 0 (`repro_only`) and computes `effective_level = min(config.adoption.level, policy.adoption_max_level, current_level)`, frozen into `run_created.effective_level`. Level 0 requires non-empty `workspace.test_paths` and `scope: test_paths` on edit nodes; Level 1 raises `ask` to `always` on non-`external` gates showing `tasks` or `changes`; Level 2 rejects `unproven` on tasks touching non-documentation paths (exempting `merge_repair` inherited criteria).

```sh
yunta adoption status --project default --pack yunta/bugfix-repro
yunta adoption promote yunta/bugfix-repro 1 --project default
```
