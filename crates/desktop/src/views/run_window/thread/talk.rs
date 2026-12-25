//! What a session said and did, in rows: prose, what a command prints, and the tools it used.
//!
//! A talk can hold twenty thousand lines, and it grows many times a second while its agent
//! writes. So it is cut in parts of a few lines, always at the same places from its start: a
//! word that arrives changes the last part alone, and only the parts on show are painted.

use std::collections::BTreeMap;
use std::rc::Rc;

use gpui::SharedString;
use yunta_domain::id::SessionId;
use yunta_render::run_window::{Action, Said, ToolGroup, ToolRow};

use super::super::piece::{Does, Piece, Telling, Voice};
use super::super::roll::Row;
use super::super::text::{Spot, Words};
use crate::run_window::RunScreen;

/// The lines of one part. A screen shows two or three parts, so little is painted beyond it.
const PART_LINES: usize = 24;

/// The letters of one part, for a talk with no line breaks: about as many as the lines above hold.
const PART_LETTERS: usize = 4_000;

/// Between two things an agent says or does.
const NEXT: f32 = 8.;

/// A stretch of a talk, cut once and kept while it stays as it is.
#[derive(Debug, Clone)]
enum Stretch {
    Words {
        seq: u64,
        part: usize,
        /// As it was said, to tell whether it stayed the same.
        said: SharedString,
        words: Words,
    },
    Printed {
        seq: u64,
        part: usize,
        last: bool,
        words: Words,
    },
    Tools {
        seq: usize,
        group: Rc<ToolGroup>,
    },
}

/// The talks on show, as they were cut last.
#[derive(Default)]
pub(in crate::views::run_window) struct Talks {
    held: BTreeMap<SessionId, (u64, Rc<Vec<Stretch>>)>,
}

/// Cuts `text` in parts of [`PART_LINES`] lines and [`PART_LETTERS`] letters at most. A part never
/// starts elsewhere because the text grew.
pub(in crate::views::run_window) fn cut(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut rest = text;
    loop {
        let mut lines = rest.match_indices('\n').skip(PART_LINES - 1);
        let by_lines = lines.next().map(|(at, _)| at);
        let by_letters = rest.char_indices().nth(PART_LETTERS).map(|(at, _)| at);
        let end = match (by_lines, by_letters) {
            (Some(line), Some(letter)) if line <= letter => (line, line + 1),
            (Some(line), None) => (line, line + 1),
            (_, Some(letter)) => (letter, letter),
            (None, None) => {
                parts.push(rest);
                return parts;
            }
        };
        let (Some(part), Some(next)) = (rest.get(..end.0), rest.get(end.1..)) else {
            parts.push(rest);
            return parts;
        };
        parts.push(part);
        rest = next;
    }
}

impl Talks {
    /// What `session` said, cut. The parts that stayed as they were are the same ones as before.
    fn of(&mut self, screen: &RunScreen, session: &SessionId) -> Rc<Vec<Stretch>> {
        let revision = screen.voice_revision(session);
        let before = self.held.get(session);
        if let Some((at, held)) = before {
            if *at == revision {
                return Rc::clone(held);
            }
        }
        let before = before.map(|(_, held)| Rc::clone(held)).unwrap_or_default();
        let mut stretches: Vec<Stretch> = Vec::new();
        for (at, said) in screen.window.said(session).into_iter().enumerate() {
            match said {
                Said::Prose { seq, text, .. } => {
                    for (part, text) in cut(text.trim()).into_iter().enumerate() {
                        let same = before.get(stretches.len()).filter(|held| {
                            matches!(held, Stretch::Words { seq: at, part: held, said, .. }
                                if (*at, *held) == (seq, part) && **said == *text)
                        });
                        stretches.push(same.cloned().unwrap_or_else(|| Stretch::Words {
                            seq,
                            part,
                            said: text.to_string().into(),
                            words: Words::coded(text),
                        }));
                    }
                }
                Said::Output { seq, text } => {
                    let parts = cut(text.trim_end());
                    let last = parts.len().saturating_sub(1);
                    for (part, text) in parts.into_iter().enumerate() {
                        let is_last = part == last;
                        let same = before.get(stretches.len()).filter(|held| {
                            matches!(held, Stretch::Printed { seq: at, part: held, last, words }
                                if (*at, *held, *last) == (seq, part, is_last)
                                    && *words.plain == *text)
                        });
                        stretches.push(same.cloned().unwrap_or_else(|| Stretch::Printed {
                            seq,
                            part,
                            last: is_last,
                            words: Words::plain(text.to_string()),
                        }));
                    }
                }
                Said::Tools(group) => stretches.push(Stretch::Tools {
                    seq: at,
                    group: Rc::new(group),
                }),
            }
        }
        let stretches = Rc::new(stretches);
        self.held
            .insert(session.clone(), (revision, Rc::clone(&stretches)));
        stretches
    }

    /// Lets go of the talks nobody shows.
    pub(in crate::views::run_window) fn keep(&mut self, shown: impl Fn(&SessionId) -> bool) {
        self.held.retain(|session, _| shown(session));
    }

    /// Writes what `session` said and did, oldest first, and what it is at while it `works`.
    pub(in crate::views::run_window) fn tell(
        &mut self,
        tell: &mut Telling,
        session: &SessionId,
        works: bool,
        above: f32,
    ) {
        let window = &tell.screen.window;
        let mut air = above;
        if window.goes_further_back(session) {
            tell.press(
                &format!("{session}/before"),
                air,
                Piece::Link {
                    label: "Show what it said before".into(),
                    does: Does::Act(Action::ReadFurtherBack(session.clone())),
                },
            );
            air = NEXT;
        }
        if let Some(problem) = window.voice_problem(session) {
            let name = format!("{session}/problem");
            let spot = Spot::whole(tell.key(&name));
            tell.put(
                &name,
                air,
                Piece::Say {
                    spot,
                    words: Words::plain(problem),
                    voice: Voice::Bad,
                },
            );
            air = NEXT;
        }
        let stretches = self.of(tell.screen, session);
        let last = stretches.len().saturating_sub(1);
        // Every stretch is a part of the whole talk, so a selection goes from one to the next.
        let talk = tell.key(&format!("{session}/talk"));
        for (at, stretch) in stretches.iter().enumerate() {
            let spot = Spot {
                text: talk.clone(),
                part: at,
            };
            match stretch {
                Stretch::Words {
                    seq, part, words, ..
                } => {
                    let voice = if works && at == last {
                        Voice::Writes
                    } else {
                        Voice::Talk
                    };
                    let mut row = tell.row(
                        &format!("{session}/say:{seq}:{part}"),
                        if *part == 0 { air } else { 0. },
                        Piece::Say {
                            spot,
                            words: words.clone(),
                            voice,
                        },
                    );
                    row.begins = *part == 0;
                    tell.add(row);
                }
                Stretch::Printed {
                    seq,
                    part,
                    last,
                    words,
                } => {
                    let mut row = tell.row(
                        &format!("{session}/out:{seq}:{part}"),
                        if *part == 0 { air } else { 0. },
                        Piece::Printed {
                            spot,
                            words: words.clone(),
                            first: *part == 0,
                            last: *last,
                        },
                    );
                    row.begins = *part == 0;
                    tell.add(row);
                }
                Stretch::Tools { seq, group } => {
                    tools(tell, session, *seq, group, works && at == last, air);
                }
            }
            air = NEXT;
        }
        if works {
            let name = format!("{session}/live");
            tell.put(&name, air, Piece::Live(session.clone()));
        }
    }
}

/// The calls between two things it said. A failed one always shows.
fn tools(
    tell: &mut Telling,
    session: &SessionId,
    seq: usize,
    group: &ToolGroup,
    works: bool,
    above: f32,
) {
    let name = format!("{session}/tools:{seq}");
    let mut air = above;
    let mut shown: Vec<&ToolRow> = group.calls.iter().collect();
    if let Some(summary) = group.summary() {
        let row = tell.key(&name);
        let open = tell.is_open(&row, !group.rests_folded());
        tell.press(
            &name,
            air,
            Piece::Fold {
                label: summary.into(),
                open,
            },
        );
        air = 2.;
        if !open {
            return;
        }
    }
    if works {
        // The line of a session at work says what it runs.
        shown.retain(|call| call.status != "running");
    }
    for (at, call) in shown.into_iter().enumerate() {
        one_call(tell, &format!("{name}/{at}"), call, air);
        air = 2.;
    }
}

fn one_call(tell: &mut Telling, name: &str, call: &ToolRow, above: f32) {
    let row = tell.key(name);
    let open = tell.is_open(&row, false);
    tell.press(
        name,
        above,
        Piece::Call {
            call: Box::new(call.clone()),
            open,
        },
    );
    if !open {
        return;
    }
    let held = &call.call;
    let failed = call.status == "failed";
    let result = (held.result.as_deref())
        .filter(|result| !result.trim().is_empty())
        .unwrap_or(match call.status {
            "running" => "Waiting for the tool…",
            "incomplete" => "No final status received.",
            _ => "It printed nothing.",
        });
    let exit = held.exit_code.map(|code| code.to_string());
    let facts: [(&str, Option<&str>); 5] = [
        ("Tool", Some(&held.name)),
        ("Command", held.command.as_deref()),
        ("Arguments", held.arguments.as_deref()),
        ("Exit code", exit.as_deref()),
        (if failed { "Error" } else { "Result" }, Some(result)),
    ];
    for (fact, value) in facts {
        let Some(value) = value else {
            continue;
        };
        tell.say(&format!("{name}/{fact}"), 6., Voice::Soft, fact);
        printed(tell, &format!("{name}/{fact}/text"), value, 2.);
    }
}

/// What a command printed, or anything read as it was written, in parts.
pub(in crate::views::run_window) fn printed(
    tell: &mut Telling,
    name: &str,
    text: &str,
    above: f32,
) {
    let whole = tell.key(name);
    let parts = cut(text.trim_end_matches('\n'));
    let last = parts.len().saturating_sub(1);
    for (part, text) in parts.into_iter().enumerate() {
        tell.put(
            &format!("{name}:{part}"),
            if part == 0 { above } else { 0. },
            Piece::Printed {
                spot: Spot {
                    text: whole.clone(),
                    part,
                },
                words: Words::plain(text.to_string()),
                first: part == 0,
                last: part == last,
            },
        );
    }
}

/// The words of the part `part` of `text` among `rows`: a selection can go over rows that were
/// never painted.
pub(in crate::views::run_window) fn part_of_a_text(
    rows: &[Row<Piece>],
    text: &str,
    part: usize,
) -> Option<SharedString> {
    rows.iter().find_map(|row| match &*row.piece {
        Piece::Say { spot, words, .. }
        | Piece::Printed { spot, words, .. }
        | Piece::Bubble { spot, words, .. }
            if spot.part == part && *spot.text == *text =>
        {
            Some(words.plain.clone())
        }
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_talk_that_grows_changes_its_last_part_alone() {
        let line = "a line of talk\n";
        let before = line.repeat(PART_LINES * 3 + 5);
        let after = format!("{before}{}", line.repeat(PART_LINES));
        let (before, after) = (cut(&before), cut(&after));
        assert_eq!(before.len(), 4);
        assert_eq!(after.len(), 5);
        assert_eq!(before.get(..3), after.get(..3));
        for part in before.iter().take(3) {
            assert_eq!(part.lines().count(), PART_LINES);
        }
    }

    #[test]
    fn a_talk_with_no_line_breaks_is_cut_too() {
        let text = "é".repeat(PART_LETTERS * 2 + 10);
        let parts = cut(&text);
        assert_eq!(parts.len(), 3);
        assert_eq!(parts.concat(), text);
    }

    #[test]
    fn nothing_is_lost_between_two_parts() {
        let text: String = (0..PART_LINES * 2 + 1)
            .map(|line| format!("line {line}\n"))
            .collect();
        assert_eq!(cut(text.trim_end()).join("\n"), text.trim_end());
    }
}
