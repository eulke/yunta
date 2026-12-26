//! What the agents say, as one conversation per session: the rows the daemon keeps, and the live
//! frames above the last one of them.
//!
//! The two arrive in any order. Every frame at or below the last kept `seq` of a session is in a
//! kept row, so a read lets go of the live frames it covers, and a frame that repeats one held
//! changes nothing. What is missing between the two is read again.
//!
//! Only an open row listens. A closed one keeps what it had and asks for nothing.

use yunta_protocol::views::{Page, ToolCallView, VoiceMessage};

use super::evidence::PRINTED_NOTHING;
use super::*;
use crate::voice::{duration, preview, CallStatus, Group};

/// A session that works and says nothing for five seconds may be talking to another daemon of
/// the same server, whose live frames never come here.
pub const SILENT_AFTER_MS: i64 = 5_000;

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
        // A stretch of prose keeps the time of its first word while it grows.
        let covered = |held: &VoiceMessage| first.is_some_and(|first| held.at >= first.at);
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

    /// The conversation: prose joined where nothing interrupts it, and the calls of a turn that
    /// follow each other in one group. A call shows once, in its latest state, where it started.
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
                    seq: frame.seq,
                    at: frame.at,
                    text: frame.text.clone(),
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
    },
    Tools(ToolGroup),
    /// What a command of a remote worker prints.
    Output {
        seq: u64,
        text: String,
    },
}

/// The calls of one turn with nothing said between them.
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
        let stands = match self.status {
            CallStatus::Finished => None,
            CallStatus::Incomplete => Some("no final status"),
            status @ (CallStatus::Running | CallStatus::Failed) => Some(status.words()),
        };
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
    /// `7 tools · 1 failed · 6 finished`, or `None` for a call alone.
    #[must_use]
    pub fn summary(&self) -> Option<String> {
        let mut group = Group::default();
        for call in &self.calls {
            group.add(call.status);
        }
        (group.count > 1).then(|| group.summary())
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

    /// A page of what a session said, with the request it answers.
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

    /// What `session` said and did, oldest first.
    #[must_use]
    pub fn said(&self, session: &SessionId) -> Vec<Said> {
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

    /// What `session` is at, for the row of a step that works.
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

/// What a call does, in a line. A command runs, and any other tool goes by its own name.
fn doing(call: &ToolCallView, status: CallStatus) -> String {
    let about = preview(call);
    let is_command = call.command.is_some() && !about.is_empty();
    let what = match (is_command, about.is_empty()) {
        (true, _) => about,
        (false, true) => call.name.clone(),
        (false, false) => format!("{} {about}", call.name),
    };
    match status {
        CallStatus::Failed => format!("Failed: {what}"),
        _ if !is_command => what,
        CallStatus::Running => format!("Running {what}"),
        CallStatus::Finished | CallStatus::Incomplete => format!("Ran {what}"),
    }
}
