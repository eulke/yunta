//! Append-only event log, transactional SQLite projections, content-addressed
//! local blob store, outbox, cursors, backups, and forward-only migrations.
//!
//! Its map:
//!
//! - `traits`: Storage traits (`EventStore`, `BlobStore`), projection row types, and [`traits::StoreError`].
//! - `blobs`: Content-addressed local [`blobs::LocalBlobStore`] under `objects/<aa>/<sha256>`.
//! - `migrations`: Numbered forward-only SQL schema migrations with `VACUUM INTO` backups and version gating.
//! - `sqlite`: WAL-mode [`sqlite::SqliteStore`] updating derived tables transactionally and rebuilding projections from the log.

pub mod blobs;
pub mod migrations;
pub mod sqlite;
pub mod traits;
