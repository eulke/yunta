//! What a step changes, file by file.
//!
//! A plan can show a file in more than one piece, and what a person points at is a line of the
//! file. So the lines of a file go on counting from one piece to the next: a number names one line
//! wherever it is written, in a note, in an address or in what the agent reads. The rejected
//! alternative counts each piece from 1, which makes a note on the second piece quote the first.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::PlanStep;
use crate::document::split_lines;

/// What a step changes in one file. Not a file of the run, whose lines are the ones it has on
/// disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PlannedFile {
    pub path: String,
    /// In the order of the plan, one at least.
    pub pieces: Vec<PlannedPiece>,
}

/// One stretch of a file as a plan shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlannedPiece {
    Code {
        /// The number of its first line.
        from: u32,
        code: String,
        /// What it changes, when nothing over it says so already.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        what: Option<String>,
    },
    /// What it changes, for a piece with no code. Its words are what a person points at.
    Words { from: u32, words: String },
}

impl PlannedPiece {
    /// What a person points at, with the number each line goes by.
    pub fn lines(&self) -> impl Iterator<Item = (u32, &str)> {
        let (from, text) = match self {
            Self::Code { from, code, .. } => (*from, code),
            Self::Words { from, words } => (*from, words),
        };
        (from..).zip(split_lines(text))
    }
}

impl PlannedFile {
    /// Every line of it a person can point at, each number once.
    pub fn lines(&self) -> impl Iterator<Item = (u32, &str)> {
        self.pieces.iter().flat_map(PlannedPiece::lines)
    }
}

impl PlanStep {
    /// What it changes, one entry a file, in the order its plan names them.
    #[must_use]
    pub fn by_file(&self) -> Vec<PlannedFile> {
        let mut files: Vec<PlannedFile> = Vec::new();
        for change in &self.changes {
            if files.iter().any(|file| file.path == change.at) {
                continue;
            }
            let mut from = 1;
            let mut told = &self.does;
            let mut pieces = Vec::new();
            for piece in self.changes.iter().filter(|it| it.at == change.at) {
                let code = piece.code.as_ref().filter(|code| !code.trim().is_empty());
                let shown = match code {
                    Some(code) => PlannedPiece::Code {
                        from,
                        code: code.clone(),
                        what: (piece.what != *told).then(|| piece.what.clone()),
                    },
                    None => PlannedPiece::Words {
                        from,
                        words: piece.what.clone(),
                    },
                };
                from = shown.lines().last().map_or(from, |(last, _)| last + 1);
                told = &piece.what;
                pieces.push(shown);
            }
            files.push(PlannedFile {
                path: change.at.clone(),
                pieces,
            });
        }
        files
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::plan::{PlanDocument, PlannedChange};

    fn changes(changes: &[(&str, &str, Option<&str>)]) -> Vec<PlannedFile> {
        let mut step = PlanDocument::example().steps.remove(0);
        step.does = "It stops.".to_owned();
        let changes = changes.iter().map(|(at, what, code)| PlannedChange {
            at: (*at).to_owned(),
            what: (*what).to_owned(),
            code: code.map(str::to_owned),
        });
        step.changes = changes.collect();
        step.by_file()
    }

    #[test]
    fn a_number_names_one_line_of_a_file_whatever_the_piece_it_is_in() {
        let files = changes(&[
            ("a.rs", "Add a limit", Some("one\ntwo\n")),
            ("b.rs", "Use it", Some("other")),
            ("a.rs", "Say why.\nTwice.", None),
            ("a.rs", "Test it", Some("three")),
        ]);
        let lines = |at: usize| files.get(at).unwrap().lines().collect::<Vec<_>>();
        assert_eq!(files.len(), 2);
        assert_eq!(
            lines(0),
            [
                (1, "one"),
                (2, "two"),
                (3, "Say why."),
                (4, "Twice."),
                (5, "three"),
            ]
        );
        assert_eq!(lines(1), [(1, "other")]);
    }

    #[test]
    fn blank_code_is_none_so_the_words_are_what_there_is_to_point_at() {
        for blank in ["", " \n", "\n\n"] {
            let files = changes(&[("a.rs", "Say why.", Some(blank))]);
            let words = PlannedPiece::Words {
                from: 1,
                words: "Say why.".to_owned(),
            };
            assert_eq!(files.first().unwrap().pieces, [words]);
        }
    }

    #[test]
    fn a_piece_says_what_it_changes_unless_the_words_over_it_do() {
        let files = changes(&[
            ("a.rs", "It stops.", Some("one")),
            ("a.rs", "It says why.", Some("two")),
            ("a.rs", "It says why.", Some("three")),
        ]);
        let says = files
            .first()
            .unwrap()
            .pieces
            .iter()
            .map(|piece| match piece {
                PlannedPiece::Code { what, .. } => what.as_deref(),
                PlannedPiece::Words { words, .. } => Some(words.as_str()),
            });
        assert_eq!(says.collect::<Vec<_>>(), [None, Some("It says why."), None]);
    }
}
