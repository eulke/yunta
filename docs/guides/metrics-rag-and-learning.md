# Track rework and manage storage

A team sees more repairs after a change to its review process. Start in **Health**. Select a repository and time range, then check how many runs actually finish. Compare similar workloads before drawing a conclusion from a percentage.

![Health separates Flow, Quality and rework, Harness health, and Cost and economics across recent runs.](../assets/health.png)

## Investigate a change

1. Open **System snapshot** and check **Flow** for delivered versus waiting or failed runs across the selected time range.
2. Check **Quality & rework** for repeat visits, findings, and flaky tests. A repeat visit is one time that a run came back to a step or to a delivery check, after a failure or because the work was sent back. Open linked runs in **Work** to inspect their decisions.
3. Check **Harness health** for confined runs, policy refusals, and engine faults, and **Cost & economics** for what the runs cost at API prices and the tokens they used. Choose **Table** to inspect raw rows.

```bash
yunta metrics summary
yunta metrics flaky
yunta metrics export
```

If the same kind of repair keeps appearing, [inspect learning signals and review a draft](learning.md). If the problem comes from stale guidance, [check the knowledge source](knowledge-sources.md).

## Control access to metrics

- `GET /metrics` requires a valid remote Bearer token (`401 Unauthorized` when missing or invalid) and returns `403 Forbidden` when metrics are disabled by policy or by project opt-out (`metrics.enabled: false` while `policy.metrics_allow_project_opt_out: true`).
- Setting `metrics_allowed: false` disables collection and hides `Capability::Metrics` from `initialize`. Every `metrics.*` RPC returns `refused` with rule `feature_disabled`, and `GET /metrics` returns HTTP `403 Forbidden`.
- `metrics_groups_deny` suppresses individual quadrants (for example `economics` or `quality_rework`) across `metrics.summary`, `metrics.flaky`, and the Health view. `economics` also [hides dollars everywhere else](organizations.md#hide-prices), such as in runs and receipts.
- `actor_attribution_ceiling` caps actor identity visibility (`none`, `team`, `individual`) so metrics never leak individual attribution beyond organization policy.

## PostgreSQL and S3-compatible storage

In team and cluster deployments, `PostgresStore` (`tokio-postgres` + `deadpool-postgres` + TLS via `rustls`) replaces the local SQLite database while preserving the exact `EventStore` and `BlobStore` invariants:

- Per-run transactional advisory locks (`pg_advisory_xact_lock(hashtextextended(run_id, 0))`) prevent conflicting sequence numbers on the same run without blocking sibling runs.
- Global `public_events.position` and `learning_events.signal_seq` cursors advance monotonically under leader-serialized advisory locks.
- Checksummed forward-only migrations are serialized with `pg_advisory_lock` and recorded in `schema_migrations`. A server that finds older projections does not start, and says to run [`yunta migrate --apply`](recovery.md#storage-migrations-and-maintenance-mode) once for all of them.
- PostgreSQL `LISTEN` / `NOTIFY` (`yunta_run_events`, `yunta_voice`, `yunta_worker_control`) fans out run updates, live voice frames, and steer/interrupt signals across stateless API pods.
- `run_snapshots` and `object_refs` (preserving `run`, `ingestion`, and `merge_queue` GC roots separately) keep replay fast and garbage collection safe across crash/restart boundaries.
- `daemon.backup` executes `pg_dump --format=custom` on PostgreSQL profiles (passing passwords strictly through `PGPASSWORD`) and `VACUUM INTO` on SQLite profiles.
- `S3BlobStore` stores content-addressed blobs by SHA-256 digest over AWS SigV4 signed HTTP requests and mints short-lived AWS SigV4 query-parameter presigned `PUT`/`GET` URLs via `blob.presign_put` and `blob.presign_get` so remote workers transfer git bundles and checkpoints without database or object-store credentials. Single-node servers without S3 mint HMAC-SHA256 signed `/blobs/{digest}` URLs with identical expiry, byte-ceiling, and digest verification.

```bash
yunta daemon start \
  --listen 0.0.0.0:8443 \
  --postgres-url postgres://yunta@db.internal:5432/yunta \
  --s3-endpoint https://s3.internal:9000 \
  --s3-bucket yunta-blobs \
  --s3-path-style \
  --leader-id cp-1 \
  --internal-url https://cp-1.internal:8443
```

[Set up a team server](server.md) · [Plan a backup](recovery.md) · [Connect workers](cluster-and-initiatives.md)
