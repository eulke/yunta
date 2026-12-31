//! Validated domain identifiers, sequence numbers, timestamps, durations, and sizes.
//!
//! No raw `String` crosses a domain boundary as an identifier. Every identifier
//! validates its exact lexical grammar on construction and deserialization.

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest as Sha2Digest, Sha256};
use thiserror::Error;
use ulid::Ulid;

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

/// Words that follow the grammar of an identifier and still cannot be one, and why.
struct Reserved {
    words: &'static [&'static str],
    reason: &'static str,
}

const NOTHING_RESERVED: Reserved = Reserved {
    words: &[],
    reason: "",
};

/// The two nodes the engine derives for every workflow.
const GRAPH_ENDS: Reserved = Reserved {
    words: &["start", "end"],
    reason: "`start` and `end` are reserved",
};

/// The one source of work that is not a bridge.
const YUNTA_ITSELF: Reserved = Reserved {
    words: &["workspace"],
    reason: "`workspace` is what people write in Yunta, not a bridge",
};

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
    /// The value follows its grammar but is larger than its type holds. Not `Invalid`: the
    /// text is well formed, so a caller can say the amount is too large instead of malformed.
    #[error("invalid {kind} `{value}`: larger than the most it holds")]
    TooLarge {
        /// Type name of the value.
        kind: &'static str,
        /// Rejected input string.
        value: String,
    },
}

/// Why `raw` is not a kebab-case identifier, and `None` when it is one.
const fn not_kebab(raw: &str) -> Option<&'static str> {
    let [first, rest @ ..] = raw.as_bytes() else {
        return Some("must not be empty");
    };
    if raw.len() > MAX_KEBAB_ID_LEN {
        return Some("must be at most 48 characters");
    }
    if !first.is_ascii_lowercase() {
        return Some("must start with a lowercase ASCII letter");
    }
    let mut rest = rest;
    while let [byte, after @ ..] = rest {
        if !matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-') {
            return Some("must match `[a-z][a-z0-9-]*`");
        }
        rest = after;
    }
    None
}

fn validate_kebab_id(kind: &'static str, raw: &str, reserved: &Reserved) -> Result<(), IdError> {
    let is_reserved = reserved.words.contains(&raw);
    let refused = is_reserved.then_some(reserved.reason);
    match refused.or(not_kebab(raw)) {
        None => Ok(()),
        Some(reason) => Err(IdError::Invalid {
            kind,
            value: raw.to_string(),
            reason,
        }),
    }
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
    if GRAPH_ENDS.words.contains(&raw) {
        return Err(IdError::Invalid {
            kind: "OptionId",
            value: raw.to_string(),
            reason: GRAPH_ENDS.reason,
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
    let parsed = Ulid::from_string(raw).map_err(|_| IdError::Invalid {
        kind,
        value: raw.to_string(),
        reason: "must be a valid 26-character Crockford Base32 ULID",
    })?;
    if parsed.to_string() != raw {
        return Err(IdError::Invalid {
            kind,
            value: raw.to_string(),
            reason: "must use canonical uppercase Crockford Base32 characters",
        });
    }
    Ok(())
}

/// Encodes a 48-bit millisecond timestamp and 80-bit entropy into a 26-character ULID.
pub fn encode_ulid(timestamp_ms: u64, random_low: u128) -> String {
    Ulid::from_parts(timestamp_ms, random_low).to_string()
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
    const_hex::encode(Sha256::digest(bytes))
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
    ($name:ident, $doc:expr, $reserved:expr, $example:expr) => {
        #[doc = $doc]
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, JsonSchema)]
        #[schemars(transparent)]
        pub struct $name(Cow<'static, str>);

        impl $name {
            /// Parses and validates a kebab-case identifier (`[a-z][a-z0-9-]*`, max 48 chars).
            pub fn parse(raw: impl AsRef<str>) -> Result<Self, IdError> {
                let s = raw.as_ref();
                validate_kebab_id(stringify!($name), s, &$reserved)?;
                Ok(Self(Cow::Owned(s.to_owned())))
            }

            /// Returns the identifier as a string slice.
            pub fn as_str(&self) -> &str {
                &self.0
            }

            /// Returns a deterministic valid example for schemas and tests.
            pub fn example() -> Self {
                Self(Cow::Borrowed($example))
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

impl SessionId {
    /// When the session opened, which its ID begins with.
    #[must_use]
    pub fn opened_at(&self) -> Timestamp {
        let ms = Ulid::from_string(&self.0).map_or(0, |id| id.timestamp_ms());
        Timestamp::from_millis(i64::try_from(ms).unwrap_or(i64::MAX))
    }
}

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

/// Result of resolving a [`RunRef`] against candidate [`RunId`] values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunRefMatch {
    /// Exactly one run matched the reference.
    Unique(RunId),
    /// No run matched the reference.
    NotFound,
    /// Two or more runs matched the suffix (sorted in canonical ULID order).
    Ambiguous(Vec<RunId>),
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
        let padded = format!("{s:0>ULID_LEN$}");
        let valid = Ulid::from_string(&padded)
            .ok()
            .is_some_and(|u| u.to_string() == padded);
        if !valid {
            return Err(IdError::Invalid {
                kind: "RunRef",
                value: raw.as_ref().to_string(),
                reason: "must use Crockford Base32 characters",
            });
        }
        Ok(Self(s))
    }

    /// Returns whether this reference is already a complete 26-character [`RunId`].
    #[must_use]
    pub fn is_full(&self) -> bool {
        self.0.len() == ULID_LEN
    }

    /// Converts this reference directly into a [`RunId`] when it is a full 26-character ULID.
    #[must_use]
    pub fn as_full_run_id(&self) -> Option<RunId> {
        if self.is_full() {
            RunId::parse(&self.0).ok()
        } else {
            None
        }
    }

    /// Returns whether `run_id` matches this reference (exact match or suffix match).
    pub fn matches(&self, run_id: &RunId) -> bool {
        run_id.as_str().ends_with(&self.0)
    }

    /// Resolves this reference against `candidates`, failing closed whenever more than one run matches.
    #[must_use]
    pub fn resolve_unique(&self, candidates: impl IntoIterator<Item = RunId>) -> RunRefMatch {
        let mut matched: Vec<RunId> = candidates
            .into_iter()
            .filter(|id| self.matches(id))
            .collect();
        matched.sort();
        matched.dedup();
        match matched.len() {
            0 => RunRefMatch::NotFound,
            1 => RunRefMatch::Unique(matched.remove(0)),
            _ => RunRefMatch::Ambiguous(matched),
        }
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

impl FromStr for RunRef {
    type Err = IdError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl From<RunId> for RunRef {
    fn from(id: RunId) -> Self {
        Self(id.0)
    }
}

impl From<&RunId> for RunRef {
    fn from(id: &RunId) -> Self {
        Self(id.0.clone())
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
    GRAPH_ENDS,
    "plan"
);
define_kebab_id!(GateId, "Identifier of a gate node.", GRAPH_ENDS, "depth");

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
    "Identifier of a step or a choice inside a plan, and of a task inside a spec.",
    GRAPH_ENDS,
    "add-parser"
);
define_kebab_id!(
    OutputName,
    "Identifier of a typed node output.",
    NOTHING_RESERVED,
    "tasks"
);
define_kebab_id!(
    InputName,
    "Identifier of a workflow input.",
    NOTHING_RESERVED,
    "request"
);
define_kebab_id!(
    AgentName,
    "Name of a workflow role, a reviewer seat or a configured agent profile.",
    NOTHING_RESERVED,
    "builder"
);
define_kebab_id!(
    CommandName,
    "Identifier of a configured project command.",
    NOTHING_RESERVED,
    "test"
);
define_kebab_id!(
    ProviderId,
    "Identifier of a configured provider.",
    NOTHING_RESERVED,
    "claude"
);
define_kebab_id!(
    McpServerName,
    "Identifier of a configured MCP server.",
    NOTHING_RESERVED,
    "docs"
);
define_kebab_id!(
    SourceId,
    "Identifier of a federated knowledge source.",
    NOTHING_RESERVED,
    "org-standards"
);
define_kebab_id!(
    EnvName,
    "Identifier of an ephemeral environment stack.",
    NOTHING_RESERVED,
    "integration"
);
define_kebab_id!(
    RouteId,
    "Identifier of a routing rule.",
    NOTHING_RESERVED,
    "default-route"
);
define_kebab_id!(
    BridgeName,
    "Name of a bridge, the program that connects a tool to Yunta, and of every work item it brings.",
    YUNTA_ITSELF,
    "tracker"
);
define_kebab_id!(
    FactName,
    "Name of a fact a bridge says of a work item, such as the `repository` it is in.",
    NOTHING_RESERVED,
    "repository"
);

impl FactName {
    /// A name that the code of a bridge says, checked when it is compiled:
    ///
    /// ```
    /// # use yunta_domain::id::FactName;
    /// const REPOSITORY: FactName = FactName::from_static("repository");
    /// ```
    ///
    /// ```compile_fail
    /// # use yunta_domain::id::FactName;
    /// const REPOSITORY: FactName = FactName::from_static("Repository");
    /// ```
    #[must_use]
    pub const fn from_static(name: &'static str) -> Self {
        assert!(not_kebab(name).is_none(), "a fact has a kebab-case name");
        Self(Cow::Borrowed(name))
    }
}

define_kebab_id!(
    StageId,
    "Identifier of a stage in a multi-repository initiative.",
    NOTHING_RESERVED,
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
            validate_kebab_id("NodePath", segment, &GRAPH_ENDS)?;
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

    /// Appends a child [`NodePath`] beneath this `call` node path.
    pub fn join_path(&self, suffix: &NodePath) -> Self {
        Self(format!("{}/{}", self.0, suffix.0))
    }

    /// Returns the final [`NodeId`] segment of this path.
    pub fn leaf(&self) -> NodeId {
        let seg = self.0.rsplit('/').next().unwrap_or(self.0.as_str());
        NodeId::parse(seg).unwrap_or_else(|_| NodeId::example())
    }

    /// Returns the enclosing `call` node path, or `None` for a top-level node.
    pub fn parent(&self) -> Option<Self> {
        let (prefix, _) = self.0.rsplit_once('/')?;
        Some(Self(prefix.to_string()))
    }

    /// Strips `prefix` and its `/` separator when this path is a strict descendant of `prefix`.
    pub fn strip_prefix(&self, prefix: &Self) -> Option<Self> {
        let rest = self.0.strip_prefix(prefix.0.as_str())?.strip_prefix('/')?;
        if rest.is_empty() {
            return None;
        }
        Some(Self(rest.to_string()))
    }

    /// Number of segments in the path (1 for top-level nodes).
    pub fn depth(&self) -> usize {
        self.0.matches('/').count() + 1
    }

    /// Returns the path string.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Where what fails at the end of a run is told. The checks there judge the whole run and
    /// belong to no step.
    pub fn delivery() -> Self {
        Self("delivery".to_string())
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
        validate_kebab_id("PackRef", publisher, &GRAPH_ENDS)?;
        validate_kebab_id("PackRef", name, &GRAPH_ENDS)?;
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
                    validate_kebab_id(stringify!($name), publisher, &GRAPH_ENDS)?;
                    validate_kebab_id(stringify!($name), item, &GRAPH_ENDS)?;
                } else {
                    validate_kebab_id(stringify!($name), s, &GRAPH_ENDS)?;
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
        Self::from_origin("https://git.example/eulke/yunta.git")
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
        Self::of_bytes(b"tracker:acme/shop#42")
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
    Call,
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
            Self::Call => "call",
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

    /// Prefixes a child-relative node [`StepId`] with its enclosing `call_path`, preserving
    /// its monotonically derived visit number, task id, step kind, and ordinal.
    pub fn with_call_prefix(&self, call_path: &NodePath) -> Self {
        Self(format!("{}/{}", call_path.as_str(), self.0))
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

/// Seconds per minute for whole-second duration conversion.
pub(crate) const SECS_PER_MINUTE: u64 = 60;
/// Seconds per hour for whole-second duration conversion.
pub(crate) const SECS_PER_HOUR: u64 = 3_600;
/// Seconds per fixed 24-hour day for whole-second duration conversion.
pub const SECS_PER_DAY: u64 = 86_400;

impl DurationSpec {
    /// Parses a non-negative whole-second duration string such as `30s`, `10m`,
    /// `1h 30m`, or `7d` using fixed-length units (`s`, `m`, `h`, `d`).
    pub fn parse(raw: &str) -> Result<Self, IdError> {
        let s = raw.trim();
        if s.is_empty() || s.starts_with('-') || s.starts_with('+') {
            return Err(IdError::Invalid {
                kind: "DurationSpec",
                value: raw.to_string(),
                reason: "duration must be non-negative",
            });
        }
        let bytes = s.as_bytes();
        let mut i = 0;
        let mut total: u64 = 0;
        let mut saw_part = false;
        while i < bytes.len() {
            while bytes.get(i).is_some_and(u8::is_ascii_whitespace) {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            let num_start = i;
            while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                i += 1;
            }
            if i == num_start {
                return Err(IdError::Invalid {
                    kind: "DurationSpec",
                    value: raw.to_string(),
                    reason: "must be a non-negative duration with unit suffix (`s`, `m`, `h`, `d`)",
                });
            }
            let amount: u64 = s[num_start..i].parse().map_err(|_| IdError::TooLarge {
                kind: "DurationSpec",
                value: raw.to_string(),
            })?;
            while bytes.get(i).is_some_and(u8::is_ascii_whitespace) {
                i += 1;
            }
            let unit_start = i;
            while bytes.get(i).is_some_and(u8::is_ascii_alphabetic) {
                i += 1;
            }
            if i == unit_start {
                return Err(IdError::Invalid {
                    kind: "DurationSpec",
                    value: raw.to_string(),
                    reason: "must be a non-negative duration with unit suffix (`s`, `m`, `h`, `d`)",
                });
            }
            let unit = &s[unit_start..i];
            if unit == "M" {
                return Err(IdError::Invalid {
                    kind: "DurationSpec",
                    value: raw.to_string(),
                    reason:
                        "duration must use fixed-length whole-second units (`s`, `m`, `h`, `d`)",
                });
            }
            let mult = match unit.to_ascii_lowercase().as_str() {
                "s" | "sec" | "secs" | "second" | "seconds" => 1u64,
                "m" | "min" | "mins" | "minute" | "minutes" => SECS_PER_MINUTE,
                "h" | "hr" | "hrs" | "hour" | "hours" => SECS_PER_HOUR,
                "d" | "day" | "days" => SECS_PER_DAY,
                _ => {
                    return Err(IdError::Invalid {
                        kind: "DurationSpec",
                        value: raw.to_string(),
                        reason:
                            "duration must use fixed-length whole-second units (`s`, `m`, `h`, `d`)",
                    });
                }
            };
            let part_secs = amount.checked_mul(mult).ok_or_else(|| IdError::TooLarge {
                kind: "DurationSpec",
                value: raw.to_string(),
            })?;
            total = total
                .checked_add(part_secs)
                .ok_or_else(|| IdError::TooLarge {
                    kind: "DurationSpec",
                    value: raw.to_string(),
                })?;
            saw_part = true;
        }
        if !saw_part {
            return Err(IdError::Invalid {
                kind: "DurationSpec",
                value: raw.to_string(),
                reason: "must be a non-negative duration with unit suffix (`s`, `m`, `h`, `d`)",
            });
        }
        Ok(Self(total))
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
    /// Parses a byte size string or plain integer byte count using `bytesize`.
    pub fn parse(raw: &str) -> Result<Self, IdError> {
        let s = raw.trim();
        if s.is_empty() || s.starts_with('-') {
            return Err(IdError::Invalid {
                kind: "ByteSize",
                value: raw.to_string(),
                reason:
                    "must be a non-negative integer optionally suffixed with `KiB`, `MiB`, or `GiB`",
            });
        }
        let parsed: bytesize::ByteSize = s.parse().map_err(|_| IdError::Invalid {
            kind: "ByteSize",
            value: raw.to_string(),
            reason: "must be an integer optionally suffixed with `KiB`, `MiB`, or `GiB`",
        })?;
        let val = parsed.as_u64();
        // `bytesize::ByteSize::from_str` saturates overflowing inputs to `u64::MAX`.
        // Since `u64::MAX` is indivisible by 1000 and 1024, only an exact bare or
        // `B`-suffixed `u64::MAX` string can legitimately produce it.
        if val == u64::MAX {
            let num_part = s
                .strip_suffix('B')
                .or_else(|| s.strip_suffix('b'))
                .unwrap_or(s)
                .trim();
            if num_part.parse::<u64>().ok() != Some(u64::MAX) {
                return Err(IdError::TooLarge {
                    kind: "ByteSize",
                    value: raw.to_string(),
                });
            }
        }
        Ok(Self(val))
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

        assert!(BridgeName::parse("tracker").is_ok());
        assert!(BridgeName::parse("Tracker").is_err());
        assert!(
            BridgeName::parse("workspace").is_err(),
            "that word on a work item says that somebody wrote it in Yunta"
        );

        assert!(OptionId::parse("approve").is_ok());
        assert!(OptionId::parse("changes_requested").is_ok());
        assert!(OptionId::parse("start").is_err());
        assert!(OptionId::parse("end").is_err());

        let path = NodePath::parse("build/plan").unwrap();
        assert_eq!(path.depth(), 2);
        assert!(NodePath::parse("build/start").is_err());

        let run = RunId::from_parts(1_767_225_600_000, 42);
        assert_eq!(run.as_str().len(), 26);
        assert_eq!(run.short_id().len(), 6);
        assert!(run.as_str().ends_with(run.short_id()));
        let rref = RunRef::parse(run.short_id()).unwrap();
        assert!(rref.matches(&run));
        assert!(!rref.is_full());
        assert_eq!(rref.as_full_run_id(), None);
        assert_eq!(RunRef::from(&run).as_full_run_id().as_ref(), Some(&run));
        assert!(RunRef::parse("abc").is_err());

        // Same timestamp prefix -> different trailing suffixes resolve uniquely.
        let run_a = RunId::from_parts(1_767_225_600_000, 1);
        let run_b = RunId::from_parts(1_767_225_600_000, 2);
        assert_eq!(&run_a.as_str()[..10], &run_b.as_str()[..10]);
        assert_ne!(run_a.short_id(), run_b.short_id());
        let ref_a = RunRef::parse(run_a.short_id().to_ascii_lowercase()).unwrap();
        assert_eq!(
            ref_a.resolve_unique([run_a.clone(), run_b.clone()]),
            RunRefMatch::Unique(run_a.clone())
        );

        // Two runs sharing the same trailing suffix must fail closed as Ambiguous.
        let run_c = RunId::from_parts(1_767_225_600_001, 1);
        assert_eq!(run_a.short_id(), run_c.short_id());
        assert_eq!(
            ref_a.resolve_unique([run_c.clone(), run_a.clone()]),
            RunRefMatch::Ambiguous(vec![run_a, run_c])
        );
        assert_eq!(
            RunRef::parse("ZZZZ99").unwrap().resolve_unique([run_b]),
            RunRefMatch::NotFound
        );

        assert!(PackRef::parse("yunta/fragua").is_ok());
        assert!(PackRef::parse("fragua").is_err());
        assert!(WorkflowName::parse("fragua").is_ok());
        assert!(WorkflowName::parse("yunta/fragua").is_ok());
        assert!(WorkflowName::parse("a/b/c").is_err());

        assert!(SecretName::parse("ANTHROPIC_AUTH_TOKEN").is_ok());
        assert!(SecretName::parse("lowercase").is_err());

        assert_eq!(DurationSpec::parse("0s").unwrap().as_secs(), 0);
        assert_eq!(DurationSpec::parse("10m").unwrap().as_secs(), 600);
        assert_eq!(DurationSpec::parse("1day").unwrap().as_secs(), 86_400);
        assert_eq!(DurationSpec::parse("7days").unwrap().as_secs(), 604_800);
        assert_eq!(DurationSpec::parse("1h 30m").unwrap().as_secs(), 5_400);
        assert_eq!(DurationSpec::parse("1h30m").unwrap().as_secs(), 5_400);
        assert_eq!(
            DurationSpec::parse("2 days 3 hr 4 sec").unwrap().as_secs(),
            183_604
        );
        assert!(DurationSpec::parse("").is_err());
        assert!(DurationSpec::parse("30").is_err());
        assert!(DurationSpec::parse("+5s").is_err());
        assert!(DurationSpec::parse("-5s").is_err());
        assert!(DurationSpec::parse("1.5s").is_err());
        assert!(DurationSpec::parse("10m 5").is_err());
        assert!(DurationSpec::parse("999999999999999999d").is_err());
        assert!(DurationSpec::parse("0ms").is_err());
        assert!(DurationSpec::parse("500ms").is_err());
        assert!(DurationSpec::parse("1000ms").is_err());
        assert!(DurationSpec::parse("1w").is_err());
        assert!(DurationSpec::parse("1M").is_err());
        assert!(DurationSpec::parse("1mo").is_err());
        assert!(DurationSpec::parse("1y").is_err());

        assert_eq!(ByteSize::parse("4MiB").unwrap().as_bytes(), 4 * 1024 * 1024);
        assert_eq!(ByteSize::parse("1024").unwrap().as_bytes(), 1024);
        assert!(ByteSize::parse("-1MiB").is_err());
        assert!(ByteSize::parse("9999999999999GiB").is_err());
        assert!(ByteSize::parse("100000000000000000000B").is_err());

        let session = SessionId::from_parts(1_767_225_600_000, 7);
        assert_eq!(session.opened_at(), Timestamp::example());

        assert!(RunId::parse(run.as_str().to_ascii_lowercase()).is_err());
        assert!(RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FAIL").is_err());
    }
}
