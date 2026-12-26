//! What people read of the model of a session: the one a person picked, and who answered.
//!
//! Nobody picked the model that a CLI puts in the place of a session's own, so whatever names the
//! model of a session says its own one, and beside it a sentence for each other one that answered
//! ([`SessionModelWords`]). An answer that another model wrote says so on itself
//! ([`AnswerAuthor`]), and keeps saying it whatever runs later.
//!
//! The web writes the same words in `sessionModel.ts`. Both are held by the cases of
//! `crates/testkit/data/session_model_words.json`.

use std::collections::BTreeMap;
use std::fmt;

use yunta_domain::document::ReceiptSession;
use yunta_domain::id::SessionId;
use yunta_domain::model::at_effort;
use yunta_domain::session_model::{who_else_answered, StandInView};
use yunta_protocol::views::SessionView;

/// What says the model of a session, in the words every surface shares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionModelWords {
    /// `Fable 5.2 · High`, and for the fallback of a role what it runs in place of: `GPT 6.2 Sol
    /// · Medium, because Haiku 5.5 ran out of quota`.
    pub pick: String,
    /// One sentence for each model its CLI put in its place, without the full stop: `Opus 4.8
    /// took over, because Fable 5.2 could not answer`.
    pub others: Vec<String>,
}

impl SessionModelWords {
    #[must_use]
    pub fn of(session: &SessionView) -> Self {
        let mut pick = at_effort(&session.model_name, session.effort.as_deref());
        if let Some(took_over) = &session.took_over {
            let because = format!(", because {} {}", took_over.from, took_over.because);
            pick.push_str(&because);
        }
        Self {
            pick,
            others: who_else_answered(session.stand_in.as_ref(), &session.earlier_stand_ins),
        }
    }

    #[must_use]
    pub fn of_receipt(session: &ReceiptSession) -> Self {
        Self {
            pick: session.model_name.clone(),
            others: who_else_answered(session.stand_in.as_ref(), &session.earlier_stand_ins),
        }
    }

    /// The pick, then each sentence.
    pub fn lines(&self) -> impl Iterator<Item = &str> {
        let others = self.others.iter().map(String::as_str);
        std::iter::once(self.pick.as_str()).chain(others)
    }
}

impl fmt::Display for SessionModelWords {
    /// All of it on one line, the pick first, so a line that is cut keeps it.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.pick)?;
        for sentence in &self.others {
            write!(f, ". {sentence}")?;
        }
        Ok(())
    }
}

/// The author of each answer of a stream, taken in the order they came. A stream can hold the
/// answers of many sessions.
#[derive(Debug, Default)]
pub struct AnswerAuthors<'a>(BTreeMap<&'a SessionId, Option<&'a StandInView>>);

impl<'a> AnswerAuthors<'a> {
    /// The author of the next answer of `session`, when it is `stand_in` and not the session's own
    /// model.
    pub fn of_next(
        &mut self,
        session: &'a SessionId,
        stand_in: Option<&'a StandInView>,
    ) -> Option<AnswerAuthor> {
        let before = self.0.insert(session, stand_in).flatten();
        stand_in.map(|stand_in| AnswerAuthor::of(stand_in, before))
    }
}

/// Who wrote an answer that was not written by the model of its session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnswerAuthor {
    /// `Opus 4.8`.
    pub name: String,
    /// What follows the name: `, because Fable 5.2 could not answer` on the first answer of a
    /// stretch, and `, in place of Fable 5.2` on the rest.
    pub why: String,
}

impl AnswerAuthor {
    /// The author of the answer `stand_in` wrote, where `before` wrote the answer before it in
    /// the same session. A stretch is the answers in a row that one model wrote for one reason.
    fn of(stand_in: &StandInView, before: Option<&StandInView>) -> Self {
        let reason =
            |it: &StandInView| (it.model_name.clone(), it.from.clone(), it.because.clone());
        let goes_on = before.is_some_and(|before| reason(before) == reason(stand_in));
        let StandInView { from, because, .. } = stand_in;
        let why = match because {
            Some(because) if !goes_on => format!(", because {from} {because}"),
            _ => format!(", in place of {from}"),
        };
        Self {
            name: stand_in.model_name.clone(),
            why,
        }
    }
}

impl fmt::Display for AnswerAuthor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", self.name, self.why)
    }
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;
    use yunta_protocol::views::TookOverView;

    use super::*;

    #[derive(Deserialize)]
    struct Cases {
        beside_the_pick: Vec<Pick>,
        on_answers: Vec<Answers>,
    }

    #[derive(Deserialize)]
    struct Pick {
        case: String,
        model_name: String,
        effort: Option<String>,
        took_over: Option<TookOverView>,
        stand_in: Option<StandInView>,
        #[serde(default)]
        earlier_stand_ins: Vec<StandInView>,
        lines: Vec<String>,
    }

    #[derive(Deserialize)]
    struct Answers {
        case: String,
        written_by: Vec<Option<StandInView>>,
        words: Vec<Option<String>>,
    }

    fn cases() -> Cases {
        let cases = include_str!("../../testkit/data/session_model_words.json");
        serde_json::from_str(cases).expect("the cases parse")
    }

    /// The model of a session reads the same on every surface: what a person picked first, and a
    /// sentence for each other model that answered.
    ///
    /// Reached by: `crates/testkit/data/session_model_words.json`, `web/src/features/models/sessionModel.ts`
    #[test]
    fn the_pick_comes_first_and_a_sentence_for_each_other_model_after_it() {
        for of in cases().beside_the_pick {
            let session = serde_json::json!({
                "id": "01JABCDEFGHJKMNPQRSTVWXY01",
                "node": "build",
                "visit": 1,
                "runner": "builder",
                "provider": "claude",
                "model": "asked",
                "model_name": of.model_name,
                "active": false,
                "parked": false,
                "backend": "seatbelt",
            });
            let session = SessionView {
                effort: of.effort,
                took_over: of.took_over,
                stand_in: of.stand_in,
                earlier_stand_ins: of.earlier_stand_ins,
                ..serde_json::from_value(session).expect("a session")
            };
            let words = SessionModelWords::of(&session);
            assert_eq!(words.lines().collect::<Vec<_>>(), of.lines, "{}", of.case);
            assert_eq!(words.to_string(), of.lines.join(". "), "{}", of.case);
        }
    }

    /// Reached by: `crates/testkit/data/session_model_words.json`, `web/src/features/models/sessionModel.ts`
    #[test]
    fn an_answer_says_why_another_model_wrote_it_once_for_each_stretch() {
        for of in cases().on_answers {
            let session = SessionId::example();
            let mut authors = AnswerAuthors::default();
            let answers = of.written_by.iter();
            let words = answers.map(|author| {
                let author = authors.of_next(&session, author.as_ref());
                author.map(|author| author.to_string())
            });
            assert_eq!(words.collect::<Vec<_>>(), of.words, "{}", of.case);
        }
    }
}
