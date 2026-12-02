//! The `mock` adapter's fixture format — a YAML script of events
//! plus filesystem effects, parsed once and replayed on `spawn()`.
//!
//! A fixture scripts a whole run, not a single session: a workflow test
//! declares one fixture for everything its run spawns. Two forms parse:
//!
//! - **multi-session**: `sessions:` lists one script per spawn, consumed
//!   in spawn order — deterministic because execution is sequential;
//! - **single-session**: the script's fields at the top level — sugar
//!   for a one-entry `sessions:`.
//!
//! Both forms name the CLI the fixture stands for with `dialect:`.
//! Spawning past the end of the script is an explicit adapter error,
//! never a silent replay of the last session. A person writes fixtures,
//! so every shape here refuses a key it does not know.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use yunta_core::template::TemplateVar;
use yunta_core::yaml::{self, Value};
use yunta_core::{ModelName, RunTool};

use super::check;
use super::file_act::FileAct;
use crate::dialect::DialectName;

pub use super::error::FixtureError;
pub use outcome::{KillBehavior, MockOutcome, OnInterrupt};

mod outcome;

/// A parsed fixture: the CLI it stands for and one script per expected
/// `spawn()`, in order.
#[derive(Debug, Clone)]
pub struct MockFixture {
    /// The CLI this fixture stands for. Its launch, its fence, its hooks
    /// and how it names tools all come from it, so a fixture scripts what
    /// that CLI does and declares none of its own.
    dialect: DialectName,
    pub sessions: Vec<SessionScript>,
    /// How many times the service the mock stands for answers that it
    /// cannot be reached before it answers that it can — what a session
    /// cut off from it waits on.
    pub service_down_for: u32,
    /// Whether a session lists its run tools before its first turn, as
    /// every real CLI does. `false` stands for one whose tools never
    /// reached it.
    pub lists_tools: bool,
}

/// What a fixture that says nothing about listing does: list, as every
/// real CLI does.
fn lists() -> bool {
    true
}

/// The run directories a fixture names. They are the caller's to
/// compute — a fixture is parsed before any run exists in some callers
/// and beside a live one in others — and this is what they are called
/// inside the YAML.
#[derive(Debug, Clone, Copy)]
pub struct RunPaths<'a> {
    /// `{{run.dir}}` — the run's own directory.
    pub run_dir: &'a Path,
    /// `{{run.worktree}}` — the checkout the session works in.
    pub worktree: &'a Path,
    /// `{{run.staging}}` — the root under which each node writes the files
    /// it declares, one directory per node id: a session scripted to
    /// produce an artifact of node `grill` writes
    /// `{{run.staging}}/grill/<name>`, which is exactly the directory that
    /// session is granted.
    pub staging: &'a Path,
}

impl MockFixture {
    /// The CLI this fixture stands for.
    pub(crate) fn dialect(&self) -> DialectName {
        self.dialect
    }

    /// Reads one fixture, resolving the run directories it names against
    /// `paths` before the YAML is parsed.
    ///
    /// The one way a scripted session comes to exist. Rendering here
    /// rather than in each caller is what makes a fixture mean the same
    /// thing from the `yunta test` harness, from `yunta run --adapter
    /// mock --fixture` and from the run bench — the paths differ, the
    /// document does not.
    pub fn parse(yaml: &str, paths: &RunPaths<'_>) -> Result<Self, FixtureError> {
        Self::render(
            yaml,
            BTreeMap::from([
                (TemplateVar::RunDir, paths.run_dir.display().to_string()),
                (TemplateVar::Worktree, paths.worktree.display().to_string()),
                (TemplateVar::Staging, paths.staging.display().to_string()),
            ]),
        )
    }

    /// One fixture for a caller that has no run: the same door with no
    /// directory defined, so a fixture that names one is refused here
    /// instead of scripting the literal `{{run.staging}}` as a path.
    pub fn parse_without_a_run(yaml: &str) -> Result<Self, FixtureError> {
        Self::render(yaml, BTreeMap::new())
    }

    fn render(yaml: &str, vars: BTreeMap<TemplateVar, String>) -> Result<Self, FixtureError> {
        let rendered = yunta_core::template::render_template(yaml, &vars)?;
        let fixture: Self = yunta_core::yaml::parse(&rendered)?;
        fixture.check()?;
        Ok(fixture)
    }

    /// Refuses what a fixture states that its CLI would not do: a declared
    /// cause its message does not read as, a run tool named by its protocol
    /// name where the CLI prefixes the names of its tools, and invalid
    /// single-turn vs `turns:` combinations.
    fn check(&self) -> Result<(), FixtureError> {
        let naming = self.dialect.capabilities().tool_naming;
        for session in &self.sessions {
            for turn in session.resolved_turns()? {
                turn.outcome.check(self.dialect)?;
                check::names(&turn.steps, naming)?;
            }
        }
        Ok(())
    }
}

impl<'de> Deserialize<'de> for MockFixture {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        // The two forms are told apart structurally — by the presence of
        // a `sessions` key — never by guessing from what parses.
        let value = Value::deserialize(deserializer)?;
        let has_sessions = value
            .as_mapping()
            .is_some_and(|m| m.contains_key("sessions"));
        if has_sessions {
            multi_session(value)
        } else {
            single_session(value)
        }
    }
}

/// The `sessions:` form: the fixture's own keys, and one script per session.
fn multi_session<E: serde::de::Error>(value: Value) -> Result<MockFixture, E> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Multi {
        dialect: DialectName,
        sessions: Vec<SessionScript>,
        #[serde(default)]
        service_down_for: u32,
        #[serde(default = "lists")]
        lists_tools: bool,
    }
    let multi: Multi = yaml::from_value(value).map_err(E::custom)?;
    Ok(MockFixture {
        dialect: multi.dialect,
        sessions: multi.sessions,
        service_down_for: multi.service_down_for,
        lists_tools: multi.lists_tools,
    })
}

/// The single-session form: the script's fields alongside the fixture's own
/// keys. Those keys are taken out first, so the script itself is read as
/// strictly as in the `sessions:` form.
fn single_session<E: serde::de::Error>(value: Value) -> Result<MockFixture, E> {
    let Value::Mapping(mut mapping) = value else {
        return Err(E::custom(
            "a fixture is a mapping: `sessions:` with one script per session, or one \
             session's own fields",
        ));
    };
    let dialect: DialectName = match mapping.remove("dialect") {
        Some(value) => yaml::from_value(value).map_err(E::custom)?,
        None => {
            return Err(E::custom(
                "a fixture names the CLI it stands for: `dialect: claude-code` or \
                 `dialect: codex`",
            ))
        }
    };
    let lists_tools: bool = match mapping.remove("lists_tools") {
        Some(value) => yaml::from_value(value).map_err(E::custom)?,
        None => true,
    };
    let script: SessionScript = yaml::from_value(Value::Mapping(mapping)).map_err(E::custom)?;
    Ok(MockFixture {
        dialect,
        sessions: vec![script],
        service_down_for: 0,
        lists_tools,
    })
}

/// What one spawned session does: the model it announces, the events
/// it emits, the files it writes, and how its stream ends (either as a
/// single-turn top-level script or as a multi-turn `turns:` list). The
/// agent is the request's, never the script's: the mock records what the
/// engine asked for and announces nothing of its own.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionScript {
    #[serde(default = "default_model")]
    pub model: ModelName,
    #[serde(default)]
    pub steps: Vec<MockStep>,
    #[serde(default)]
    pub effects: Vec<MockEffect>,
    #[serde(default)]
    pub outcome: Option<MockOutcome>,
    /// Multi-turn script list; mutually exclusive with top-level
    /// `steps`/`effects`/`outcome`/`kill`.
    #[serde(default)]
    pub turns: Vec<TurnScript>,
    /// Selects this script by a substring of Turn 1's prompt, instead of
    /// by call order: concurrent task dispatch means several sessions
    /// open at once, so pure declaration-order consumption can no longer
    /// promise which request gets which script. Absent keeps declaration
    /// order among the other unmatched scripts.
    #[serde(default)]
    pub match_prompt_contains: Option<String>,
    /// Scripted `kill` behavior; absent, `kill` ends the session as usual.
    #[serde(default)]
    pub kill: Option<KillBehavior>,
}

/// One turn of a multi-turn scripted session: its steps, filesystem
/// effects, terminal outcome, and optional `kill` behavior.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnScript {
    #[serde(default)]
    pub steps: Vec<MockStep>,
    #[serde(default)]
    pub effects: Vec<MockEffect>,
    pub outcome: MockOutcome,
    #[serde(default)]
    pub kill: Option<KillBehavior>,
}

impl SessionScript {
    /// Resolves this script into its ordered sequence of turns, supporting
    /// both top-level single-turn fields and explicit `turns:`.
    pub(crate) fn resolved_turns(&self) -> Result<Vec<TurnScript>, FixtureError> {
        if !self.turns.is_empty() {
            if self.outcome.is_some()
                || !self.steps.is_empty()
                || !self.effects.is_empty()
                || self.kill.is_some()
            {
                return Err(FixtureError::Turns(
                    "a session cannot define both `turns` and top-level \
                     `steps`/`effects`/`outcome`/`kill`"
                        .to_string(),
                ));
            }
            return Ok(self.turns.clone());
        }
        let Some(outcome) = self.outcome.clone() else {
            return Err(FixtureError::Turns(
                "a session must define either `outcome` or a non-empty `turns` list".to_string(),
            ));
        };
        Ok(vec![TurnScript {
            steps: self.steps.clone(),
            effects: self.effects.clone(),
            outcome,
            kill: self.kill,
        }])
    }
}

fn default_model() -> ModelName {
    ModelName::from_static("mock-model")
}

/// One progress event the session emits before its outcome, with an
/// optional delay before it — the fixture's way of injecting latency.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum MockStep {
    ToolUse {
        name: String,
        /// What the scripted call acts on. A fixture writes what a real
        /// session would hand over, so the mock produces the same
        /// opaque target every other adapter does.
        target: String,
        #[serde(default)]
        after_ms: u64,
    },
    /// A call on a file, which each CLI makes its own way: its dedicated tool,
    /// or a shell command that reads and an item that changes.
    FileCall {
        action: FileAct,
        path: String,
        #[serde(default)]
        after_ms: u64,
    },
    Usage {
        input_tokens: u64,
        output_tokens: u64,
        #[serde(default)]
        cached_input_tokens: Option<u64>,
        #[serde(default)]
        after_ms: u64,
    },
    Note {
        text: String,
        #[serde(default)]
        after_ms: u64,
    },
    /// What the session reasons, which its CLI prints and its reader drops:
    /// the session keeps it to itself, and nothing downstream sees it.
    Reasoning {
        text: String,
        #[serde(default)]
        after_ms: u64,
    },
    /// The notice a CLI prints when a request to its service failed and it
    /// tries again on its own, as that CLI writes it: the session goes on,
    /// and the notice ends nothing.
    RetryNotice {
        #[serde(default)]
        after_ms: u64,
    },
    /// The lines of every kind the CLI prints that its reader does not read,
    /// as the CLI writes them, which the reader tolerates.
    UnknownLine {
        #[serde(default)]
        after_ms: u64,
    },
    /// A text line the CLI prints before it opens its session. The player
    /// prints it ahead of the open line, where the stream guard refuses it.
    BeforeOpen {
        text: String,
        #[serde(default)]
        after_ms: u64,
    },
    /// Performs a REAL MCP `tools/call` against the session's own
    /// `run_tools_endpoint` — the mock as a genuine client of the
    /// engine's per-run listener, over the wire. A fixture using this
    /// on a session the engine gave no endpoint is an authoring error
    /// and fails the session loudly, never silently skips.
    RunTool {
        tool: String,
        #[serde(default)]
        arguments: serde_json::Map<String, serde_json::Value>,
        #[serde(default)]
        expect: ToolExpectation,
        #[serde(default)]
        after_ms: u64,
    },
    /// A run tool call the CLI reports as rejected, with the call never made:
    /// nothing reaches the endpoint, so the engine reads the rejection as a
    /// call its server never saw.
    RunToolRejected {
        tool: RunTool,
        #[serde(default)]
        after_ms: u64,
    },
    /// Holds the session as a test's `Hold` holds a node: it says nothing and goes on once
    /// the file `word` stands, the word that test gives. Once the directory holding the
    /// word is gone, the test that would give it ended, and the session ends as a stop
    /// ends it, so no session outlives its test. A stop ends it while it waits.
    AwaitsWord {
        #[serde(deserialize_with = "absolute_word")]
        word: PathBuf,
        #[serde(default)]
        after_ms: u64,
    },
}

/// Reads the word a step awaits, refusing one that is not an absolute path: a relative
/// word's directory is the empty path, which never stands, so its session would end at
/// once and a test would read a held session that was never held.
fn absolute_word<'de, D>(deserializer: D) -> Result<PathBuf, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let word = PathBuf::deserialize(deserializer)?;
    if word.is_absolute() {
        return Ok(word);
    }
    Err(<D::Error as serde::de::Error>::custom(format!(
        "`word` is `{}`, a relative path; a word is an absolute path, where its test gives it",
        word.display()
    )))
}

/// What a scripted tool call expects the engine to answer.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ToolExpectation {
    /// The call succeeds. A tool error fails the session, which is what
    /// a fixture that scripted a working call means by scripting it.
    #[default]
    Accepted,
    /// The engine refuses the call and the session goes on — the shape
    /// every refusal has: a diagnostic the session can act on, not the
    /// end of it. A success fails the session instead, so a fixture
    /// cannot claim a refusal it did not get.
    Refused,
}

impl MockStep {
    pub fn after_ms(&self) -> u64 {
        match self {
            MockStep::ToolUse { after_ms, .. }
            | MockStep::FileCall { after_ms, .. }
            | MockStep::Usage { after_ms, .. }
            | MockStep::Note { after_ms, .. }
            | MockStep::Reasoning { after_ms, .. }
            | MockStep::RetryNotice { after_ms }
            | MockStep::UnknownLine { after_ms }
            | MockStep::BeforeOpen { after_ms, .. }
            | MockStep::RunTool { after_ms, .. }
            | MockStep::RunToolRejected { after_ms, .. }
            | MockStep::AwaitsWord { after_ms, .. } => *after_ms,
        }
    }
}

/// A file the session writes under the request's `cwd`, simulating the
/// agent's own edits. Whether it lands is the request's business: with a
/// fence declared, a path the request's fence refuses is never written,
/// exactly as a hook-capable CLI would; without one every effect lands
/// and the engine's post-check scope diff is what catches it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MockEffect {
    pub path: PathBuf,
    pub content: String,
    /// How the write is made. A write through the CLI's own tool call is
    /// asked of the engine's rail before it lands; a write through a shell
    /// command reaches no write hook, so the rail is never asked about it.
    #[serde(default)]
    pub via: Via,
}

/// How a scripted write is made: through the CLI's tool call, which its
/// write hook judges, or through a shell command, which no hook sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Via {
    /// Through the CLI's tool call, which the write hook judges first.
    #[default]
    Tool,
    /// Through a shell command, which lands without the write hook seeing it.
    Command,
}
