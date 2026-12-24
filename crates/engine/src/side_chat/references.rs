//! What an answer can point at, and the reading of an answer that points at it.
//!
//! The brief hands out a marker beside each fact, `[[r3]]`, and keeps what it stands for. The
//! model cites a fact by repeating its marker. Reading its words back turns each marker into the
//! thing it was handed out for and drops the rest, so nothing an agent wrote and nothing a model
//! made up becomes a link, and no marker ever reaches a screen.
//!
//! An answer is read whole every time it grows. Whatever at its end could still turn out to be a
//! marker, or the start of a draft, waits for the words that decide it. Rejected: a reader that
//! edits the words as they arrive, which shows half a marker when one is cut in two.

use serde::{Deserialize, Serialize};
use yunta_domain::id::TaskId;
use yunta_protocol::side_chat::{ReferenceTarget, RunReference};

/// What opens and closes the words a person could send to the run.
const DRAFT_OPENS: &str = "<draft>";
const DRAFT_CLOSES: &str = "</draft>";

/// 60 characters: longer than any marker, and than any name a model makes up in the place of
/// one.
const LONGEST_MARKER: usize = 60;

/// The things of a run handed out to be cited, each under its marker.
#[derive(Debug, Clone, Default)]
pub(super) struct References(Vec<RunReference>);

impl References {
    /// The marker that cites `to`. The same thing always gets the same one.
    pub(super) fn mark(&mut self, label: impl Into<String>, to: ReferenceTarget) -> String {
        self.marker_of(&to).unwrap_or_else(|| {
            self.0.push(RunReference {
                label: label.into(),
                to,
            });
            marker(self.0.len() - 1)
        })
    }

    /// The marker of `to`, when it was handed out.
    pub(super) fn marker_of(&self, to: &ReferenceTarget) -> Option<String> {
        let place = self.0.iter().position(|known| known.to == *to)?;
        Some(marker(place))
    }

    fn cited(&self, name: &str) -> Option<&RunReference> {
        let place: usize = name.strip_prefix('r')?.parse().ok()?;
        self.0.get(place.checked_sub(1)?)
    }
}

/// What was said, without a marker in it: the words, what they cite, and what they propose to
/// send.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Answer {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) cites: Vec<RunReference>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) draft: Option<String>,
}

impl Answer {
    pub(super) fn is_empty(&self) -> bool {
        self.text.is_empty() && self.draft.is_none()
    }

    /// Reads what a model has said so far.
    pub(super) fn growing(raw: &str, references: &References) -> Self {
        Reading::new(raw, references, false).answer()
    }

    /// Reads everything a model said.
    pub(super) fn whole(raw: &str, references: &References) -> Self {
        Reading::new(raw, references, true).answer()
    }
}

/// What the text that starts at a `[` is.
enum Bracket<'a> {
    /// Names between brackets, of what was handed out or of nothing.
    Marker {
        names: Vec<&'a str>,
        len: usize,
    },
    /// Everything there is could be the start of a marker.
    Unfinished,
    Text,
}

struct Reading<'a> {
    rest: &'a str,
    references: &'a References,
    whole: bool,
    text: String,
    draft: Option<String>,
    in_draft: bool,
    cites: Vec<RunReference>,
    /// How many backticks opened the code the reading is in.
    code: Option<usize>,
}

impl<'a> Reading<'a> {
    fn new(raw: &'a str, references: &'a References, whole: bool) -> Self {
        Self {
            rest: raw,
            references,
            whole,
            text: String::new(),
            draft: None,
            in_draft: false,
            cites: Vec::new(),
            code: None,
        }
    }

    fn answer(mut self) -> Answer {
        while let Some(next) = self.rest.chars().next() {
            let held = match next {
                '`' => {
                    self.backticks();
                    false
                }
                '[' => self.bracket(),
                '<' if self.code.is_none() => self.tag(),
                _ => {
                    self.take(next);
                    false
                }
            };
            if held {
                break;
            }
        }
        let draft = self.draft.map(|draft| draft.trim().to_string());
        Answer {
            text: self.text.trim().to_string(),
            cites: self.cites,
            draft: draft.filter(|draft| !draft.is_empty()),
        }
    }

    fn out(&mut self) -> &mut String {
        if self.in_draft {
            self.draft.get_or_insert_default()
        } else {
            &mut self.text
        }
    }

    /// Moves one character to what was said. A terminal obeys control characters, so none of
    /// them passes.
    fn take(&mut self, next: char) {
        self.rest = &self.rest[next.len_utf8()..];
        if !next.is_control() || matches!(next, '\n' | '\t') {
            self.out().push(next);
        }
    }

    fn backticks(&mut self) {
        let ticks = self.rest.len() - self.rest.trim_start_matches('`').len();
        let (run, rest) = self.rest.split_at(ticks);
        self.rest = rest;
        self.out().push_str(run);
        self.code = match self.code {
            None => Some(ticks),
            Some(open) if open == ticks => None,
            open => open,
        };
    }

    /// Reads `<draft>` and `</draft>`. Returns whether the reading waits for the rest of one.
    fn tag(&mut self) -> bool {
        for (tag, opens) in [(DRAFT_OPENS, true), (DRAFT_CLOSES, false)] {
            if let Some(rest) = self.rest.strip_prefix(tag) {
                self.rest = rest;
                self.in_draft = opens;
                return false;
            }
            if tag.starts_with(self.rest) && !self.whole {
                return true;
            }
        }
        self.take('<');
        false
    }

    /// Reads what starts at a `[`. Returns whether the reading waits for the rest of it.
    fn bracket(&mut self) -> bool {
        let (names, len) = match self.bracket_at(self.rest) {
            Bracket::Text => {
                self.take('[');
                return false;
            }
            // Half a marker at the end of everything is nobody's word.
            Bracket::Unfinished => return true,
            Bracket::Marker { names, len } => (names, len),
        };
        let cited: Vec<RunReference> = names
            .iter()
            .filter_map(|name| self.references.cited(name))
            .filter(|_| !self.in_draft)
            .cloned()
            .collect();
        for reference in cited {
            if self.cites.iter().all(|known| known.to != reference.to) {
                self.cites.push(reference);
            }
        }
        self.rest = &self.rest[len..];
        self.close_the_gap()
    }

    /// Leaves the words around a marker as if it had never been there: one that follows it with
    /// its comma, the parentheses that held it, the space before it.
    fn close_the_gap(&mut self) -> bool {
        let after = self.rest.trim_start_matches([' ', ',', ';']);
        if after.is_empty() && !self.whole {
            return true;
        }
        if after.starts_with('[') && !matches!(self.bracket_at(after), Bracket::Text) {
            self.rest = after;
            return false;
        }
        let inside_parentheses = self.rest.starts_with(')') && self.out().ends_with('(');
        if inside_parentheses {
            self.out().pop();
            self.rest = &self.rest[1..];
        }
        if self.out().is_empty() || self.out().ends_with('\n') {
            self.rest = self.rest.trim_start_matches(' ');
        } else if !self.rest.starts_with(char::is_alphanumeric) {
            let kept = self.out().trim_end_matches(' ').len();
            self.out().truncate(kept);
        }
        false
    }

    /// What the `[` that starts `at` opens. Inside code only a marker that was handed out is one:
    /// `[[bin]]` is a line of a file there.
    fn bracket_at(&self, at: &'a str) -> Bracket<'a> {
        let (inner, closes) = match at.strip_prefix("[[") {
            Some(inner) => (inner, "]]"),
            None => (&at[1..], "]"),
        };
        let handed_out = |name: &str| {
            name.strip_prefix('r').is_some_and(|number| {
                !number.is_empty() && number.chars().all(|digit| digit.is_ascii_digit())
            })
        };
        let made_up = |name: &str| {
            closes == "]]" && self.code.is_none() && name.starts_with(char::is_alphabetic)
        };
        let Some(end) = inner.find(closes) else {
            let could_be_one = split_names(inner.trim_end_matches(']'))
                .all(|name| name.is_empty() || name == "r" || handed_out(name) || made_up(name));
            let fits = inner.chars().count() <= LONGEST_MARKER && !inner.contains('\n');
            let only_a_bracket = self.whole && closes == "]" && inner.is_empty();
            return if could_be_one && fits && !only_a_bracket {
                Bracket::Unfinished
            } else {
                Bracket::Text
            };
        };
        let inside = &inner[..end];
        let names: Vec<&str> = split_names(inside).collect();
        let fits = inside.chars().count() <= LONGEST_MARKER && !inside.contains('\n');
        if fits && names.iter().all(|name| handed_out(name) || made_up(name)) {
            Bracket::Marker {
                names,
                len: at.len() - inner.len() + end + closes.len(),
            }
        } else {
            Bracket::Text
        }
    }
}

/// The marker of the thing at `place` among those handed out.
fn marker(place: usize) -> String {
    format!("[[r{}]]", place + 1)
}

pub(super) fn task_label(task: &TaskId) -> String {
    format!("plan/{task}")
}

pub(super) fn choice_label(choice: &TaskId) -> String {
    format!("choice/{choice}")
}

pub(super) fn line_label(path: &str, line: usize) -> String {
    format!("{path}:{line}")
}

fn split_names(inside: &str) -> impl Iterator<Item = &str> {
    inside.split([',', ';']).map(str::trim)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn handed_out() -> References {
        let mut references = References::default();
        for path in ["src/a.rs", "src/b.rs", "src/c.rs"] {
            references.mark(
                path,
                ReferenceTarget::File {
                    path: path.to_string(),
                },
            );
        }
        references
    }

    fn cited(answer: &Answer) -> Vec<&str> {
        answer
            .cites
            .iter()
            .map(|cite| cite.label.as_str())
            .collect()
    }

    #[test]
    fn a_thing_has_one_marker() {
        let mut references = handed_out();
        let file = ReferenceTarget::File {
            path: "src/b.rs".to_string(),
        };
        assert_eq!(references.mark("again", file.clone()), "[[r2]]");
        assert_eq!(references.mark("record", ReferenceTarget::Record), "[[r4]]");
        assert_eq!(references.marker_of(&file).as_deref(), Some("[[r2]]"));
        let answer = Answer::whole("[[r2]]", &references);
        assert_eq!(cited(&answer), ["src/b.rs"]);
    }

    #[test]
    fn markers_become_cites_and_leave_the_words_whole() {
        for (raw, text, cites) in [
            (
                "It caps the wait [[r1]].",
                "It caps the wait.",
                vec!["src/a.rs"],
            ),
            (
                "Two files [[r2]], [[r1]]; done",
                "Two files; done",
                vec!["src/b.rs", "src/a.rs"],
            ),
            (
                "Two files [[r2, r1]] changed",
                "Two files changed",
                vec!["src/b.rs", "src/a.rs"],
            ),
            (
                "Both ([[r1]]) say so [[r1]]",
                "Both say so",
                vec!["src/a.rs"],
            ),
            (
                "[[r3]] The wait.\n[[r1]] Next.",
                "The wait.\nNext.",
                vec!["src/c.rs", "src/a.rs"],
            ),
            ("One [r2] bracket", "One bracket", vec!["src/b.rs"]),
            ("Glued[[r1]]words", "Gluedwords", vec!["src/a.rs"]),
        ] {
            let answer = Answer::whole(raw, &handed_out());
            assert_eq!(answer.text, text, "{raw}");
            assert_eq!(cited(&answer), cites, "{raw}");
        }
    }

    #[test]
    fn an_unknown_marker_never_shows_and_cites_nothing() {
        for raw in [
            "It holds [[r9]].",
            "It holds [[r0]].",
            "It holds [[r99999999999999999999999]].",
            "It holds [[the plan]].",
            "It holds [[src/a.rs:8]].",
            "It holds [r77].",
            "It holds [[r9",
            "It holds [[",
        ] {
            let answer = Answer::whole(raw, &handed_out());
            assert_eq!(answer.text.trim_end_matches('.'), "It holds", "{raw}");
            assert!(answer.cites.is_empty(), "{raw}");
        }
    }

    #[test]
    fn code_and_plain_brackets_stay_as_written() {
        for raw in [
            "It adds `[[bin]]` to the manifest.",
            "It runs `[[ -f x ]] && y`.",
            "The test `a[0]` and [1] stay.",
            "Pick one of [a, b].",
            "a < b and `<draft>` too",
        ] {
            assert_eq!(Answer::whole(raw, &handed_out()).text, raw);
        }
        let answer = Answer::whole("In code `x [[r1]]` too", &handed_out());
        assert_eq!(answer.text, "In code `x` too");
        assert_eq!(cited(&answer), ["src/a.rs"]);
    }

    #[test]
    fn a_marker_or_a_draft_cut_anywhere_never_flashes() {
        let raw = "The cap [[r1]], [[r9]] holds ([[r2, r3]]). <draft>Add [[r1]] a test.</draft>";
        let whole = Answer::whole(raw, &handed_out());
        assert_eq!(whole.text, "The cap holds.");
        assert_eq!(whole.draft.as_deref(), Some("Add a test."));
        for end in 0..=raw.len() {
            let grown = Answer::growing(&raw[..end], &handed_out());
            let shown = format!("{}|{}", grown.text, grown.draft.unwrap_or_default());
            for piece in ["[", "]", "<", ">", "r1", "r2", "r9", "draft"] {
                assert!(!shown.contains(piece), "{end}: {shown}");
            }
            assert!(
                whole
                    .text
                    .starts_with(grown.text.trim_end_matches(['(', '.', ' '])),
                "{end}: {}",
                grown.text
            );
        }
    }

    #[test]
    fn an_order_becomes_a_sentence_and_a_draft() {
        let answer = Answer::whole(
            "I only answer here, so nothing was sent.\n<draft>Add a test for attempt 0.",
            &handed_out(),
        );
        assert_eq!(answer.text, "I only answer here, so nothing was sent.");
        assert_eq!(answer.draft.as_deref(), Some("Add a test for attempt 0."));
        assert!(Answer::whole(" <draft> </draft> ", &handed_out()).is_empty());
    }

    #[test]
    fn a_terminal_gets_no_control_character_from_an_answer() {
        let answer = Answer::whole("red \u{1b}[31mtext\u{7}\r\n\tnext", &handed_out());
        assert_eq!(answer.text, "red [31mtext\n\tnext");
    }
}
