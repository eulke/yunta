# Route incoming work safely

A customer files a bug. A maintainer adds a label. A webhook retries the delivery. Yunta needs to answer three questions before work starts.

1. **Which project and workflow own the request?** The bridge submits a target. The server can apply routing and input mappings.
2. **Is this a repeat?** A stable fingerprint ties the issue to its incident. Check the returned run ID before submitting again.
3. **Who can authorize the work?** A trusted maintainer can trigger work on untrusted content. Keep the reporter's trust level separate from the actor's permission to act.

[Walk through GitHub, Jira and Slack](bridges.md) to see the request and reply from the user's perspective.

## Select a workspace for an incoming issue

On a [managed server](workspace-and-knowledge.md), the server checks the GitHub or Jira actor against the project that the route selects. Map the external account to a subject or grant the provider identity, such as `github:442`, access to that project. If more than one workspace grants execution, supply `target.workspace` in the envelope. A retry returns the original run and work ID. A fresh run after the incident closes and its cooldown expires gets a separate work ID. Inspect both requests with `yunta work list`.

A [Slack request](bridges.md) uses a signed team and channel binding. Its private reply can ask the sender to choose a project before confirming the run.

Each accepted run freezes its destination (`project_id`, stable `repository_id`, optional public repository name, workspace, and work item) alongside its authorized read context, declared and dynamic write scope, protected path patterns, and delivery conditions. Replay, preflight, and receipts keep that launch snapshot even if a project alias or Git remote changes later, while tree-audit paths remain labeled as observed changes separate from `delivered_commit` and rejected scope or protected attempts.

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

## Verify the human behind an action

The bridge identifies the external account and webhook event. When trusted identity mapping is enabled, the daemon checks replay protection, maps the external account to a verified subject and enforces the approval policy, including `no_self_approval`. The event records the service that relays the action. An unknown account has no delegated approval rights.

## Untrusted input safety (`--profile untrusted-safe`)

External untrusted items follow `policy.untrusted_mode`:

- **`gate_before_any_agent`** *(default)*: prepends a synthetic `ask: always` human gate (`approve-run` / `close`) before any agent session opens.
- **`untrusted_safe_workflow`**: permits only allowlisted workflows passing static verification:

```sh
yunta check my-workflow --profile untrusted-safe
```

The `untrusted-safe` checker proves that every path to a privileged node passes through a non-external `ask: always` human gate (closing parallel-branch bypasses) and rejects `command`, `tasks`, `pull_request`, `call`, `permissions: edit`, non-`none` `network`, `secrets`, `mcp`, `knowledge_rag`, `environment`, `context: [{ command }]`, and `hooks` before that gate.

The check follows `on_failure` routes and gate options through chains of `standby` nodes. A gate with an automatic `on_expiry` answer cannot guarantee human approval. Put the approval gate before every sender that can trigger a privileged repair, or route to a human gate before starting the repair. An `after` dependency on the repair alone cannot enforce approval.

Give each gate option a distinct ID. If a forward answer shares its ID with a `to` route, even a disabled route, the checker cannot rely on that answer to guarantee a later approval.

## Signed packs and gradual adoption levels

- **Signed `packs.lock`:** Setting `policy.packs_require_signature: true` and configuring `packs_publisher_keys` verifies canonical Ed25519 signatures on every project and global locked pack during `yunta pack audit`, `run.start`, and `ingestion.submit`. The bundled `packs/bugfix-repro` pack demonstrates a test-first reproduction workflow.
- **Adoption levels:** Each `(project_id, pack_ref)` starts at Level 0 (`repro_only`) and computes `effective_level = min(config.adoption.level, policy.adoption_max_level, current_level)`, frozen into `run_created.effective_level`. Level 0 requires non-empty `workspace.test_paths` and `scope: test_paths` on edit nodes; Level 1 raises `ask` to `always` on non-`external` gates showing `tasks` or `changes`; Level 2 rejects `unproven` on tasks touching non-documentation paths (exempting `merge_repair` inherited criteria).

```sh
yunta adoption status --project default --pack yunta/bugfix-repro
yunta adoption promote yunta/bugfix-repro 1 --project default
```

[Install a pack](writing-packs.md) · [Check policy](organizations.md) · [Queue a reviewed change](environments-and-merge-queue.md)
