//! Validated domain identifiers, sequence numbers, timestamps, durations, and sizes.
//!
//! No raw `String` crosses a domain boundary as an identifier. Every identifier
//! validates its exact lexical grammar on construction and deserialization.

use std::fmt;
use std::str::FromStr;

use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest as Sha2Digest, Sha256};
use thiserror::Error;

/// Maximum length in characters for workflow-authored kebab-case identifiers.
const MAX_KEBAB_ID_LEN: usize = 48;

/// Exact length of a Crockford Base32 ULID string.
const ULID_LEN: usize = 26;

/// Minimum suffix length accepted by [`RunRef`] short references.
const MIN_RUN_REF_SUFFIX_LEN: usize = 4;

/// Length of the displayed short suffix of a [`RunId`].
const SHORT_RUN_ID_LEN: usize = 6;

/// Exact hex length of a SHA-256 digest payload (64 lowercase hex digits).
const SHA256_HEX_LEN: usize = 64;

/// Reserved workflow node identifiers derived by the engine (`start` and `end`).
const RESERVED_IDS: &[&str] = &["start", "end"];

/// Crockford Base32 alphabet for ULID encoding and validation.
const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Error returned when parsing or validating a domain identifier or scalar.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum IdError {
    /// Identifier violates its lexical grammar or length bound.
    #[error("invalid {kind} `{value}`: {reason}")]
    Invalid {
        /// Type name of the identifier.
        kind: &'static str,
        /// Rejected input string.
        value: String,
        /// Human-readable reason the input was rejected.
        reason: &'static str,
    },
}

fn validate_kebab_id(kind: &'static str, raw: &str, allow_reserved: bool) -> Result<(), IdError> {
    if raw.is_empty() {
        return Err(IdError::Invalid {
            kind,
            value: raw.to_string(),
            reason: "must not be empty",
        });
    }
    if raw.len() > MAX_KEBAB_ID_LEN {
        return Err(IdError::Invalid {
            kind,
            value: raw.to_string(),
            reason: "must be at most 48 characters",
        });
    }
    if !allow_reserved && RESERVED_IDS.contains(&raw) {
        return Err(IdError::Invalid {
            kind,
            value: raw.to_string(),
            reason: "`start` and `end` are reserved",
        });
    }
    let bytes = raw.as_bytes();
    let Some(&first) = bytes.first() else {
        return Err(IdError::Invalid {
            kind,
            value: raw.to_string(),
            reason: "must not be empty",
        });
    };
    if !first.is_ascii_lowercase() {
        return Err(IdError::Invalid {
            kind,
            value: raw.to_string(),
            reason: "must start with a lowercase ASCII letter",
        });
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
    {
        return Err(IdError::Invalid {
            kind,
            value: raw.to_string(),
            reason: "must match `[a-z][a-z0-9-]*`",
        });
    }
    Ok(())
}

fn validate_option_id(raw: &str) -> Result<(), IdError> {
    if raw.is_empty() {
        return Err(IdError::Invalid {
            kind: "OptionId",
            value: raw.to_string(),
            reason: "must not be empty",
        });
    }
    if raw.len() > MAX_KEBAB_ID_LEN {
        return Err(IdError::Invalid {
            kind: "OptionId",
            value: raw.to_string(),
            reason: "must be at most 48 characters",
        });
    }
    if RESERVED_IDS.contains(&raw) {
        return Err(IdError::Invalid {
            kind: "OptionId",
            value: raw.to_string(),
            reason: "`start` and `end` are reserved",
        });
    }
    let bytes = raw.as_bytes();
    let Some(&first) = bytes.first() else {
        return Err(IdError::Invalid {
            kind: "OptionId",
            value: raw.to_string(),
            reason: "must not be empty",
        });
    };
    if !first.is_ascii_lowercase() {
        return Err(IdError::Invalid {
            kind: "OptionId",
            value: raw.to_string(),
            reason: "must start with a lowercase ASCII letter",
        });
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
    {
        return Err(IdError::Invalid {
            kind: "OptionId",
            value: raw.to_string(),
            reason: "must match `[a-z][a-z0-9_-]*`",
        });
    }
    Ok(())
}

fn validate_ulid(kind: &'static str, raw: &str) -> Result<(), IdError> {
    if raw.len() != ULID_LEN {
        return Err(IdError::Invalid {
            kind,
            value: raw.to_string(),
            reason: "must be a 26-character ULID",
        });
    }
    let bytes = raw.as_bytes();
    // First character of a valid 128-bit ULID is at most '7'.
    let Some(&first) = bytes.first() else {
        return Err(IdError::Invalid {
            kind,
            value: raw.to_string(),
            reason: "must not be empty",
        });
    };
    if !(b'0'..=b'7').contains(&first) {
        return Err(IdError::Invalid {
            kind,
            value: raw.to_string(),
            reason: "first ULID character must be in `0..=7`",
        });
    }
    if !bytes.iter().all(|b| CROCKFORD.contains(b)) {
        return Err(IdError::Invalid {
            kind,
            value: raw.to_string(),
            reason: "must use uppercase Crockford Base32 characters",
        });
    }
    Ok(())
}

/// Encodes a 48-bit millisecond timestamp and 80-bit entropy into a 26-character ULID.
pub fn encode_ulid(timestamp_ms: u64, random_low: u128) -> String {
    /// Mask for the 48-bit ULID timestamp field.
    const TS_MASK: u64 = (1u64 << 48) - 1;
    /// Shift placing the 48-bit timestamp in the top bits of a 128-bit ULID.
    const TS_SHIFT: u32 = 80;
    /// Mask for the 80-bit ULID random component.
    const RAND_MASK: u128 = (1u128 << 80) - 1;
    /// Bits per Crockford Base32 character.
    const BITS_PER_CHAR: u32 = 5;
    /// Mask selecting one 5-bit Base32 digit.
    const DIGIT_MASK: u128 = 0x1f;

    let value: u128 = (u128::from(timestamp_ms & TS_MASK) << TS_SHIFT) | (random_low & RAND_MASK);
    let mut chars = [b'0'; ULID_LEN];
    for (idx, slot) in chars.iter_mut().enumerate() {
        let shift = ((ULID_LEN - 1 - idx) as u32) * BITS_PER_CHAR;
        let digit = ((value >> shift) & DIGIT_MASK) as usize;
        if let Some(&ch) = CROCKFORD.get(digit) {
            *slot = ch;
        }
    }
    String::from_utf8_lossy(&chars).into_owned()
}

fn validate_sha256_prefixed(kind: &'static str, raw: &str) -> Result<(), IdError> {
    let Some(hex) = raw.strip_prefix("sha256:") else {
        return Err(IdError::Invalid {
            kind,
            value: raw.to_string(),
            reason: "must start with `sha256:`",
        });
    };
    if hex.len() != SHA256_HEX_LEN
        || !hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(IdError::Invalid {
            kind,
            value: raw.to_string(),
            reason: "must have 64 lowercase hex digits after `sha256:`",
        });
    }
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let hash = Sha256::digest(bytes);
    let mut out = String::with_capacity(SHA256_HEX_LEN);
    for byte in hash {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

macro_rules! define_ulid_id {
    ($name:ident, $doc:expr, $example:expr) => {
        #[doc = $doc]
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, JsonSchema)]
        #[schemars(transparent)]
        pub struct $name(String);

        impl $name {
            /// Parses and validates a ULID string.
            pub fn parse(raw: impl AsRef<str>) -> Result<Self, IdError> {
                let s = raw.as_ref();
                validate_ulid(stringify!($name), s)?;
                Ok(Self(s.to_string()))
            }

            /// Builds a deterministic ULID from timestamp milliseconds and 80-bit entropy.
            pub fn from_parts(timestamp_ms: u64, entropy: u128) -> Self {
                Self(encode_ulid(timestamp_ms, entropy))
            }

            /// Returns the canonical 26-character ULID string.
            pub fn as_str(&self) -> &str {
                &self.0
            }

            /// Returns a deterministic valid example for schemas and tests.
            pub fn example() -> Self {
                Self($example.to_string())
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl FromStr for $name {
            type Err = IdError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Self::parse(s)
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(&self.0)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let raw = String::deserialize(deserializer)?;
                Self::parse(&raw).map_err(serde::de::Error::custom)
            }
        }
    };
}

macro_rules! define_kebab_id {
    ($name:ident, $doc:expr, $allow_reserved:expr, $example:expr) => {
        #[doc = $doc]
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, JsonSchema)]
        #[schemars(transparent)]
        pub struct $name(String);

        impl $name {
            /// Parses and validates a kebab-case identifier (`[a-z][a-z0-9-]*`, max 48 chars).
            pub fn parse(raw: impl AsRef<str>) -> Result<Self, IdError> {
                let s = raw.as_ref();
                validate_kebab_id(stringify!($name), s, $allow_reserved)?;
                Ok(Self(s.to_string()))
            }

            /// Returns the identifier as a string slice.
            pub fn as_str(&self) -> &str {
                &self.0
            }

            /// Returns a deterministic valid example for schemas and tests.
            pub fn example() -> Self {
                Self($example.to_string())
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl FromStr for $name {
            type Err = IdError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Self::parse(s)
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(&self.0)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let raw = String::deserialize(deserializer)?;
                Self::parse(&raw).map_err(serde::de::Error::custom)
            }
        }
    };
}

define_ulid_id!(
    RunId,
    "Unique ULID identifier of a workflow run.",
    "01JABCDEFGHJKMNPQRSTVWXY01"
);
define_ulid_id!(
    SessionId,
    "Unique ULID identifier of an agent session.",
    "01JABCDEFGHJKMNPQRSTVWXY02"
);
define_ulid_id!(
    DecisionId,
    "Unique ULID identifier of a decision waiting on a person or rule.",
    "01JABCDEFGHJKMNPQRSTVWXY03"
);
define_ulid_id!(
    FindingId,
    "Unique ULID identifier of a review finding.",
    "01JABCDEFGHJKMNPQRSTVWXY04"
);
define_ulid_id!(
    LeaseId,
    "Unique ULID identifier of a worktree lease.",
    "01JABCDEFGHJKMNPQRSTVWXY05"
);
define_ulid_id!(
    InitiativeId,
    "Unique ULID identifier of a multi-repository initiative.",
    "01JABCDEFGHJKMNPQRSTVWXY06"
);
define_ulid_id!(
    WorkerId,
    "Unique ULID identifier of a registered worker node.",
    "01JABCDEFGHJKMNPQRSTVWXY07"
);

impl RunId {
    /// Returns the short 6-character suffix shown in CLI, TUI, and branch names.
    pub fn short_id(&self) -> &str {
        let start = self.0.len().saturating_sub(SHORT_RUN_ID_LEN);
        self.0.get(start..).unwrap_or(&self.0)
    }
}

/// User-facing run reference: either a full 26-character [`RunId`] or a suffix of 4+ Base32 characters.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, JsonSchema)]
#[schemars(transparent)]
pub struct RunRef(String);

impl RunRef {
    /// Parses a full ULID or a Crockford Base32 suffix of 4 to 26 characters.
    pub fn parse(raw: impl AsRef<str>) -> Result<Self, IdError> {
        let s = raw.as_ref().to_ascii_uppercase();
        if s.len() < MIN_RUN_REF_SUFFIX_LEN || s.len() > ULID_LEN {
            return Err(IdError::Invalid {
                kind: "RunRef",
                value: raw.as_ref().to_string(),
                reason: "must be 4 to 26 Crockford Base32 characters",
            });
        }
        if !s.bytes().all(|b| CROCKFORD.contains(&b)) {
            return Err(IdError::Invalid {
                kind: "RunRef",
                value: raw.as_ref().to_string(),
                reason: "must use Crockford Base32 characters",
            });
        }
        Ok(Self(s))
    }

    /// Returns whether `run_id` matches this reference (exact match or suffix match).
    pub fn matches(&self, run_id: &RunId) -> bool {
        run_id.as_str().ends_with(&self.0)
    }

    /// Returns the normalized uppercase reference string.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns a valid example reference.
    pub fn example() -> Self {
        Self("VWXY01".to_string())
    }
}

impl fmt::Display for RunRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for RunRef {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for RunRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

define_kebab_id!(
    NodeId,
    "Identifier of a node inside a single workflow file.",
    false,
    "plan"
);
define_kebab_id!(GateId, "Identifier of a gate node.", false, "depth");

/// Identifier of a gate option (`[a-z][a-z0-9_-]*`, including `changes_requested` for external PR gates).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, JsonSchema)]
#[schemars(transparent)]
pub struct OptionId(String);

impl OptionId {
    /// Parses and validates a gate option identifier (`[a-z][a-z0-9_-]*`, max 48 chars).
    pub fn parse(raw: impl AsRef<str>) -> Result<Self, IdError> {
        let s = raw.as_ref();
        validate_option_id(s)?;
        Ok(Self(s.to_string()))
    }

    /// Returns the identifier as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns a deterministic valid example for schemas and tests.
    pub fn example() -> Self {
        Self("approve".to_string())
    }
}

impl fmt::Display for OptionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for OptionId {
    type Err = IdError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl Serialize for OptionId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for OptionId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}
define_kebab_id!(
    TaskId,
    "Identifier of a task inside a tasks document or choice inside a plan.",
    false,
    "add-parser"
);
define_kebab_id!(
    OutputName,
    "Identifier of a typed node output.",
    true,
    "tasks"
);
define_kebab_id!(
    InputName,
    "Identifier of a workflow input.",
    true,
    "request"
);
define_kebab_id!(
    RunnerName,
    "Identifier of a configured runner.",
    true,
    "builder"
);
define_kebab_id!(
    CommandName,
    "Identifier of a configured project command.",
    true,
    "test"
);
define_kebab_id!(
    ProviderId,
    "Identifier of a configured provider.",
    true,
    "claude"
);
define_kebab_id!(
    McpServerName,
    "Identifier of a configured MCP server.",
    true,
    "docs"
);
define_kebab_id!(
    SourceId,
    "Identifier of a federated knowledge source.",
    true,
    "org-standards"
);
define_kebab_id!(
    EnvName,
    "Identifier of an ephemeral environment stack.",
    true,
    "integration"
);
define_kebab_id!(
    RouteId,
    "Identifier of a routing rule.",
    true,
    "default-route"
);
define_kebab_id!(
    StageId,
    "Identifier of a stage in a multi-repository initiative.",
    true,
    "backend"
);

/// Hierarchical path of one or more [`NodeId`] segments joined by `/` (`build/plan`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, JsonSchema)]
#[schemars(transparent)]
pub struct NodePath(String);

impl NodePath {
    /// Parses a `/`-delimited path of validated [`NodeId`] segments.
    pub fn parse(raw: impl AsRef<str>) -> Result<Self, IdError> {
        let s = raw.as_ref();
        if s.is_empty() {
            return Err(IdError::Invalid {
                kind: "NodePath",
                value: s.to_string(),
                reason: "must contain at least one NodeId segment",
            });
        }
        for segment in s.split('/') {
            validate_kebab_id("NodePath", segment, false)?;
        }
        Ok(Self(s.to_string()))
    }

    /// Creates a root [`NodePath`] from a single [`NodeId`].
    pub fn from_node(id: &NodeId) -> Self {
        Self(id.as_str().to_string())
    }

    /// Appends a child [`NodeId`] beneath this `call` node path.
    pub fn join(&self, child: &NodeId) -> Self {
        Self(format!("{}/{}", self.0, child.as_str()))
    }

    /// Number of segments in the path (1 for top-level nodes).
    pub fn depth(&self) -> usize {
        self.0.matches('/').count() + 1
    }

    /// Returns the path string.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns a deterministic example path.
    pub fn example() -> Self {
        Self("build/plan".to_string())
    }
}

impl fmt::Display for NodePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for NodePath {
    type Err = IdError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl Serialize for NodePath {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for NodePath {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Pack identity in `publisher/name` form.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, JsonSchema)]
#[schemars(transparent)]
pub struct PackRef(String);

impl PackRef {
    /// Parses a `publisher/name` pack reference.
    pub fn parse(raw: impl AsRef<str>) -> Result<Self, IdError> {
        let s = raw.as_ref();
        let Some((publisher, name)) = s.split_once('/') else {
            return Err(IdError::Invalid {
                kind: "PackRef",
                value: s.to_string(),
                reason: "must have `publisher/name` form",
            });
        };
        if name.contains('/') {
            return Err(IdError::Invalid {
                kind: "PackRef",
                value: s.to_string(),
                reason: "must have exactly two `/` segments",
            });
        }
        validate_kebab_id("PackRef", publisher, false)?;
        validate_kebab_id("PackRef", name, false)?;
        Ok(Self(s.to_string()))
    }

    /// Returns `(publisher, name)`.
    pub fn parts(&self) -> (&str, &str) {
        self.0.split_once('/').unwrap_or(("", ""))
    }

    /// Returns the string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns an example pack reference.
    pub fn example() -> Self {
        Self("yunta/fragua".to_string())
    }
}

impl fmt::Display for PackRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for PackRef {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for PackRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

macro_rules! define_qualified_name {
    ($name:ident, $doc:expr, $example:expr) => {
        #[doc = $doc]
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, JsonSchema)]
        #[schemars(transparent)]
        pub struct $name(String);

        impl $name {
            /// Parses either a bare `<name>` or a pack-qualified `<publisher>/<name>`.
            pub fn parse(raw: impl AsRef<str>) -> Result<Self, IdError> {
                let s = raw.as_ref();
                if let Some((publisher, item)) = s.split_once('/') {
                    if item.contains('/') {
                        return Err(IdError::Invalid {
                            kind: stringify!($name),
                            value: s.to_string(),
                            reason: "qualified name must have at most two parts",
                        });
                    }
                    validate_kebab_id(stringify!($name), publisher, false)?;
                    validate_kebab_id(stringify!($name), item, false)?;
                } else {
                    validate_kebab_id(stringify!($name), s, false)?;
                }
                Ok(Self(s.to_string()))
            }

            /// Whether this name is qualified with a pack publisher (`publisher/name`).
            pub fn is_qualified(&self) -> bool {
                self.0.contains('/')
            }

            /// Returns the string slice.
            pub fn as_str(&self) -> &str {
                &self.0
            }

            /// Returns an example value.
            pub fn example() -> Self {
                Self($example.to_string())
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl FromStr for $name {
            type Err = IdError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Self::parse(s)
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(&self.0)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let raw = String::deserialize(deserializer)?;
                Self::parse(&raw).map_err(serde::de::Error::custom)
            }
        }
    };
}

define_qualified_name!(
    WorkflowName,
    "Bare project workflow name or pack-qualified `publisher/workflow` name.",
    "yunta/fragua"
);
define_qualified_name!(
    SkillName,
    "Bare project skill name or pack-qualified `publisher/skill` name.",
    "yunta/plan-review"
);

/// Content-addressed SHA-256 object digest (`sha256:<64 hex>`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, JsonSchema)]
#[schemars(transparent)]
pub struct Digest(String);

impl Digest {
    /// Parses a `sha256:<64 lowercase hex>` digest.
    pub fn parse(raw: impl AsRef<str>) -> Result<Self, IdError> {
        let s = raw.as_ref();
        validate_sha256_prefixed("Digest", s)?;
        Ok(Self(s.to_string()))
    }

    /// Computes the SHA-256 digest of `bytes`.
    pub fn of_bytes(bytes: &[u8]) -> Self {
        Self(format!("sha256:{}", sha256_hex(bytes)))
    }

    /// Returns the 64-character hex payload without the `sha256:` prefix.
    pub fn hex(&self) -> &str {
        self.0.strip_prefix("sha256:").unwrap_or(&self.0)
    }

    /// Returns the full `sha256:<hex>` string.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns a deterministic example digest.
    pub fn example() -> Self {
        Self::of_bytes(b"yunta-example-object")
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for Digest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Digest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Stable project identifier derived by hashing the git remote URL (or canonical local path).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, JsonSchema)]
#[schemars(transparent)]
pub struct ProjectId(String);

impl ProjectId {
    /// Parses a `sha256:<64 lowercase hex>` project identifier.
    pub fn parse(raw: impl AsRef<str>) -> Result<Self, IdError> {
        let s = raw.as_ref();
        validate_sha256_prefixed("ProjectId", s)?;
        Ok(Self(s.to_string()))
    }

    /// Derives a stable [`ProjectId`] from a normalized git remote URL or repository path.
    pub fn from_origin(origin: &str) -> Self {
        Self(format!("sha256:{}", sha256_hex(origin.trim().as_bytes())))
    }

    /// Returns the identifier string.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns a deterministic example project identifier.
    pub fn example() -> Self {
        Self::from_origin("https://github.com/eulke/yunta.git")
    }
}

impl fmt::Display for ProjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for ProjectId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for ProjectId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Deterministic SHA-256 deduplication key for inbound work items and incidents.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, JsonSchema)]
#[schemars(transparent)]
pub struct Fingerprint(String);

impl Fingerprint {
    /// Parses a `sha256:<64 lowercase hex>` fingerprint.
    pub fn parse(raw: impl AsRef<str>) -> Result<Self, IdError> {
        let s = raw.as_ref();
        validate_sha256_prefixed("Fingerprint", s)?;
        Ok(Self(s.to_string()))
    }

    /// Computes a fingerprint from canonical bytes.
    pub fn of_bytes(bytes: &[u8]) -> Self {
        Self(format!("sha256:{}", sha256_hex(bytes)))
    }

    /// Returns the string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns an example fingerprint.
    pub fn example() -> Self {
        Self::of_bytes(b"github:eulke/yunta#42")
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for Fingerprint {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Fingerprint {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Environment-variable secret name (`[A-Z][A-Z0-9_]*`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, JsonSchema)]
#[schemars(transparent)]
pub struct SecretName(String);

impl SecretName {
    /// Parses and validates an uppercase environment variable name (`[A-Z][A-Z0-9_]*`).
    pub fn parse(raw: impl AsRef<str>) -> Result<Self, IdError> {
        let s = raw.as_ref();
        let Some(&first) = s.as_bytes().first() else {
            return Err(IdError::Invalid {
                kind: "SecretName",
                value: s.to_string(),
                reason: "must not be empty",
            });
        };
        if !first.is_ascii_uppercase()
            || !s
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        {
            return Err(IdError::Invalid {
                kind: "SecretName",
                value: s.to_string(),
                reason: "must match `[A-Z][A-Z0-9_]*`",
            });
        }
        Ok(Self(s.to_string()))
    }

    /// Returns the string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns an example secret name.
    pub fn example() -> Self {
        Self("ANTHROPIC_AUTH_TOKEN".to_string())
    }
}

impl fmt::Display for SecretName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for SecretName {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for SecretName {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Kind of engine step encoded inside a deterministic [`StepId`].
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum StepKind {
    LeaseTree,
    ReleaseTree,
    ProvisionEnv,
    ReleaseEnv,
    Checkpoint,
    SessionOpen,
    Turn,
    Judge,
    DeliveryJudge,
    Commit,
    Decision,
    Command,
    Hook,
    PullRequest,
    Finish,
}

impl StepKind {
    /// Returns the canonical lowercase token used inside [`StepId`].
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LeaseTree => "lease",
            Self::ReleaseTree => "release",
            Self::ProvisionEnv => "provision-env",
            Self::ReleaseEnv => "release-env",
            Self::Checkpoint => "checkpoint",
            Self::SessionOpen => "session",
            Self::Turn => "turn",
            Self::Judge => "judge",
            Self::DeliveryJudge => "delivery",
            Self::Commit => "commit",
            Self::Decision => "decision",
            Self::Command => "command",
            Self::Hook => "hook",
            Self::PullRequest => "pr",
            Self::Finish => "finish",
        }
    }
}

/// Deterministic idempotency identifier computed by `next` for every step (`YUNTA_STEP` and `Yunta-Step`).
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[schemars(transparent)]
pub struct StepId(String);

impl StepId {
    /// Derives a deterministic [`StepId`] from node path, visit number, optional task, step kind, and ordinal.
    pub fn derive(
        node: &NodePath,
        visit: u32,
        task: Option<&TaskId>,
        kind: StepKind,
        ordinal: u32,
    ) -> Self {
        match task {
            Some(t) => Self(format!(
                "{}@{}:{}:{}:{}",
                node.as_str(),
                visit,
                t.as_str(),
                kind.as_str(),
                ordinal
            )),
            None => Self(format!(
                "{}@{}:{}:{}",
                node.as_str(),
                visit,
                kind.as_str(),
                ordinal
            )),
        }
    }

    /// Derives a run-level [`StepId`] (such as final delivery judgment or run finish).
    pub fn run_level(kind: StepKind, ordinal: u32) -> Self {
        Self(format!("run:{}:{}", kind.as_str(), ordinal))
    }

    /// Returns the canonical step id string.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns an example [`StepId`].
    pub fn example() -> Self {
        Self::derive(&NodePath::example(), 1, None, StepKind::Turn, 1)
    }
}

impl fmt::Display for StepId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Per-run gap-free event sequence number starting at 1.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[schemars(transparent)]
pub struct Seq(u64);

impl Seq {
    /// First event sequence number of a run.
    pub const FIRST: Self = Self(1);

    /// Creates a sequence number (0 is rejected).
    pub fn new(value: u64) -> Result<Self, IdError> {
        if value == 0 {
            return Err(IdError::Invalid {
                kind: "Seq",
                value: "0".to_string(),
                reason: "sequence numbers start at 1",
            });
        }
        Ok(Self(value))
    }

    /// Returns the raw integer value.
    pub fn get(self) -> u64 {
        self.0
    }

    /// Returns the next sequence number.
    pub fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

impl fmt::Display for Seq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Strictly monotonic worker fencing epoch.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[schemars(transparent)]
pub struct LeaseEpoch(pub u64);

/// Strictly monotonic serialized learning signal cursor.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[schemars(transparent)]
pub struct SignalSeq(pub u64);

/// UTC instant stored as milliseconds since Unix epoch (deterministic and WASM-safe).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[schemars(transparent)]
pub struct Timestamp(pub i64);

impl Timestamp {
    /// Creates a timestamp from Unix epoch milliseconds.
    pub fn from_millis(ms: i64) -> Self {
        Self(ms)
    }

    /// Returns Unix epoch milliseconds.
    pub fn as_millis(self) -> i64 {
        self.0
    }

    /// Advances the timestamp by `millis`.
    pub fn saturating_add_millis(self, millis: i64) -> Self {
        Self(self.0.saturating_add(millis))
    }

    /// Deterministic example timestamp (`2026-01-01T00:00:00Z` in epoch ms).
    pub fn example() -> Self {
        /// Milliseconds from 1970-01-01T00:00:00Z to 2026-01-01T00:00:00Z.
        const EXAMPLE_EPOCH_MS: i64 = 1_767_225_600_000;
        Self(EXAMPLE_EPOCH_MS)
    }
}

/// Parsed duration value stored in whole seconds (`30s`, `10m`, `2h`, `7d`).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[schemars(transparent)]
pub struct DurationSpec(pub u64);

impl DurationSpec {
    /// Parses a duration string such as `30s`, `10m`, `2h`, or `7d`.
    pub fn parse(raw: &str) -> Result<Self, IdError> {
        /// Seconds per minute.
        const SECS_PER_MIN: u64 = 60;
        /// Seconds per hour.
        const SECS_PER_HOUR: u64 = 3600;
        /// Seconds per day.
        const SECS_PER_DAY: u64 = 86_400;

        let s = raw.trim();
        let Some((num_str, mult)) = s
            .strip_suffix('s')
            .map(|n| (n, 1u64))
            .or_else(|| s.strip_suffix('m').map(|n| (n, SECS_PER_MIN)))
            .or_else(|| s.strip_suffix('h').map(|n| (n, SECS_PER_HOUR)))
            .or_else(|| s.strip_suffix('d').map(|n| (n, SECS_PER_DAY)))
        else {
            return Err(IdError::Invalid {
                kind: "DurationSpec",
                value: raw.to_string(),
                reason: "must end with `s`, `m`, `h`, or `d`",
            });
        };
        let qty: u64 = num_str.parse().map_err(|_| IdError::Invalid {
            kind: "DurationSpec",
            value: raw.to_string(),
            reason: "must start with a non-negative integer",
        })?;
        qty.checked_mul(mult)
            .map(Self)
            .ok_or_else(|| IdError::Invalid {
                kind: "DurationSpec",
                value: raw.to_string(),
                reason: "duration overflows u64 seconds",
            })
    }

    /// Returns the duration in seconds.
    pub fn as_secs(self) -> u64 {
        self.0
    }
}

/// Parsed byte size (`512KiB`, `4MiB`, `2GiB`, or plain integer bytes).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[schemars(transparent)]
pub struct ByteSize(pub u64);

impl ByteSize {
    /// Parses a byte size string or plain integer byte count.
    pub fn parse(raw: &str) -> Result<Self, IdError> {
        /// Bytes in one kibibyte.
        const KIB: u64 = 1024;
        /// Bytes in one mebibyte.
        const MIB: u64 = 1024 * 1024;
        /// Bytes in one gibibyte.
        const GIB: u64 = 1024 * 1024 * 1024;

        let s = raw.trim();
        let (num_str, mult) = if let Some(n) = s.strip_suffix("GiB") {
            (n, GIB)
        } else if let Some(n) = s.strip_suffix("MiB") {
            (n, MIB)
        } else if let Some(n) = s.strip_suffix("KiB") {
            (n, KIB)
        } else {
            (s, 1u64)
        };
        let qty: u64 = num_str.parse().map_err(|_| IdError::Invalid {
            kind: "ByteSize",
            value: raw.to_string(),
            reason: "must be an integer optionally suffixed with `KiB`, `MiB`, or `GiB`",
        })?;
        qty.checked_mul(mult)
            .map(Self)
            .ok_or_else(|| IdError::Invalid {
                kind: "ByteSize",
                value: raw.to_string(),
                reason: "byte size overflows u64",
            })
    }

    /// Returns the size in bytes.
    pub fn as_bytes(self) -> u64 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifier_validation_accepts_valid_and_rejects_invalid() {
        assert!(NodeId::parse("plan").is_ok());
        assert!(NodeId::parse("fix-findings-2").is_ok());
        assert!(NodeId::parse("start").is_err());
        assert!(NodeId::parse("end").is_err());
        assert!(NodeId::parse("BadCase").is_err());
        assert!(NodeId::parse("a".repeat(49)).is_err());

        assert!(OptionId::parse("approve").is_ok());
        assert!(OptionId::parse("changes_requested").is_ok());
        assert!(OptionId::parse("start").is_err());
        assert!(OptionId::parse("end").is_err());

        let path = NodePath::parse("build/plan").unwrap();
        assert_eq!(path.depth(), 2);
        assert!(NodePath::parse("build/start").is_err());

        let run = RunId::from_parts(1_767_225_600_000, 42);
        assert_eq!(run.as_str().len(), 26);
        let rref = RunRef::parse(run.short_id()).unwrap();
        assert!(rref.matches(&run));
        assert!(RunRef::parse("abc").is_err());

        assert!(PackRef::parse("yunta/fragua").is_ok());
        assert!(PackRef::parse("fragua").is_err());
        assert!(WorkflowName::parse("fragua").is_ok());
        assert!(WorkflowName::parse("yunta/fragua").is_ok());
        assert!(WorkflowName::parse("a/b/c").is_err());

        assert!(SecretName::parse("ANTHROPIC_AUTH_TOKEN").is_ok());
        assert!(SecretName::parse("lowercase").is_err());

        assert_eq!(DurationSpec::parse("10m").unwrap().as_secs(), 600);
        assert_eq!(ByteSize::parse("4MiB").unwrap().as_bytes(), 4 * 1024 * 1024);
    }
}
