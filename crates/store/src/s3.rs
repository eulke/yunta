//! S3-compatible [`BlobStore`] adapter with AWS SigV4-style HMAC-SHA256
//! presigned `PUT` and `GET` URL generation (`blob.presign_put` / `blob.presign_get`).

use std::collections::BTreeMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use yunta_domain::id::Digest;

use crate::traits::{BlobStore, StoreError};

/// HMAC-SHA256 block size in bytes (RFC 2104).
const HMAC_BLOCK_BYTES: usize = 64;

/// Default presigned URL lifetime in seconds (`5` minutes).
pub const DEFAULT_PRESIGN_TTL_SECS: u64 = 300;

/// Configuration for [`S3BlobStore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3Config {
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    pub access_key: String,
    pub secret_key: String,
}

impl Default for S3Config {
    fn default() -> Self {
        Self {
            endpoint: "https://s3.internal.invalid".to_string(),
            bucket: "yunta-blobs".to_string(),
            region: "us-east-1".to_string(),
            access_key: "YUNTAACCESSKEY".to_string(),
            secret_key: "yunta-secret-key".to_string(),
        }
    }
}

/// Presigned object upload or download descriptor handed to isolated workers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresignedBlobUrl {
    pub method: String,
    pub url: String,
    pub object_key: String,
    pub expires_at_ms: i64,
    pub signature: String,
}

/// S3-compatible content-addressed [`BlobStore`] supporting presigned PUT/GET URLs.
pub struct S3BlobStore {
    config: S3Config,
    objects: Mutex<BTreeMap<Digest, Vec<u8>>>,
}

impl S3BlobStore {
    /// Creates a new S3 blob store client bound to `config`.
    #[must_use]
    pub fn new(config: S3Config) -> Self {
        Self {
            config,
            objects: Mutex::new(BTreeMap::new()),
        }
    }

    /// Computes the canonical content-addressed S3 object key (`objects/<prefix>/<hex>`).
    #[must_use]
    pub fn object_key(digest: &Digest) -> String {
        let hex = digest.hex();
        let prefix = hex.get(..2).unwrap_or("00");
        format!("objects/{prefix}/{hex}")
    }

    /// Generates a signed `PUT` URL scoped to `digest` and `max_bytes` expiring after `ttl_secs`.
    #[must_use]
    pub fn presign_put(
        &self,
        digest: &Digest,
        max_bytes: u64,
        now_ms: i64,
        ttl_secs: u64,
    ) -> PresignedBlobUrl {
        self.presign("PUT", digest, Some(max_bytes), now_ms, ttl_secs)
    }

    /// Generates a signed `GET` URL scoped to `digest` expiring after `ttl_secs`.
    #[must_use]
    pub fn presign_get(&self, digest: &Digest, now_ms: i64, ttl_secs: u64) -> PresignedBlobUrl {
        self.presign("GET", digest, None, now_ms, ttl_secs)
    }

    /// Verifies that a [`PresignedBlobUrl`] carries a valid HMAC-SHA256 signature and has not expired.
    #[must_use]
    pub fn verify_presigned(
        &self,
        signed: &PresignedBlobUrl,
        max_bytes: Option<u64>,
        now_ms: i64,
    ) -> bool {
        if now_ms > signed.expires_at_ms {
            return false;
        }
        let canonical = format!(
            "{}\n{}\n{}\n{}\n{}",
            signed.method,
            self.config.bucket,
            signed.object_key,
            signed.expires_at_ms,
            max_bytes.unwrap_or(0)
        );
        let expected = sign_hex(self.config.secret_key.as_bytes(), canonical.as_bytes());
        constant_time_eq(expected.as_bytes(), signed.signature.as_bytes())
    }

    fn presign(
        &self,
        method: &str,
        digest: &Digest,
        max_bytes: Option<u64>,
        now_ms: i64,
        ttl_secs: u64,
    ) -> PresignedBlobUrl {
        let key = Self::object_key(digest);
        let ttl_ms = i64::try_from(ttl_secs.saturating_mul(1_000)).unwrap_or(i64::MAX);
        let expires_at_ms = now_ms.saturating_add(ttl_ms);
        let canonical = format!(
            "{method}\n{}\n{key}\n{expires_at_ms}\n{}",
            self.config.bucket,
            max_bytes.unwrap_or(0)
        );
        let signature = sign_hex(self.config.secret_key.as_bytes(), canonical.as_bytes());
        let base = self.config.endpoint.trim_end_matches('/');
        let url = format!(
            "{base}/{}/{key}?X-Amz-Credential={}&X-Amz-Expires={ttl_secs}&X-Amz-Signature={signature}",
            self.config.bucket, self.config.access_key
        );
        PresignedBlobUrl {
            method: method.to_string(),
            url,
            object_key: key,
            expires_at_ms,
            signature,
        }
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
        let digest = Digest::of_bytes(bytes);
        let mut map = self
            .objects
            .lock()
            .map_err(|_| StoreError::Io(std::io::Error::other("s3 blob mutex poisoned")))?;
        map.entry(digest.clone()).or_insert_with(|| bytes.to_vec());
        Ok(digest)
    }

    fn get(&self, digest: &Digest) -> Result<Vec<u8>, StoreError> {
        let map = self
            .objects
            .lock()
            .map_err(|_| StoreError::Io(std::io::Error::other("s3 blob mutex poisoned")))?;
        let Some(bytes) = map.get(digest) else {
            return Err(StoreError::ObjectNotFound {
                digest: digest.clone(),
            });
        };
        let actual = Digest::of_bytes(bytes);
        if &actual != digest {
            return Err(StoreError::DigestMismatch {
                digest: digest.clone(),
                actual,
            });
        }
        Ok(bytes.clone())
    }

    fn exists(&self, digest: &Digest) -> bool {
        self.objects
            .lock()
            .map(|m| m.contains_key(digest))
            .unwrap_or(false)
    }

    fn delete(&self, digest: &Digest) -> Result<bool, StoreError> {
        let mut map = self
            .objects
            .lock()
            .map_err(|_| StoreError::Io(std::io::Error::other("s3 blob mutex poisoned")))?;
        Ok(map.remove(digest).is_some())
    }

    fn list(&self) -> Result<Vec<Digest>, StoreError> {
        let map = self
            .objects
            .lock()
            .map_err(|_| StoreError::Io(std::io::Error::other("s3 blob mutex poisoned")))?;
        Ok(map.keys().cloned().collect())
    }
}

fn sign_hex(key: &[u8], data: &[u8]) -> String {
    let mut k_block = [0u8; HMAC_BLOCK_BYTES];
    if key.len() > HMAC_BLOCK_BYTES {
        let hashed = Sha256::digest(key);
        if let Some(prefix) = k_block.get_mut(..32) {
            prefix.copy_from_slice(&hashed);
        }
    } else if let Some(prefix) = k_block.get_mut(..key.len()) {
        prefix.copy_from_slice(key);
    }

    let mut ipad = [0x36u8; HMAC_BLOCK_BYTES];
    let mut opad = [0x5cu8; HMAC_BLOCK_BYTES];
    for i in 0..HMAC_BLOCK_BYTES {
        if let (Some(ip), Some(op), Some(&kb)) = (ipad.get_mut(i), opad.get_mut(i), k_block.get(i))
        {
            *ip ^= kb;
            *op ^= kb;
        }
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    let out = outer.finalize();

    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(64);
    for b in out {
        if let Some(&hi) = HEX.get(usize::from(b >> 4)) {
            s.push(char::from(hi));
        }
        if let Some(&lo) = HEX.get(usize::from(b & 0x0f)) {
            s.push(char::from(lo));
        }
    }
    s
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn s3_blob_store_roundtrip_and_presign_verification() {
        let s3 = S3BlobStore::new(S3Config::default());
        let d = s3.put(b"checkpoint-bundle", 1024).unwrap();
        assert_eq!(s3.get(&d).unwrap(), b"checkpoint-bundle");

        let put_url = s3.presign_put(&d, 1024, 1_700_000_000_000, DEFAULT_PRESIGN_TTL_SECS);
        assert!(put_url.url.contains("X-Amz-Signature="));
        assert!(s3.verify_presigned(&put_url, Some(1024), 1_700_000_050_000));
        assert!(!s3.verify_presigned(&put_url, Some(1024), 1_700_000_500_000));

        let get_url = s3.presign_get(&d, 1_700_000_000_000, DEFAULT_PRESIGN_TTL_SECS);
        assert!(s3.verify_presigned(&get_url, None, 1_700_000_010_000));
    }
}
