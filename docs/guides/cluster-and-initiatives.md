# Coordinate workers and repositories

A checkout change may need an API update before the storefront can use it. Define an **initiative** to express that dependency across repositories. A worker pool handles a different concern, where each step runs.

**Example rollout** · API run → API delivery and deployment report → Dependent storefront run

Start with a [team server](server.md) and [shared storage](metrics-rag-and-learning.md). For an existing cluster, go straight to [defining an initiative](#multi-repository-initiatives-and-adoption-level-3).

## Request work from another team

An initiative coordinates projects that the starter can run. Start one with `yunta initiative start rollout --workspace checkout` to require that workspace for every stage. Without a workspace flag, each project needs a single eligible workspace on a managed server. Pass `--work-item <work-id>` to continue an existing durable work item into an initiative so prior investigation runs, stage runs, PRs, and receipts keep one identity. Each stage gets its own run ID. The server checks the stored starter's grants before it launches a dependent stage.

For a private dependency, publish an operation from the owning [workspace](workspace-and-knowledge.md). For example, add the following entry to the `operations` array of the Payments workspace, which includes the registered `ledger` project. Install the `check-order` workflow there first, and optionally declare kebab-case scalar `inputs` and `outputs`:

```json
{"name":"reconcile","project":"ledger","workflow":"check-order","consumers":["checkout"],"inputs":["order-id"],"outputs":["ledger-ref"]}
```

Publishing an operation rejects missing required workflow inputs and any undeclared or unsupported non-scalar `inputs` or `outputs`.

1. In Checkout, run `yunta work submit checkout "Check order 42" --operation reconcile --input order-id=42 --project shop --workflow review --key order-42`. The request text and declared scalar inputs go to Payments as untrusted external input. Leave out the project and workflow for a standalone request.
2. In Payments, inspect the quoted operation inputs in **Delivery → Work items** or with `yunta work show <work-id>`. A different person with approval access accepts or declines the request (`yunta work respond <work-id> accept` or `decline`).
3. Payments reviews those quoted inputs on `yunta decide <run-id>` (or in the TUI) before approving the untrusted input gate to run its own workflow. The server re-checks that the operation is still published on approval; if Payments unpublishes it while the gate is open, the approver can still close the run. Checkout sees only the safe status and declared `outputs`. The private project, workflow, run ID, PR, and artifacts stay with Payments.
4. When the owner run finishes, confirm the Checkout run with `yunta work respond <work-id> start`. A stopped, closed, revoked, or declined request cannot release the dependent run.

### Inspect work history and related deliveries

Run `yunta work show <id>` with a work item ID, run ID, or initiative ID to inspect its chronological history (revisions, approvals, PRs, and receipts), linked runs across investigations, stages, and retries, and the routing and live grant explanation visible to your account.

Consumer and owner views stay strictly separated: querying a private owner run ID from the consumer audience returns no match.

### Published operations as Initiative DAG stages

An initiative can include a published operation directly as a DAG stage without granting the initiative starter access to the owning repository or revealing the owner's workflow:

```json
{
  "id": "order-rollout",
  "description": "Reconcile payment before updating storefront",
  "stages": [
    {
      "id": "pay",
      "project_id": "shop",
      "operation": "reconcile",
      "inputs": { "order-id": "42", "request": "Reconcile order 42" }
    },
    {
      "id": "storefront",
      "project_id": "shop",
      "workflow": "review",
      "after": ["pay"],
      "inputs": { "request": "Ship ref ${stages.pay.outputs.ledger-ref}" }
    }
  ]
}
```

- On an operation stage, `project_id` names the consumer project in the starter's workspace; omit `workflow`.
- `yunta initiative check` and `yunta initiative define` validate declared operation `inputs`, `outputs`, and downstream `${stages.<id>.outputs.<name>}` references, while rejecting private `${stages.<id>.merge_sha|pr_url|head_sha}` references on operation stages.
- When an operation stage starts, the server creates one handoff work item for each visit to the stage. A different user with approval access in the owning workspace inspects the quoted operation inputs with `yunta work show <handoff-id>` (and on `yunta decide <run-id>` or in the TUI before approving the untrusted input gate), then accepts or declines with `yunta work respond <handoff-id> accept` or `yunta work respond <handoff-id> decline`.
- On owner success, the server re-checks that the operation is still published, exports only declared scalar `outputs`, renders downstream `${stages.<id>.outputs.<name>}` inputs, re-checks the starter's live grants, and launches downstream stages automatically.
- On decline, owner run close, missing declared outputs, or live revocation, the stage fails without launching downstream stages. Run `yunta initiative resume <id>` to run the failed stages again in a new visit, without repeating the ones that are done.

## Active-Passive Control Plane and WFQ scheduling

- **Leader election (`pg_try_advisory_lock`)**: one Active Leader serializes `public_events.position`, `learning_events.signal_seq`, and forge operations while Standby instances promote automatically via `run_snapshots` within the 15-second failover budget without duplicating event positions.
- **Weighted Fair Queuing (WFQ)**: per-pool queues apply `40% / 25% / 25% / 10%` priority shares (`urgent`, `high`, `normal`, `low`) while enforcing per-repository concurrency caps so one busy repository cannot starve others, with a `+1` burst slot for urgent work and `merge_repair`.

## Standalone `yunta-worker` and `lease_epoch` fencing

`yunta-worker` is a continuous standalone Unix execution daemon linking `yunta-exec` without linking `yunta-store`, `yunta-forge`, or `yunta-engine`:

- **Continuous daemon loop**: registers with exponential reconnect backoff, maintains periodic `worker.heartbeat` liveness while polling `worker.claim` with WFQ, fetches read-only repository git bundles and prior checkpoints over presigned `blob.presign_get` URLs, runs steps inside OS confinement, streams `worker.voice_stream` output, and checkpoints and parks cleanly on `SIGTERM`/`SIGINT` or preemption.
- **Strict credential separation and worker identity binding**: workers hold zero database credentials, zero forge tokens, and zero external RAG tokens. Every `worker.*` RPC and worker blob presign request verifies that `worker_id` matches the authenticated token identity (`worker_id_mismatch`). `blob.presign_get` enforces that every requested digest is scoped to the worker's actively leased `run_id`, `PUT /blobs/{digest}` verifies HMAC signatures and size limits before reading request bodies, S3 presigned `PUT` URLs bind `content-length`, and workers enforce bounded streaming downloads and OS confinement resource limits alongside protected `.yunta`, `.git`, `AGENTS.md`, `CLAUDE.md`, and configured project judge paths.
- **Monotonic `lease_epoch` fencing**: every `worker.claim` increments `lease_epoch` in `worker_leases`. Every `worker.append_events`, `worker.voice_stream`, `worker.control_stream`, and `worker.release` call carries `(run_id, lease_epoch)` and fails immediately with `conflict/stale_lease` if a killed or partitioned worker attempts to write after failover. Each claim and heartbeat returns the server’s lease timeout. The worker shortens long heartbeat intervals and cancels disconnected execution before the server can reassign the run. Stop and close revoke the lease atomically. Unclaimed work stays queued during a stop and becomes eligible on resume. Delayed steering and interrupt messages expire with that lease.
- **Filtered bounded checkpoints**: portable checkpoints bundle commits, tracked diffs, and filtered non-ignored untracked files (excluding `workspace.warm` paths and `.git`), enforce the 32 MiB compressed cap (`limits.checkpoint_size`), and allow surviving workers to resume cleanly after `worker_lost` with a consistent recovery banner across Web, TUI, and Desktop. Interrupted non-repeatable steps require human approval even without a checkpoint. The worker consumes that approval once for the interrupted step, its checkpoint (if present), and the new lease. Choosing `stop` keeps the decision pending for resume. Choosing `treat_done` accepts the step and keeps its checkpoint available to the next command. A rolled-back claim or a new step after completion needs no retry approval.

```bash
yunta-worker \
  --server https://cp.internal:8443 \
  --token "$YUNTA_WORKER_TOKEN" \
  --pool linux-default \
  --max-slots 4 \
  --heartbeat-secs 5
```

## Kubernetes ephemeral environments

In cluster deployments, `K8sEnvManager` constructs typed Kubernetes API resources (`kube` + `k8s-openapi`) for each ephemeral environment: an isolated `Namespace` with `pod-security.kubernetes.io/enforce: restricted`, rootless `Pod` containers (`runAsNonRoot: true`, `allowPrivilegeEscalation: false`, `automountServiceAccountToken: false`, `capabilities.drop: [ALL]`, zero `docker.sock` or `hostPath` mounts), a `Service`, and a default-deny egress `NetworkPolicy` blocking internet, LAN, and cloud metadata access.

## Multi-repository Initiatives and Adoption Level 3

`Initiative` manifests coordinate ordered workflow stages across repositories:

- `yunta initiative check` verifies DAG acyclicity, valid registered `(project_id, workflow)` entries across the server's projects, and that `${stages.<id>.merge_sha}` is only referenced when the upstream stage declares `wait_for: merged` (`pr_opened` exposes only `pr_url` and `head_sha`).
- `yunta initiative start` enforces per-project `runner` authorization across every target project, starts a real child run for each stage that waits for no other, all at the same time, and answers as soon as those runs exist. A stage that finds no place under `limits.parallel_runs`, or no room under the [limit of its project](organizations.md#limit-what-projects-spend), starts in a later round. One that cannot start, or whose run is closed or deleted, fails and says why. An initiative with a failed stage is over once nothing of it works. `yunta initiative resume <id>` tries the failed stages again, and so does starting it once more. The active leader automatically monitors child run outcomes (`pr_opened`, `merged`, `no_changes`) to render `${stages.<id>.*}` inputs and launch downstream stages.
- Upstream `no_changes` outcomes with `on_upstream_no_changes: skip` propagate `skipped` transitively without evaluating skipped placeholders.
- `yunta initiative abort` marks already-merged stages `merged_needs_compensation` and lists their `merge_sha` commits for bounded revert runs.
- **Adoption Level 3 (`selective_auto_merge`)**: requires `policy.adoption_max_level == 3`, active `deployment.status` telemetry (`deployer` token), and at least 30 consecutive clean merged PRs. Any single `rolled_back` deployment immediately demotes Level 3 packs back to Level 2 until manually promoted.

CLI commands:

```bash
yunta work list --workspace checkout
yunta work show <work-id-or-run-id-or-initiative-id>
yunta initiative check rollout.json --workspace checkout
yunta initiative define rollout.json --workspace checkout
yunta initiative start oidc-rollout --workspace checkout --work-item <work-id>
yunta initiative list
yunta initiative pause oidc-rollout
yunta initiative resume oidc-rollout
yunta initiative abort oidc-rollout
yunta deployment status --env production --sha <merge-sha> --outcome deployed
```

[Organize workspaces](workspace-and-knowledge.md) · [Review a queued PR](environments-and-merge-queue.md) · [Recover an interrupted run](recovery.md)
