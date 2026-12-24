//! One question about a run, and what came of it.
//!
//! An exchange is asked once, is answered for a while and ends once. Only an answer under way
//! has something it is reading, only a failure has a reason, and one that ends without a word is
//! a failure, never an empty answer. The store keeps it as written here.

use serde::{Deserialize, Serialize};
use yunta_domain::id::Timestamp;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::side_chat::{ExchangeState, RunReference, SideChatExchange};
use yunta_store::side_chat::SideChatRecord;

use super::references::Answer;

/// 4,000 characters: a page of text. A longer one would take its answer's room in the prompt.
const LONGEST_QUESTION: usize = 4_000;

/// What a person asked: some text, and not more than a page of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub(super) struct Question(String);

impl Question {
    pub(super) fn parse(raw: &str) -> Result<Self, ProtocolError> {
        let text = raw.trim();
        if text.is_empty() {
            return Err(ProtocolError::invalid(
                "side_chat_question_empty",
                "Write a question about the run.",
            ));
        }
        if text.chars().count() > LONGEST_QUESTION {
            return Err(ProtocolError::invalid(
                "side_chat_question_too_long",
                format!("A question holds up to {LONGEST_QUESTION} characters. Ask it in fewer."),
            ));
        }
        Ok(Self(text.to_string()))
    }

    pub(super) fn as_str(&self) -> &str {
        &self.0
    }
}

/// Why a question got no whole answer, in words for the person who asked, with what they can do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Failure {
    pub(super) reason: String,
    pub(super) fix: String,
}

impl Failure {
    pub(super) fn new(reason: impl Into<String>, fix: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            fix: fix.into(),
        }
    }

    /// Nobody answers it any more, and nobody was left to say so.
    fn lost() -> Self {
        Self::new("The daemon that was answering stopped.", "Ask it again.")
    }

    fn silent() -> Self {
        Self::new("It ended without an answer.", "Ask it again.")
    }
}

/// How an answer ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum End {
    Answered,
    /// By the person who asked.
    Stopped,
    Failed(Failure),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Course {
    Answering {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reading: Option<String>,
    },
    Answered,
    Stopped,
    Failed(Failure),
}

/// A question, where the run was when it was asked, and how its answer goes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Exchange {
    moment: String,
    question: Question,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    about: Option<RunReference>,
    course: Course,
    /// What was said so far. It stays when the exchange is stopped or fails.
    said: Answer,
}

impl Exchange {
    pub(super) fn asked(question: Question, about: Option<RunReference>, moment: String) -> Self {
        Self {
            moment,
            question,
            about,
            course: Course::Answering { reading: None },
            said: Answer::default(),
        }
    }

    /// The exchange with what it has said so far, and what it looks at while it says nothing.
    pub(super) fn answering(&self, said: Answer, reading: Option<String>) -> Self {
        self.then(Course::Answering { reading }, said)
    }

    pub(super) fn ended(&self, end: End, said: Answer) -> Self {
        let course = match end {
            End::Answered if said.is_empty() => Course::Failed(Failure::silent()),
            End::Answered => Course::Answered,
            End::Stopped => Course::Stopped,
            End::Failed(failure) => Course::Failed(failure),
        };
        self.then(course, said)
    }

    /// The exchange ended with what it had said.
    pub(super) fn cut(&self, end: End) -> Self {
        self.ended(end, self.said.clone())
    }

    fn then(&self, course: Course, said: Answer) -> Self {
        Self {
            course,
            said,
            ..self.clone()
        }
    }

    pub(super) fn question(&self) -> &str {
        self.question.as_str()
    }

    pub(super) fn moment(&self) -> &str {
        &self.moment
    }

    pub(super) fn about(&self) -> Option<&RunReference> {
        self.about.as_ref()
    }

    pub(super) fn said(&self) -> &Answer {
        &self.said
    }
}

/// An exchange read back from the store, with what the clock says of it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct KeptExchange {
    pub(super) id: u64,
    pub(super) at: Timestamp,
    pub(super) exchange: Exchange,
    pub(super) weighted_tokens: u64,
    pub(super) cost_usd: Option<f64>,
}

impl KeptExchange {
    /// Reads `record`. One nobody closed, or still open from before `lost_before`, is lost: it
    /// reads as failed, ready to be asked again.
    pub(super) fn read(
        record: SideChatRecord,
        lost_before: Timestamp,
    ) -> Result<Self, ProtocolError> {
        let exchange: Exchange = serde_json::from_str(&record.body).map_err(|err| {
            ProtocolError::internal(format!("a kept question does not read back: {err}"))
        })?;
        let alive = record.open && record.at >= lost_before;
        let exchange = match exchange.course {
            Course::Answering { .. } if !alive => exchange.cut(End::Failed(Failure::lost())),
            _ => exchange,
        };
        Ok(Self {
            id: record.id,
            at: record.at,
            exchange,
            weighted_tokens: record.charge.weighted_tokens,
            cost_usd: record.charge.cost_usd,
        })
    }

    pub(super) fn is_open(&self) -> bool {
        matches!(self.exchange.course, Course::Answering { .. })
    }

    pub(super) fn view(&self) -> SideChatExchange {
        let exchange = &self.exchange;
        SideChatExchange {
            id: self.id,
            asked_at: self.at,
            moment: exchange.moment.clone(),
            question: exchange.question.0.clone(),
            about: exchange.about.clone(),
            state: match &exchange.course {
                Course::Answering { reading } => ExchangeState::Answering {
                    reading: reading.clone(),
                },
                Course::Answered => ExchangeState::Answered,
                Course::Stopped => ExchangeState::Stopped,
                Course::Failed(failure) => ExchangeState::Failed {
                    reason: failure.reason.clone(),
                    fix: failure.fix.clone(),
                },
            },
            answer: exchange.said.text.clone(),
            cites: exchange.said.cites.clone(),
            draft: exchange.said.draft.clone(),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use yunta_store::side_chat::SideChatCharge;

    fn said(text: &str) -> Answer {
        Answer {
            text: text.to_string(),
            ..Answer::default()
        }
    }

    fn asked() -> Exchange {
        Exchange::asked(
            Question::parse(" Why? ").unwrap(),
            None,
            "Planning".to_string(),
        )
    }

    fn kept(exchange: &Exchange, open: bool) -> SideChatRecord {
        SideChatRecord {
            id: 3,
            at: Timestamp::example(),
            open,
            body: serde_json::to_string(exchange).unwrap(),
            charge: SideChatCharge::default(),
        }
    }

    #[test]
    fn a_question_is_text_that_fits_a_page() {
        assert_eq!(asked().question(), "Why?");
        assert_eq!(
            Question::parse(" \n ").unwrap_err().rule.as_deref(),
            Some("side_chat_question_empty")
        );
        assert!(Question::parse(&"ñ".repeat(LONGEST_QUESTION)).is_ok());
        assert_eq!(
            Question::parse(&"ñ".repeat(LONGEST_QUESTION + 1))
                .unwrap_err()
                .rule
                .as_deref(),
            Some("side_chat_question_too_long")
        );
    }

    #[test]
    fn an_answer_that_says_nothing_is_a_failure() {
        let silent = asked().ended(End::Answered, Answer::default());
        assert!(matches!(silent.course, Course::Failed(_)));
        let drafted = Answer {
            draft: Some("Add a test.".to_string()),
            ..Answer::default()
        };
        let exchange = asked().ended(End::Answered, drafted);
        assert_eq!(exchange.course, Course::Answered);
    }

    #[test]
    fn a_question_nobody_answers_any_more_reads_as_failed_with_what_it_had_said() {
        let half = asked().answering(said("The plan"), Some("the plan".to_string()));
        let on_time = KeptExchange::read(kept(&half, true), Timestamp::example()).unwrap();
        assert!(on_time.is_open());

        let after = Timestamp::example().saturating_add_millis(1);
        for (open, lost_before) in [(true, after), (false, Timestamp::example())] {
            let lost = KeptExchange::read(kept(&half, open), lost_before).unwrap();
            assert!(!lost.is_open());
            let view = lost.view();
            assert_eq!(
                (view.question.as_str(), view.answer.as_str()),
                ("Why?", "The plan")
            );
            let ExchangeState::Failed { fix, .. } = view.state else {
                panic!("{:?}", view.state);
            };
            assert_eq!(fix, "Ask it again.");
        }

        let whole = half.ended(End::Answered, said("The plan is ready."));
        let kept = KeptExchange::read(kept(&whole, false), after).unwrap();
        assert_eq!(kept.view().state, ExchangeState::Answered);
    }
}
