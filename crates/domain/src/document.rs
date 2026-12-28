//! Typed workflow documents, parts, passages, pack manifests, lock files, and receipts.
//!
//! Every document type carries a deterministic `example()` constructor and
//! derives `JsonSchema` so `cargo xtask schema` emits its public contract.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config::KnownCli;
use crate::id::{
    CommandName, Digest, EnvName, FindingId, GateId, IdError, NodePath, OptionId, OutputName,
    PackRef, ProviderId, RunId, RunnerName, Seq, SessionId, TaskId, Timestamp,
};
use crate::session_model::{StandInView, TookOverView};
use crate::spend::{Spend, SpendLimit};

/// Closed set of typed document kinds understood by the engine.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum DocumentKind {
    Tasks,
    Spec,
    Findings,
    Questions,
    Recommendation,
    Text,
}

/// Plan document submitted by a planning node or a `plan: self` session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TasksDocument {
    pub summary: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub design: Option<String>,
    #[serde(default)]
    pub choices: Vec<PlanChoice>,
    #[serde(default)]
    pub shapes: Vec<PlanShape>,
    #[serde(default)]
    pub risks: Vec<String>,
    #[serde(default)]
    pub out_of_scope: Vec<String>,
    pub tasks: Vec<TaskItem>,
}

impl TasksDocument {
    /// The tasks that are not in `before` as they are here. Not [`Self::impacted_tasks`], which
    /// adds the ones that stayed as they were and depend on them.
    #[must_use]
    pub fn changed_tasks(&self, before: &Self) -> BTreeSet<TaskId> {
        let changed = self
            .tasks
            .iter()
            .filter(|task| !before.tasks.contains(task));
        changed.map(|task| task.id.clone()).collect()
    }

    /// Contracts to judge again after a plan edit. Shared instructions or a new
    /// integration order affect everyone. Local edits propagate along dependencies.
    pub fn impacted_tasks(&self, before: &Self) -> BTreeSet<TaskId> {
        let mut here = self.clone();
        let mut there = before.clone();
        let current = std::mem::take(&mut here.tasks);
        let previous = std::mem::take(&mut there.tasks);
        if here != there
            || current
                .iter()
                .map(|t| &t.id)
                .ne(previous.iter().map(|t| &t.id))
        {
            return current.into_iter().map(|t| t.id).collect();
        }
        let mut changed: BTreeSet<_> = current
            .iter()
            .zip(previous)
            .filter_map(|(new, old)| (*new != old).then(|| new.id.clone()))
            .collect();
        loop {
            let count = changed.len();
            for t in &current {
                if t.depends_on.iter().any(|id| changed.contains(id))
                    || self
                        .shapes
                        .iter()
                        .any(|s| t.uses.contains(&s.name) && changed.contains(&s.owner))
                {
                    changed.insert(t.id.clone());
                }
            }
            if count == changed.len() {
                return changed;
            }
        }
    }

    /// Deterministic example `tasks` document for schemas and tests.
    pub fn example() -> Self {
        Self {
            summary: "Fix off-by-one bug in parser".to_string(),
            description: Some("Corrects slice bounds on empty input.".to_string()),
            design: Some("Guard empty slices before indexing.".to_string()),
            choices: vec![PlanChoice {
                id: TaskId::example(),
                question: "How should empty input behave?".to_string(),
                choice: "Return typed ParseError::Empty".to_string(),
                alternatives: vec!["Return default value".to_string()],
                why: "Callers distinguish missing from empty input.".to_string(),
                answers: Vec::new(),
            }],
            shapes: vec![PlanShape {
                name: "ParseError".to_string(),
                owner: TaskId::example(),
                file: "src/parse.rs".to_string(),
                code: Some("pub enum ParseError { Empty }".to_string()),
            }],
            risks: vec!["Existing callers expecting default may need updating.".to_string()],
            out_of_scope: vec!["Streaming parser support.".to_string()],
            tasks: vec![TaskItem {
                id: TaskId::example(),
                title: "Handle empty slice cleanly".to_string(),
                scope: vec!["src/parse.rs".to_string(), "tests/parse.rs".to_string()],
                criteria: vec![TaskCriterion::Cmd {
                    cmd: "cargo test empty_slice".to_string(),
                    proves: "Empty input returns ParseError::Empty".to_string(),
                    proof: vec!["tests/parse.rs".to_string()],
                    guard: false,
                    environment: None,
                }],
                changes: vec![TaskChange {
                    at: "src/parse.rs".to_string(),
                    what: "Return Err(ParseError::Empty) when input is empty".to_string(),
                    code: None,
                }],
                uses: Vec::new(),
                depends_on: Vec::new(),
                invariants: Vec::new(),
                notes: None,
                unproven: None,
            }],
        }
    }
}

/// A design choice documented by the planner. Not an engine `Decision`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanChoice {
    pub id: TaskId,
    pub question: String,
    pub choice: String,
    #[serde(default)]
    pub alternatives: Vec<String>,
    pub why: String,
    #[serde(default)]
    pub answers: Vec<String>,
}

/// Shared type or interface signature owned by one task and consumed by others via `uses`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanShape {
    pub name: String,
    pub owner: TaskId,
    pub file: String,
    #[serde(default)]
    pub code: Option<String>,
}

/// Single task inside a [`TasksDocument`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskItem {
    pub id: TaskId,
    pub title: String,
    pub scope: Vec<String>,
    pub criteria: Vec<TaskCriterion>,
    #[serde(default)]
    pub changes: Vec<TaskChange>,
    #[serde(default)]
    pub uses: Vec<String>,
    #[serde(default)]
    pub depends_on: Vec<TaskId>,
    #[serde(default)]
    pub invariants: Vec<String>,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub unproven: Option<String>,
}

impl TaskItem {
    /// Paths named by `changes[].at`, exposed to expressions as `task.files`.
    pub fn files(&self) -> Vec<String> {
        self.changes.iter().map(|c| c.at.clone()).collect()
    }
}

/// Planned edit within a [`TaskItem`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskChange {
    pub at: String,
    pub what: String,
    #[serde(default)]
    pub code: Option<String>,
}

/// Closed set of criterion forms accepted inside a [`TaskItem`] or review finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum TaskCriterion {
    /// Shell command criterion.
    Cmd {
        cmd: String,
        proves: String,
        #[serde(default)]
        proof: Vec<String>,
        #[serde(default)]
        guard: bool,
        #[serde(default)]
        environment: Option<EnvName>,
    },
    /// Named project command criterion (`commands.<name>`).
    Run {
        run: CommandName,
        proves: String,
        #[serde(default)]
        proof: Vec<String>,
        #[serde(default)]
        guard: bool,
        #[serde(default)]
        environment: Option<EnvName>,
    },
    /// Deletion proof: text exists in base and is absent in head.
    Gone {
        gone: String,
        #[serde(rename = "in")]
        in_glob: String,
        proves: String,
    },
}

/// Proofs written ahead of implementation by a separate `spec` node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SpecDocument {
    pub tasks: BTreeMap<TaskId, TaskSpec>,
}

impl SpecDocument {
    /// Deterministic example `spec` document.
    pub fn example() -> Self {
        let mut tasks = BTreeMap::new();
        tasks.insert(
            TaskId::example(),
            TaskSpec {
                files: vec![SpecFile {
                    path: "tests/parse.rs".to_string(),
                    content: "#[test]\nfn empty_slice() { assert!(parse(\"\").is_err()); }\n"
                        .to_string(),
                }],
                tests: vec![SpecTest {
                    cmd: "cargo test empty_slice".to_string(),
                    proves: "Empty input is rejected with ParseError::Empty".to_string(),
                }],
            },
        );
        Self { tasks }
    }
}

/// Pre-written proof files and commands for one task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskSpec {
    pub files: Vec<SpecFile>,
    pub tests: Vec<SpecTest>,
}

/// One read-only proof file materialized into a task's tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SpecFile {
    pub path: String,
    pub content: String,
}

/// One test command bound to a task's [`SpecFile`] list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SpecTest {
    pub cmd: String,
    pub proves: String,
}

/// Severity of a review finding, ordered from most severe to least severe.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum FindingSeverity {
    Note,
    Minor,
    Major,
    Blocking,
}

impl FindingSeverity {
    /// Parses a severity keyword (`blocking`, `major`, `minor`, `note`).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "blocking" => Some(Self::Blocking),
            "major" => Some(Self::Major),
            "minor" => Some(Self::Minor),
            "note" => Some(Self::Note),
            _ => None,
        }
    }
}

/// Tagged location of a review finding: either a worktree file or a document [`Part`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FindingLocation {
    /// A path inside the worktree with an optional 1-based line number.
    Tree {
        path: String,
        #[serde(default)]
        line: Option<u32>,
    },
    /// A part (and optional passage) of a reviewed document.
    Document {
        read: String,
        part: Part,
        #[serde(default)]
        passage: Option<Passage>,
    },
}

/// As a person writes it: `src/parse.rs:42`, or the address of a passage, `4-6@task:parser`.
impl fmt::Display for FindingLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tree { path, line: None } => f.write_str(path),
            Self::Tree {
                path,
                line: Some(line),
            } => write!(f, "{path}:{line}"),
            Self::Document {
                part,
                passage: None,
                ..
            } => write!(f, "{part}"),
            Self::Document {
                part,
                passage: Some(passage),
                ..
            } => write!(f, "{passage}@{part}"),
        }
    }
}

/// One review finding posted by a read-only reviewer session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FindingItem {
    pub id: FindingId,
    pub title: String,
    pub detail: String,
    pub severity: FindingSeverity,
    pub location: FindingLocation,
    #[serde(default)]
    pub proposed_criterion: Option<TaskCriterion>,
}

/// Collection of review findings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FindingsDocument {
    pub findings: Vec<FindingItem>,
}

impl FindingsDocument {
    /// Deterministic example `findings` document.
    pub fn example() -> Self {
        Self {
            findings: vec![FindingItem {
                id: FindingId::example(),
                title: "Missing empty-slice check".to_string(),
                detail: "Direct indexing panics on empty input.".to_string(),
                severity: FindingSeverity::Major,
                location: FindingLocation::Tree {
                    path: "src/parse.rs".to_string(),
                    line: Some(12),
                },
                proposed_criterion: None,
            }],
        }
    }
}

/// Input type of a question presented to a person via `ask`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum QuestionType {
    Text,
    Choice,
    Bool,
}

/// Single structured question inside a [`QuestionsDocument`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QuestionItem {
    pub id: TaskId,
    pub text: String,
    #[serde(rename = "type")]
    pub kind: QuestionType,
    #[serde(default)]
    pub values: Vec<String>,
    #[serde(default = "default_true")]
    pub required: bool,
    #[serde(default)]
    pub assumes: Option<String>,
}

fn default_true() -> bool {
    true
}

/// Parses a boolean question answer or `assumes` default (`true`/`yes`/`false`/`no`, case-insensitive).
#[must_use]
pub fn parse_bool_answer(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" => Some(true),
        "false" | "no" => Some(false),
        _ => None,
    }
}

/// Questions document asking a person for clarification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QuestionsDocument {
    pub questions: Vec<QuestionItem>,
}

impl QuestionsDocument {
    /// Deterministic example `questions` document.
    pub fn example() -> Self {
        Self {
            questions: vec![QuestionItem {
                id: TaskId::example(),
                text: "Should empty input return an error?".to_string(),
                kind: QuestionType::Bool,
                values: Vec::new(),
                required: true,
                assumes: Some("true".to_string()),
            }],
        }
    }
}

/// Recommended answer for a single gate inside a [`RecommendationDocument`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GateRecommendation {
    pub option: OptionId,
    pub why: String,
    #[serde(default)]
    pub evidence: Vec<String>,
}

/// Recommendation document proposing answers for one or more gates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecommendationDocument {
    pub gates: BTreeMap<GateId, GateRecommendation>,
}

impl RecommendationDocument {
    /// Deterministic example `recommendation` document.
    pub fn example() -> Self {
        let mut gates = BTreeMap::new();
        gates.insert(
            GateId::example(),
            GateRecommendation {
                option: OptionId::parse("quick").unwrap_or_else(|_| OptionId::example()),
                why: "Single-file bug fix with one regression test.".to_string(),
                evidence: vec!["src/parse.rs:12".to_string()],
            },
        );
        Self { gates }
    }
}

/// Opaque Markdown document carried and rendered without structural parsing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TextDocument {
    pub body: String,
}

impl TextDocument {
    /// Deterministic example `text` document.
    pub fn example() -> Self {
        Self {
            body: "# Notes\n\nSummary text.\n".to_string(),
        }
    }
}

/// Closed set of addressable parts of a document or gate `shows` item.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Part {
    /// The decision as a whole: what a person writes with an answer that sends work back. It
    /// comes first, so an agent meets it before the notes on single parts.
    Decision,
    Plan,
    Task {
        task: TaskId,
    },
    Change {
        task: TaskId,
        path: String,
    },
    Shape {
        name: String,
    },
    Proof {
        task: TaskId,
    },
    ProofFile {
        task: TaskId,
        path: String,
    },
    Choices,
    Choice {
        id: TaskId,
    },
    OutOfScope,
    Risks,
    Findings,
    Finding {
        id: FindingId,
    },
    ChangedFile {
        path: String,
    },
    Shown {
        index: u32,
    },
    /// Disambiguated part inside the `index`-th shown item (`shown:<n>#<part>`).
    QualifiedShown {
        index: u32,
        inner: Box<Part>,
    },
}

/// Error parsing a [`Part`] or [`Passage`] notation.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PartError {
    #[error("invalid part `{0}`: {1}")]
    InvalidPart(String, &'static str),
    #[error("invalid passage `{0}`: {1}")]
    InvalidPassage(String, &'static str),
    #[error(transparent)]
    Id(#[from] IdError),
}

impl Part {
    /// Parses the canonical written form (`plan`, `task:<id>`, `task:<id>:<path>`, `shown:2#task:<id>`, etc.).
    pub fn parse(raw: &str) -> Result<Self, PartError> {
        if let Some((prefix, rest)) = raw.split_once('#') {
            let Some(num_str) = prefix.strip_prefix("shown:") else {
                return Err(PartError::InvalidPart(
                    raw.to_string(),
                    "only `shown:<n>#<part>` may contain `#`",
                ));
            };
            let index: u32 = num_str.parse().map_err(|_| {
                PartError::InvalidPart(raw.to_string(), "`shown` index must be a positive integer")
            })?;
            if index == 0 {
                return Err(PartError::InvalidPart(
                    raw.to_string(),
                    "`shown` index is 1-based",
                ));
            }
            let inner = Self::parse(rest)?;
            return Ok(Self::QualifiedShown {
                index,
                inner: Box::new(inner),
            });
        }
        match raw {
            "decision" => return Ok(Self::Decision),
            "plan" => return Ok(Self::Plan),
            "choices" => return Ok(Self::Choices),
            "out_of_scope" => return Ok(Self::OutOfScope),
            "risks" => return Ok(Self::Risks),
            "findings" => return Ok(Self::Findings),
            _ => {}
        }
        let Some((head, tail)) = raw.split_once(':') else {
            return Err(PartError::InvalidPart(
                raw.to_string(),
                "unknown part identifier",
            ));
        };
        match head {
            "task" => {
                if let Some((task_s, path)) = tail.split_once(':') {
                    if path.is_empty() {
                        return Err(PartError::InvalidPart(
                            raw.to_string(),
                            "change path must not be empty",
                        ));
                    }
                    Ok(Self::Change {
                        task: TaskId::parse(task_s)?,
                        path: path.to_string(),
                    })
                } else {
                    Ok(Self::Task {
                        task: TaskId::parse(tail)?,
                    })
                }
            }
            "shape" => {
                if tail.is_empty() {
                    return Err(PartError::InvalidPart(
                        raw.to_string(),
                        "shape name must not be empty",
                    ));
                }
                Ok(Self::Shape {
                    name: tail.to_string(),
                })
            }
            "proof" => {
                if let Some((task_s, path)) = tail.split_once(':') {
                    if path.is_empty() {
                        return Err(PartError::InvalidPart(
                            raw.to_string(),
                            "proof file path must not be empty",
                        ));
                    }
                    Ok(Self::ProofFile {
                        task: TaskId::parse(task_s)?,
                        path: path.to_string(),
                    })
                } else {
                    Ok(Self::Proof {
                        task: TaskId::parse(tail)?,
                    })
                }
            }
            "choice" => Ok(Self::Choice {
                id: TaskId::parse(tail)?,
            }),
            "finding" => Ok(Self::Finding {
                id: FindingId::parse(tail)?,
            }),
            "changes" => {
                if tail.is_empty() {
                    return Err(PartError::InvalidPart(
                        raw.to_string(),
                        "changed file path must not be empty",
                    ));
                }
                Ok(Self::ChangedFile {
                    path: tail.to_string(),
                })
            }
            "shown" => {
                let index: u32 = tail.parse().map_err(|_| {
                    PartError::InvalidPart(
                        raw.to_string(),
                        "`shown` index must be a positive integer",
                    )
                })?;
                if index == 0 {
                    return Err(PartError::InvalidPart(
                        raw.to_string(),
                        "`shown` index is 1-based",
                    ));
                }
                Ok(Self::Shown { index })
            }
            _ => Err(PartError::InvalidPart(raw.to_string(), "unknown part kind")),
        }
    }

    /// Whether this part accepts a 1-based [`Passage`] range.
    pub fn accepts_passage(&self) -> bool {
        match self {
            Self::Change { .. }
            | Self::Shape { .. }
            | Self::ProofFile { .. }
            | Self::Proof { .. }
            | Self::OutOfScope
            | Self::Risks
            | Self::ChangedFile { .. }
            | Self::Shown { .. } => true,
            Self::QualifiedShown { inner, .. } => inner.accepts_passage(),
            Self::Decision
            | Self::Plan
            | Self::Task { .. }
            | Self::Choices
            | Self::Choice { .. }
            | Self::Findings
            | Self::Finding { .. } => false,
        }
    }
}

impl fmt::Display for Part {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Decision => f.write_str("decision"),
            Self::Plan => f.write_str("plan"),
            Self::Task { task } => write!(f, "task:{task}"),
            Self::Change { task, path } => write!(f, "task:{task}:{path}"),
            Self::Shape { name } => write!(f, "shape:{name}"),
            Self::Proof { task } => write!(f, "proof:{task}"),
            Self::ProofFile { task, path } => write!(f, "proof:{task}:{path}"),
            Self::Choices => f.write_str("choices"),
            Self::Choice { id } => write!(f, "choice:{id}"),
            Self::OutOfScope => f.write_str("out_of_scope"),
            Self::Risks => f.write_str("risks"),
            Self::Findings => f.write_str("findings"),
            Self::Finding { id } => write!(f, "finding:{id}"),
            Self::ChangedFile { path } => write!(f, "changes:{path}"),
            Self::Shown { index } => write!(f, "shown:{index}"),
            Self::QualifiedShown { index, inner } => write!(f, "shown:{index}#{inner}"),
        }
    }
}

/// Inclusive 1-based range of consecutive lines or list items inside a [`Part`].
///
/// Not Surco's `Span`, which is a styled text run.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
pub struct Passage {
    pub start: u32,
    pub end: u32,
}

impl Passage {
    /// Creates an inclusive 1-based passage (`1 <= start <= end`).
    pub fn new(start: u32, end: u32) -> Result<Self, PartError> {
        if start == 0 || end < start {
            return Err(PartError::InvalidPassage(
                format!("{start}-{end}"),
                "passage must satisfy `1 <= start <= end`",
            ));
        }
        Ok(Self { start, end })
    }

    /// Parses `<n>` or `<start>-<end>`.
    pub fn parse(raw: &str) -> Result<Self, PartError> {
        if let Some((a, b)) = raw.split_once('-') {
            let start: u32 = a
                .parse()
                .map_err(|_| PartError::InvalidPassage(raw.to_string(), "invalid start number"))?;
            let end: u32 = b
                .parse()
                .map_err(|_| PartError::InvalidPassage(raw.to_string(), "invalid end number"))?;
            Self::new(start, end)
        } else {
            let n: u32 = raw
                .parse()
                .map_err(|_| PartError::InvalidPassage(raw.to_string(), "invalid line number"))?;
            Self::new(n, n)
        }
    }

    /// Parses an optional `<passage>@<part>` or bare `<part>` address.
    pub fn parse_address(raw: &str) -> Result<(Option<Self>, Part), PartError> {
        if raw.as_bytes().first().is_some_and(u8::is_ascii_digit) {
            let Some((p_str, part_str)) = raw.split_once('@') else {
                return Err(PartError::InvalidPassage(
                    raw.to_string(),
                    "passage address must use `<passage>@<part>`",
                ));
            };
            let passage = Self::parse(p_str)?;
            let part = Part::parse(part_str)?;
            if !part.accepts_passage() {
                return Err(PartError::InvalidPassage(
                    raw.to_string(),
                    "this part does not accept a passage",
                ));
            }
            Ok((Some(passage), part))
        } else {
            Ok((None, Part::parse(raw)?))
        }
    }
}

impl fmt::Display for Passage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.start == self.end {
            write!(f, "{}", self.start)
        } else {
            write!(f, "{}-{}", self.start, self.end)
        }
    }
}

/// Canonical line splitter shared by the daemon and renderer so line numbers always agree.
///
/// A trailing `\n` ends the last line without opening a new empty line after it;
/// blank lines count (including trailing blank lines such as `\n\n`).
pub fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let trimmed = text.strip_suffix('\n').unwrap_or(text);
    trimmed
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect()
}

/// Pack manifest (`pack.yaml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PackManifest {
    pub name: String,
    pub publisher: String,
    pub version: String,
    pub description: String,
    pub license: String,
    pub contents: PackContents,
}

impl PackManifest {
    /// Returns the validated [`PackRef`] (`publisher/name`).
    pub fn pack_ref(&self) -> Result<PackRef, IdError> {
        PackRef::parse(format!("{}/{}", self.publisher, self.name))
    }

    /// Deterministic example pack manifest.
    pub fn example() -> Self {
        Self {
            name: "fragua".to_string(),
            publisher: "yunta".to_string(),
            version: "1.0.0".to_string(),
            description: "Fixes a bug or builds a feature, with proof.".to_string(),
            license: "Apache-2.0".to_string(),
            contents: PackContents {
                workflows: vec!["workflows/fragua.yaml".to_string()],
                prompts: vec!["prompts".to_string()],
                skills: Vec::new(),
                docs: vec!["README.md".to_string()],
            },
        }
    }
}

/// Listed files and directories belonging to a pack.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PackContents {
    #[serde(default)]
    pub workflows: Vec<String>,
    #[serde(default)]
    pub prompts: Vec<String>,
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default)]
    pub docs: Vec<String>,
}

/// Project or personal pack lock file (`packs.lock`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct PacksLock {
    pub packs: BTreeMap<PackRef, LockedPack>,
}

impl PacksLock {
    /// Deterministic example lock file.
    pub fn example() -> Self {
        let mut packs = BTreeMap::new();
        packs.insert(
            PackRef::example(),
            LockedPack {
                version: "1.0.0".to_string(),
                origin: PackOrigin::Git {
                    url: "https://github.com/eulke/yunta.git".to_string(),
                    dir: Some("packs/fragua".to_string()),
                    reference: "main".to_string(),
                    commit: "0000000000000000000000000000000000000000".to_string(),
                },
                content_hash: Digest::example(),
                accepted: AcceptedCapabilities {
                    commands: vec!["test".to_string()],
                    network: Vec::new(),
                    secrets: Vec::new(),
                    written_paths: vec!["tree".to_string()],
                },
                signature: None,
            },
        );
        Self { packs }
    }
}

/// Locked installation record for one pack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LockedPack {
    pub version: String,
    pub origin: PackOrigin,
    pub content_hash: Digest,
    pub accepted: AcceptedCapabilities,
    #[serde(default)]
    pub signature: Option<String>,
}

impl LockedPack {
    /// Builds the RFC 8785 canonical JSON Ed25519 signature payload preventing
    /// cross-pack, cross-version, or newline-delimited replay.
    pub fn canonical_signature_payload(&self, pack_ref: &PackRef) -> String {
        #[derive(Serialize)]
        struct CanonicalLockedPackPayload<'a> {
            domain: &'static str,
            pack_ref: &'a str,
            version: &'a str,
            origin: &'a str,
            content_hash: &'a str,
        }
        let origin_url = match &self.origin {
            PackOrigin::Git { url, .. } => url.as_str(),
            PackOrigin::Local { path } => path.as_str(),
        };
        let payload = CanonicalLockedPackPayload {
            domain: "yunta-pack-lock",
            pack_ref: pack_ref.as_str(),
            version: &self.version,
            origin: origin_url,
            content_hash: self.content_hash.as_str(),
        };
        serde_json_canonicalizer::to_string(&payload).unwrap_or_default()
    }
}

/// Source origin of an installed pack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PackOrigin {
    Git {
        url: String,
        #[serde(default)]
        dir: Option<String>,
        #[serde(rename = "ref")]
        reference: String,
        commit: String,
    },
    Local {
        path: String,
    },
}

/// Derived capabilities accepted by the user when installing or updating a pack.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AcceptedCapabilities {
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default)]
    pub network: Vec<String>,
    #[serde(default)]
    pub secrets: Vec<String>,
    #[serde(default)]
    pub written_paths: Vec<String>,
}

/// Typed evidence receipt covering a run up to sequence `through`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Receipt {
    pub run: RunId,
    /// Destination, authorized scopes, delivery conditions, and audited observations frozen for replay.
    /// Separate from `delivered_commit`, which certifies the delivered commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<crate::event::RunTarget>,
    pub through: Seq,
    pub log_digest: Digest,
    #[serde(default)]
    pub delivered_commit: Option<String>,
    #[serde(default)]
    pub accepted_without_evidence: Vec<AcceptedDeviation>,
    #[serde(default)]
    pub sessions: Vec<ReceiptSession>,
    /// Pending usage indexed by turn start. It stays outside `spent`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pending_usage: BTreeMap<String, PendingUsage>,
    /// What the turns that ended used, by model and price. An older receipt has the counts of the
    /// whole run, under another name.
    #[serde(alias = "tokens")]
    pub spent: Spend,
    /// A turn that ended did not say all it used, so `spent` is the least it can be.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub at_least: bool,
    #[serde(default)]
    pub cited_objects: Vec<Digest>,
    #[serde(default)]
    pub knowledge_pins: Vec<KnowledgePin>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub workflow_outputs: BTreeMap<OutputName, serde_json::Value>,
    pub created_at: Timestamp,
}

/// Pinned provenance record for one knowledge source consulted during a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct KnowledgePin {
    pub source_id: String,
    pub kind: String,
    #[serde(default)]
    pub pinned_sha: Option<String>,
    #[serde(default)]
    pub doc_count: usize,
}

impl Receipt {
    /// The same for who may not see prices. It is not what `log_digest` or the digest of a stored
    /// receipt vouches for.
    #[must_use]
    pub fn without_prices(mut self) -> Self {
        self.spent = self.spent.without_prices();
        for pending in self.pending_usage.values_mut() {
            *pending = PendingUsage {
                reported: pending.reported.without_prices(),
                reserved: pending.reserved.without_prices(),
            };
        }
        self
    }

    /// All that the run is known to have used, by model and price: `spent`, and the last that each
    /// turn nobody heard the end of said.
    #[must_use]
    pub fn known_use(&self) -> Spend {
        let mut known = self.spent.clone();
        for pending in self.pending_usage.values() {
            known.merge(&pending.reported);
        }
        known
    }

    /// Whether the run may have used more than [`Self::known_use`].
    #[must_use]
    pub fn used_at_least(&self) -> bool {
        self.at_least || !self.pending_usage.is_empty()
    }

    /// Deterministic example receipt.
    pub fn example() -> Self {
        Self {
            run: RunId::example(),
            target: None,
            through: Seq::FIRST,
            log_digest: Digest::example(),
            delivered_commit: Some("0123456789abcdef0123456789abcdef01234567".to_string()),
            accepted_without_evidence: Vec::new(),
            sessions: Vec::new(),
            pending_usage: BTreeMap::new(),
            spent: Spend::default(),
            at_least: false,
            cited_objects: vec![Digest::example()],
            knowledge_pins: Vec::new(),
            workflow_outputs: BTreeMap::new(),
            created_at: Timestamp::example(),
        }
    }
}

/// Criterion accepted by a person without passing evidence, listed first in every [`Receipt`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AcceptedDeviation {
    /// Only the proof on the original base is waived.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub base_only: bool,
    pub node: NodePath,
    #[serde(default)]
    pub task: Option<TaskId>,
    pub criterion: String,
    pub reason: String,
    pub accepted_by: String,
}

/// Provider and confinement summary recorded per session in a [`Receipt`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReceiptSession {
    pub id: SessionId,
    /// The step it worked on, with its task and which reviewer it was: a session goes on only
    /// from one of the same three.
    pub node: NodePath,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<TaskId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<RunnerName>,
    pub provider: ProviderId,
    /// The CLI of `provider`. Absent for an agent Yunta knows nothing about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli: Option<KnownCli>,
    pub model: String,
    /// What people call the model it was asked to run: `Opus 5.6`.
    pub model_name: String,
    /// The session whose work this one goes on with, without a person starting it again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goes_on_from: Option<SessionId>,
    /// The model it took over from, when the one before it could not go on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub took_over: Option<TookOverView>,
    /// The model its CLI put in the place of `model`, when one ran last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stand_in: Option<StandInView>,
    /// The others that answered part of the session.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub earlier_stand_ins: Vec<StandInView>,
    /// The box the session ran in: the sandbox backend, and the read mode it launched with.
    pub sandbox: String,
    /// How the session's CLI was launched, as its `session_opened` recorded it.
    pub launch: crate::launch::SessionLaunch,
}

/// What is known of a turn that never said what it used in all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PendingUsage {
    /// The last it said. Empty when it said nothing, which is no proof that it used nothing.
    pub reported: Spend,
    /// What it set aside beyond `reported`.
    #[serde(default, skip_serializing_if = "SpendLimit::is_none")]
    pub reserved: SpendLimit,
}

/// Post-finish delivery re-judgment receipt recorded by the PR merge queue without mutating the finished run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RejudgmentReceipt {
    pub parent_receipt: Digest,
    pub head_sha: String,
    pub passed: bool,
    pub created_at: Timestamp,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spend::{Cost, ModelSpend, TokenTotals, Usd};

    #[test]
    fn part_and_passage_roundtrip_and_rules() {
        let (passage, part) = Passage::parse_address("4-6@task:add-parser:src/parse.rs").unwrap();
        assert_eq!(passage, Some(Passage { start: 4, end: 6 }));
        assert_eq!(part.to_string(), "task:add-parser:src/parse.rs");

        assert!(Passage::parse_address("2@risks").is_ok());
        assert!(Passage::parse_address("1@plan").is_err());

        assert_eq!(Part::parse("decision").unwrap().to_string(), "decision");
        assert!(Passage::parse_address("1@decision").is_err());
        assert!(Part::Decision < Part::Plan);

        let qualified = Part::parse("shown:2#task:add-parser").unwrap();
        assert_eq!(qualified.to_string(), "shown:2#task:add-parser");
    }

    #[test]
    fn split_lines_handles_trailing_newlines_and_blank_lines() {
        assert_eq!(split_lines(""), Vec::<&str>::new());
        assert_eq!(split_lines("a\nb\n"), vec!["a", "b"]);
        assert_eq!(split_lines("a\nb\n\n"), vec!["a", "b", ""]);
        assert_eq!(split_lines("a\r\nb\r\n"), vec!["a", "b"]);
    }

    #[test]
    fn a_receipt_without_prices_keeps_its_tokens() {
        let priced = |micros| -> Spend {
            let tokens = TokenTotals {
                output: 40,
                ..TokenTotals::default()
            };
            let cost = Cost::Reported {
                amount: Usd::from_micros(micros),
                rate: None,
            };
            [ModelSpend {
                model: None,
                tokens,
                cost,
            }]
            .into_iter()
            .collect()
        };
        let mut receipt = Receipt::example();
        receipt.spent = priced(7_770_000);
        let pending = PendingUsage {
            reported: priced(880_000),
            reserved: SpendLimit::only(crate::spend::Measure::Cost, 990_000),
        };
        receipt.pending_usage.insert("7".to_string(), pending);
        let hidden = receipt.without_prices();
        let wire = serde_json::to_string(&hidden).unwrap();
        for dollars in ["7.77", "0.88", "0.99"] {
            assert!(!wire.contains(dollars), "{dollars} in {wire}");
        }
        assert_eq!(hidden.spent.used().tokens, 40);
        assert_eq!(hidden.pending_usage["7"].reported.used().tokens, 40);
    }

    /// It says what the meter of its run says, so nobody reads two costs of one run.
    #[test]
    fn a_receipt_counts_what_the_turns_nobody_heard_the_end_of_said() {
        let of = |tokens, dollars| -> Spend {
            let tokens = TokenTotals {
                output: tokens,
                ..TokenTotals::default()
            };
            let cost = Cost::Reported {
                amount: Usd::parse(dollars).unwrap(),
                rate: None,
            };
            let model = Some("claude-fable-5-2".to_string());
            std::iter::once(ModelSpend {
                model,
                tokens,
                cost,
            })
            .collect()
        };
        let pending = |reported| PendingUsage {
            reported,
            reserved: SpendLimit::only(crate::spend::Measure::Cost, 990_000),
        };
        let mut receipt = Receipt::example();
        receipt.spent = of(50_000, "$0.50");
        assert_eq!(receipt.known_use(), receipt.spent);
        assert!(!receipt.used_at_least());

        receipt
            .pending_usage
            .insert("6".into(), pending(of(40_000, "$0.16")));
        receipt
            .pending_usage
            .insert("9".into(), pending(Spend::default()));
        let known = receipt.known_use();
        assert_eq!((known.used().tokens, known.iter().count()), (90_000, 1));
        assert_eq!(known.used().cost, Usd::parse("$0.66").unwrap());
        assert!(receipt.used_at_least());

        receipt.pending_usage.clear();
        receipt.at_least = true;
        assert!(receipt.used_at_least(), "a turn that ended said a part");
    }

    /// A receipt written before prices holds the counts of the whole run and of each open turn.
    /// They read as tokens of a model nobody named, with no price, and never as nothing.
    #[test]
    fn a_receipt_written_before_prices_opens_with_its_tokens() {
        let mut old = serde_json::to_value(Receipt::example()).unwrap();
        let receipt = old.as_object_mut().unwrap();
        receipt.remove("spent").unwrap();
        receipt.insert(
            "tokens".into(),
            serde_json::json!({
                "uncached_input": 100, "cache_write": 20, "cache_read": 3_000, "output": 40,
                "weighted_tokens": 625,
            }),
        );
        receipt.insert(
            "pending_usage".into(),
            serde_json::json!({
                "7": { "reported": null, "reserved_weighted": 600_000 },
                "9": {
                    "reported": {
                        "uncached_input": 5, "cache_write": 0, "cache_read": 0, "output": 1,
                        "weighted_tokens": 10,
                    },
                    "reserved_weighted": 599_990,
                },
            }),
        );

        let read: Receipt = serde_json::from_value(old).unwrap();
        let used = read.spent.used();
        assert_eq!((used.tokens, used.unpriced_tokens), (3_160, 3_160));
        assert!(used.cost.is_zero());
        let entry = read.spent.iter().next().unwrap();
        assert_eq!((&entry.model, entry.cost), (&None, Cost::Unpriced));
        assert_eq!(entry.tokens.cache_read, 3_000);
        assert!(read.pending_usage["7"].reported.is_empty());
        assert_eq!(read.pending_usage["9"].reported.used().tokens, 6);
        assert!(read.pending_usage["9"].reserved.is_none());

        let written = serde_json::to_string(&read).unwrap();
        assert!(written.contains(r#""spent":[{"#), "{written}");
        assert_eq!(serde_json::from_str::<Receipt>(&written).unwrap(), read);
    }
}
