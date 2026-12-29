//! Append-only event log, transactional SQLite and PostgreSQL projections,
//! content-addressed local and S3 blob stores, outbox, cursors, backups, and
//! checksummed forward-only migrations.
//!
//! Its map:
//!
//! - `traits`: Storage traits (`EventStore`, `BlobStore`), projection row types, and [`traits::StoreError`].
//! - `backend`: Unified [`backend::ControlStore`] and [`backend::BlobBackend`] runtime selectors.
//! - `blobs`: Content-addressed local [`blobs::LocalBlobStore`] under `objects/<aa>/<sha256>`.
//! - `s3`: Real S3-compatible [`s3::S3BlobStore`] with AWS SigV4 request signing and presigned `PUT`/`GET` URLs.
//! - `lock`: Per-database exclusive kernel file lock (`<data_dir>/yunta.db.lock`) preventing cross-socket WAL corruption.
//! - `migrations`: Checksummed forward-only SQLite migrations via `rusqlite_migration`, physical schema contract verification, additive drift repair, WAL-clean rollback, and `VACUUM INTO` backups.
//! - `sqlite`: WAL-mode [`sqlite::SqliteStore`] updating derived tables transactionally and rebuilding projections from the log.
//! - `standing`: How a run goes on, as both stores keep it: status, place, nodes at rest and steps that wait.
//! - `server_state`: Durable SQLite persistence for tokens, audit, projects, schedules, webhooks/outbox, run starters, policy bundles, spend buckets, and run snapshots.
//! - `voice`: What the agents of a run said and did, one [`voice::VoiceRecord`] per stretch of prose or tool call. No event holds it.
//! - `spend`: What runs, days and side questions used, as the rows of both backends hold it.
//! - `side_chat`: What each person asked about a run on the side, and what answering used. No event holds it.
//! - `postgres`: Real PostgreSQL Control Store ([`postgres::PostgresStore`], migrations, `pg_try_advisory_lock` leader election, and `LISTEN`/`NOTIFY` pub/sub).

pub mod backend;
pub mod blobs;
pub mod lock;
pub mod migrations;
pub mod postgres;
pub mod s3;
pub mod server_state;
pub mod side_chat;
mod spend;
pub mod sqlite;
mod standing;
pub mod traits;
pub mod voice;
