//! What the agents say, as one conversation per session: the rows the daemon keeps, and the live
//! frames above the last one of them.
//!
//! The two arrive in any order. Every frame at or below the last kept `seq` of a session is in a
//! kept row, so a read lets go of the live frames it covers, and a frame that repeats one held
//! changes nothing. What is missing between the two is read again.
//!
//! Only an open row listens. A closed one keeps what it had and asks for nothing.
//!
//! Who wrote each thing, and the relay that goes before it where another model comes in, is
//! `crate::relay`'s. A row can have several sessions of one conversation, as when a step begins
//! again, so [`RunWindow::talk`] reads each of them among the others of its row.

use yunta_domain::breakdown::Breakdown;
use yunta_domain::mark::Marked;
use yunta_domain::session_model::StandInView;
use yunta_protocol::views::{Page, ToolCallView, VoiceMessage};

use super::evidence::PRINTED_NOTHING;
use super::*;
use crate::relay::{self, conversation_of, Along, Entry, Relay, Shown, Writer};
use crate::voice::{duration, preview, CallStatus};

/// A session that works and says nothing for five seconds may be talking to another daemon of
/// the same server, whose live frames never come here.
pub const SILENT_AFTER_MS: i64 = 5_000;

/// What a group of calls counts, one and many.
pub const TOOLS: (&str, &str) = ("tool", "tools");

/// Up to this many calls, a group shows them all: folding two saves nobody a line.
const SHOWN_WHOLE: usize = 2;

/// One session as the window hears it.
#[derive(Debug, Clone, Default)]
pub(super) struct Listening {
    /// Its row is open.
    open: bool,
    reading: Reading,
    /// As `run.voice` gives them, oldest first.
    kept: Vec<VoiceMessage>,
    /// Above the last kept one, by `seq`.
    live: Vec<VoiceMessage>,
    /// Reads what came before the first kept row.
    earlier: Option<String>,
    /// That read is on its way.
    reads_earlier: bool,
    /// When it was last heard or read, by the reader's clock.
    heard_at: Option<Timestamp>,
    /// When the last thing it said was said.
    spoke_at: Option<Timestamp>,
    unread: Option<ProtocolError>,
}

impl Listening {
    pub(super) fn close(&mut self) {
        self.open = false;
    }

    pub(super) fn forget_the_read(&mut self) {
        self.reading = Reading::Idle;
        self.reads_earlier = false;
    }

    /// The rows stand in the order they started, and a call that took long ends after the ones
    /// below it.
    fn last_kept(&self) -> u64 {
        self.kept.iter().map(|row| row.seq).max().unwrap_or(0)
    }

    fn hear(&mut self, frame: VoiceMessage) {
        let known = |held: &VoiceMessage| held.seq == frame.seq;
        if frame.seq <= self.last_kept() || self.live.iter().any(known) {
            return;
        }
        let at = self.live.partition_point(|held| held.seq < frame.seq);
        self.live.insert(at, frame);
    }

    /// Takes the last page. What was read further back stays when the page reaches it; when it
    /// does not, something between the two is unknown and the older part goes, to be read back.
    fn read(&mut self, page: Page<VoiceMessage>) {
        let first = page.items.first();
        let covered =
            |held: &VoiceMessage| first.is_some_and(|first| held.first_seq >= first.first_seq);
        let reaches = page.next_cursor.is_none() || self.kept.iter().any(covered);
        if reaches && first.is_some() {
            self.kept.retain(|held| !covered(held));
        } else if first.is_some() {
            self.kept.clear();
        }
        if self.kept.is_empty() {
            self.earlier = page.next_cursor;
        }
        self.kept.extend(page.items);
        let last = self.last_kept();
        self.live.retain(|frame| frame.seq > last);
    }

    /// Whether frames between the kept rows and the live ones never came.
    fn misses_some(&self) -> bool {
        let first = self.live.first();
        first.is_some_and(|frame| frame.seq > self.last_kept() + 1)
    }

    /// The conversation: prose joined where nothing interrupts it, and the calls that one model made
    /// in a turn, one after another, in one group. A call shows once, in its latest state, where it
    /// started.
    fn said(&self) -> Vec<Said> {
        let mut said: Vec<Said> = Vec::new();
        let mut last: Option<yunta_protocol::views::VoiceCursor> = None;
        for frame in self.kept.iter().chain(&self.live) {
            let cursor = frame.cursor();
            let follows = last
                .as_ref()
                .is_some_and(|last| cursor.continues_prose(last));
            last = Some(cursor.clone());
            if let Some(call) = &frame.tool_call {
                let row = ToolRow::of(frame, call);
                let mut groups = said.iter_mut().rev().filter_map(|said| match said {
                    Said::Tools(group) => Some(group),
                    _ => None,
                });
                let same = groups.find_map(|group| {
                    let mut calls = group.calls.iter_mut();
                    calls.find(|held| held.cursor.same_call(&cursor))
                });
                if let Some(held) = same {
                    *held = row;
                } else if let Some(Said::Tools(group)) = said.last_mut() {
                    let together = group.calls.first();
                    if together.is_some_and(|held| held.cursor.groups_with(&cursor)) {
                        group.calls.push(row);
                    } else {
                        said.push(Said::Tools(ToolGroup { calls: vec![row] }));
                    }
                } else {
                    said.push(Said::Tools(ToolGroup { calls: vec![row] }));
                }
                continue;
            }
            match said.last_mut() {
                Some(Said::Prose { text, .. }) if follows => text.push_str(&frame.text),
                _ if frame.kind == "voice" => said.push(Said::Prose {
                    seq: frame.first_seq,
                    at: frame.at,
                    text: frame.text.clone(),
                    stand_in: frame.stand_in.as_deref().cloned(),
                }),
                _ => said.push(Said::Output {
                    seq: frame.seq,
                    text: frame.text.clone(),
                }),
            }
        }
        said
    }
}

/// Something a session said or did, in order.
#[derive(Debug, Clone, PartialEq)]
pub enum Said {
    Prose {
        /// The first frame of it, which names it while it grows.
        seq: u64,
        at: Timestamp,
        text: String,
        /// The model that wrote it, when the CLI put it in the place of the one that its session
        /// was asked to run.
        stand_in: Option<StandInView>,
    },
    Tools(ToolGroup),
    /// What a command of a remote worker prints.
    Output {
        seq: u64,
        text: String,
    },
}

impl Said {
    /// Which model of its session wrote it or ran it.
    fn writer(&self) -> Writer<'_> {
        let stand_in = match self {
            Self::Prose { stand_in, .. } => stand_in.as_ref(),
            Self::Tools(group) => group.stand_in(),
            // A remote worker runs that command itself, in a session where no model says a word.
            Self::Output { .. } => None,
        };
        stand_in.into()
    }

    /// Whether it says who wrote it. The line along a stretch tells its tools.
    const fn is_signed(&self) -> bool {
        matches!(self, Self::Prose { .. })
    }
}

/// A line of what a row shows of one of its sessions.
#[derive(Debug, Clone, PartialEq)]
pub enum TalkLine {
    /// Another model comes in here, or came in before the row began.
    Relay(Relay, Along),
    Said {
        said: Said,
        /// The model that wrote it, when it is not the one a person picked.
        by: Option<String>,
        /// How far the line of its stretch goes beside it. Absent where the model a person picked
        /// is at work.
        along: Option<Along>,
    },
}

impl TalkLine {
    /// How far the line of a stretch of another model goes beside it. What a session is at has it
    /// too, where the last thing it said has a line that goes on.
    #[must_use]
    pub const fn along(&self) -> Option<Along> {
        match self {
            Self::Relay(_, along) => Some(*along),
            Self::Said { along, .. } => *along,
        }
    }

    /// Something of a session that the run on screen does not have yet.
    fn before_its_run(said: Said) -> Self {
        let by = match said.writer() {
            Writer::StandIn(stand_in) if said.is_signed() => Some(stand_in.model_name.clone()),
            Writer::StandIn(_) | Writer::OwnModel => None,
        };
        Self::Said {
            said,
            by,
            along: None,
        }
    }
}

/// The calls that one model made in a turn with nothing said between them.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolGroup {
    pub calls: Vec<ToolRow>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolRow {
    cursor: yunta_protocol::views::VoiceCursor,
    pub call: ToolCallView,
    pub status: CallStatus,
    /// The command, the file or the search it is about. Empty when nobody said.
    pub about: String,
    /// `1.2 s`.
    pub took: Option<String>,
}

impl ToolRow {
    fn of(frame: &VoiceMessage, call: &ToolCallView) -> Self {
        Self {
            cursor: frame.cursor(),
            status: CallStatus::of(&frame.kind),
            about: preview(call),
            took: call.duration_ms.map(duration),
            call: call.clone(),
        }
    }

    /// The end of its row: how it stands, unless it finished, and how long it took.
    #[must_use]
    pub fn says(&self) -> String {
        let stands = (self.status != CallStatus::Finished).then(|| self.status.word());
        let says = [stands, self.took.as_deref()];
        says.into_iter().flatten().collect::<Vec<_>>().join(" · ")
    }

    /// Everything it holds, name and value. One with no result says why.
    #[must_use]
    pub fn facts(&self) -> Vec<(&'static str, String)> {
        let result = self.call.result.as_deref();
        let result = result.filter(|result| !result.trim().is_empty());
        let result = result.unwrap_or(match self.status {
            CallStatus::Running => "Waiting for the tool…",
            CallStatus::Incomplete => "No final status received.",
            CallStatus::Finished | CallStatus::Failed => PRINTED_NOTHING,
        });
        // by hand: the name of what it gave back
        let ended = match self.status {
            CallStatus::Failed => "Error",
            CallStatus::Running | CallStatus::Finished | CallStatus::Incomplete => "Result",
        };
        let facts = [
            ("Tool", Some(self.call.name.clone())),
            ("Command", self.call.command.clone()),
            ("Arguments", self.call.arguments.clone()),
            (
                "Exit code",
                self.call.exit_code.map(|code| code.to_string()),
            ),
            (ended, Some(result.to_string())),
        ];
        let said = facts
            .into_iter()
            .filter_map(|(name, value)| Some((name, value.filter(|value| !value.is_empty())?)));
        said.collect()
    }
}

impl ToolGroup {
    /// The model that its CLI put there to run it, as the last call says it: the reason can come
    /// after the first one.
    fn stand_in(&self) -> Option<&StandInView> {
        self.calls.last()?.cursor.stand_in()
    }

    /// Its calls by how they stand, for the line over them: `7 tools · 1 failed`. `None` for a call
    /// alone, which says it itself.
    #[must_use]
    pub fn count(&self) -> Option<Breakdown> {
        let calls = Breakdown::of(self.calls.iter().map(|call| call.status));
        (calls.total() > 1).then_some(calls)
    }

    /// Whether it rests folded until a person opens it. A call that failed or still runs always
    /// shows.
    #[must_use]
    pub fn rests_folded(&self) -> bool {
        self.calls.len() > SHOWN_WHOLE
            && self
                .calls
                .iter()
                .all(|call| call.status == CallStatus::Finished)
    }
}

/// The line of a session at work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveLine {
    /// `Running cargo test`, `Edit src/retry.rs`. Empty until it uses a tool.
    pub does: String,
    /// `active now`, `active 12 s ago`.
    pub beat: String,
}

impl LiveLine {
    /// What it does, in words, before its first tool too.
    #[must_use]
    pub fn says(&self) -> &str {
        if self.does.is_empty() {
            "Working"
        } else {
            &self.does
        }
    }
}

impl RunWindow {
    pub(super) fn sessions_listened_to(&self) -> Vec<SessionId> {
        let open = self.listening.iter().filter(|(_, held)| held.open);
        open.map(|(session, _)| session.clone()).collect()
    }

    pub(super) fn listen_to(&mut self, session: SessionId, now: Timestamp) -> Reaction {
        let listening = self.listening.entry(session.clone()).or_default();
        listening.open = true;
        listening.heard_at = Some(now);
        self.read_voice(&session)
    }

    pub(super) fn read_voice(&mut self, session: &SessionId) -> Reaction {
        let run_id = self.id.clone();
        let Some(listening) = self.listening.get_mut(session) else {
            return Reaction::default();
        };
        if !self.open || !listening.open || !listening.reading.ask() {
            return Reaction::default();
        }
        Reaction::send(Call::ReadVoice(RunVoiceParams {
            run_id,
            session_id: session.clone(),
            before: None,
            limit: None,
        }))
    }

    /// Reads the page before the first row, once.
    pub(super) fn read_further_back(&mut self, session: &SessionId) -> Reaction {
        let run_id = self.id.clone();
        let Some(listening) = self.listening.get_mut(session) else {
            return Reaction::default();
        };
        let Some(before) = listening.earlier.clone() else {
            return Reaction::default();
        };
        if std::mem::replace(&mut listening.reads_earlier, true) {
            return Reaction::default();
        }
        Reaction::send(Call::ReadVoice(RunVoiceParams {
            run_id,
            session_id: session.clone(),
            before: Some(before),
            limit: None,
        }))
    }

    pub fn voice_read(
        &mut self,
        asked: &RunVoiceParams,
        page: Page<VoiceMessage>,
        now: Timestamp,
    ) -> Reaction {
        let Some(listening) = self.listening.get_mut(&asked.session_id) else {
            return Reaction::default();
        };
        listening.unread = None;
        if asked.before.is_some() {
            if asked.before == listening.earlier {
                listening.reads_earlier = false;
                listening.earlier = page.next_cursor;
                listening.kept.splice(0..0, page.items);
            }
            return Reaction::default();
        }
        listening.heard_at = Some(now);
        listening.spoke_at = (page.items.iter().map(|row| row.at))
            .max()
            .max(listening.spoke_at);
        listening.read(page);
        self.next_voice_read(&asked.session_id)
    }

    pub fn voice_unread(&mut self, asked: &RunVoiceParams, error: ProtocolError) -> Reaction {
        let Some(listening) = self.listening.get_mut(&asked.session_id) else {
            return Reaction::default();
        };
        listening.unread = Some(error);
        if asked.before.is_some() {
            listening.reads_earlier = false;
            return Reaction::default();
        }
        self.next_voice_read(&asked.session_id)
    }

    fn next_voice_read(&mut self, session: &SessionId) -> Reaction {
        let Some(listening) = self.listening.get_mut(session) else {
            return Reaction::default();
        };
        let next = listening.reading.done();
        listening.reading = Reading::Idle;
        if next {
            self.read_voice(session)
        } else {
            Reaction::default()
        }
    }

    /// A live frame of the topic `run:<id>/voice`. One of a row that is closed is let go: the
    /// daemon keeps it. Whoever starts to listen first gets again what was said before, so a frame
    /// is as old as it says and not as when it came.
    pub fn heard(&mut self, frame: VoiceMessage, now: Timestamp) -> Reaction {
        let listening = self.listening.get_mut(&frame.session_id);
        if let Some(listening) = listening.filter(|held| held.open) {
            listening.heard_at = Some(now);
            listening.spoke_at = Some(frame.at).max(listening.spoke_at);
            listening.hear(frame);
        }
        Reaction::default()
    }

    /// The server says frames were lost on the way here.
    pub fn lagged(&mut self) -> Reaction {
        let mut reaction = Reaction::default();
        for session in self.sessions_listened_to() {
            reaction = reaction.and(self.read_voice(&session));
        }
        reaction
    }

    /// Reads again every open row whose agent works and went silent, or that misses something.
    pub(super) fn read_the_silent(&mut self, now: Timestamp) -> Reaction {
        let works = |session: &SessionId| {
            let sessions = self.run.iter().flat_map(|run| &run.sessions);
            let mut at = sessions.filter(|held| held.id == *session);
            at.any(|held| held.active)
        };
        let silent = |held: &Listening| {
            let heard = held.heard_at.map_or(0, Timestamp::as_millis);
            now.as_millis().saturating_sub(heard) >= SILENT_AFTER_MS
        };
        let behind: Vec<SessionId> = (self.listening.iter())
            .filter(|(session, held)| held.open && held.reading == Reading::Idle && works(session))
            .filter(|(_, held)| silent(held) || held.misses_some())
            .map(|(session, _)| session.clone())
            .collect();
        let mut reaction = Reaction::default();
        for session in behind {
            reaction = reaction.and(self.read_voice(&session));
        }
        reaction
    }

    // What it says.

    /// What a row shows of `session`, oldest first. `row` has the sessions that it shows one after
    /// the other, `session` among them. Only who can write a configuration chooses who takes over.
    #[must_use]
    pub fn talk(&self, row: &[SessionId], session: &SessionId) -> Vec<TalkLine> {
        let sessions = self.run.as_ref().map_or(&[][..], |run| &run.sessions);
        let Some(conversation) = conversation_of(sessions, session) else {
            let said = self.said(session).into_iter();
            return said.map(TalkLine::before_its_run).collect();
        };
        let of_it = row.iter().filter(|id| conversation.has(id));
        let said = of_it.flat_map(|of| self.said(of).into_iter().map(move |said| (of, said)));
        let said: Vec<_> = said.collect();
        let entries = said.iter().enumerate().map(|(at, (of, said))| Entry {
            at,
            session: of,
            seq: at as u64,
            writer: said.writer(),
        });
        let entries: Vec<_> = entries.collect();
        let shown = Shown::in_a_row(&conversation, &entries, |id| row.contains(id));

        // A relay of an earlier row goes before the first thing said in this one.
        let first = said.first().map(|(of, _)| *of);
        let is_here = |relay: &Relay| {
            let of = Some(&relay.session).filter(|of| row.contains(of));
            of.or(first) == Some(session)
        };
        let chooses = self.role.can_invoke(Method::ConfigSave);
        let mut said: Vec<_> = said.into_iter().map(Some).collect();
        let lines = shown.into_iter().filter_map(|line| match line {
            Shown::Relay(mut relay, along) => {
                relay.list_of = relay.list_of.filter(|_| chooses);
                is_here(&relay).then_some(TalkLine::Relay(relay, along))
            }
            Shown::Said(relay::Said { at, author, .. }, along) => {
                let (of, said) = said.get_mut(at)?.take()?;
                let is_marked = said.is_signed() && !author.is_pick;
                (of == session).then(|| TalkLine::Said {
                    said,
                    by: is_marked.then_some(author.name),
                    along,
                })
            }
        });
        lines.collect()
    }

    fn said(&self, session: &SessionId) -> Vec<Said> {
        self.listening
            .get(session)
            .map(Listening::said)
            .unwrap_or_default()
    }

    /// Whether there is more before the first row, for [`Action::ReadFurtherBack`].
    #[must_use]
    pub fn goes_further_back(&self, session: &SessionId) -> bool {
        let listening = self.listening.get(session);
        listening.is_some_and(|held| held.earlier.is_some())
    }

    /// Why what `session` said could not be read. What was read before stays.
    #[must_use]
    pub fn voice_problem(&self, session: &SessionId) -> Option<String> {
        let error = self.listening.get(session)?.unread.as_ref()?;
        Some(unread_says("what it said", error))
    }

    #[must_use]
    pub fn live_line(&self, session: &SessionId, now: Timestamp) -> Option<LiveLine> {
        let listening = self.listening.get(session)?;
        let heard = listening.spoke_at?;
        let frames = listening
            .live
            .iter()
            .rev()
            .chain(listening.kept.iter().rev());
        let mut calls = frames.filter_map(|frame| Some((frame, frame.tool_call.as_deref()?)));
        let does = calls
            .next()
            .map(|(frame, call)| doing(call, CallStatus::of(&frame.kind)));
        Some(LiveLine {
            does: does.unwrap_or_default(),
            beat: saying::beat(heard, now),
        })
    }
}

fn doing(call: &ToolCallView, status: CallStatus) -> String {
    let about = preview(call);
    let is_command = call.command.is_some() && !about.is_empty();
    let what = match (is_command, about.is_empty()) {
        (true, _) => about,
        (false, true) => call.name.clone(),
        (false, false) => format!("{} {about}", call.name),
    };
    // by hand: what the agent does with it, as a verb
    match status {
        CallStatus::Failed => format!("Failed: {what}"),
        _ if !is_command => what,
        CallStatus::Running => format!("Running {what}"),
        CallStatus::Finished | CallStatus::Incomplete => format!("Ran {what}"),
    }
}
