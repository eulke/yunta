//! What the sessions of a row said and did, in rows: prose, what a command prints, the tools they
//! used, and a relay where another model than the one a person picked comes in.
//!
//! A talk can hold twenty thousand lines, and it grows many times a second while its agent
//! writes. So it is cut in parts of a few lines, always at the same places from its start: a
//! word that arrives changes the last part alone, and only the parts on show are painted.

use std::collections::BTreeMap;
use std::rc::Rc;

use gpui::SharedString;
use yunta_domain::id::SessionId;
use yunta_domain::mark::{Mark, Marked};
use yunta_render::relay::{Along, Relay};
use yunta_render::run_window::{Action, Said, TalkLine, ToolGroup, ToolRow};

use super::super::paint::line_of_the_wording;
use super::super::piece::{Byline, Does, Piece, Telling, Voice};
use super::super::roll::{Goes, Line, Row};
use super::super::text::{Spot, Words};
use crate::run_window::RunScreen;
use crate::views::components::AgentProfileMark;

/// The lines of one part. A screen shows two or three parts, so little is painted beyond it.
const PART_LINES: usize = 24;

/// The letters of one part, for a talk with no line breaks: about as many as the lines above hold.
const PART_LETTERS: usize = 4_000;

/// Between two things an agent says or does.
const NEXT: f32 = 8.;

/// What a step holds stands under its name, past its mark. The line along what another model did
/// goes in that gutter, and an answer starts at the same place with a line beside it or without.
pub(in crate::views::run_window) const INSIDE: f32 = 24.;

/// A stretch of a talk.
#[derive(Debug)]
struct Stretch {
    what: What,
    /// How far the line along it goes, where another model than the one a person picked is at
    /// work.
    along: Option<Along>,
}

#[derive(Debug)]
enum What {
    Relay(Rc<Relay>),
    Words {
        seq: u64,
        part: usize,
        /// As it was said, to tell whether it stayed the same.
        said: SharedString,
        words: Words,
        by: Option<SharedString>,
    },
    Printed {
        seq: u64,
        part: usize,
        last: bool,
        words: Words,
    },
    Tools {
        at: usize,
        group: Rc<ToolGroup>,
    },
}

/// What a talk was cut from. It is cut again when it is another.
#[derive(Debug, PartialEq, Eq)]
struct CutFrom {
    /// The sessions of its row: a relay stands between two of them.
    row: Vec<SessionId>,
    voices: Vec<u64>,
    /// The run says which model each session runs.
    run: u64,
}

impl CutFrom {
    fn of(screen: &RunScreen, row: &[SessionId]) -> Self {
        let voices = row.iter().map(|session| screen.voice_revision(session));
        Self {
            row: row.to_vec(),
            voices: voices.collect(),
            run: screen.revision(),
        }
    }
}

/// The talks on show, as they were cut last.
#[derive(Default)]
pub(in crate::views::run_window) struct Talks {
    held: BTreeMap<SessionId, (CutFrom, Rc<Vec<Stretch>>)>,
}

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
    /// What `session` said in a row of the sessions `row`, cut. The words that stayed as they were
    /// are the same ones as before.
    fn of(
        &mut self,
        screen: &RunScreen,
        row: &[SessionId],
        session: &SessionId,
    ) -> Rc<Vec<Stretch>> {
        let from = CutFrom::of(screen, row);
        let before = self.held.get(session);
        if let Some((held_from, held)) = before {
            if *held_from == from {
                return Rc::clone(held);
            }
        }
        let before = before.map(|(_, held)| Rc::clone(held)).unwrap_or_default();
        let mut stretches: Vec<Stretch> = Vec::new();
        let mut told = 0;
        for line in screen.window.talk(row, session) {
            let (said, by, along) = match line {
                TalkLine::Relay(relay, along) => {
                    stretches.push(Stretch {
                        what: What::Relay(Rc::new(relay)),
                        along: Some(along),
                    });
                    continue;
                }
                TalkLine::Said { said, by, along } => (said, by, along),
            };
            let at = told;
            told += 1;
            match said {
                Said::Prose { seq, text, .. } => {
                    let by = by.map(SharedString::from);
                    let parts = cut(text.trim());
                    let last = parts.len().saturating_sub(1);
                    for (part, text) in parts.into_iter().enumerate() {
                        let same = before
                            .get(stretches.len())
                            .and_then(|held| match &held.what {
                                What::Words {
                                    seq: at,
                                    part: held,
                                    said,
                                    words,
                                    ..
                                } if (*at, *held) == (seq, part) && **said == *text => {
                                    Some((said.clone(), words.clone()))
                                }
                                _ => None,
                            });
                        let (said, words) =
                            same.unwrap_or_else(|| (text.to_string().into(), Words::coded(text)));
                        stretches.push(Stretch {
                            what: What::Words {
                                seq,
                                part,
                                said,
                                words,
                                by: by.clone().filter(|_| part == last),
                            },
                            along: along_a_part(along, part == last),
                        });
                    }
                }
                Said::Output { seq, text } => {
                    let parts = cut(text.trim_end());
                    let last = parts.len().saturating_sub(1);
                    for (part, text) in parts.into_iter().enumerate() {
                        let same = before
                            .get(stretches.len())
                            .and_then(|held| match &held.what {
                                What::Printed {
                                    seq: at,
                                    part: held,
                                    words,
                                    ..
                                } if (*at, *held) == (seq, part) && *words.plain == *text => {
                                    Some(words.clone())
                                }
                                _ => None,
                            });
                        stretches.push(Stretch {
                            what: What::Printed {
                                seq,
                                part,
                                last: part == last,
                                words: same.unwrap_or_else(|| Words::plain(text.to_string())),
                            },
                            along: along_a_part(along, part == last),
                        });
                    }
                }
                Said::Tools(group) => stretches.push(Stretch {
                    what: What::Tools {
                        at,
                        group: Rc::new(group),
                    },
                    along,
                }),
            }
        }
        let stretches = Rc::new(stretches);
        self.held
            .insert(session.clone(), (from, Rc::clone(&stretches)));
        stretches
    }

    pub(in crate::views::run_window) fn keep(&mut self, shown: impl Fn(&SessionId) -> bool) {
        self.held.retain(|session, _| shown(session));
    }

    /// What the sessions of a row said and did, one after the other. The last of them is at work
    /// when `works`.
    pub(in crate::views::run_window) fn tell(
        &mut self,
        tell: &mut Telling,
        row: &[SessionId],
        works: bool,
        above: f32,
    ) {
        let last = row.last();
        let inset = tell.inset().max(INSIDE);
        tell.inside(inset, |tell| {
            let mut comes = false;
            for session in row {
                let stretches = self.of(tell.screen, row, session);
                let works = works && Some(session) == last;
                comes = one_session(tell, session, &stretches, works, comes, above);
            }
        });
    }
}

/// How far the line goes along a part of something: past every part but the last.
fn along_a_part(along: Option<Along>, is_last: bool) -> Option<Along> {
    if is_last {
        along
    } else {
        along.map(|_| Along::Through)
    }
}

/// `comes` says whether the line of another model comes in from the session before, and what it
/// returns, whether it goes on to the next one.
fn one_session(
    tell: &mut Telling,
    session: &SessionId,
    stretches: &[Stretch],
    works: bool,
    comes: bool,
    above: f32,
) -> bool {
    let window = &tell.screen.window;
    let agent_profile = AgentProfileMark::of_session(window.run(), session);
    let mut comes = comes;
    let mut air = above;
    let from_before = if comes { Goes::Down } else { Goes::Nowhere };
    if window.goes_further_back(session) {
        tell.along(from_before, |tell| {
            tell.press(
                &format!("{session}/before"),
                air,
                Piece::Link {
                    label: "Show what it said before".into(),
                    does: Does::Act(Action::ReadFurtherBack(session.clone())),
                },
            );
        });
        air = NEXT;
    }
    if let Some(problem) = window.voice_problem(session) {
        let name = format!("{session}/problem");
        let piece = Piece::Say {
            spot: Spot::whole(tell.key(&name)),
            words: Words::plain(problem),
            voice: Voice::Bad,
            by: None,
        };
        tell.along(from_before, |tell| tell.put(&name, air, piece));
        air = NEXT;
    }
    let last = stretches.len().saturating_sub(1);
    // Every stretch is a part of the whole talk, so a selection goes from one to the next.
    let talk = tell.key(&format!("{session}/talk"));
    let mut part_of_the_talk = 0;
    for (at, stretch) in stretches.iter().enumerate() {
        let goes = match stretch.along {
            None => Goes::Nowhere,
            // Under the last thing, the line goes on beside what the agent is at.
            Some(Along::GoesOn) if !works => Goes::Fades,
            Some(_) => Goes::Down,
        };
        let mut spot = || {
            let part = part_of_the_talk;
            part_of_the_talk += 1;
            Spot {
                text: talk.clone(),
                part,
            }
        };
        match &stretch.what {
            What::Relay(relay) => relay_row(tell, relay, Line { comes, goes }, air),
            What::Words {
                seq,
                part,
                words,
                by,
                ..
            } => {
                let voice = if works && at == last {
                    Voice::Writes
                } else {
                    Voice::Talk
                };
                let piece = Piece::Say {
                    spot: spot(),
                    words: words.clone(),
                    voice,
                    by: by.as_ref().map(|model| Byline {
                        model: model.clone(),
                        agent_profile: agent_profile.clone(),
                    }),
                };
                let name = format!("{session}/say:{seq}:{part}");
                tell.along(goes, |tell| part_row(tell, &name, *part, air, piece));
            }
            What::Printed {
                seq,
                part,
                last,
                words,
            } => {
                let piece = Piece::Printed {
                    spot: spot(),
                    words: words.clone(),
                    first: *part == 0,
                    last: *last,
                };
                let name = format!("{session}/out:{seq}:{part}");
                tell.along(goes, |tell| part_row(tell, &name, *part, air, piece));
            }
            What::Tools {
                at: group_at,
                group,
            } => tell.along(goes, |tell| {
                tools(tell, session, *group_at, group, works && at == last, air);
            }),
        }
        comes = stretch.along == Some(Along::Through);
        air = NEXT;
    }
    if works {
        let goes_on = stretches.last().and_then(|last| last.along) == Some(Along::GoesOn);
        let goes = if goes_on { Goes::Fades } else { Goes::Nowhere };
        let live = Piece::Live(session.clone());
        tell.along(goes, |tell| tell.put(&format!("{session}/live"), air, live));
    }
    comes
}

/// A part of something said, which touches the one before it.
fn part_row(tell: &mut Telling, name: &str, part: usize, air: f32, piece: Piece) {
    let mut row = tell.row(name, if part == 0 { air } else { 0. }, piece);
    row.begins = part == 0;
    tell.add(row);
}

/// Its node stands in the gutter. A row that starts after a relay repeats it, so it is named by the
/// session it is of.
fn relay_row(tell: &mut Telling, relay: &Rc<Relay>, line: Line, above: f32) {
    let name = format!("{}/relay:{}", relay.session, relay.nth);
    let key = tell.key(&name);
    let open = tell.is_open(&key, false);
    let piece = Piece::Relay {
        relay: Rc::clone(relay),
        open,
    };
    let mut row = tell.row(&name, above, piece).control(key.clone());
    if open && relay.list_of.is_some() {
        row = row.control(format!("{key}/choose"));
    }
    row.inset = tell.inset() - INSIDE;
    row.line = line;
    tell.add(row);
}

/// The calls between two things it said. A failed one always shows.
fn tools(
    tell: &mut Telling,
    session: &SessionId,
    at: usize,
    group: &ToolGroup,
    works: bool,
    above: f32,
) {
    let name = format!("{session}/tools:{at}");
    let mut air = above;
    let mut shown: Vec<&ToolRow> = group.calls.iter().collect();
    if let Some(calls) = group.count() {
        let row = tell.key(&name);
        let open = tell.is_open(&row, !group.rests_folded());
        tell.press(&name, air, Piece::Tools { calls, open });
        air = 2.;
        if !open {
            return;
        }
    }
    if works {
        // The line of a session at work says what it runs.
        shown.retain(|call| call.status.mark() != Mark::Running);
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
    for (fact, value) in call.facts() {
        tell.say(&format!("{name}/{fact}"), 6., Voice::Soft, fact);
        printed(tell, &format!("{name}/{fact}/text"), &value, 2.);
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
        Piece::Plan(plan) => {
            line_of_the_wording(plan, (&row.key, text), part).map(|line| line.to_string().into())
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
