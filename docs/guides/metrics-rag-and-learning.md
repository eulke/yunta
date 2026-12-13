# Postgres/S3 Storage, Toggleable Metrics, Federated RAG, and Guarded Learning

Yunta scales from a single workstation SQLite daemon to a shared control-plane deployment with PostgreSQL and S3-compatible object storage, opt-in factory metrics, authenticated external RAG sources with deterministic replay, and a guarded continuous learning loop.

## PostgreSQL and S3-compatible storage

In team and cluster deployments, `PostgresStore` (`tokio-postgres` + `deadpool-postgres` + TLS via `rustls`) replaces the local SQLite database while preserving the exact `EventStore` and `BlobStore` invariants:

- Per-run transactional advisory locks (`pg_advisory_xact_lock(hashtextextended(run_id, 0))`) prevent conflicting sequence numbers on the same run without blocking sibling runs.
- Global `public_events.position` and `learning_events.signal_seq` cursors advance monotonically under leader-serialized advisory locks.
- Checksummed forward-only migrations run automatically on startup (both `rusqlite_migration` on SQLite with pre-migration `VACUUM INTO` safety backups and `schema_migrations` serialized via `pg_advisory_lock` on PostgreSQL).
- PostgreSQL `LISTEN` / `NOTIFY` (`yunta_run_events`, `yunta_voice`, `yunta_worker_control`) fans out run updates, ephemeral voice frames, and steer/interrupt signals across stateless API pods.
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

## Toggleable factory metrics

Factory metrics are organized into four quadrants:

- **Flow**: total runs, running/waiting/finished/delivered counts, and median duration.
- **Quality & rework**: total reroutes, open findings, quarantined flaky tests, and clean delivery rate.
- **Harness health**: confined runs, untrusted gated runs, policy refusals, and engine faults.
- **Economics**: weighted tokens, cache read tokens, average weighted tokens per run, and estimated cost in cents.

Organization policy governs metrics monotonically:

- Setting `metrics_allowed: false` disables collection and hides `Capability::Metrics` from `initialize`. Every `metrics.*` RPC returns `refused` with rule `feature_disabled`, and `GET /metrics` returns HTTP `403 Forbidden`.
- `metrics_groups_deny` suppresses individual quadrants (for example `economics`) across both `metrics.summary` and the Health view.
- `actor_attribution_ceiling` caps actor identity visibility (`none`, `team`, `individual`) so metrics never leak individual attribution beyond organization policy.

CLI commands:

```bash
yunta metrics summary
yunta metrics flaky
yunta metrics export
```

## Federated HTTP RAG with deterministic replay

External knowledge bases (`kind: rag`) run strictly inside the Control Plane broker (`RagBroker`) rather than inside confined agent sandboxes:

- **Anti-SSRF**: endpoints targeting cloud metadata (`169.254.169.254` / `fd00:ec2::254`) are unconditionally rejected, and private/loopback ranges require explicit CIDR allowlists.
- **Policy and network gates**: `network: none` runs refuse external RAG calls; `actor_oidc` sources require a human actor; `external_untrusted` sources cannot run inside edit nodes unless `rag_allow_untrusted_with_edit: true`.
- **Redaction and delimiting**: outgoing queries pass through `SecretRedactor` before leaving the host, responses are capped (`top_k <= 20`, score threshold, deduplication, byte caps), and untrusted snippets are wrapped in `<untrusted_rag_chunk>` delimiters.
- **Crash-safe deterministic replay**: successful results (`status: ok`) are persisted in `BlobStore` and keyed by `(run_id, node_path, visit_index, source_id, query_digest)` — never by an ephemeral `StepId`. Resumed runs serve identical chunks from the blob store even when the upstream RAG server is offline, while `timeout` and `error` results are never cached.

## Guarded continuous learning loop

Yunta collects structured learning signals (`run_completed`, `pr_merged_clean`, `pr_merge_repaired`, `pr_human_rework`, `pr_reverted`) and groups them deterministically into clusters before generating any improvement proposal.

Before a proposal can open a **Draft PR**, `check_learning_proposal_guard` verifies every proposed file change:

- Refuses writes under `.git/**` or `spec/**`.
- Refuses any diff that weakens `guards`, `commands`, `silencers`, or `required_sources`, or widens `network`, `permissions`, or `adoption` ceilings.
- Refuses any edit to `applies_when` or `visibility` on a required-source knowledge document.
- Flags edits touching `judges/` with `requires_human_judge_review: true`.

Dismissed proposals enter a `reject_cooldown` so the same cluster is not re-proposed immediately. Operators can also purge learning signals by run (`yunta learning purge-run`) or by actor (`yunta learning purge-actor`).

```bash
yunta learning signals
yunta learning proposals
yunta learning trigger <target-source-id>
yunta learning dismiss <proposal-id> --cooldown-ms 1209600000
yunta learning purge-run <run-id>
yunta learning purge-actor <actor-id>
```
