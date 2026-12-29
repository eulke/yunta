# Test and queue a pull request

A change passes on its own branch. Another PR lands before it merges. The queue checks whether the change still meets the requirements on the integration baseline.

**Queue path** · Enqueue the PR → Recheck the candidate → Merge through the forge or request repair → Verify the queue receipt

If a test fails, first compare it with the base. If a repair changes code, inspect the repaired commit and give fresh approval.

## Ephemeral test environments (Compose)

Repositories declare strict allowlisted stacks under `workspace.environments.<name>` rather than arbitrary Compose files:

- **Digest-pinned, approved registries**: every service image must carry a 64-character `@sha256:` digest pin and match `policy.environments_registries_allow` before any pull or container creation occurs.
- **Container engine orchestration and egress isolation**: local and team daemons drive the Docker/Podman API directly (`bollard`), attaching every service to an `internal: true` bridge network with `no-new-privileges:true`, CPU/memory resource limits, and zero host bind-mounts.
- **Concurrency cap, forwarders, and confined seeding**: `limits.parallel_environments` (default `2`) bounds concurrent stacks per host, per-service `EnvEndpoint` forwarders (`yunta sandbox-helper --env-endpoint` inside `--unshare-net` on Linux, `0600` Unix sockets on macOS) expose `YUNTA_ENV_<SERVICE>_HOST`, `YUNTA_ENV_<SERVICE>_PORT`, and `YUNTA_ENV_<SERVICE>_SOCK`, and declared `seed_command` steps run inside OS confinement over the worktree without bind-mounting host paths into containers.
- **Virgin delivery isolation and zero-leak teardown**: provisioning appends `environment_provisioned`, `DeliveryJudge` always provisions a fresh virgin stack isolated from agent sessions, and release appends `environment_released` after removing containers, networks, and temporary forwarder sockets within the 10-second teardown budget. Closing a run takes down the stacks it still has, and its `run_closed` event stands for their release.

## JUnit XML flakiness diagnosis

When a guard emits JUnit XML to `$YUNTA_REPORT`, Yunta classifies failures without weakening red-before-green criteria:

- **Vacuous-subset rejection**: a missing, malformed, or zero-test report — or a non-zero exit with zero failing test cases (`F_head` empty) — is classified as `harness_or_compile_crash` and always blocks red.
- **Preexisting base flake**: only when `F_head` is non-empty and every failing canonical test ID (`testsuite::classname::name`) appears in the union of 3 fresh `base_sha` passes (`F_base`) does Yunta record `flake_diagnosed` (`preexisting_base_flake`) and update `flaky_tests`. Any single new failure in `F_head \ F_base` blocks red.
- **Stability passes and scoped repair**: criteria marked `flake_sensitive: true` run `stability_runs: 3` consecutively (any single failure fails the criterion), and the bundled `yunta/test-coverage` pack strictly confines edits to `scope: test_paths`.

## PR-only Merge Queue and Adoption Level 2

By default (`policy.merge_queue_direct_push_allowed: false`), Yunta never executes a direct `git push` to protected branches (`main`, `master`, `develop`, `release/*`). Queue state lives in `merge_queue_items`, `merge_queue_events`, and `tracked_prs` without mutating finished parent run event logs.

- **`pr_api_strict` (default)**: the active leader reconciles queued items serially under a durable per-project reconcile lock — syncing the PR branch against the target branch via the forge API (pausing in `awaiting_reapproval` whenever `merge_queue.on_stale_approval: require_reapproval` observes a new synced head SHA), checking out the synced ref in an isolated temporary worktree to execute `DeliveryJudge` over the union of current target-branch guards and parent run criteria (with command-level `network`/`secrets` and virgin isolated environments when declared), persisting a `RejudgmentReceipt` in `BlobStore` with a `MergeQueue` GC root, publishing `yunta/verified` bound to that receipt on `pr_head_sha`, and merging strictly via the forge PR API with expected head SHA. Successful merges update clean PR streaks, record post-delivery learning signals, wake webhook deliveries, and broadcast live `merge_queue` updates.
- **`external` and `manual_pr_merge`**: delegate serialization to native forge merge queues or human merges while keeping `yunta/verified` up to date.
- **Unavailable checks** pause the queue item and leave verification unsuccessful. Correct the check environment or deadline, then use `yunta merge-queue resume <item-id>`. A pause consumes no repair allowance.
- **Guarded `yunta/merge-repair`**: on sync conflict or red rejudgment, the reconciler starts a child `yunta/merge-repair` run from the pull request's commit, judged against `guard-baseline-sha`. The item shows as `repairing` while that run goes on, and the queues of other projects go on meanwhile. Once the run delivers a commit, a later round of the queue pushes it to the pull request's branch (`branch-name`). Approving the child run's `approve-repair` gate records durable human approval on the repaired SHA before the PR can merge. An item whose repair delivers nothing goes back to the queue; exhausting `max_repairs` evicts it and posts diagnostics.
- **Adoption Level 2 (`full_evidence`)**: prohibits `unproven` on steps that touch files outside documentation (`**/*.md`, `docs/**`) while permitting inherited criteria on `merge_repair`.

CLI commands:

```bash
yunta merge-queue enqueue --pr 42 --run <run-id> --branch yunta/fix-42 --sha <head-sha>
yunta merge-queue status
yunta merge-queue pause <item-id>
yunta merge-queue resume <item-id>
yunta merge-queue evict <item-id> --reason "superseded"
yunta verify --queue-item <item-id>
```

[Compare test and repair workflows](../gallery.md) · [Look for recurring rework](learning.md) · [Coordinate related releases](cluster-and-initiatives.md)
