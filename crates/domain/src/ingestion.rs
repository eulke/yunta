//! Normalized bidirectional work-item ingestion (`WorkItemEnvelope`), server
//! routing rules, canonical deduplication fingerprints, untrusted-input policy
//! modes, Ed25519 `packs.lock` signature verification, and gradual adoption
//! levels (`0..=3`, `wasm32`-ready).
//!
//! Nothing here knows what brings an item. A bridge names itself ([`WorkItemSource`]), writes the
//! references of its items in one way and says what it knows of them as [`Facts`] under names of its
//! own. Yunta compares all of it as text and reads none of it, so a rule serves a bridge that nobody
//! had written when this was built.
//!
//! One item can need work in several places. [`plain_destinations`] says which ones an envelope
//! asks for on a server without workspaces: what somebody known asked for wins over a rule, and a
//! rule wins over the bridge's own target and over what anybody else named. Each [`Destination`]
//! gets a run of its own, and [`IncidentKey`] says when a later event joins that run instead of
//! starting another.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use ed25519_compact::{PublicKey, Signature};
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

use crate::document::LockedPack;
use crate::id::{BridgeName, Digest, FactName, IdError, PackRef};
use crate::policy::PolicyKeyPair;
use crate::routing::glob_match_ci;

/// Maximum adoption level permitted across all deployment profiles (`Level 3`).
pub const MAX_ADOPTION_LEVEL: u8 = 3;

/// Canonical decision node path used when `UntrustedMode::GateBeforeAnyAgent` opens
/// a synthetic pre-agent human approval gate for external untrusted work items.
pub const UNTRUSTED_ENTRY_NODE_PATH: &str = "untrusted-entry";

/// Default incident deduplication cooldown window in milliseconds (30 minutes).
pub const DEFAULT_INCIDENT_COOLDOWN_MS: i64 = 30 * 60 * 1_000;

/// What a work item says of itself where people wrote it in Yunta.
const WORKSPACE: &str = "workspace";

/// Where a work item comes from. One word outside this type: `workspace`, or the bridge's name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, JsonSchema)]
#[schemars(with = "String")]
pub enum WorkItemSource {
    /// Somebody wrote it in Yunta: the web, the desktop, the terminal or a tool of an agent.
    Workspace,
    Bridge(BridgeName),
}

impl WorkItemSource {
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Workspace => WORKSPACE,
            Self::Bridge(name) => name.as_str(),
        }
    }

    /// The bridge that brought the item, or `None` when somebody wrote it in Yunta.
    #[must_use]
    pub const fn bridge(&self) -> Option<&BridgeName> {
        match self {
            Self::Workspace => None,
            Self::Bridge(name) => Some(name),
        }
    }
}

impl From<BridgeName> for WorkItemSource {
    fn from(name: BridgeName) -> Self {
        Self::Bridge(name)
    }
}

impl fmt::Display for WorkItemSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for WorkItemSource {
    type Err = IdError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        if raw == WORKSPACE {
            return Ok(Self::Workspace);
        }
        BridgeName::parse(raw).map(Self::Bridge)
    }
}

impl Serialize for WorkItemSource {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for WorkItemSource {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        raw.parse().map_err(serde::de::Error::custom)
    }
}

/// One thing a bridge says of an item: a text, or several where the item has more than one, such as
/// the boards it is on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum Fact {
    One(String),
    Several(Vec<String>),
}

impl Fact {
    #[must_use]
    pub fn values(&self) -> &[String] {
        match self {
            Self::One(value) => std::slice::from_ref(value),
            Self::Several(values) => values,
        }
    }
}

impl From<String> for Fact {
    fn from(value: String) -> Self {
        Self::One(value)
    }
}

impl From<&str> for Fact {
    fn from(value: &str) -> Self {
        Self::One(value.to_owned())
    }
}

impl From<Vec<String>> for Fact {
    fn from(values: Vec<String>) -> Self {
        Self::Several(values)
    }
}

/// All of it in one text, for an input, an expression or a name that takes one.
impl fmt::Display for Fact {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.values().join(", "))
    }
}

/// What a bridge says of an item under names of its own, such as `repository` → `acme/shop`.
pub type Facts = BTreeMap<FactName, Fact>;

/// What a rule asks of the facts of an item: for each a text, where `*` stands for any text and `?`
/// for any character.
pub type WantedFacts = BTreeMap<FactName, String>;

/// The labels and the facts an item has.
#[derive(Debug, Clone, Copy)]
pub struct Marks<'a> {
    pub labels: &'a [String],
    pub facts: &'a Facts,
}

/// The labels and the facts a rule asks for. Not [`Marks`], the ones an item has.
#[derive(Debug, Clone, Copy)]
pub struct WantedMarks<'a> {
    pub labels: &'a [String],
    pub facts: &'a WantedFacts,
}

impl Marks<'_> {
    /// Whether every one of `wanted` is here, in any case. A fact with several values has what a
    /// rule asks for when any of them is it.
    #[must_use]
    pub fn include(self, wanted: WantedMarks<'_>) -> bool {
        let labelled = |wanted: &String| self.labels.iter().any(|l| l.eq_ignore_ascii_case(wanted));
        wanted.labels.iter().all(labelled)
            && wanted.facts.iter().all(|(name, wanted)| {
                let mut values = self.facts.get(name).into_iter().flat_map(Fact::values);
                values.any(|value| glob_match_ci(wanted, value))
            })
    }
}

/// Trust classification of inbound work-item content.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ContentTrust {
    Internal,
    #[default]
    ExternalUntrusted,
}

/// Organization policy governing how `ContentTrust::ExternalUntrusted` items execute.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum UntrustedMode {
    /// Prepends a mandatory `ask: always` gate before any agent opens (default).
    #[default]
    GateBeforeAnyAgent,
    /// Allows only allowlisted workflows passing `yunta check --profile untrusted-safe`.
    UntrustedSafeWorkflow,
}

/// Gradual factory adoption level (`0 = repro_only` through `3 = selective_auto_merge`).
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum AdoptionLevel {
    /// Level 0: writes restricted strictly to `workspace.test_paths`.
    #[default]
    ReproOnly,
    /// Level 1: production edits allowed with `unproven` + guards + double human gate.
    GuardedUnproven,
    /// Level 2: full red-before-green criteria required for non-doc scopes.
    FullEvidence,
    /// Level 3: selective auto-merge gated by `deployment.status` and clean PR streak.
    SelectiveAutoMerge,
}

impl AdoptionLevel {
    /// Converts a numeric level (`0..=3`) into an [`AdoptionLevel`], clamping above 3.
    #[must_use]
    pub const fn from_u8(level: u8) -> Self {
        match level {
            0 => Self::ReproOnly,
            1 => Self::GuardedUnproven,
            2 => Self::FullEvidence,
            _ => Self::SelectiveAutoMerge,
        }
    }

    /// Returns the numeric level (`0..=3`).
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::ReproOnly => 0,
            Self::GuardedUnproven => 1,
            Self::FullEvidence => 2,
            Self::SelectiveAutoMerge => 3,
        }
    }
}

/// Computes `effective_level = min(config_level, policy_max_level, current_state_level)`.
#[must_use]
pub fn effective_adoption_level(
    config_level: u8,
    policy_max_level: u8,
    current_state_level: u8,
) -> AdoptionLevel {
    let raw = config_level
        .min(policy_max_level)
        .min(current_state_level)
        .min(MAX_ADOPTION_LEVEL);
    AdoptionLevel::from_u8(raw)
}

/// Scheduling priority for an ingested work item (`urgent > high > normal > low`).
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum WorkItemPriority {
    Urgent,
    High,
    #[default]
    Normal,
    Low,
}

/// Target project, workflow, and scheduling priority for an ingested work item.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkItemTarget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item: Option<String>,
    pub project_id: String,
    pub workflow: String,
    #[serde(default)]
    pub priority: WorkItemPriority,
}

/// What a person asked for in a command, such as `run yunta/fix --project mobile Fix the cart`.
/// What they left out is decided by the rules, then by the bridge's target. Not
/// [`WorkItemTarget`], the bridge's own default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AskedWork {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<String>,
    /// The person's own words. The run works from them in place of the item's body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub words: Option<String>,
}

/// The account of the bridge's tool that asked for an item. The server finds the person it is linked
/// to, and nothing a bridge says here gives that person more than their own access.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkItemTriggerActor {
    pub external_account_id: String,
    /// Whether the bridge knows this person as one of the organization's own.
    /// Not [`ContentTrust`], which also covers whoever wrote the item.
    #[serde(default)]
    pub trusted: bool,
}

/// Content-addressed attachment reference attached to an ingested work item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkItemArtifact {
    pub kind: String,
    pub blob_digest: Digest,
}

/// Normalized work-item body fields mapped into workflow `inputs`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkItemPayload {
    pub title: String,
    #[serde(default)]
    pub body_markdown: String,
    #[serde(default)]
    pub labels: Vec<String>,
    /// What the bridge knows of the item beside its words. Rules, expressions and the names of
    /// branches ask for a fact by its name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub facts: Facts,
    #[serde(default)]
    pub artifacts: Vec<WorkItemArtifact>,
}

impl WorkItemPayload {
    #[must_use]
    pub fn marks(&self) -> Marks<'_> {
        Marks {
            labels: &self.labels,
            facts: &self.facts,
        }
    }
}

/// Canonical inbound work-item envelope submitted via `ingestion.submit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkItemEnvelope {
    pub source: WorkItemSource,
    /// The item as people of its tool name it.
    pub external_id: String,
    /// What names the item among all there are. Two envelopes are about one item when their
    /// fingerprints are the same text, so a bridge always writes it in one way.
    pub fingerprint: String,
    pub idempotency_key: String,
    pub target: WorkItemTarget,
    #[serde(default)]
    pub trigger_actor: WorkItemTriggerActor,
    #[serde(default)]
    pub content_trust: ContentTrust,
    pub payload: WorkItemPayload,
    /// Present when a person's command sent this, absent for a label or any other event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked: Option<AskedWork>,
    /// The item as it was before the event that sent this, when the event only changed it. A
    /// rule that already held then starts nothing, because an earlier event started its run.
    /// Absent for an item that is new to Yunta. For a command it does not count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<WorkItemPayload>,
}

/// Where a piece of work of an envelope goes, and what its run is given. One envelope can have
/// several. Not [`WorkItemTarget`], the bridge's own default, which a rule or a person replaces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Destination {
    /// The team the work is for, on a server that has teams.
    pub workspace: Option<String>,
    pub project_id: String,
    pub workflow: String,
    /// Whether whoever sent the envelope named this workflow, and the rule or the target that leads
    /// here gives another one. It tells apart what somebody unknown chose, so a server with
    /// workspaces, where everybody who gets this far is known, leaves it `false`.
    pub workflow_chosen: bool,
    pub inputs: IngestionInputBindings,
}

impl Destination {
    /// The bridge's own target, for work no rule and no person sends elsewhere.
    #[must_use]
    pub fn of_target(target: &WorkItemTarget) -> Self {
        Self {
            workspace: target.workspace.clone(),
            project_id: named(&target.project_id).unwrap_or(DEFAULT_PROJECT).into(),
            workflow: target.workflow.trim().into(),
            workflow_chosen: false,
            inputs: IngestionInputBindings::Expressions(BTreeMap::new()),
        }
    }
}

/// Which work an event asks for. Two events with one key ask for the same work, so the second joins
/// the run of the first. Not the item: one item can need work in several projects, for several
/// teams, with several workflows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncidentKey {
    /// The item the event is about.
    pub fingerprint: String,
    pub project_id: String,
    pub workspace: Option<String>,
    /// `None` when somebody unknown chose it in place of the configured one. All that they choose
    /// on an item is one work, or each workflow there is would give them another run.
    pub workflow: Option<String>,
    /// Digest of the words of a person the bridge or the server knows.
    pub words: Option<Digest>,
}

impl IncidentKey {
    /// The digest of `words`, the same for one request typed with other spaces or line breaks.
    /// `None` when they say nothing.
    #[must_use]
    pub fn digest_of(words: &str) -> Option<Digest> {
        let words = words.split_whitespace().collect::<Vec<_>>().join(" ");
        (!words.is_empty()).then(|| Digest::of_bytes(words.as_bytes()))
    }
}

/// How long a run that is over goes on holding the events of its work, as the event that arrives
/// counts it. A run that is not over holds them always.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cooldown {
    /// The time the run was given when it started: a label, or somebody who is not known, asks
    /// again for work that was just done.
    AsGiven,
    /// None at all: somebody known asks for the work now.
    Skipped,
    /// The milliseconds the event itself names, counted from the start of the run.
    Named(i64),
}

impl Cooldown {
    /// `named_ms` wins when the event has it.
    #[must_use]
    pub fn of(named_ms: Option<i64>, known_person_asks: bool) -> Self {
        match named_ms {
            Some(ms) => Self::Named(ms),
            None if known_person_asks => Self::Skipped,
            None => Self::AsGiven,
        }
    }

    /// The milliseconds a run is given when it starts at this event.
    #[must_use]
    pub const fn given_ms(self) -> i64 {
        match self {
            Self::Named(ms) => ms,
            Self::AsGiven | Self::Skipped => DEFAULT_INCIDENT_COOLDOWN_MS,
        }
    }

    /// The moment after which a run has to have started to hold this event at `now_ms`. `None`
    /// when the time the run was given decides.
    #[must_use]
    pub const fn held_if_started_after_ms(self, now_ms: i64) -> Option<i64> {
        match self {
            Self::AsGiven => None,
            Self::Skipped => Some(now_ms),
            Self::Named(ms) => Some(now_ms.saturating_sub(ms)),
        }
    }
}

/// Workflow input bindings overlaid onto a [`WorkItemEnvelope`]'s implicit metadata
/// (`request`, `work_item_id`, `work_item_source`, `work_item_title`, `work_item_labels`,
/// `work_item_facts`, and `artifact_*`).
///
/// Keeps unrendered routing-rule expressions distinct from already-rendered literal
/// values so user-approved inputs never trigger envelope expression substitution.
/// Not a workflow's declared `inputs:` schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IngestionInputBindings {
    /// Routing-rule `input_map` expressions (`payload.title`, `payload.body_markdown`,
    /// `payload.facts.<name>`, `external_id`, `fingerprint`, or fallback constant)
    /// evaluated against the [`WorkItemEnvelope`].
    Expressions(BTreeMap<String, String>),
    /// Already-rendered literal values (such as owner-approved operation inputs or
    /// automation trace metadata) inserted verbatim without expression substitution.
    Literals(BTreeMap<String, String>),
}

impl WorkItemEnvelope {
    /// What names this request, the same each time it is sent again. `None` when its sender gives it
    /// no key, and then nothing says that two envelopes are one request.
    #[must_use]
    pub fn request_key(&self) -> Option<&str> {
        named(&self.idempotency_key)
    }

    /// What the run works from beside the title: the words of the person who asked for it, or the
    /// item's body when they wrote none.
    #[must_use]
    pub fn body(&self) -> &str {
        self.asked
            .as_ref()
            .and_then(|asked| asked.words.as_deref())
            .and_then(named)
            .unwrap_or(&self.payload.body_markdown)
    }

    /// Maps this envelope deterministically into workflow `inputs` (`request` defaults to
    /// `title + "\n\n" + body`, plus artifact digests and the typed `bindings`).
    ///
    /// A request that is about no item has its own words for a title, and `request` says them once.
    #[must_use]
    pub fn to_workflow_inputs(
        &self,
        bindings: &IngestionInputBindings,
    ) -> BTreeMap<String, String> {
        let mut inputs = BTreeMap::new();
        let (title, body) = (&self.payload.title, self.body());
        let request = if body.trim().is_empty() || body.trim() == title.trim() {
            title.clone()
        } else {
            format!("{title}\n\n{body}")
        };
        inputs.insert("request".to_string(), request);
        inputs.insert("work_item_id".to_string(), self.external_id.clone());
        inputs.insert(
            "work_item_source".to_string(),
            self.source.as_str().to_string(),
        );
        if !self.payload.title.is_empty() {
            inputs.insert("work_item_title".to_string(), self.payload.title.clone());
        }
        if !self.payload.labels.is_empty() {
            if let Ok(encoded) = serde_json::to_string(&self.payload.labels) {
                inputs.insert("work_item_labels".to_string(), encoded);
            }
        }
        if !self.payload.facts.is_empty() {
            if let Ok(encoded) = serde_json::to_string(&self.payload.facts) {
                inputs.insert(FACTS_INPUT.to_string(), encoded);
            }
        }
        for (idx, art) in self.payload.artifacts.iter().enumerate() {
            inputs.insert(
                format!("artifact_{idx}_{}", art.kind),
                art.blob_digest.as_str().to_string(),
            );
        }
        match bindings {
            IngestionInputBindings::Expressions(expr_map) => {
                for (dest_key, source_expr) in expr_map {
                    let val = match source_expr.as_str() {
                        "payload.title" => self.payload.title.clone(),
                        "payload.body_markdown" => self.body().to_string(),
                        "external_id" => self.external_id.clone(),
                        "fingerprint" => self.fingerprint.clone(),
                        other => match fact_asked_for(other) {
                            Some(name) => {
                                let fact = self.payload.facts.get(&name);
                                fact.map(Fact::to_string).unwrap_or_default()
                            }
                            None => other.to_string(),
                        },
                    };
                    inputs.insert(dest_key.clone(), val);
                }
            }
            IngestionInputBindings::Literals(literals) => {
                for (dest_key, literal) in literals {
                    inputs.insert(dest_key.clone(), literal.clone());
                }
            }
        }
        inputs
    }
}

/// The input a run keeps the facts of its work item in.
const FACTS_INPUT: &str = "work_item_facts";

/// The facts of the work item a run started from, read back from the `inputs` of the run.
#[must_use]
pub fn facts_in(inputs: &BTreeMap<String, String>) -> Facts {
    inputs
        .get(FACTS_INPUT)
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_default()
}

/// The fact `payload.facts.<name>` asks for, or `None` for any other text.
fn fact_asked_for(expression: &str) -> Option<FactName> {
    FactName::parse(expression.strip_prefix("payload.facts.")?).ok()
}

/// The project of a server that has no other registered.
const DEFAULT_PROJECT: &str = "default";

/// `raw` without the spaces around it, or `None` when nothing is left.
fn named(raw: &str) -> Option<&str> {
    Some(raw.trim()).filter(|name| !name.is_empty())
}

/// Match predicate inside `server.ingestion.routing`. What a rule leaves out holds for any item.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct IngestionRouteMatch {
    /// The bridge that brings the item.
    #[serde(default)]
    pub source: Option<BridgeName>,
    /// The project the item is for before any rule: what the person asked for, or the bridge's
    /// target.
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub facts: WantedFacts,
}

impl IngestionRouteMatch {
    /// Whether this holds for `envelope` with the item as `payload` has it, for work in `project`.
    fn holds(&self, envelope: &WorkItemEnvelope, project: &str, payload: &WorkItemPayload) -> bool {
        let wanted = WantedMarks {
            labels: &self.labels,
            facts: &self.facts,
        };
        (self.source.is_none() || self.source.as_ref() == envelope.source.bridge())
            && self
                .project
                .as_deref()
                .is_none_or(|wanted| wanted == project)
            && payload.marks().include(wanted)
    }
}

/// Server-level routing rule resolving target `project_id`, `workflow`, `priority`, and `input_map`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct IngestionRouteRule {
    pub r#match: IngestionRouteMatch,
    pub project_id: String,
    pub workflow: String,
    #[serde(default)]
    pub priority: WorkItemPriority,
    #[serde(default)]
    pub input_map: BTreeMap<String, String>,
    /// Whether the rules after this one are tried too when it matches.
    #[serde(default)]
    pub r#continue: bool,
}

/// Every place `envelope` asks for work in, on a server without workspaces.
///
/// `rules` are walked in order until one matches that does not say `continue`. A person who names a
/// project leaves only the rules of that project. A workflow they name takes the place of the
/// rule's when they are a `known_person`, and of the target's whoever they are. When no rule
/// matches, the work goes where the person said, or to the bridge's target.
///
/// An event that says how the item was `before` asks only for what it brought: a rule that already
/// held gives no destination, though it still ends the walk, and neither does the bridge's target.
/// So the answer can be empty. A command asks for its work now, whatever the item was.
#[must_use]
pub fn plain_destinations(
    rules: &[IngestionRouteRule],
    envelope: &WorkItemEnvelope,
    known_person: bool,
) -> Vec<Destination> {
    route_plain(rules, envelope, PlainIntake::Bridge { known_person })
}

/// What a plain server starts for an event when only a rule may ask for work.
/// A bridge's default workflow alone never starts a run.
#[must_use]
pub fn plain_rule_destinations(
    rules: &[IngestionRouteRule],
    envelope: &WorkItemEnvelope,
) -> Vec<Destination> {
    route_plain(rules, envelope, PlainIntake::RulesOnly)
}

enum PlainIntake {
    Bridge { known_person: bool },
    RulesOnly,
}

fn route_plain(
    rules: &[IngestionRouteRule],
    envelope: &WorkItemEnvelope,
    intake: PlainIntake,
) -> Vec<Destination> {
    let (asked, known_person) = match intake {
        PlainIntake::Bridge { known_person } => (envelope.asked.as_ref(), known_person),
        PlainIntake::RulesOnly => (None, false),
    };
    let asked_project = asked.and_then(|asked| named(asked.project.as_deref()?));
    let asked_workflow = asked.and_then(|asked| named(asked.workflow.as_deref()?));
    let before = envelope.before.as_ref().filter(|_| asked.is_none());
    let target = Destination::of_target(&envelope.target);
    let project = asked_project.unwrap_or(&target.project_id);

    let mut found: Vec<Destination> = Vec::new();
    for rule in rules {
        let rule_project = named(&rule.project_id).unwrap_or(project);
        if asked_project.is_some_and(|asked| asked != rule_project)
            || !rule.r#match.holds(envelope, project, &envelope.payload)
        {
            continue;
        }
        let held = before.is_some_and(|before| rule.r#match.holds(envelope, project, before));
        let of_the_rule = named(&rule.workflow);
        if !held && (of_the_rule.is_some() || matches!(intake, PlainIntake::Bridge { .. })) {
            let configured = of_the_rule.unwrap_or(&target.workflow);
            let workflow = asked_workflow
                .filter(|_| known_person || of_the_rule.is_none())
                .unwrap_or(configured);
            let workflow_chosen = workflow != configured;
            // What a rule feeds its own workflow means nothing to another one.
            let input_map = if workflow_chosen {
                BTreeMap::new()
            } else {
                rule.input_map.clone()
            };
            if !found
                .iter()
                .any(|known| known.project_id == rule_project && known.workflow == workflow)
            {
                found.push(Destination {
                    workspace: None,
                    project_id: rule_project.into(),
                    workflow: workflow.into(),
                    workflow_chosen,
                    inputs: IngestionInputBindings::Expressions(input_map),
                });
            }
        }
        if !rule.r#continue {
            break;
        }
    }
    if !found.is_empty() || before.is_some() || matches!(intake, PlainIntake::RulesOnly) {
        return found;
    }
    let workflow = asked_workflow.unwrap_or(&target.workflow);
    vec![Destination {
        project_id: project.into(),
        workflow: workflow.into(),
        workflow_chosen: workflow != target.workflow,
        ..target.clone()
    }]
}

/// Failure verifying an Ed25519 signature on a locked pack entry.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PackSignatureError {
    #[error("pack `{0}` is unsigned while `packs.require_signature` is enabled")]
    MissingSignature(String),
    #[error("publisher `{0}` has no trusted public key configured in `packs.publishers.keys`")]
    UnknownPublisher(String),
    #[error("invalid public key encoding for publisher `{0}`")]
    InvalidPublicKey(String),
    #[error("invalid signature encoding on pack `{0}`")]
    InvalidSignatureEncoding(String),
    #[error("Ed25519 signature verification failed for pack `{0}`")]
    VerificationFailed(String),
}

/// Signs `locked` for `pack_ref` using `keypair` over [`LockedPack::canonical_signature_payload`],
/// returning a URL-safe base64 Ed25519 signature string.
#[must_use]
pub fn sign_locked_pack(
    pack_ref: &PackRef,
    locked: &LockedPack,
    keypair: &PolicyKeyPair,
) -> String {
    let payload = locked.canonical_signature_payload(pack_ref);
    let sig = keypair.sign_raw(payload.as_bytes());
    URL_SAFE_NO_PAD.encode(sig)
}

/// Verifies `locked.signature` against the publisher's hex-encoded Ed25519 public key in
/// `publisher_keys` over [`LockedPack::canonical_signature_payload`].
pub fn verify_locked_pack_signature(
    pack_ref: &PackRef,
    locked: &LockedPack,
    publisher_keys: &BTreeMap<String, String>,
) -> Result<(), PackSignatureError> {
    let Some(sig_b64) = locked.signature.as_deref().filter(|s| !s.is_empty()) else {
        return Err(PackSignatureError::MissingSignature(
            pack_ref.as_str().to_string(),
        ));
    };
    let publisher = pack_ref
        .as_str()
        .split_once('/')
        .map(|(p, _)| p)
        .unwrap_or(pack_ref.as_str());
    let Some(pk_hex) = publisher_keys.get(publisher) else {
        return Err(PackSignatureError::UnknownPublisher(publisher.to_string()));
    };
    let mut pk_bytes = [0u8; 32];
    const_hex::decode_to_slice(pk_hex, &mut pk_bytes)
        .map_err(|_| PackSignatureError::InvalidPublicKey(publisher.to_string()))?;
    let pk = PublicKey::from_slice(&pk_bytes)
        .map_err(|_| PackSignatureError::InvalidPublicKey(publisher.to_string()))?;
    let sig_bytes = URL_SAFE_NO_PAD
        .decode(sig_b64.as_bytes())
        .map_err(|_| PackSignatureError::InvalidSignatureEncoding(pack_ref.as_str().to_string()))?;
    let sig = Signature::from_slice(&sig_bytes)
        .map_err(|_| PackSignatureError::InvalidSignatureEncoding(pack_ref.as_str().to_string()))?;
    let payload = locked.canonical_signature_payload(pack_ref);
    pk.verify(payload.as_bytes(), &sig)
        .map_err(|_| PackSignatureError::VerificationFailed(pack_ref.as_str().to_string()))
}

/// Validates that a tasks document obeys Adoption Level 2 (`full_evidence`):
/// prohibits `unproven` on any task whose scope touches files outside docs/comments
/// (`**/*.md`, `docs/**`), unless the run is a `merge_repair` carrying inherited criteria.
pub fn validate_adoption_level_2_tasks(
    adoption_level: AdoptionLevel,
    plan: &crate::plan::PlanDocument,
    is_merge_repair: bool,
) -> Result<(), Vec<String>> {
    if adoption_level < AdoptionLevel::FullEvidence || is_merge_repair {
        return Ok(());
    }
    let mut violations = Vec::new();
    for step in plan.steps.iter().filter(|step| step.is_built()) {
        if step.unproven.is_some() {
            let touches_non_doc =
                step.scope.is_empty() || step.scope.iter().any(|p| !is_doc_only_scope_pattern(p));
            if touches_non_doc {
                violations.push(format!(
                    "step `{}` uses `unproven` on non-documentation scope under Adoption Level 2 (full_evidence)",
                    step.id.as_str()
                ));
            }
        }
    }
    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

fn is_doc_only_scope_pattern(pattern: &str) -> bool {
    let norm = pattern.trim().trim_start_matches("./");
    norm.ends_with(".md") || norm.starts_with("docs/") || norm == "docs"
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::{AcceptedCapabilities, PackOrigin};

    #[test]
    fn ed25519_pack_signature_verifies_canonical_payload_and_rejects_tampering() {
        let kp = PolicyKeyPair::from_seed("yunta-pub", [0x42; 32]);
        let pack_ref = PackRef::parse("yunta/bugfix-repro").unwrap();
        let mut locked = LockedPack {
            version: "1.0.0".into(),
            origin: PackOrigin::Git {
                url: "https://git.example/eulke/yunta.git".into(),
                dir: Some("packs/bugfix-repro".into()),
                reference: "main".into(),
                commit: "0000000000000000000000000000000000000000".into(),
            },
            content_hash: Digest::example(),
            accepted: AcceptedCapabilities::default(),
            signature: None,
        };
        let mut keys = BTreeMap::new();
        keys.insert("yunta".into(), kp.public_key_hex());

        // Unsigned fails.
        assert_eq!(
            verify_locked_pack_signature(&pack_ref, &locked, &keys),
            Err(PackSignatureError::MissingSignature(
                "yunta/bugfix-repro".into()
            ))
        );

        // Signed passes.
        locked.signature = Some(sign_locked_pack(&pack_ref, &locked, &kp));
        assert!(verify_locked_pack_signature(&pack_ref, &locked, &keys).is_ok());

        // Cross-version replay fails.
        locked.version = "1.0.1".into();
        assert_eq!(
            verify_locked_pack_signature(&pack_ref, &locked, &keys),
            Err(PackSignatureError::VerificationFailed(
                "yunta/bugfix-repro".into()
            ))
        );
    }

    #[test]
    fn adoption_level_takes_minimum_of_config_policy_and_state() {
        assert_eq!(
            effective_adoption_level(2, 1, 3),
            AdoptionLevel::GuardedUnproven
        );
        assert_eq!(effective_adoption_level(3, 3, 0), AdoptionLevel::ReproOnly);
    }

    fn tracker() -> BridgeName {
        BridgeName::parse("tracker").unwrap()
    }

    /// What a bridge says of an item, or what a rule asks for.
    fn facts<'a, F: From<&'a str>>(facts: &[(&str, &'a str)]) -> BTreeMap<FactName, F> {
        let named =
            |(name, fact): &(&str, &'a str)| (FactName::parse(name).unwrap(), F::from(*fact));
        facts.iter().map(named).collect()
    }

    /// An item with `labels`, for the bridge's own `yunta/fix` in `shop`.
    fn item(labels: &[&str]) -> WorkItemEnvelope {
        WorkItemEnvelope {
            source: tracker().into(),
            external_id: "cart-7".into(),
            fingerprint: "tracker:cart-7".into(),
            idempotency_key: "7".into(),
            target: WorkItemTarget {
                project_id: "shop".into(),
                workflow: "yunta/fix".into(),
                ..WorkItemTarget::default()
            },
            trigger_actor: WorkItemTriggerActor::default(),
            content_trust: ContentTrust::Internal,
            payload: labelled(labels),
            asked: None,
            before: None,
        }
    }

    fn labelled(labels: &[&str]) -> WorkItemPayload {
        WorkItemPayload {
            title: "The cart is empty".into(),
            body_markdown: "It was not.".into(),
            labels: labels.iter().map(ToString::to_string).collect(),
            ..WorkItemPayload::default()
        }
    }

    /// A rule that sends the items with `label` to `workflow` in `project` with inputs of its own.
    fn rule(label: &str, project: &str, workflow: &str) -> IngestionRouteRule {
        IngestionRouteRule {
            r#match: IngestionRouteMatch {
                labels: vec![label.into()],
                ..IngestionRouteMatch::default()
            },
            project_id: project.into(),
            workflow: workflow.into(),
            priority: WorkItemPriority::Normal,
            input_map: [("of".into(), label.into())].into(),
            r#continue: false,
        }
    }

    fn and_the_next(rule: IngestionRouteRule) -> IngestionRouteRule {
        IngestionRouteRule {
            r#continue: true,
            ..rule
        }
    }

    /// Each destination as `project workflow`, with what its rule feeds it when it feeds anything.
    fn places(rules: &[IngestionRouteRule], envelope: &WorkItemEnvelope) -> Vec<String> {
        plain_destinations(rules, envelope, envelope.trigger_actor.trusted)
            .iter()
            .map(|at| match &at.inputs {
                IngestionInputBindings::Expressions(map) => match map.get("of") {
                    Some(of) => format!("{} {} of {of}", at.project_id, at.workflow),
                    None => format!("{} {}", at.project_id, at.workflow),
                },
                IngestionInputBindings::Literals(_) => "literals".into(),
            })
            .collect()
    }

    #[test]
    fn a_rule_that_says_continue_leaves_the_next_ones_their_turn() {
        let both = item(&["web", "app"]);
        let (web, app) = (rule("web", "shop", "fix"), rule("app", "mobile", "fix"));
        let last = rule("web", "docs", "write");

        assert_eq!(
            places(&[web.clone(), app.clone()], &both),
            ["shop fix of web"]
        );
        assert_eq!(
            places(&[and_the_next(web.clone()), app.clone(), last], &both),
            ["shop fix of web", "mobile fix of app"],
            "the first match that does not say so ends the walk"
        );
        assert_eq!(
            places(&[web, app], &item(&["other"])),
            ["shop yunta/fix"],
            "an item no rule knows goes where the bridge sends it"
        );
    }

    #[test]
    fn only_a_new_matching_rule_with_a_workflow_starts_an_event() {
        let rules = [rule("web", "shop", "fix"), rule("mobile", "app", "")];
        for label in ["unknown", "mobile"] {
            assert!(plain_rule_destinations(&rules, &item(&[label])).is_empty());
        }
        let mut event = item(&["web"]);
        let found = plain_rule_destinations(&rules, &event);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].workflow, "fix");
        event.before = Some(labelled(&["web"]));
        assert!(plain_rule_destinations(&rules, &event).is_empty());
    }

    #[test]
    fn two_rules_for_one_place_give_it_once_with_the_inputs_of_the_first() {
        let rules = [
            and_the_next(rule("web", "shop", "fix")),
            and_the_next(rule("urgent", "shop", "fix")),
            rule("urgent", "shop", "review"),
        ];
        assert_eq!(
            places(&rules, &item(&["web", "urgent"])),
            ["shop fix of web", "shop review of urgent"]
        );
    }

    /// [`item`] with a command on it that names a project and a workflow, by somebody the bridge
    /// knows or not.
    fn commanded(
        labels: &[&str],
        project: Option<&str>,
        workflow: Option<&str>,
        trusted: bool,
    ) -> WorkItemEnvelope {
        WorkItemEnvelope {
            asked: Some(AskedWork {
                project: project.map(Into::into),
                workflow: workflow.map(Into::into),
                ..AskedWork::default()
            }),
            trigger_actor: WorkItemTriggerActor {
                trusted,
                ..WorkItemTriggerActor::default()
            },
            ..item(labels)
        }
    }

    #[test]
    fn a_rule_wins_over_the_workflow_that_somebody_unknown_names() {
        let any = IngestionRouteRule {
            workflow: String::new(),
            ..rule("any", "docs", "")
        };
        let rules = [rule("web", "shop", "fix"), any];
        let at = |label: &str, workflow: &str, known| {
            let envelope = commanded(&[label], None, Some(workflow), known);
            let to = plain_destinations(&rules, &envelope, known).remove(0);
            (to.workflow, to.workflow_chosen)
        };
        let is = |workflow: &str, chosen| (workflow.to_owned(), chosen);

        assert_eq!(at("web", "review", false), is("fix", false));
        assert_eq!(at("web", "review", true), is("review", true));
        for label in ["any", "unruled"] {
            for known in [false, true] {
                assert_eq!(at(label, "review", known), is("review", true), "{label}");
                assert_eq!(
                    at(label, "yunta/fix", known),
                    is("yunta/fix", false),
                    "{label}: it is the bridge's own"
                );
            }
        }
        let fed = commanded(&["web"], None, Some("review"), false);
        assert_eq!(places(&rules, &fed), ["shop fix of web"]);
    }

    /// Nothing in Yunta knows this bridge or its facts, and a rule asks for them all the same.
    #[test]
    fn a_rule_asks_a_bridge_nobody_knows_for_its_own_facts() {
        let marked = |labels: &[&str], of: &[(&str, &str)]| {
            let mut item = item(labels);
            item.payload.facts = facts(of);
            item
        };
        let holds = |change: fn(&mut IngestionRouteMatch), item: &WorkItemEnvelope| {
            let mut asked = IngestionRouteMatch {
                source: Some(tracker()),
                labels: vec!["Web".into()],
                facts: facts(&[("team", "check*"), ("kind", "Bug")]),
                ..IngestionRouteMatch::default()
            };
            change(&mut asked);
            let rule = IngestionRouteRule {
                r#match: asked,
                ..rule("any", "mobile", "fix")
            };
            places(&[rule], item) == ["mobile fix of any"]
        };
        let found = marked(&["web"], &[("team", "Checkout"), ("kind", "bug")]);
        assert!(holds(|_| (), &found), "in any case, and `*` for the rest");
        assert!(holds(|asked| asked.source = None, &found));
        let of_teams = |teams: &[&str]| {
            let mut item = found.clone();
            let teams: Vec<String> = teams.iter().map(ToString::to_string).collect();
            let team = FactName::parse("team").unwrap();
            item.payload.facts.insert(team, teams.into());
            item
        };
        assert!(holds(|_| (), &of_teams(&["Payments", "Checkout"])));

        assert!(!holds(
            |asked| asked.source = BridgeName::parse("chat").ok(),
            &found
        ));
        for less in [
            marked(&["web"], &[("team", "Checkout")]),
            marked(&["web"], &[("team", "Payments"), ("kind", "bug")]),
            marked(&[], &[("team", "Checkout"), ("kind", "bug")]),
            of_teams(&["Payments", "Search"]),
            of_teams(&[]),
        ] {
            assert!(!holds(|_| (), &less), "{:?}", less.payload);
        }
        let typed = WorkItemEnvelope {
            source: WorkItemSource::Workspace,
            ..found
        };
        assert!(!holds(|_| (), &typed), "no bridge brought it");
    }

    #[test]
    fn a_source_is_one_word() {
        let read = |word: &str| serde_json::from_value::<WorkItemSource>(word.into());
        for (word, source) in [
            ("workspace", WorkItemSource::Workspace),
            ("tracker", tracker().into()),
        ] {
            assert_eq!(read(word).unwrap(), source);
            assert_eq!(serde_json::to_value(&source).unwrap(), word);
        }
        for none in ["", "Tracker", "acme/tracker"] {
            assert!(read(none).is_err(), "{none}");
        }
    }

    #[test]
    fn what_a_person_asked_for_wins_over_the_rules() {
        let rules = [
            and_the_next(rule("web", "shop", "fix")),
            rule("web", "mobile", "review"),
        ];
        let asks = |project, workflow| commanded(&["web"], project, workflow, true);
        assert_eq!(
            places(&rules, &asks(None, Some("review"))),
            ["shop review", "mobile review of web"],
            "what a rule feeds its own workflow is not for another one"
        );
        assert_eq!(
            places(&rules, &asks(Some("mobile"), None)),
            ["mobile review of web"],
            "the rules of other projects have no say"
        );
        assert_eq!(
            places(&rules, &asks(Some("docs"), None)),
            ["docs yunta/fix"]
        );
        assert_eq!(
            places(&rules, &asks(Some("docs"), Some("write"))),
            ["docs write"]
        );

        let by_project = IngestionRouteRule {
            r#match: IngestionRouteMatch {
                project: Some("mobile".into()),
                ..IngestionRouteMatch::default()
            },
            ..rule("web", "mobile", "release")
        };
        let rules = [by_project];
        assert_eq!(places(&rules, &item(&["web"])), ["shop yunta/fix"]);
        assert_eq!(
            places(&rules, &asks(Some("mobile"), None)),
            ["mobile release of web"],
            "a rule about a project looks at the one the person named"
        );
    }

    #[test]
    fn an_event_that_changed_an_item_asks_only_for_what_it_brought() {
        let rules = [
            and_the_next(rule("web", "shop", "fix")),
            rule("app", "mobile", "fix"),
        ];
        let changed = |before: &[&str], now: &[&str]| WorkItemEnvelope {
            before: Some(labelled(before)),
            ..item(now)
        };
        assert_eq!(
            places(&rules, &changed(&["web"], &["web", "app"])),
            ["mobile fix of app"]
        );
        assert!(places(&rules, &changed(&["web"], &["web", "later"])).is_empty());
        assert!(
            places(&rules, &changed(&[], &["later"])).is_empty(),
            "the bridge's own target is no news either"
        );

        let first_only = [rule("web", "shop", "fix"), rule("app", "mobile", "fix")];
        assert!(
            places(&first_only, &changed(&["web"], &["web", "app"])).is_empty(),
            "a rule that already held still ends the walk"
        );

        for (label, to) in [("web", "shop fix of web"), ("later", "shop yunta/fix")] {
            let command = WorkItemEnvelope {
                before: Some(labelled(&[label])),
                ..commanded(&[label], None, None, true)
            };
            assert_eq!(
                places(&first_only, &command),
                [to],
                "somebody asks for it now"
            );
        }
    }

    #[test]
    fn a_run_works_from_the_words_of_the_person_who_asked() {
        let of_the_body = [("body".into(), "payload.body_markdown".into())];
        let inputs = |words: Option<&str>| {
            let envelope = WorkItemEnvelope {
                asked: Some(AskedWork {
                    words: words.map(Into::into),
                    ..AskedWork::default()
                }),
                ..item(&[])
            };
            envelope.to_workflow_inputs(&IngestionInputBindings::Expressions(
                of_the_body.clone().into(),
            ))
        };
        let asked = inputs(Some("Only on the phone"));
        assert_eq!(asked["request"], "The cart is empty\n\nOnly on the phone");
        assert_eq!(asked["body"], "Only on the phone");
        for nothing_said in [None, Some(" \n ")] {
            let asked = inputs(nothing_said);
            assert_eq!(asked["request"], "The cart is empty\n\nIt was not.");
            assert_eq!(asked["body"], "It was not.");
        }
        let words_of_a_chat = inputs(Some("The cart is empty"));
        assert_eq!(words_of_a_chat["request"], "The cart is empty");
        assert_eq!(words_of_a_chat["body"], "The cart is empty");
    }

    #[test]
    fn workflow_inputs_keep_literal_bindings_distinct_from_routing_expressions() {
        let env = WorkItemEnvelope {
            source: WorkItemSource::Workspace,
            external_id: "work-123".into(),
            fingerprint: "workspace:work-123:payments".into(),
            idempotency_key: "key-123".into(),
            target: WorkItemTarget {
                workspace: Some("payments".into()),
                work_item: Some("work-123".into()),
                project_id: "vault".into(),
                workflow: "check-order".into(),
                priority: WorkItemPriority::Normal,
            },
            trigger_actor: WorkItemTriggerActor::default(),
            content_trust: ContentTrust::ExternalUntrusted,
            payload: WorkItemPayload {
                title: "Check this order".into(),
                body_markdown: "Details".into(),
                labels: vec!["urgent".into()],
                facts: [
                    (FactName::parse("kind").unwrap(), "Incident".into()),
                    (
                        FactName::parse("boards").unwrap(),
                        vec!["web".to_owned(), "app".to_owned()].into(),
                    ),
                ]
                .into(),
                artifacts: Vec::new(),
            },
            asked: None,
            before: None,
        };

        let raw_map: BTreeMap<String, String> = [
            ("a-title".into(), "payload.title".into()),
            ("b-body".into(), "payload.body_markdown".into()),
            ("c-kind".into(), "payload.facts.kind".into()),
            ("c-boards".into(), "payload.facts.boards".into()),
            ("c-none".into(), "payload.facts.team".into()),
            ("d-ext".into(), "external_id".into()),
            ("e-fp".into(), "fingerprint".into()),
            ("f-plain".into(), "ORD-42".into()),
        ]
        .into();

        let rendered_literals =
            env.to_workflow_inputs(&IngestionInputBindings::Literals(raw_map.clone()));
        assert_eq!(
            rendered_literals.get("a-title").map(String::as_str),
            Some("payload.title")
        );
        assert_eq!(
            rendered_literals.get("b-body").map(String::as_str),
            Some("payload.body_markdown")
        );
        assert_eq!(
            rendered_literals.get("c-kind").map(String::as_str),
            Some("payload.facts.kind")
        );
        assert_eq!(
            rendered_literals.get("d-ext").map(String::as_str),
            Some("external_id")
        );
        assert_eq!(
            rendered_literals.get("e-fp").map(String::as_str),
            Some("fingerprint")
        );
        assert_eq!(
            rendered_literals.get("f-plain").map(String::as_str),
            Some("ORD-42")
        );
        assert_eq!(
            rendered_literals.get("request").map(String::as_str),
            Some("Check this order\n\nDetails")
        );
        assert_eq!(
            rendered_literals.get("work_item_id").map(String::as_str),
            Some("work-123")
        );
        assert_eq!(
            rendered_literals
                .get("work_item_source")
                .map(String::as_str),
            Some("workspace")
        );

        let rendered_exprs = env.to_workflow_inputs(&IngestionInputBindings::Expressions(raw_map));
        assert_eq!(
            rendered_exprs.get("a-title").map(String::as_str),
            Some("Check this order")
        );
        assert_eq!(
            rendered_exprs.get("b-body").map(String::as_str),
            Some("Details")
        );
        assert_eq!(
            rendered_exprs.get("c-kind").map(String::as_str),
            Some("Incident")
        );
        assert_eq!(rendered_exprs["c-boards"], "web, app");
        assert_eq!(rendered_exprs["c-none"], "", "nobody said that fact");
        assert_eq!(facts_in(&rendered_exprs), env.payload.facts);
        assert_eq!(
            rendered_exprs.get("d-ext").map(String::as_str),
            Some("work-123")
        );
        assert_eq!(
            rendered_exprs.get("e-fp").map(String::as_str),
            Some("workspace:work-123:payments")
        );
        assert_eq!(
            rendered_exprs.get("f-plain").map(String::as_str),
            Some("ORD-42")
        );
    }
}
