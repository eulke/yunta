//! Append-only event log, transactional SQLite projections, content-addressed
//! local blob store, outbox, cursors, backups, and forward-only migrations.
//!
//! Its map:
//!
//! - `traits`: Storage traits (`EventStore`, `BlobStore`), projection row types, and [`traits::StoreError`].
//! - `blobs`: Content-addressed local [`blobs::LocalBlobStore`] under `objects/<aa>/<sha256>`.
//! - `s3`: S3-compatible [`s3::S3BlobStore`] with HMAC-SHA256 presigned `PUT` and `GET` URLs.
//! - `migrations`: Numbered forward-only SQL schema migrations with `VACUUM INTO` backups and version gating.
//! - `sqlite`: WAL-mode [`sqlite::SqliteStore`] updating derived tables transactionally and rebuilding projections from the log.
//! - `server_state`: Durable SQLite persistence for tokens, audit, projects, schedules, webhooks/outbox, run starters, policy bundles, spend buckets, and run snapshots.
//! - `postgres`: Postgres Control Store ([`postgres::PostgresStore`], DDL schema, and `pg_dump` backup specs).

pub mod blobs;
pub mod migrations;
pub mod postgres;
pub mod s3;
pub mod server_state;
pub mod sqlite;
pub mod traits;
