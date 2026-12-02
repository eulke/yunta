//! Content hashes and commit ids as the log records them: lowercase hex,
//! parsed once at the frontier. A content hash is what this crate
//! computes over bytes; a commit id is what git or a forge reports. The
//! two types keep them from being swapped, and a value that is not hex
//! is refused with its rule instead of flowing on as text.

use std::borrow::{Borrow, Cow};
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha1::Sha1;
use sha2::{Digest, Sha256};

use crate::ids::{string_id, InvalidId};

const fn is_lower_hex(bytes: &[u8]) -> bool {
    let mut rest = bytes;
    while let Some((byte, tail)) = rest.split_first() {
        if !(byte.is_ascii_digit() || (b'a' <= *byte && *byte <= b'f')) {
            return false;
        }
        rest = tail;
    }
    true
}

/// A SHA-256 is exactly 32 bytes: 64 hex digits, nothing shorter passes
/// for one.
const CONTENT_HASH_RULE: &str = "64 lowercase hex digits, the SHA-256 of the content";

const fn is_content_hash(bytes: &[u8]) -> bool {
    bytes.len() == 64 && is_lower_hex(bytes)
}

/// Git prints an object id abbreviated to no fewer than 7 digits, in
/// full as 40 (SHA-1) or 64 (SHA-256). A commit and a tree are both
/// objects and are named by the same shape, so one rule serves the two
/// types that carry them.
const GIT_OBJECT_RULE: &str = "7 to 64 lowercase hex digits: a git object id, abbreviated or full";

const fn is_git_object(bytes: &[u8]) -> bool {
    bytes.len() >= 7 && bytes.len() <= 64 && is_lower_hex(bytes)
}

string_id!(
    /// The SHA-256 of some content, as `sha256_hex` renders it: the hash
    /// of a manifest, a workflow, an artifact's bytes, a context segment.
    ContentHash, what = "content hash", rule = CONTENT_HASH_RULE, check = is_content_hash
);

string_id!(
    /// A git object id as git or a forge reports it: the commit a run
    /// starts from, the head a review covers, the merge commit an
    /// approval landed as.
    CommitSha, what = "commit sha", rule = GIT_OBJECT_RULE, check = is_git_object
);

string_id!(
    /// The id of a git tree, as `git write-tree` prints it: the state a
    /// unit of work started from, which its own diff is judged against.
    ///
    /// Its own type and not a [`CommitSha`]: a tree is what a commit
    /// points at, and a caller that hands one where the other belongs is
    /// a mistake the compiler catches rather than a diff against the
    /// wrong thing.
    TreeId, what = "tree id", rule = GIT_OBJECT_RULE, check = is_git_object
);

/// One lowercase hex digit for a value below 16.
fn nibble(n: u8) -> char {
    char::from(if n < 10 { b'0' + n } else { b'a' + (n - 10) })
}

fn lower_hex(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        hex.push(nibble(byte >> 4));
        hex.push(nibble(byte & 0x0f));
    }
    hex
}

/// How many hex digits a content hash shows when a surface names one
/// beside something else. Twelve: enough that no two artifacts of one
/// run read as the same object, short enough to scan in a line a person
/// reads.
const ABBREVIATED_DIGITS: usize = 12;

/// What names the algorithm in front of a hash, wherever a hash travels
/// as a value rather than as a field of its own.
const ALGORITHM: &str = "sha256:";

impl ContentHash {
    /// The SHA-256 of `bytes`, hex-encoded: the one way this workspace
    /// produces a content hash, so every hash it records has this shape.
    pub fn sha256(bytes: &[u8]) -> Self {
        Self(Cow::Owned(lower_hex(&Sha256::digest(bytes))))
    }

    /// The hash as a reader meets it in a line about something else:
    /// `sha256:` and the first twelve digits. Prose, not an identifier —
    /// what compares, and what a log records, is the whole value.
    pub fn abbreviated(&self) -> String {
        format!("{ALGORITHM}{}", &self.as_str()[..ABBREVIATED_DIGITS])
    }

    /// The hash as a value that stands for the content itself:
    /// `sha256:` and every digit.
    ///
    /// What a frozen `document` input carries, where the value *is* the
    /// document the run holds — a whole hash, so two contents never
    /// share a value, and an algorithm in front, so a reader can tell
    /// what the digits are.
    pub fn qualified(&self) -> String {
        format!("{ALGORITHM}{self}")
    }
}

/// Incremental SHA-256 hasher producing a [`ContentHash`] over streamed bytes.
#[derive(Debug, Default, Clone)]
pub struct Sha256Hasher(Sha256);

impl Sha256Hasher {
    /// A fresh hasher with no bytes fed yet.
    pub fn new() -> Self {
        Self(Sha256::new())
    }

    /// Feeds `bytes` into the digest.
    pub fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    /// Finalizes the digest as a lowercase-hex [`ContentHash`].
    pub fn finish(self) -> ContentHash {
        ContentHash(Cow::Owned(lower_hex(&self.0.finalize())))
    }
}

impl CommitSha {
    /// A commit id from its raw bytes, hex-encoded — `N` bytes render as
    /// `2 * N` digits, so any length git can print (4 to 32 bytes) is a
    /// valid id by construction. Real ids come from git's output through
    /// `FromStr`; this is for producers that mint ids, such as the mock
    /// forge.
    pub fn from_bytes<const N: usize>(bytes: &[u8; N]) -> Self {
        const {
            assert!(N >= 4 && N <= 32, "a git object id is 4 to 32 bytes");
        }
        Self(Cow::Owned(lower_hex(bytes)))
    }

    /// The id as a reader meets it in a line about something else: the
    /// first twelve digits, or the whole id when git printed a shorter
    /// one. Prose, not an identifier — what compares, and what a lock
    /// records, is the whole value.
    pub fn abbreviated(&self) -> &str {
        let digits = self.as_str();
        &digits[..digits.len().min(ABBREVIATED_DIGITS)]
    }
}

/// Lowercase-hex SHA-256 of raw bytes — what `artifact_accepted` records
/// for an artifact's content, and the name that content is stored under
/// (artifacts are identified by their bytes, never by their format).
pub fn sha256_hex(bytes: &[u8]) -> ContentHash {
    ContentHash::sha256(bytes)
}

/// The id git gives `bytes` as a blob: the SHA-1 of `blob <length>`, a NUL
/// byte and the bytes, in lowercase hex. It is the `sha` the GitHub Contents
/// API reports for a file, so a local copy of the content compares with that
/// report directly.
pub fn git_blob_id(bytes: &[u8]) -> String {
    let mut hasher = Sha1::new();
    hasher.update(format!("blob {}\0", bytes.len()).as_bytes());
    hasher.update(bytes);
    lower_hex(&hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_content_hash_is_exactly_a_sha256() {
        let hash = sha256_hex(b"content");
        assert_eq!(hash.as_str().len(), 64);
        assert_eq!(hash.as_str().parse::<ContentHash>().unwrap(), hash);
        assert!(
            "deadbeef".parse::<ContentHash>().is_err(),
            "too short for a SHA-256"
        );
        assert!(
            format!("sha256:{hash}").parse::<ContentHash>().is_err(),
            "no prefix"
        );
        assert!(
            hash.as_str().to_uppercase().parse::<ContentHash>().is_err(),
            "lowercase only"
        );
    }

    #[test]
    fn an_abbreviated_hash_is_a_prefix_a_person_can_read() {
        let hash = sha256_hex(b"content");
        let short = hash.abbreviated();
        assert_eq!(short, format!("sha256:{}", &hash.as_str()[..12]));
        assert!(hash
            .as_str()
            .starts_with(short.trim_start_matches("sha256:")));
    }

    #[test]
    fn a_qualified_hash_keeps_every_digit_of_the_content_it_names() {
        let hash = sha256_hex(b"content");
        assert_eq!(hash.qualified(), format!("sha256:{hash}"));
        assert_ne!(
            hash.qualified(),
            sha256_hex(b"other content").qualified(),
            "a value that stands for content distinguishes two contents"
        );
    }

    #[test]
    fn a_commit_sha_is_what_git_prints() {
        assert!("deadbeef".parse::<CommitSha>().is_ok(), "an abbreviation");
        assert!("a".repeat(40).parse::<CommitSha>().is_ok(), "a full SHA-1");
        assert!(
            "f".repeat(64).parse::<CommitSha>().is_ok(),
            "a full SHA-256"
        );
        assert!(
            "abcdef".parse::<CommitSha>().is_err(),
            "shorter than git abbreviates"
        );
        assert!(
            "a".repeat(65).parse::<CommitSha>().is_err(),
            "longer than any object id"
        );
        assert!(
            "sha0000000000000000000000000000000000001"
                .parse::<CommitSha>()
                .is_err(),
            "not hex"
        );
        assert_eq!(
            CommitSha::from_bytes(&7u64.to_be_bytes()).as_str(),
            "0000000000000007"
        );
    }

    #[test]
    fn the_empty_blob_has_the_id_git_gives_it() {
        assert_eq!(git_blob_id(b""), "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391");
    }
}
