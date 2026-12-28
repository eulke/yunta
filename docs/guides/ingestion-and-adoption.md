# Route incoming work safely

A customer files a bug. A maintainer adds a label. A webhook retries the delivery. Yunta needs to answer three questions before work starts.

1. **Which project and workflow own the request?** Whoever submits it can say. The rules of the server decide the rest, and can fill the inputs of the workflow.
2. **Is this work under way already?** The item alone does not say, because one item can need work in several projects. Yunta compares the item, the project, the workspace, the workflow and the words of a person it knows. Check the returned run IDs before submitting again.
3. **Who can authorize the work?** A trusted maintainer can trigger work on untrusted content. Keep the reporter's trust level separate from the actor's permission to act.

A **work item** is what a [bridge](bridges.md) brings, or you with `yunta ingest submit`: a bug report, a ticket, a message or an alert. Yunta reads its text, its labels and its facts, and has no kind of item of its own.

[Walk through GitHub, Jira and Slack](bridges.md) to see the request and reply from the user's perspective.

## Select a workspace for an incoming item

On a [managed server](workspace-and-knowledge.md), whoever caused the event has to be a person the server knows, with access to the project the work goes to. [Link their account](bridges.md#link-the-accounts-of-people) and grant them access. An item that nobody caused, such as one of an alert system, belongs to the bridge itself: grant access to the bridge by its name, as to any member.

Every automation rule that matches starts a run of its own, linked to the work of its workspace. When a request names a project that several workspaces share, it also has to say which workspace it is for, with `--workspace` in a command or `asked.workspace` in an envelope. When several places fit a request and nobody says which, the answer asks: `workspace_required` or `project_required`, with the ones to choose from in its data. A retry returns the original run and work ID. A new run of the same work gets a separate work ID. Inspect both requests with `yunta work list`.

Each accepted run freezes its destination (`project_id`, stable `repository_id`, optional public repository name, workspace, and work item) alongside its authorized read context, declared and dynamic write scope, protected path patterns, and delivery conditions. Replay, preflight, and receipts keep that launch snapshot even if a project alias or Git remote changes later, while tree-audit paths remain labeled as observed changes separate from `delivered_commit` and rejected scope or protected attempts.

## Send one item to several projects

On a server without workspaces, `server.ingestion.routing` says where items go. Yunta reads its rules in order and stops at the first one that matches. Add `continue: true` to a rule when the ones after it should be tried too:

```yaml
server:
  ingestion:
    routing:
      - match: { source: github, labels: [shop] }
        project_id: shop
        workflow: yunta/fix
        continue: true
      - match: { source: github, labels: [mobile] }
        project_id: mobile
        workflow: yunta/fix
      - match: { facts: { repository: "acme/docs*" } }
        project_id: docs
        workflow: yunta/fix
```

An item with both labels starts a run in `shop` and another one in `mobile`. An item with one of them starts one run. `match` can ask for the `source`, the `project` the item comes for, `labels` and `facts`. On a server with workspaces, every matching [automation](bridges.md#route-work-with-workspace-automations) starts its own run without such a key.

What a person writes in a command comes first, so a project or a workflow they name wins over the rules. On a server without workspaces, that holds for the people the bridge or the server knows. When anybody else names a workflow, a rule that matches still decides. Where none matches, the workflow they name counts, and all the workflows they name on one item share one run.

The project and the workflow that the bridge is set up with come last. They say where an item goes that no rule fits, and which workflow runs when a rule names none.

## Normalized ingestion and deduplication

Bridges submit normalized `WorkItemEnvelope` payloads carrying:

- `source`, the name of the bridge, or `workspace` for an item of Yunta itself
- `external_id`, the item as people name it, and `fingerprint`, the reference that is the same for every event of that item, such as `github:acme/shop#42` or `jira:acme:PAY-42`. Yunta compares it and never reads it
- `idempotency_key`, target `(project_id, workflow, priority)` (optionally resolved by `server.ingestion.routing` rules, whose `input_map` fills an input of the workflow with `payload.title`, `payload.body_markdown`, `payload.facts.<name>`, `external_id`, `fingerprint` or a text of yours), `trigger_actor`, and `payload`, with the `title`, the `body_markdown`, the `labels` and the `facts` of the item
- `asked`, when a person's command sent the envelope, with the `workspace`, `project`, `workflow` and `words` they wrote. The rules and the target decide what they left out.
- `trigger_actor.trusted`, which says whether the bridge knows that person. The server also knows a person whose account is linked. On a server without workspaces, only a known person can name a project, and only their words and their choice of a workflow make a request of its own.
- `content_trust`, which says whether somebody from outside can have written the item. On a server with workspaces, everything that a bridge brings for a person is untrusted.
- `before`, the `payload` as it was before the event, when the event changed an item that Yunta could already see. A rule that matched it starts nothing, because an earlier event started that work. A command asks for its work now, so it leaves `before` without effect.

The answer lists `runs`, one for each place the item needs work in. `started` is `false` for a run that was already doing the work, and `workflow` says what the run does. `refused` lists the places that could not start, each with its error. The call fails only when no place has a run, and both lists are empty when the event brought no new work, such as a change to an item that no rule matches.

Every submission checks the `incidents` table atomically inside a transaction, under the item, the project, the workspace, the workflow and the words. A repeat increments `occurrence_count` and joins the run while that run is not over, and for 30 minutes after its start. Each run counts its own events, so a new one starts at `1`. The command of a known person does not wait for those 30 minutes, so it starts the work again as soon as the run is over. `cooldown_ms` in the request sets another time.

Give each event an `idempotency_key` of its own. The same envelope sent again with its key counts once. In each place it goes to, it gets the run it got before, also when that run is over and others did the work since, and it starts only what has no run yet. The rules decide each time where it goes, so a rule you changed in between can add a place or leave one out.

Submit an envelope directly from CLI or MCP:

```sh
yunta ingest submit ./work-item.json
```

## Verify the human behind an action

A bridge says whose account a request comes from and which event of its tool brought it. The server finds the person [linked to that account](bridges.md#link-the-accounts-of-people), and what follows is that person's request: their access, their name in the log, and beside it the bridge that relayed it. Each event counts once, also when the tool sends it again. An approval, a note or more of a limit also needs `trusted_identity_mapping: true` in the signed policy, and `no_self_approval` holds as it does everywhere. An account that nobody linked acts for nobody.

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
