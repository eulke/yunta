//! The side chat of a run: a person asks about the run, and what answers cannot touch it.
//!
//! A chat belongs to one run and one person. Nothing here names that person: the daemon takes
//! them from the request, so there is no field a caller could fill with somebody else's name.
//! Nothing is pushed either. The one way to read a chat is to ask for your own.
//!
//! What a person writes to the run itself goes through
//! [`Addressee`](crate::thread::Addressee), never through a chat: a chat only drafts it.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use yunta_domain::id::{Digest, RunId, TaskId, Timestamp};
use yunta_domain::meter::Meter;
use yunta_domain::session_model::StandInView;
use yunta_domain::spend::Used;

/// The reader's own questions about one run, with their answers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SideChat {
    pub run: RunId,
    /// What answers: `haiku`, `gpt-6.2-sol`. Absent when nothing can.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_by: Option<String>,
    pub exchanges: Vec<SideChatExchange>,
    /// Up to three questions worth asking where the run is, none already asked at this moment.
    pub suggestions: Vec<String>,
    /// What the whole chat used. The run counts none of it.
    pub spent: Used,
    /// What the reader's chats used today, of every run, against what a day of them may use.
    /// Absent when nothing limits it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub day: Option<Meter>,
    /// Why it takes no question at the moment, with its fix. Exchanges stay readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<SideChatRefusal>,
    /// Names this state of the chat. A reader that sends it back as `after` gets the chat as soon
    /// as it differs.
    pub mark: String,
}

impl SideChat {
    /// The same for who may not see prices. The engine words `unavailable` for its reader.
    #[must_use]
    pub fn without_prices(self) -> Self {
        Self {
            spent: self.spent.without_prices(),
            day: self.day.map(Meter::without_prices),
            ..self
        }
    }
}

/// Why a side chat takes no question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SideChatRefusal {
    pub code: String,
    pub message: String,
    pub fix: String,
}

/// One question and what came of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SideChatExchange {
    pub id: u64,
    pub asked_at: Timestamp,
    /// The run's moment when it was asked. Two exchanges with different ones have a divider
    /// between them.
    pub moment: String,
    pub question: String,
    /// What the person pointed at when asking.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<RunReference>,
    pub state: ExchangeState,
    /// Grows while the exchange is `answering`.
    pub answer: String,
    pub cites: Vec<RunReference>,
    /// Words the person can send from the run's box. The chat never sends them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft: Option<String>,
    /// The model that was asked: `Haiku 5.5`. The chat can answer with another one since then.
    /// Absent until its CLI starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_name: Option<String>,
    /// The model that wrote the answer, when the CLI put it in the place of the one that was asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stand_in: Option<StandInView>,
}

/// How a question goes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExchangeState {
    Answering {
        /// What it looks at: `the diff`. Absent while it writes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reading: Option<String>,
    },
    Answered,
    /// The person stopped it. What it had said stays.
    Stopped,
    Failed {
        reason: String,
        fix: String,
    },
}

/// Something of the run a question or an answer points at, resolved by the daemon to a thing
/// that exists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunReference {
    pub label: String,
    pub to: ReferenceTarget,
}

/// Where a reference takes the reader.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReferenceTarget {
    /// A row of the thread, by its id.
    Entry { id: String },
    /// A task of a plan.
    Task { document: Digest, task: TaskId },
    /// A choice a plan made for the person.
    Choice { document: Digest, choice: TaskId },
    /// A line of the change.
    Line {
        path: String,
        line: usize,
        /// The line is one the run took out, numbered as the base has it.
        removed: bool,
    },
    /// A file of the change.
    File { path: String },
    /// What a reviewer found.
    Finding { id: String },
    /// The run's record: its events, times and spend.
    Record,
}
