//! The answers a person gives to the questions of an agent, as the log keeps them: one text the
//! agent reads as it is, and the way back from it to who asked what.

use std::collections::BTreeMap;

use serde_json::Value;
use yunta_domain::breakdown::counted;
use yunta_domain::document::{QuestionType, QuestionsDocument};

/// What stands before the answers, so an agent tells them from a comment.
const HEADING: &str = "Structured answers:";
const COMMENT: &str = "Additional comment: ";

/// Absent when the person wrote nothing.
pub(crate) fn as_kept(answers: &BTreeMap<String, Value>, freeform: Option<&str>) -> Option<String> {
    let trimmed_freeform = freeform.map(str::trim).filter(|s| !s.is_empty());
    if answers.is_empty() {
        return trimmed_freeform.map(str::to_string);
    }
    let mut lines = Vec::with_capacity(answers.len() + 2);
    lines.push(HEADING.to_string());
    for (k, v) in answers {
        let rendered = match v {
            Value::String(s) => s.clone(),
            Value::Bool(b) => b.to_string(),
            other => other.to_string(),
        };
        lines.push(format!("  - {k}: {rendered}"));
    }
    if let Some(note) = trimmed_freeform {
        lines.push(format!("{COMMENT}{note}"));
    }
    Some(lines.join("\n"))
}

/// What a kept text says to a person: the answer in a few words, and the rest of what they
/// wrote. When one question was asked its value answers it; an answer to one of several goes
/// beside its question.
pub(crate) fn as_said(
    kept: &str,
    asked: Option<&QuestionsDocument>,
) -> (Option<String>, Option<String>) {
    let some = |text: String| (!text.trim().is_empty()).then_some(text);
    let Some(rest) = kept.strip_prefix(HEADING) else {
        return (None, some(kept.to_owned()));
    };
    let questions = asked.map_or(&[][..], |asked| &asked.questions);
    let mut answers: Vec<(&str, String)> = Vec::new();
    let mut comment: Option<String> = None;
    for line in rest.trim_start_matches('\n').lines() {
        // Whatever a person writes in several lines belongs to what they were answering.
        if let Some(comment) = &mut comment {
            comment.push('\n');
            comment.push_str(line);
        } else if let Some(said) = line.strip_prefix(COMMENT) {
            comment = Some(said.to_owned());
        } else if let Some((question, value)) = questions.iter().find_map(|question| {
            let value = line
                .strip_prefix("  - ")?
                .strip_prefix(question.id.as_str())?;
            Some((question, value.strip_prefix(": ")?))
        }) {
            let said = match (question.kind, value) {
                (QuestionType::Bool, "true") => "Yes",
                (QuestionType::Bool, "false") => "No",
                _ => value,
            };
            answers.push((question.text.as_str(), said.to_owned()));
        } else if let Some((_, value)) = answers.last_mut() {
            value.push('\n');
            value.push_str(line);
        }
    }
    match answers.as_slice() {
        [] => (None, comment.or_else(|| some(rest.trim().to_owned()))),
        [(_, value)] if questions.len() == 1 => (Some(value.clone()), comment),
        given => {
            let mut lines: Vec<String> = given
                .iter()
                .map(|(question, value)| format!("{question} {value}"))
                .collect();
            lines.extend(comment);
            (
                Some(counted(given.len(), "answer", "answers")),
                some(lines.join("\n")),
            )
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use yunta_domain::document::QuestionItem;
    use yunta_domain::id::TaskId;

    fn questions(asked: &[(&str, &str)]) -> QuestionsDocument {
        QuestionsDocument {
            questions: asked
                .iter()
                .map(|(id, text)| QuestionItem {
                    id: TaskId::parse(id).unwrap(),
                    text: (*text).to_owned(),
                    kind: QuestionType::Text,
                    values: Vec::new(),
                    required: true,
                    assumes: None,
                })
                .collect(),
        }
    }

    fn given(answers: &[(&str, &str)]) -> BTreeMap<String, Value> {
        answers
            .iter()
            .map(|(id, value)| ((*id).to_owned(), Value::String((*value).to_owned())))
            .collect()
    }

    /// Reached by: `crates/engine/src/engine.rs`.
    #[test]
    fn what_a_person_answers_is_read_back_beside_its_question() {
        let one = questions(&[("cap", "How long may a retry wait?")]);
        let two = questions(&[
            ("cap", "How long may a retry wait?"),
            ("guide", "Does the guide say it?"),
        ]);
        let read = |answers: &[(&str, &str)], comment, asked| {
            as_said(&as_kept(&given(answers), comment).unwrap(), Some(asked))
        };
        let said =
            |answer: &str, text: Option<&str>| (Some(answer.to_owned()), text.map(str::to_owned));
        assert_eq!(
            read(&[("cap", "30 seconds")], None, &one),
            said("30 seconds", None)
        );
        assert_eq!(
            read(&[("cap", "30 seconds")], Some("Ask again\nin June"), &one),
            said("30 seconds", Some("Ask again\nin June"))
        );
        assert_eq!(
            read(&[("cap", "30 seconds")], None, &two),
            said("1 answer", Some("How long may a retry wait? 30 seconds"))
        );
        assert_eq!(
            read(
                &[("cap", "30 seconds\nor a minute"), ("guide", "yes")],
                Some("Thanks"),
                &two
            ),
            said(
                "2 answers",
                Some(
                    "How long may a retry wait? 30 seconds\nor a minute\n\
                     Does the guide say it? yes\nThanks"
                )
            )
        );
        assert_eq!(
            read(&[("guide", "yes")], None, &two),
            said("1 answer", Some("Does the guide say it? yes"))
        );
        let mut yes_or_no = questions(&[("guide", "Does the guide say it?")]);
        yes_or_no.questions[0].kind = QuestionType::Bool;
        assert_eq!(
            read(&[("guide", "true")], None, &yes_or_no),
            said("Yes", None)
        );
        assert_eq!(
            as_said("Leave it as it is", Some(&one)),
            (None, Some("Leave it as it is".to_owned()))
        );
    }
}
