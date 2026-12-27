//! What an answer can point at, and the reading of an answer that points at it.
//!
//! The brief hands out a marker beside each fact, `[[kvtrm3]]`, and keeps what it stands for. The
//! model cites a fact by repeating its marker. Reading its words back turns each marker into the
//! thing it was handed out for, so nothing a model made up becomes a link and no marker ever
//! reaches a screen.
//!
//! What the run wrote stands on the same page, in the same files and in the code the CLI reads,
//! and any of it may hold a name in brackets. So the markers of a question start with a
//! [`MarkerKey`] drawn for that question alone: a request or a line of a file can neither hand out
//! a marker nor pass for one, and `regs[r1]` stays the code it is. Rejected: taking the brackets
//! out of what the page quotes, because nobody quotes the code to the CLI.
//!
//! An answer is read from its start every time it grows. Whatever at its end could still turn out
//! to be a marker, or the start of a draft, waits for the words that decide it. Rejected: a
//! reader that edits the words as they arrive, which shows half a marker when one is cut in two.

use serde::{Deserialize, Serialize};
use yunta_domain::id::TaskId;
use yunta_domain::session_model::StandInView;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::side_chat::{ReferenceTarget, RunReference};

use crate::engine::random_bytes;

const DRAFT_OPENS: &str = "<draft>";
const DRAFT_CLOSES: &str = "</draft>";

/// 60 characters: longer than any marker, and than any name a model makes up in the place of
/// one.
const LONGEST_MARKER: usize = 60;

/// What ends a sentence or a part of it, and takes no comma before it.
const STOPS: [char; 7] = ['.', ',', ';', ':', ')', '!', '?'];

/// What the markers of one question start with. Not a secret: it only has to be something nobody
/// wrote before the question was asked.
#[derive(Debug, Clone)]
pub(super) struct MarkerKey(String);

impl MarkerKey {
    pub(super) fn drawn() -> Result<Self, ProtocolError> {
        /// 5 letters: one chance in three million that a name in the run starts with them.
        const LETTERS: usize = 5;
        /// Without a vowel, so that no word is a key.
        const CONSONANTS: &str = "bcdfghjklmnpqrstvwxz";
        let letters = random_bytes::<LETTERS>()?
            .into_iter()
            .filter_map(|byte| CONSONANTS.chars().cycle().nth(usize::from(byte)));
        Ok(Self(letters.collect()))
    }

    pub(super) fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone)]
pub(super) struct References {
    key: MarkerKey,
    handed_out: Vec<RunReference>,
}

impl References {
    pub(super) fn new(key: MarkerKey) -> Self {
        Self {
            key,
            handed_out: Vec::new(),
        }
    }

    /// The same thing always gets the same marker.
    pub(super) fn mark(&mut self, label: impl Into<String>, to: ReferenceTarget) -> String {
        self.marker_of(&to).unwrap_or_else(|| {
            self.handed_out.push(RunReference {
                label: label.into(),
                to,
            });
            self.marker(self.handed_out.len())
        })
    }

    pub(super) fn marker_of(&self, to: &ReferenceTarget) -> Option<String> {
        let place = self.handed_out.iter().position(|known| known.to == *to)?;
        Some(self.marker(place + 1))
    }

    fn marker(&self, number: usize) -> String {
        format!("[[{}{number}]]", self.key.as_str())
    }

    fn cited(&self, name: &str) -> Option<&RunReference> {
        let number: usize = name.strip_prefix(self.key.as_str())?.parse().ok()?;
        self.handed_out.get(number.checked_sub(1)?)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Answer {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) cites: Vec<RunReference>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) draft: Option<String>,
    /// The model that was asked, by its name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) model_name: Option<String>,
    /// The model that wrote it, when the CLI put another one in the place of the one asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) by: Option<StandInView>,
}

impl Answer {
    pub(super) fn is_empty(&self) -> bool {
        self.text.is_empty() && self.draft.is_none()
    }

    /// What an answer that is not over says, whether more of it comes or it was cut there.
    pub(super) fn so_far(raw: &str, references: &References) -> Self {
        Self::read(raw, references, false)
    }

    /// What an answer that ended by itself says.
    pub(super) fn whole(raw: &str, references: &References) -> Self {
        Self::read(raw, references, true)
    }

    fn read(raw: &str, references: &References, over: bool) -> Self {
        // A terminal obeys control characters, so none of them passes.
        let raw: String = raw
            .chars()
            .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
            .collect();
        let (words, draft) = words_and_draft(&raw, over);
        let (text, cites) = Reading::new(&words, references, over).read();
        let (draft, _) = Reading::new(&draft, references, over).read();
        Self {
            text,
            cites,
            draft: (!draft.is_empty()).then_some(draft),
            model_name: None,
            by: None,
        }
    }
}

/// The words of an answer and its draft, apart from each other and without the tags. Taking them
/// apart comes before anything is read in them, or a tag inside a marker would hide it. A tag in
/// code is code.
fn words_and_draft(raw: &str, over: bool) -> (String, String) {
    let (mut words, mut draft) = (String::new(), String::new());
    let mut in_draft = false;
    let mut in_code = None;
    let mut rest = raw;
    while let Some(next) = rest.chars().next() {
        if next == '<' && in_code.is_none() {
            if let Some(after) = rest.strip_prefix(DRAFT_OPENS) {
                if !draft.is_empty() {
                    draft.push('\n');
                }
                (in_draft, rest) = (true, after);
                continue;
            }
            if let Some(after) = rest.strip_prefix(DRAFT_CLOSES) {
                (in_draft, rest) = (false, after);
                continue;
            }
            if !over && (DRAFT_OPENS.starts_with(rest) || DRAFT_CLOSES.starts_with(rest)) {
                break;
            }
        }
        let ticks = backticks(rest);
        if ticks > 0 {
            in_code = match in_code {
                None => Some(ticks),
                Some(open) if open == ticks => None,
                open => open,
            };
        }
        let (taken, after) = rest.split_at(ticks.max(next.len_utf8()));
        let part = if in_draft { &mut draft } else { &mut words };
        part.push_str(taken);
        rest = after;
    }
    (words, draft)
}

fn backticks(text: &str) -> usize {
    text.len() - text.trim_start_matches('`').len()
}

/// What stands at a place of an answer.
enum Found<'a> {
    /// The names of a marker. `len` holds the brackets around them too.
    Marker {
        names: Vec<&'a str>,
        len: usize,
    },
    /// Everything from there on could be a marker that is not over.
    Unfinished,
    Words,
}

/// Code the reading is in.
struct Code {
    /// How many backticks opened it.
    ticks: usize,
    /// Where in the text they are.
    from: usize,
    /// Whether a marker was taken out of it.
    marked: bool,
}

/// The reading of the words of an answer, or of its draft, without their markers.
struct Reading<'a> {
    rest: &'a str,
    references: &'a References,
    over: bool,
    text: String,
    cites: Vec<RunReference>,
    code: Option<Code>,
}

impl<'a> Reading<'a> {
    fn new(part: &'a str, references: &'a References, over: bool) -> Self {
        Self {
            rest: part,
            references,
            over,
            text: String::new(),
            cites: Vec::new(),
            code: None,
        }
    }

    fn read(mut self) -> (String, Vec<RunReference>) {
        while let Some(next) = self.rest.chars().next() {
            let waits = match self.found_at(self.rest) {
                Found::Marker { names, len } => {
                    self.cites_what_was_handed_out(&names);
                    self.rest = &self.rest[len..];
                    if let Some(code) = &mut self.code {
                        code.marked = true;
                    }
                    self.closes_the_gap()
                }
                Found::Unfinished => true,
                Found::Words if next == '`' => self.takes_backticks(),
                Found::Words => {
                    self.text.push(next);
                    self.rest = &self.rest[next.len_utf8()..];
                    false
                }
            };
            if waits {
                break;
            }
        }
        if !self.over {
            self.holds_what_a_marker_would_take();
        }
        (self.text.trim().to_string(), self.cites)
    }

    fn cites_what_was_handed_out(&mut self, names: &[&str]) {
        for cited in names.iter().filter_map(|name| self.references.cited(name)) {
            if self.cites.iter().all(|known| known.to != cited.to) {
                self.cites.push(cited.clone());
            }
        }
    }

    /// Leaves the words around a marker as if it had never been there: one that follows it with
    /// its comma, the parentheses that held it, the space and the comma that led to it. Returns
    /// whether that waits for what comes next.
    fn closes_the_gap(&mut self) -> bool {
        let after = self.rest.trim_start_matches([' ', ',', ';']);
        match self.found_at(after) {
            Found::Marker { .. } => {
                self.rest = after;
                return false;
            }
            Found::Unfinished => return true,
            Found::Words => {}
        }
        if self.rest.starts_with(')') && self.text.ends_with('(') {
            self.text.pop();
            self.rest = &self.rest[1..];
        }
        if self.text.is_empty() || self.text.ends_with('\n') {
            self.rest = self.rest.trim_start_matches(' ');
        } else if !self.rest.starts_with(char::is_alphanumeric) {
            let stops = self.rest.is_empty() || self.rest.starts_with(STOPS);
            let led_to_it: &[char] = if stops { &[' ', ',', ';'] } else { &[' '] };
            self.text
                .truncate(self.text.trim_end_matches(led_to_it).len());
        }
        false
    }

    /// Code that held nothing but a marker goes with it. Returns whether that waits for what
    /// comes next, which may be the backticks that end the code.
    fn takes_backticks(&mut self) -> bool {
        let ticks = backticks(self.rest);
        let (run, rest) = self.rest.split_at(ticks);
        self.rest = rest;
        match self.code.take() {
            None => {
                self.code = Some(Code {
                    ticks,
                    from: self.text.len(),
                    marked: false,
                });
            }
            Some(code) if code.ticks != ticks => {
                let may_close_it = !self.over && self.rest.is_empty() && ticks < code.ticks;
                self.code = Some(code);
                if may_close_it {
                    return true;
                }
            }
            Some(code) if code.marked && self.text[code.from + ticks..].trim().is_empty() => {
                self.text.truncate(code.from);
                return self.closes_the_gap();
            }
            Some(_) => {}
        }
        self.text.push_str(run);
        false
    }

    /// A space, a comma, a parenthesis or the start of a code at the end of what is shown would go
    /// with a marker that came next.
    fn holds_what_a_marker_would_take(&mut self) {
        let hold = |text: &mut String| {
            text.truncate(text.trim_end_matches([' ', ',', ';', '(']).len());
        };
        hold(&mut self.text);
        if let Some(code) = &self.code {
            if self.text[code.from + code.ticks..].trim().is_empty() {
                self.text.truncate(code.from);
                hold(&mut self.text);
            }
        }
    }

    fn found_at(&self, at: &'a str) -> Found<'a> {
        match self.between_brackets(at) {
            Found::Words => self.with_the_key(at),
            found => found,
        }
    }

    /// `[[the plan]]`: names between the brackets of a marker, whoever made them up. In code they
    /// are a line of a file, `[[bin]]`, and stay.
    fn between_brackets(&self, at: &'a str) -> Found<'a> {
        let Some(inner) = at.strip_prefix("[[").filter(|_| self.code.is_none()) else {
            return Found::Words;
        };
        let (inside, closed) = match inner.split_once("]]") {
            Some((inside, _)) => (inside, true),
            None => (inner.strip_suffix(']').unwrap_or(inner), false),
        };
        let fits =
            inside.chars().count() <= LONGEST_MARKER && !inside.contains(['[', ']', '`', '\n']);
        let starts_a_name = inside.trim_start().chars().next().map(char::is_alphabetic);
        match (starts_a_name, closed) {
            _ if !fits => Found::Words,
            (Some(true), true) => Found::Marker {
                names: names_in(inside).collect(),
                len: "[[".len() + inside.len() + "]]".len(),
            },
            (Some(true) | None, false) if !self.over => Found::Unfinished,
            _ => Found::Words,
        }
    }

    /// Names with the key, whatever the model left of the brackets around them: both pairs, one,
    /// a bracket short or none, in code too.
    fn with_the_key(&self, at: &'a str) -> Found<'a> {
        let key = self.references.key.as_str();
        let inner = at.trim_start_matches('[');
        let in_brackets = inner.len() < at.len();
        let mut rest = if in_brackets {
            inner.trim_start_matches(' ')
        } else {
            inner
        };
        if key.starts_with(rest) && !self.over {
            return Found::Unfinished;
        }
        let mut names = Vec::new();
        while let Some(after) = rest.strip_prefix(key) {
            let after = after.trim_start_matches(|c: char| c.is_ascii_digit());
            names.push(&rest[..rest.len() - after.len()]);
            let next = after.trim_start_matches([' ', ',', ';']);
            rest = if next.starts_with(key) { next } else { after };
        }
        if names.is_empty() {
            return Found::Words;
        }
        if rest.is_empty() && !self.over {
            return Found::Unfinished;
        }
        let closing = rest.trim_start_matches(' ');
        if in_brackets && closing.starts_with(']') {
            rest = closing.trim_start_matches(']');
        }
        Found::Marker {
            names,
            len: at.len() - rest.len(),
        }
    }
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

fn names_in(inside: &str) -> impl Iterator<Item = &str> {
    inside
        .split([',', ';', ' '])
        .filter(|name| !name.is_empty())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    const KEY: &str = "kvtrm";

    fn handed_out() -> References {
        let mut references = References::new(MarkerKey(KEY.to_string()));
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
        assert_eq!(references.mark("again", file.clone()), "[[kvtrm2]]");
        assert_eq!(
            references.mark("record", ReferenceTarget::Record),
            "[[kvtrm4]]"
        );
        assert_eq!(references.marker_of(&file).as_deref(), Some("[[kvtrm2]]"));
        let answer = Answer::whole("[[kvtrm2]]", &references);
        assert_eq!(cited(&answer), ["src/b.rs"]);
    }

    /// What the run wrote was there before the question, so it cannot start like its markers.
    #[test]
    fn every_question_draws_its_own_key() {
        let keys: std::collections::BTreeSet<String> = (0..20)
            .map(|_| MarkerKey::drawn().unwrap().as_str().to_string())
            .collect();
        assert!(keys.len() > 15, "{keys:?}");
        for key in keys {
            assert!(key.len() == KEY.len(), "{key}");
            assert!(!key.contains(['a', 'e', 'i', 'o', 'u', 'y']), "{key}");
        }
    }

    #[test]
    fn markers_become_cites_and_leave_the_words_whole() {
        for (raw, text, cites) in [
            (
                "It caps the wait [[kvtrm1]].",
                "It caps the wait.",
                vec!["src/a.rs"],
            ),
            (
                "Two files [[kvtrm2]], [[kvtrm1]]; done",
                "Two files; done",
                vec!["src/b.rs", "src/a.rs"],
            ),
            (
                "Two files [[kvtrm2, kvtrm1]] changed",
                "Two files changed",
                vec!["src/b.rs", "src/a.rs"],
            ),
            (
                "Both ([[kvtrm1]]) say so [[kvtrm1]]",
                "Both say so",
                vec!["src/a.rs"],
            ),
            (
                "[[kvtrm3]] The wait.\n[[kvtrm1]] Next.",
                "The wait.\nNext.",
                vec!["src/c.rs", "src/a.rs"],
            ),
            ("Glued[[kvtrm1]]words", "Gluedwords", vec!["src/a.rs"]),
            // The model kept the name and lost a bracket.
            ("One [kvtrm2] bracket", "One bracket", vec!["src/b.rs"]),
            ("The cap [[kvtrm1] holds", "The cap holds", vec!["src/a.rs"]),
            ("The cap [kvtrm1]] holds", "The cap holds", vec!["src/a.rs"]),
            ("The cap holds [[kvtrm1]", "The cap holds", vec!["src/a.rs"]),
            ("The cap holds [[kvtrm1", "The cap holds", vec!["src/a.rs"]),
            ("The cap holds, kvtrm1.", "The cap holds.", vec!["src/a.rs"]),
            (
                "The cap, [[kvtrm1]], holds",
                "The cap, holds",
                vec!["src/a.rs"],
            ),
            // In code a marker is still one, and code that was all marker goes.
            ("In `x [[kvtrm1]]` too", "In `x` too", vec!["src/a.rs"]),
            (
                "The cap `[[kvtrm1]]` holds",
                "The cap holds",
                vec!["src/a.rs"],
            ),
            (
                "The cap (`kvtrm1`) holds",
                "The cap holds",
                vec!["src/a.rs"],
            ),
        ] {
            let answer = Answer::whole(raw, &handed_out());
            assert_eq!(answer.text, text, "{raw}");
            assert_eq!(cited(&answer), cites, "{raw}");
        }
    }

    #[test]
    fn an_unknown_marker_never_shows_and_cites_nothing() {
        for raw in [
            "It holds [[kvtrm9]].",
            "It holds [[kvtrm0]].",
            "It holds [[kvtrm99999999999999999999999]].",
            "It holds [[kvtrm]].",
            "It holds [kvtrm77].",
            "It holds kvtrm9.",
            "It holds [[r1]].",
            "It holds [[the plan]].",
            "It holds [[src/a.rs:8]].",
            "It holds [[record, kvtrm9]].",
        ] {
            let answer = Answer::whole(raw, &handed_out());
            assert_eq!(answer.text, "It holds.", "{raw}");
            assert!(answer.cites.is_empty(), "{raw}");
        }
    }

    /// Neither the code nor the words of a run become a source because they look like one.
    #[test]
    fn code_and_plain_brackets_stay_as_written() {
        for raw in [
            "It adds `[[bin]]` to the manifest.",
            "It runs `[[ -f x ]] && y`.",
            "It loads `ldr r0, [r1]` and stores `str r2, [r977]`.",
            "It reads `mem[r1]`, `regs[[r2]]` and mem[r3].",
            "The test `a[0]` and [1] stay.",
            "The pairs [[1, 2], [3, 4]] stay.",
            "Pick one of [a, b].",
            "a < b and `<draft>` too",
            "It opens [[the plan and never closes it",
            "It closes [[the plan] once",
        ] {
            let answer = Answer::whole(raw, &handed_out());
            assert_eq!(answer.text, raw);
            assert!(answer.cites.is_empty(), "{raw}");
        }
    }

    #[test]
    fn an_answer_that_was_cut_ends_before_what_is_not_over() {
        for raw in [
            "It holds [",
            "It holds [[",
            "It holds [[kv",
            "It holds [[kvtrm1",
            "It holds [[the pl",
            "It holds ([[kvtrm",
            "It holds kvtrm1",
            "It holds `",
            "It holds <dra",
        ] {
            let answer = Answer::so_far(raw, &handed_out());
            assert_eq!(answer.text, "It holds", "{raw}");
            assert!(answer.cites.is_empty(), "{raw}");
        }
    }

    #[test]
    fn an_order_becomes_a_sentence_and_a_draft() {
        let answer = Answer::whole(
            "I only answer here, so nothing was sent.\n<draft>Add a test for attempt 0 [[kvtrm1]].",
            &handed_out(),
        );
        assert_eq!(answer.text, "I only answer here, so nothing was sent.");
        assert_eq!(answer.draft.as_deref(), Some("Add a test for attempt 0."));
        assert!(answer.cites.is_empty(), "a draft cites nothing");
        let twice = "<draft>One.</draft> Or: <draft>Two.</draft>";
        let answer = Answer::whole(twice, &handed_out());
        assert_eq!(answer.draft.as_deref(), Some("One.\nTwo."));
        assert!(Answer::whole(" <draft> </draft> ", &handed_out()).is_empty());
    }

    #[test]
    fn a_terminal_gets_no_control_character_from_an_answer() {
        let raw = "red \u{1b}[31mtext\u{7}\r\n\tnext [[kv\u{7}trm1]]";
        let answer = Answer::whole(raw, &handed_out());
        assert_eq!(answer.text, "red [31mtext\n\tnext");
        assert_eq!(cited(&answer), ["src/a.rs"]);
    }

    /// Whatever the pieces an answer is made of and wherever it is cut, nobody reads the key of a
    /// marker or a tag, and nothing somebody read is taken back.
    #[test]
    fn an_answer_only_grows() {
        /// 4,000 answers take a third of a second and meet every pair of pieces many times.
        const ANSWERS: usize = 4_000;
        const PIECES: &[&str] = &[
            "[[kvtrm1]]",
            "[[kvtrm2",
            "kvtrm3",
            "kv",
            "[[",
            "[",
            "]]",
            "]",
            "[[the plan]]",
            "[[r1]]",
            "<draft>",
            "</draft>",
            "<",
            "`",
            "``",
            "(",
            ")",
            ", ",
            "; ",
            ". ",
            " ",
            "\n",
            "cap",
            "é",
            "k",
            "1",
        ];
        let references = handed_out();
        let mut drawn: u64 = 7;
        let mut draw = |below: usize| {
            // The numbers of a linear congruential generator: the same answers every time.
            drawn = drawn
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            usize::try_from(drawn >> 33).unwrap() % below
        };
        for _ in 0..ANSWERS {
            let raw: String = (0..=draw(9)).map(|_| PIECES[draw(PIECES.len())]).collect();
            let grown = raw
                .char_indices()
                .map(|(end, _)| Answer::so_far(&raw[..end], &references))
                .chain([
                    Answer::so_far(&raw, &references),
                    Answer::whole(&raw, &references),
                ]);
            let mut read = [String::new(), String::new()];
            for part in grown {
                let shown = [part.text, part.draft.unwrap_or_default()];
                for (now, before) in shown.iter().zip(&read) {
                    assert!(now.starts_with(before), "{raw:?} took back {before:?}");
                    assert!(!now.contains(KEY), "{raw:?} shows {now:?}");
                }
                read = shown;
            }
        }
    }
}
