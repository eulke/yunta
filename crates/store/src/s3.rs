//! Real S3-compatible [`BlobStore`] backed by `reqwest` + official `aws-sigv4`
//! request signing and AWS SigV4 query-parameter presigned `PUT`/`GET` URLs
//! (`blob.presign_put` / `blob.presign_get`).
//!
//! Supports both path-style endpoints (MinIO, local S3-compatible services) and
//! virtual-host-style endpoints (AWS S3).

use std::collections::BTreeSet;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_credential_types::Credentials;
use aws_sigv4::http_request::{
    sign, PayloadChecksumKind, PercentEncodingMode, SignableBody, SignableRequest,
    SignatureLocation, SigningSettings, UriPathNormalizationMode,
};
use aws_sigv4::sign::v4;
use quick_xml::events::Event as XmlEvent;
use quick_xml::Reader as XmlReader;
use serde::{Deserialize, Serialize};
use tokio::runtime::{Builder as RuntimeBuilder, Runtime};
use url::Url;
use yunta_domain::id::Digest;

use crate::traits::{BlobStore, StoreError};

/// Default presigned URL lifetime in seconds (`5` minutes).
pub const DEFAULT_PRESIGN_TTL_SECS: u64 = 300;

/// Maximum permitted presigned URL lifetime in seconds (`15` minutes) for worker transfers.
pub const MAX_PRESIGN_TTL_SECS: u64 = 900;

/// HTTP connect/request timeout in seconds for direct S3 blob operations.
const S3_HTTP_TIMEOUT_SECS: u64 = 60;

/// Number of worker threads dedicated to the internal S3 HTTP bridge runtime.
const S3_IO_WORKER_THREADS: usize = 2;

/// Expected lowercase SHA-256 hex digest length in ASCII characters.
const SHA256_HEX_LEN: usize = 64;

/// Configuration for [`S3BlobStore`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct S3Config {
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    pub access_key: String,
    pub secret_key: String,
    #[serde(default)]
    pub session_token: Option<String>,
    #[serde(default = "default_force_path_style")]
    pub force_path_style: bool,
}

fn default_force_path_style() -> bool {
    true
}

impl Default for S3Config {
    fn default() -> Self {
        Self {
            endpoint: "http://127.0.0.1:9000".to_string(),
            bucket: "yunta-blobs".to_string(),
            region: "us-east-1".to_string(),
            access_key: "minioadmin".to_string(),
            secret_key: "minioadmin".to_string(),
            session_token: None,
            force_path_style: true,
        }
    }
}

/// AWS SigV4 presigned object upload or download descriptor handed to isolated workers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresignedBlobUrl {
    pub method: String,
    pub url: String,
    pub object_key: String,
    pub expires_at_ms: i64,
    pub signature: String,
}

struct S3IoRuntime {
    rt: Option<Runtime>,
}

impl S3IoRuntime {
    fn new() -> Result<Self, StoreError> {
        let rt = RuntimeBuilder::new_multi_thread()
            .worker_threads(S3_IO_WORKER_THREADS)
            .thread_name("yunta-s3-io")
            .enable_all()
            .build()
            .map_err(|e| StoreError::S3(format!("cannot create S3 I/O runtime: {e}")))?;
        Ok(Self { rt: Some(rt) })
    }

    fn block_on_io<F, T>(&self, fut: F) -> Result<T, StoreError>
    where
        F: Future<Output = Result<T, StoreError>> + Send + 'static,
        T: Send + 'static,
    {
        let Some(rt) = self.rt.as_ref() else {
            return Err(StoreError::S3(
                "S3 I/O runtime already shut down".to_string(),
            ));
        };
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let _handle = rt.spawn(async move {
            // best-effort: caller may drop wait receiver if cancelled.
            let _ = tx.send(fut.await);
        });
        yunta_blocking::run(|| rx.recv())
            .map_err(|_| StoreError::S3("S3 I/O task terminated without reply".to_string()))?
    }
    async fn run_async<F, T>(&self, fut: F) -> Result<T, StoreError>
    where
        F: Future<Output = Result<T, StoreError>> + Send + 'static,
        T: Send + 'static,
    {
        let Some(rt) = self.rt.as_ref() else {
            return Err(StoreError::S3(
                "S3 I/O runtime already shut down".to_string(),
            ));
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _handle = rt.spawn(async move {
            // best-effort: caller may drop wait receiver if cancelled.
            let _ = tx.send(fut.await);
        });
        rx.await
            .map_err(|_| StoreError::S3("S3 I/O task terminated without reply".to_string()))?
    }

    fn build_http_client(
        &self,
        http: reqwest::ClientBuilder,
    ) -> Result<reqwest::Client, StoreError> {
        let Some(rt) = self.rt.as_ref() else {
            return Err(StoreError::S3(
                "S3 I/O runtime already shut down".to_string(),
            ));
        };
        let _guard = rt.enter();
        http.timeout(Duration::from_secs(S3_HTTP_TIMEOUT_SECS))
            .no_proxy()
            .build()
            .map_err(|e| StoreError::S3(format!("failed to build S3 HTTP client: {e}")))
    }
}

impl Drop for S3IoRuntime {
    fn drop(&mut self) {
        if let Some(rt) = self.rt.take() {
            rt.shutdown_background();
        }
    }
}

/// Real S3-compatible content-addressed [`BlobStore`] backed by `reqwest` and `aws-sigv4`.
pub struct S3BlobStore {
    config: S3Config,
    http: reqwest::Client,
    io_rt: Arc<S3IoRuntime>,
}

impl S3BlobStore {
    /// Creates a new [`S3BlobStore`] client bound to `config`, validating its endpoint URL.
    /// `http` is a builder that already trusts the roots of its process.
    pub fn new(config: S3Config, http: reqwest::ClientBuilder) -> Result<Self, StoreError> {
        validate_s3_config(&config)?;
        let io_rt = Arc::new(S3IoRuntime::new()?);
        let http = io_rt.build_http_client(http)?;
        Ok(Self {
            config,
            http,
            io_rt,
        })
    }

    /// Returns the active [`S3Config`].
    #[must_use]
    pub fn config(&self) -> &S3Config {
        &self.config
    }

    /// Computes the canonical content-addressed S3 object key (`objects/<prefix>/<hex>`).
    #[must_use]
    pub fn object_key(digest: &Digest) -> String {
        let hex = digest.hex();
        let prefix = hex.get(..2).unwrap_or("00");
        format!("objects/{prefix}/{hex}")
    }

    /// Generates a real AWS SigV4 query-parameter presigned `PUT` URL scoped to `digest`
    /// expiring after `ttl_secs` and signing the exact `content-length` (`exact_bytes`).
    pub fn presign_put(
        &self,
        digest: &Digest,
        exact_bytes: u64,
        now_ms: i64,
        ttl_secs: u64,
    ) -> Result<PresignedBlobUrl, StoreError> {
        if exact_bytes > MAX_S3_BLOB_BYTES {
            return Err(StoreError::ObjectTooLarge {
                size: exact_bytes,
                limit: MAX_S3_BLOB_BYTES,
            });
        }
        self.presign_query("PUT", digest, Some(exact_bytes), now_ms, ttl_secs)
    }

    /// Generates a real AWS SigV4 query-parameter presigned `GET` URL scoped to `digest`
    /// expiring after `ttl_secs`.
    pub fn presign_get(
        &self,
        digest: &Digest,
        now_ms: i64,
        ttl_secs: u64,
    ) -> Result<PresignedBlobUrl, StoreError> {
        self.presign_query("GET", digest, None, now_ms, ttl_secs)
    }

    /// Ensures the configured S3 bucket exists, creating it if absent (useful for S3/MinIO test setup).
    pub async fn ensure_bucket_exists_async(&self) -> Result<(), StoreError> {
        let cfg = self.config.clone();
        let http = self.http.clone();
        self.io_rt
            .run_async(async move {
                let runner = S3RequestRunner { config: cfg, http };
                runner.ensure_bucket_exists().await
            })
            .await
    }

    /// Ensures the configured bucket exists synchronously.
    pub fn ensure_bucket_exists(&self) -> Result<(), StoreError> {
        let cfg = self.config.clone();
        let http = self.http.clone();
        self.io_rt.block_on_io(async move {
            let store_ref = S3RequestRunner { config: cfg, http };
            store_ref.ensure_bucket_exists().await
        })
    }

    /// Asynchronously stores `bytes` under its SHA-256 [`Digest`], enforcing `max_size`.
    pub async fn put_async(&self, bytes: &[u8], max_size: u64) -> Result<Digest, StoreError> {
        let cfg = self.config.clone();
        let http = self.http.clone();
        let payload = bytes.to_vec();
        self.io_rt
            .run_async(async move {
                let runner = S3RequestRunner { config: cfg, http };
                runner.put(&payload, max_size).await
            })
            .await
    }

    /// Asynchronously reads and verifies `digest` from S3.
    pub async fn get_async(&self, digest: &Digest) -> Result<Vec<u8>, StoreError> {
        let cfg = self.config.clone();
        let http = self.http.clone();
        let digest = digest.clone();
        self.io_rt
            .run_async(async move {
                let runner = S3RequestRunner { config: cfg, http };
                runner.get(&digest).await
            })
            .await
    }

    /// Asynchronously checks whether `digest` exists in S3.
    pub async fn exists_async(&self, digest: &Digest) -> Result<bool, StoreError> {
        let cfg = self.config.clone();
        let http = self.http.clone();
        let digest = digest.clone();
        self.io_rt
            .run_async(async move {
                let runner = S3RequestRunner { config: cfg, http };
                runner.exists(&digest).await
            })
            .await
    }

    /// Returns the stored size in bytes for `digest` via S3 `HEAD`, or `None` if absent.
    #[must_use]
    pub fn size(&self, digest: &Digest) -> Option<u64> {
        let cfg = self.config.clone();
        let http = self.http.clone();
        let digest = digest.clone();
        self.io_rt
            .block_on_io(async move {
                let runner = S3RequestRunner { config: cfg, http };
                runner.size(&digest).await
            })
            .ok()
            .flatten()
    }

    /// Asynchronously deletes `digest` from S3 if present.
    pub async fn delete_async(&self, digest: &Digest) -> Result<bool, StoreError> {
        let cfg = self.config.clone();
        let http = self.http.clone();
        let digest = digest.clone();
        self.io_rt
            .run_async(async move {
                let runner = S3RequestRunner { config: cfg, http };
                runner.delete(&digest).await
            })
            .await
    }

    /// Asynchronously lists all stored object digests under `objects/`.
    pub async fn list_async(&self) -> Result<Vec<Digest>, StoreError> {
        let cfg = self.config.clone();
        let http = self.http.clone();
        self.io_rt
            .run_async(async move {
                let runner = S3RequestRunner { config: cfg, http };
                runner.list().await
            })
            .await
    }

    fn presign_query(
        &self,
        method: &str,
        digest: &Digest,
        signed_content_length: Option<u64>,
        now_ms: i64,
        ttl_secs: u64,
    ) -> Result<PresignedBlobUrl, StoreError> {
        let key = Self::object_key(digest);
        let bounded_ttl = ttl_secs.clamp(1, MAX_PRESIGN_TTL_SECS);
        let ttl_ms = i64::try_from(bounded_ttl.saturating_mul(1_000)).unwrap_or(i64::MAX);
        let expires_at_ms = now_ms.saturating_add(ttl_ms);

        let target_url = object_url(&self.config, &key)?;
        let host_header = host_header_value(&target_url)?;
        let sign_time = millis_to_system_time(now_ms);

        let identity = Credentials::new(
            self.config.access_key.clone(),
            self.config.secret_key.clone(),
            self.config.session_token.clone(),
            None,
            "yunta-s3",
        )
        .into();

        let mut settings = SigningSettings::default();
        settings.signature_location = SignatureLocation::QueryParams;
        settings.percent_encoding_mode = PercentEncodingMode::Single;
        settings.uri_path_normalization_mode = UriPathNormalizationMode::Disabled;
        settings.payload_checksum_kind = PayloadChecksumKind::NoHeader;
        settings.expires_in = Some(Duration::from_secs(bounded_ttl));

        let signing_params = v4::SigningParams::builder()
            .identity(&identity)
            .region(&self.config.region)
            .name("s3")
            .time(sign_time)
            .settings(settings)
            .build()
            .map_err(|e| StoreError::S3(format!("sigv4 presign params error: {e}")))?
            .into();

        let content_length_str = signed_content_length.map(|n| n.to_string());
        let mut headers: Vec<(&str, &str)> = Vec::with_capacity(2);
        if let Some(ref cl) = content_length_str {
            headers.push(("content-length", cl.as_str()));
        }
        headers.push(("host", host_header.as_str()));

        let signable = SignableRequest::new(
            method,
            target_url.as_str(),
            headers.into_iter(),
            SignableBody::UnsignedPayload,
        )
        .map_err(|e| StoreError::S3(format!("sigv4 signable request error: {e}")))?;

        let (instructions, signature) = sign(signable, &signing_params)
            .map_err(|e| StoreError::S3(format!("sigv4 presign failed: {e}")))?
            .into_parts();

        let mut req_builder = http::Request::builder()
            .method(method)
            .uri(target_url.as_str())
            .header(http::header::HOST, &host_header);
        if let Some(ref cl) = content_length_str {
            req_builder = req_builder.header(http::header::CONTENT_LENGTH, cl.as_str());
        }
        let mut req = req_builder
            .body(())
            .map_err(|e| StoreError::S3(format!("cannot build presigned http request: {e}")))?;
        instructions.apply_to_request_http1x(&mut req);

        Ok(PresignedBlobUrl {
            method: method.to_string(),
            url: req.uri().to_string(),
            object_key: key,
            expires_at_ms,
            signature,
        })
    }
}

impl BlobStore for S3BlobStore {
    fn put(&self, bytes: &[u8], max_size: u64) -> Result<Digest, StoreError> {
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if size > max_size {
            return Err(StoreError::ObjectTooLarge {
                size,
                limit: max_size,
            });
        }
        let payload = bytes.to_vec();
        let runner = S3RequestRunner {
            config: self.config.clone(),
            http: self.http.clone(),
        };
        self.io_rt
            .block_on_io(async move { runner.put(&payload, max_size).await })
    }

    fn get(&self, digest: &Digest) -> Result<Vec<u8>, StoreError> {
        let dig = digest.clone();
        let runner = S3RequestRunner {
            config: self.config.clone(),
            http: self.http.clone(),
        };
        self.io_rt
            .block_on_io(async move { runner.get(&dig).await })
    }

    fn exists(&self, digest: &Digest) -> bool {
        let dig = digest.clone();
        let runner = S3RequestRunner {
            config: self.config.clone(),
            http: self.http.clone(),
        };
        self.io_rt
            .block_on_io(async move { runner.exists(&dig).await })
            .unwrap_or(false)
    }

    fn delete(&self, digest: &Digest) -> Result<bool, StoreError> {
        let dig = digest.clone();
        let runner = S3RequestRunner {
            config: self.config.clone(),
            http: self.http.clone(),
        };
        self.io_rt
            .block_on_io(async move { runner.delete(&dig).await })
    }

    fn list(&self) -> Result<Vec<Digest>, StoreError> {
        let runner = S3RequestRunner {
            config: self.config.clone(),
            http: self.http.clone(),
        };
        self.io_rt.block_on_io(async move { runner.list().await })
    }
}

/// Maximum S3 object payload size accepted during bounded streaming `GET` reads (64 MiB).
pub const MAX_S3_BLOB_BYTES: u64 = 64 * 1024 * 1024;

struct S3RequestRunner {
    config: S3Config,
    http: reqwest::Client,
}

impl S3RequestRunner {
    async fn ensure_bucket_exists(&self) -> Result<(), StoreError> {
        let url = bucket_url(&self.config, None)?;
        let head_req = build_signed_reqwest(&self.config, &self.http, "HEAD", &url, &[])?;
        let resp = self
            .http
            .execute(head_req)
            .await
            .map_err(|e| StoreError::S3(format!("S3 HEAD bucket failed: {e}")))?;
        if resp.status().is_success() {
            return Ok(());
        }
        let create_body = if self.config.region == "us-east-1" {
            Vec::new()
        } else {
            format!(
                "<CreateBucketConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><LocationConstraint>{}</LocationConstraint></CreateBucketConfiguration>",
                self.config.region
            )
            .into_bytes()
        };
        let put_req = build_signed_reqwest(&self.config, &self.http, "PUT", &url, &create_body)?;
        let create_resp = self
            .http
            .execute(put_req)
            .await
            .map_err(|e| StoreError::S3(format!("S3 CREATE bucket failed: {e}")))?;
        let status = create_resp.status();
        if status.is_success() || status == reqwest::StatusCode::CONFLICT {
            return Ok(());
        }
        let body = create_resp.text().await.unwrap_or_default();
        Err(StoreError::S3(format!(
            "S3 CREATE bucket `{}` returned {status}: {body}",
            self.config.bucket
        )))
    }

    async fn put(&self, bytes: &[u8], max_size: u64) -> Result<Digest, StoreError> {
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if size > max_size {
            return Err(StoreError::ObjectTooLarge {
                size,
                limit: max_size,
            });
        }
        let digest = Digest::of_bytes(bytes);
        let key = S3BlobStore::object_key(&digest);
        let url = object_url(&self.config, &key)?;
        let req = build_signed_reqwest(&self.config, &self.http, "PUT", &url, bytes)?;
        let resp = self
            .http
            .execute(req)
            .await
            .map_err(|e| StoreError::S3(format!("S3 PUT `{key}` failed: {e}")))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(StoreError::S3(format!(
                "S3 PUT `{key}` returned {status}: {body}"
            )));
        }
        Ok(digest)
    }

    async fn get(&self, digest: &Digest) -> Result<Vec<u8>, StoreError> {
        let key = S3BlobStore::object_key(digest);
        let url = object_url(&self.config, &key)?;
        let req = build_signed_reqwest(&self.config, &self.http, "GET", &url, &[])?;
        let mut resp = self
            .http
            .execute(req)
            .await
            .map_err(|e| StoreError::S3(format!("S3 GET `{key}` failed: {e}")))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(StoreError::ObjectNotFound {
                digest: digest.clone(),
            });
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(StoreError::S3(format!(
                "S3 GET `{key}` returned {status}: {body}"
            )));
        }
        if let Some(len) = resp.content_length() {
            if len > MAX_S3_BLOB_BYTES {
                return Err(StoreError::ObjectTooLarge {
                    size: len,
                    limit: MAX_S3_BLOB_BYTES,
                });
            }
        }
        let max_len = usize::try_from(MAX_S3_BLOB_BYTES).unwrap_or(usize::MAX);
        let mut bytes = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| StoreError::S3(format!("S3 GET `{key}` body read failed: {e}")))?
        {
            let next_len = bytes.len().saturating_add(chunk.len());
            if next_len > max_len {
                return Err(StoreError::ObjectTooLarge {
                    size: u64::try_from(next_len).unwrap_or(u64::MAX),
                    limit: MAX_S3_BLOB_BYTES,
                });
            }
            bytes.extend_from_slice(&chunk);
        }
        let actual = Digest::of_bytes(&bytes);
        if &actual != digest {
            return Err(StoreError::DigestMismatch {
                digest: digest.clone(),
                actual,
            });
        }
        Ok(bytes)
    }

    async fn exists(&self, digest: &Digest) -> Result<bool, StoreError> {
        let key = S3BlobStore::object_key(digest);
        let url = object_url(&self.config, &key)?;
        let req = build_signed_reqwest(&self.config, &self.http, "HEAD", &url, &[])?;
        let resp = self
            .http
            .execute(req)
            .await
            .map_err(|e| StoreError::S3(format!("S3 HEAD `{key}` failed: {e}")))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(false);
        }
        if !resp.status().is_success() {
            return Err(StoreError::S3(format!(
                "S3 HEAD `{key}` returned {}",
                resp.status()
            )));
        }
        Ok(true)
    }

    async fn size(&self, digest: &Digest) -> Result<Option<u64>, StoreError> {
        let key = S3BlobStore::object_key(digest);
        let url = object_url(&self.config, &key)?;
        let req = build_signed_reqwest(&self.config, &self.http, "HEAD", &url, &[])?;
        let resp = self
            .http
            .execute(req)
            .await
            .map_err(|e| StoreError::S3(format!("S3 HEAD `{key}` failed: {e}")))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(StoreError::S3(format!(
                "S3 HEAD `{key}` returned {}",
                resp.status()
            )));
        }
        let len = resp
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok());
        Ok(len)
    }

    async fn delete(&self, digest: &Digest) -> Result<bool, StoreError> {
        if !self.exists(digest).await? {
            return Ok(false);
        }
        let key = S3BlobStore::object_key(digest);
        let url = object_url(&self.config, &key)?;
        let req = build_signed_reqwest(&self.config, &self.http, "DELETE", &url, &[])?;
        let resp = self
            .http
            .execute(req)
            .await
            .map_err(|e| StoreError::S3(format!("S3 DELETE `{key}` failed: {e}")))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(false);
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(StoreError::S3(format!(
                "S3 DELETE `{key}` returned {status}: {body}"
            )));
        }
        Ok(true)
    }

    async fn list(&self) -> Result<Vec<Digest>, StoreError> {
        let mut digests = BTreeSet::new();
        let mut continuation: Option<String> = None;
        loop {
            let mut query_pairs = vec![
                ("list-type", "2".to_string()),
                ("prefix", "objects/".to_string()),
            ];
            if let Some(ref token) = continuation {
                query_pairs.push(("continuation-token", token.clone()));
            }
            let mut url = bucket_url(&self.config, None)?;
            {
                let mut pairs = url.query_pairs_mut();
                for (k, v) in &query_pairs {
                    pairs.append_pair(k, v);
                }
            }
            let req = build_signed_reqwest(&self.config, &self.http, "GET", &url, &[])?;
            let resp = self
                .http
                .execute(req)
                .await
                .map_err(|e| StoreError::S3(format!("S3 ListObjects failed: {e}")))?;
            if !resp.status().is_success() {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                return Err(StoreError::S3(format!(
                    "S3 ListObjects returned {status}: {body}"
                )));
            }
            let xml = resp
                .text()
                .await
                .map_err(|e| StoreError::S3(format!("S3 ListObjects body read failed: {e}")))?;
            let page = parse_list_objects_xml(&xml)?;
            for key in page.keys {
                if let Some(digest) = parse_digest_from_object_key(&key) {
                    digests.insert(digest);
                }
            }
            if page.is_truncated && page.next_continuation_token.is_some() {
                continuation = page.next_continuation_token;
            } else {
                break;
            }
        }
        Ok(digests.into_iter().collect())
    }
}

fn validate_s3_config(config: &S3Config) -> Result<(), StoreError> {
    if config.bucket.trim().is_empty() {
        return Err(StoreError::S3("S3 bucket name cannot be empty".to_string()));
    }
    if config.region.trim().is_empty() {
        return Err(StoreError::S3("S3 region cannot be empty".to_string()));
    }
    if config.access_key.trim().is_empty() || config.secret_key.trim().is_empty() {
        return Err(StoreError::S3(
            "S3 access_key and secret_key cannot be empty".to_string(),
        ));
    }
    let parsed = Url::parse(&config.endpoint)
        .map_err(|e| StoreError::S3(format!("invalid S3 endpoint URL: {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(StoreError::S3(format!(
            "unsupported S3 endpoint scheme `{}`",
            parsed.scheme()
        )));
    }
    if parsed.host_str().is_none() {
        return Err(StoreError::S3(
            "S3 endpoint URL must include a host".to_string(),
        ));
    }
    Ok(())
}

fn bucket_url(config: &S3Config, query: Option<&str>) -> Result<Url, StoreError> {
    let mut url = Url::parse(&config.endpoint)
        .map_err(|e| StoreError::S3(format!("invalid S3 endpoint URL: {e}")))?;
    if config.force_path_style {
        let mut segs = url
            .path_segments_mut()
            .map_err(|()| StoreError::S3("S3 endpoint cannot be a base URL".to_string()))?;
        segs.pop_if_empty();
        segs.push(&config.bucket);
    } else {
        let host = url
            .host_str()
            .ok_or_else(|| StoreError::S3("S3 endpoint missing host".to_string()))?
            .to_string();
        url.set_host(Some(&format!("{}.{host}", config.bucket)))
            .map_err(|e| StoreError::S3(format!("invalid virtual-host bucket URL: {e}")))?;
    }
    if let Some(q) = query {
        url.set_query(Some(q));
    }
    Ok(url)
}

fn object_url(config: &S3Config, key: &str) -> Result<Url, StoreError> {
    let mut url = bucket_url(config, None)?;
    {
        let mut segs = url
            .path_segments_mut()
            .map_err(|()| StoreError::S3("S3 endpoint cannot be a base URL".to_string()))?;
        segs.pop_if_empty();
        for seg in key.split('/') {
            if !seg.is_empty() {
                segs.push(seg);
            }
        }
    }
    Ok(url)
}

fn host_header_value(url: &Url) -> Result<String, StoreError> {
    let host = url
        .host_str()
        .ok_or_else(|| StoreError::S3("S3 URL missing host".to_string()))?;
    match url.port() {
        Some(port) => Ok(format!("{host}:{port}")),
        None => Ok(host.to_string()),
    }
}

fn build_signed_reqwest(
    config: &S3Config,
    http_client: &reqwest::Client,
    method: &str,
    url: &Url,
    body: &[u8],
) -> Result<reqwest::Request, StoreError> {
    let host_header = host_header_value(url)?;
    let identity = Credentials::new(
        config.access_key.clone(),
        config.secret_key.clone(),
        config.session_token.clone(),
        None,
        "yunta-s3",
    )
    .into();

    let mut settings = SigningSettings::default();
    settings.signature_location = SignatureLocation::Headers;
    settings.percent_encoding_mode = PercentEncodingMode::Single;
    settings.uri_path_normalization_mode = UriPathNormalizationMode::Disabled;
    settings.payload_checksum_kind = PayloadChecksumKind::XAmzSha256;

    let signing_params = v4::SigningParams::builder()
        .identity(&identity)
        .region(&config.region)
        .name("s3")
        .time(SystemTime::now())
        .settings(settings)
        .build()
        .map_err(|e| StoreError::S3(format!("sigv4 signing params error: {e}")))?
        .into();

    let signable = SignableRequest::new(
        method,
        url.as_str(),
        std::iter::once(("host", host_header.as_str())),
        SignableBody::Bytes(body),
    )
    .map_err(|e| StoreError::S3(format!("sigv4 signable request error: {e}")))?;

    let (instructions, _sig) = sign(signable, &signing_params)
        .map_err(|e| StoreError::S3(format!("sigv4 header signing failed: {e}")))?
        .into_parts();

    let mut http_req = http::Request::builder()
        .method(method)
        .uri(url.as_str())
        .header(http::header::HOST, &host_header)
        .body(())
        .map_err(|e| StoreError::S3(format!("cannot construct http request: {e}")))?;
    instructions.apply_to_request_http1x(&mut http_req);

    let req_method = reqwest::Method::from_bytes(method.as_bytes())
        .map_err(|e| StoreError::S3(format!("invalid HTTP method `{method}`: {e}")))?;
    let mut builder = http_client.request(req_method, http_req.uri().to_string());
    for (name, val) in http_req.headers() {
        if name == http::header::HOST {
            continue;
        }
        builder = builder.header(name.as_str(), val.as_bytes());
    }
    if !body.is_empty() {
        builder = builder.body(body.to_vec());
    }
    builder
        .build()
        .map_err(|e| StoreError::S3(format!("failed to build reqwest S3 request: {e}")))
}

fn millis_to_system_time(now_ms: i64) -> SystemTime {
    if now_ms >= 0 {
        UNIX_EPOCH + Duration::from_millis(u64::try_from(now_ms).unwrap_or(0))
    } else {
        UNIX_EPOCH
    }
}

struct ListObjectsPage {
    keys: Vec<String>,
    is_truncated: bool,
    next_continuation_token: Option<String>,
}

fn parse_list_objects_xml(xml: &str) -> Result<ListObjectsPage, StoreError> {
    let mut reader = XmlReader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut keys = Vec::new();
    let mut is_truncated = false;
    let mut next_continuation_token = None;
    let mut current_tag = String::new();
    let mut current_text = String::new();

    loop {
        match reader.read_event() {
            Ok(XmlEvent::Start(e)) => {
                current_tag = e.name().as_ref().to_string();
                current_text.clear();
            }
            Ok(XmlEvent::Text(text)) => {
                current_text.push_str(text.as_ref());
            }
            Ok(XmlEvent::GeneralRef(entity)) => {
                if let Some(ch) = entity
                    .resolve_char_ref()
                    .map_err(|e| StoreError::S3(format!("invalid S3 XML char ref: {e}")))?
                {
                    current_text.push(ch);
                } else {
                    match entity.as_ref() {
                        "amp" => current_text.push('&'),
                        "lt" => current_text.push('<'),
                        "gt" => current_text.push('>'),
                        "quot" => current_text.push('"'),
                        "apos" => current_text.push('\''),
                        other => {
                            current_text.push('&');
                            current_text.push_str(other);
                            current_text.push(';');
                        }
                    }
                }
            }
            Ok(XmlEvent::End(_)) => {
                let value = current_text.trim().to_string();
                match current_tag.as_str() {
                    "Key" if !value.is_empty() => keys.push(value),
                    "IsTruncated" => is_truncated = value.eq_ignore_ascii_case("true"),
                    "NextContinuationToken" if !value.is_empty() => {
                        next_continuation_token = Some(value);
                    }
                    _ => {}
                }
                current_tag.clear();
                current_text.clear();
            }
            Ok(XmlEvent::Eof) => break,
            Ok(_) => {}
            Err(err) => {
                return Err(StoreError::S3(format!(
                    "failed to parse S3 ListObjects XML: {err}"
                )));
            }
        }
    }

    Ok(ListObjectsPage {
        keys,
        is_truncated,
        next_continuation_token,
    })
}

fn parse_digest_from_object_key(key: &str) -> Option<Digest> {
    let rest = key.strip_prefix("objects/")?;
    let (_prefix, hex) = rest.split_once('/')?;
    if hex.len() != SHA256_HEX_LEN {
        return None;
    }
    Digest::parse(format!("sha256:{hex}")).ok()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// One thread serves both tasks, and the transfer ends when the second has run.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn others_go_on_while_a_blob_travels() {
        let io = S3IoRuntime::new().unwrap();
        let (tell, told) = tokio::sync::oneshot::channel();
        let transfer = tokio::spawn(async move {
            io.block_on_io(async move {
                tokio::time::timeout(std::time::Duration::from_secs(5), told)
                    .await
                    .map_err(|_| StoreError::S3("nobody else ran meanwhile".to_string()))
            })
        });
        tokio::spawn(async move { tell.send(7) });
        assert_eq!(transfer.await.unwrap().unwrap(), Ok(7));
    }

    #[test]
    fn presigned_urls_emit_standard_aws_sigv4_query_parameters() {
        let s3 = S3BlobStore::new(
            S3Config {
                endpoint: "http://127.0.0.1:9000".to_string(),
                bucket: "yunta-blobs".to_string(),
                region: "us-east-1".to_string(),
                access_key: "AKIAEXAMPLE".to_string(),
                secret_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".to_string(),
                session_token: None,
                force_path_style: true,
            },
            reqwest::Client::builder(),
        )
        .unwrap();

        let digest = Digest::of_bytes(b"checkpoint-bundle");
        let put_url = s3
            .presign_put(&digest, 1024, 1_700_000_000_000, DEFAULT_PRESIGN_TTL_SECS)
            .unwrap();
        assert_eq!(put_url.method, "PUT");
        assert!(put_url.url.contains("X-Amz-Algorithm=AWS4-HMAC-SHA256"));
        assert!(put_url
            .url
            .contains("X-Amz-Credential=AKIAEXAMPLE%2F20231114%2Fus-east-1%2Fs3%2Faws4_request"));
        assert!(put_url.url.contains("X-Amz-Date=20231114T221320Z"));
        assert!(put_url.url.contains("X-Amz-Expires=300"));
        assert!(put_url
            .url
            .contains("X-Amz-SignedHeaders=content-length%3Bhost"));
        assert!(put_url.url.contains("X-Amz-Signature="));
        assert_eq!(put_url.signature.len(), 64);
        let empty_digest = Digest::of_bytes(b"");
        let empty_put = s3
            .presign_put(
                &empty_digest,
                0,
                1_700_000_000_000,
                DEFAULT_PRESIGN_TTL_SECS,
            )
            .unwrap();
        assert!(empty_put
            .url
            .contains("X-Amz-SignedHeaders=content-length%3Bhost"));
        assert!(s3
            .presign_put(
                &digest,
                MAX_S3_BLOB_BYTES + 1,
                1_700_000_000_000,
                DEFAULT_PRESIGN_TTL_SECS
            )
            .is_err());

        let get_url = s3
            .presign_get(&digest, 1_700_000_000_000, DEFAULT_PRESIGN_TTL_SECS)
            .unwrap();
        assert_eq!(get_url.method, "GET");
        assert!(get_url.url.contains("X-Amz-SignedHeaders=host"));
        assert_ne!(put_url.signature, get_url.signature);
        assert!(get_url.url.contains("X-Amz-Algorithm=AWS4-HMAC-SHA256"));
    }

    #[test]
    fn virtual_host_style_and_list_xml_parsing_work() {
        let cfg = S3Config {
            endpoint: "https://s3.us-west-2.amazonaws.com".to_string(),
            bucket: "acme-yunta".to_string(),
            region: "us-west-2".to_string(),
            access_key: "AKIAEXAMPLE".to_string(),
            secret_key: "secret".to_string(),
            session_token: None,
            force_path_style: false,
        };
        let d = Digest::of_bytes(b"hello");
        let key = S3BlobStore::object_key(&d);
        let url = object_url(&cfg, &key).unwrap();
        assert_eq!(
            url.host_str(),
            Some("acme-yunta.s3.us-west-2.amazonaws.com")
        );
        assert_eq!(url.path(), format!("/{key}"));

        let xml = format!(
            r#"<ListBucketResult><IsTruncated>true</IsTruncated><NextContinuationToken>tok-2</NextContinuationToken><Contents><Key>{key}</Key></Contents></ListBucketResult>"#
        );
        let page = parse_list_objects_xml(&xml).unwrap();
        assert!(page.is_truncated);
        assert_eq!(page.next_continuation_token.as_deref(), Some("tok-2"));
        assert_eq!(page.keys, vec![key.clone()]);
        assert_eq!(parse_digest_from_object_key(&key), Some(d));
    }
}
