//! What a step says when it needs a file its plan does not name, and what it is answered. The log
//! keeps both, and [`super::OutsideRecord`] is what the log holds for one step.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::id::{DecisionId, OptionId};
use crate::protected::is_a_setting_of_a_tool;

/// A file a step needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OutsideFile {
    /// From the root of the tree. A directory ends in `/`.
    pub path: String,
    /// Only for a test that was there before the run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test: Option<TestWords>,
}

impl OutsideFile {
    /// A file that is no test from before the run.
    #[must_use]
    pub fn at(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            test: None,
        }
    }
}

/// The names of a request that take in `file`: its own, and those of the directories it is in. A
/// name is no pattern: `app/[id]/` takes in `app/[id]/page.tsx` and nothing of `app/new/`.
///
/// A directory does not take in the settings of a person's tools that are deeper in it:
/// `web/.vscode/` is one of the names for `web/.vscode/tasks.json`, and `web/` is not.
pub fn names_that_open(file: &str) -> impl Iterator<Item = &str> {
    let directories = file.match_indices('/').filter_map(move |(at, _)| {
        let (directory, rest) = file.split_at_checked(at + 1)?;
        let is_above = !rest.is_empty() && !is_a_setting_of_a_tool(rest);
        is_above.then_some(directory)
    });
    std::iter::once(file).chain(directories)
}

/// What a test held before a step changed it and what it holds now, as the step tells it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TestWords {
    pub expected: String,
    /// Absent when the step removes the test.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expects: Option<String>,
}

/// What a step may do with the files it asked for. A question offers the three in this order, and
/// every window puts the first one last, as the main one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OutsideAnswer {
    /// It takes them.
    Allow,
    /// It takes them, and every step of the same plan takes what it needs from here on.
    AllowRun,
    /// It does without them and says so.
    Without,
}

impl OutsideAnswer {
    pub const ALL: [Self; 3] = [Self::Allow, Self::AllowRun, Self::Without];

    /// The id of the option a person picks.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Without => "without",
            Self::AllowRun => "allow_run",
            Self::Allow => "allow",
        }
    }

    /// What the option says.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Without => "Do without it",
            Self::AllowRun => "Allow all in this run",
            Self::Allow => "Allow it",
        }
    }

    /// The answer that picking `option` gives.
    #[must_use]
    pub fn of(option: &OptionId) -> Option<Self> {
        let mut answers = Self::ALL.into_iter();
        answers.find(|answer| answer.as_str() == option.as_str())
    }
}

/// Who answered a step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "who", rename_all = "snake_case")]
pub enum AnsweredBy {
    /// The choices in force, with nobody asked.
    Rule,
    /// A person: to this question, or to the one where they allowed all in the run.
    Person { decision: DecisionId },
}
