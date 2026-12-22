# Coordinate workers and repositories

A checkout change may need an API update before the storefront can use it. Define an **initiative** to express that dependency across repositories. A worker pool handles a different concern, where each step runs.

**Example rollout** · API run → API delivery and deployment report → Dependent storefront run

Start with a [team server](server.md) and [shared storage](metrics-rag-and-learning.md). For an existing cluster, go straight to [defining an initiative](#multi-repository-initiatives-and-adoption-level-3).

## Request work from another team

An initiative coordinates projects that the starter can run. Start one with `yunta initiative start rollout --workspace checkout` to require that workspace for every stage. Without a workspace flag, each project needs a single eligible workspace on a managed server. Each stage gets its own run ID. The server checks the stored starter's grants before it launches a dependent stage.

For a private dependency, publish an operation from the owning workspace. For example, add the following entry to the `operations` array of the Payments workspace, which includes the registered `ledger` project. Install the `check-order` workflow there first.

```json
{"name":"reconcile","project":"ledger","workflow":"check-order","consumers":["checkout"]}
```

1. In Checkout, run `yunta work submit checkout "Check order 42" --operation reconcile --project shop --workflow review --key order-42`. The request text goes to Payments. Leave out the project and workflow for a standalone request.
2. In Payments, open **Work → Work items**. A different person with approval access accepts or declines the request. From the CLI, use `yunta work respond <work-id> accept` or `yunta work respond <work-id> decline`.
3. Payments reviews the external input and runs its own workflow. Checkout sees the status. The private project, run ID and artifacts stay with Payments.
4. When the owner run finishes, confirm the Checkout run with `yunta work respond <work-id> start`. A stopped, closed or declined request cannot release the dependent run.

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
- `yunta initiative start` enforces per-project `runner` authorization across every target project and spawns real child runs in each registered repository; the active leader automatically monitors child run outcomes (`pr_opened`, `merged`, `no_changes`) to render `${stages.<id>.*}` inputs and launch downstream stages.
- Upstream `no_changes` outcomes with `on_upstream_no_changes: skip` propagate `skipped` transitively without evaluating skipped placeholders.
- `yunta initiative abort` marks already-merged stages `merged_needs_compensation` and lists their `merge_sha` commits for bounded revert runs.
- **Adoption Level 3 (`selective_auto_merge`)**: requires `policy.adoption_max_level == 3`, active `deployment.status` telemetry (`deployer` token), and at least 30 consecutive clean merged PRs. Any single `rolled_back` deployment immediately demotes Level 3 packs back to Level 2 until manually promoted.

CLI commands:

```bash
yunta initiative check rollout.json
yunta initiative define rollout.json
yunta initiative start oidc-rollout
yunta initiative list
yunta initiative pause oidc-rollout
yunta initiative resume oidc-rollout
yunta initiative abort oidc-rollout
yunta deployment status --env production --sha <merge-sha> --outcome deployed
```

[Review a queued PR](environments-and-merge-queue.md) · [Recover an interrupted run](recovery.md)
