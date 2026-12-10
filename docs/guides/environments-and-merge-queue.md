# Ephemeral Environments, JUnit Flakiness Diagnosis, and PR-Only Merge Queue

Yunta provisions egress-blocked ephemeral test environments, distinguishes preexisting base flakiness from real regressions using JUnit XML reports, and serializes pull request merges through a protected-branch-safe merge queue with verifiable `RejudgmentReceipt` records.

## Ephemeral test environments (Compose)

Repositories declare strict allowlisted stacks under `workspace.environments.<name>` rather than arbitrary Compose files:

- **Digest-pinned, approved registries**: every service image must carry a 64-character `@sha256:` digest pin and match `policy.environments_registries_allow` before any pull or container creation occurs.
- **Egress blocked by default**: generated Compose manifests attach every service to an `internal: true` bridge network with `no-new-privileges:true`, resource limits, and zero host bind-mounts.
- **Concurrency cap and forwarders**: `limits.parallel_environments` (default `2`) bounds concurrent stacks per host, and per-service `EnvEndpoint` forwarders expose `YUNTA_ENV_<SERVICE>_HOST`, `YUNTA_ENV_<SERVICE>_PORT`, and Unix sockets (`_SOCK` on macOS).
- **Lifecycle audit and zero-leak teardown**: provisioning appends `environment_provisioned`, and release appends `environment_released` after removing containers, volumes, and temporary stack manifests within the 10-second teardown budget.

## JUnit XML flakiness diagnosis

When a guard emits JUnit XML to `$YUNTA_REPORT`, Yunta classifies failures without weakening red-before-green criteria:

- **Vacuous-subset rejection**: a missing, malformed, or zero-test report — or a non-zero exit with zero failing test cases (`F_head` empty) — is classified as `harness_or_compile_crash` and always blocks red.
- **Preexisting base flake**: only when `F_head` is non-empty and every failing canonical test ID (`testsuite::classname::name`) appears in the union of 3 fresh `base_sha` passes (`F_base`) does Yunta record `flake_diagnosed` (`preexisting_base_flake`) and update `flaky_tests`. Any single new failure in `F_head \ F_base` blocks red.
- **Stability passes and scoped repair**: criteria marked `flake_sensitive: true` run `stability_runs: 3` consecutively (any single failure fails the criterion), and the bundled `yunta/test-coverage` pack strictly confines edits to `scope: test_paths`.

## PR-only Merge Queue and Adoption Level 2

By default (`policy.merge_queue_direct_push_allowed: false`), Yunta never executes a direct `git push` to protected branches (`main`, `master`, `develop`, `release/*`). Queue state lives in `merge_queue_items`, `merge_queue_events`, and `tracked_prs` without mutating finished parent run event logs.

- **`pr_api_strict` (default)**: syncs the PR branch against the target branch via the forge API, persists a `RejudgmentReceipt` in `BlobStore` with a `MergeQueue` GC root, publishes `yunta/verified` bound to that receipt on `pr_head_sha`, and merges strictly via the forge PR API with expected head SHA.
- **`external` and `manual_pr_merge`**: delegate serialization to native forge merge queues or human merges while keeping `yunta/verified` up to date.
- **Guarded `yunta/merge-repair`**: repairs conflicts or integration guard failures against `guard_baseline_sha` on the existing PR branch. Whenever a repair modifies any code file, fresh human approval on the repaired SHA is mandatory before the PR can merge; exhausting `max_repairs` evicts the item and posts diagnostics.
- **Adoption Level 2 (`full_evidence`)**: prohibits `unproven` on tasks touching files outside documentation (`**/*.md`, `docs/**`) while permitting inherited criteria on `merge_repair`.

CLI commands:

```bash
yunta merge-queue enqueue --pr 42 --run <run-id> --branch yunta/fix-42 --sha <head-sha>
yunta merge-queue status
yunta merge-queue pause <item-id>
yunta merge-queue resume <item-id>
yunta merge-queue evict <item-id> --reason "superseded"
yunta verify --queue-item <item-id>
```
