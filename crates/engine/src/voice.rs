//! What an agent says and does, kept as it happens and read back the way a person reads it.
//!
//! A turn arrives as frames of a few words, or as one state of a tool call. [`VoiceKeeper`] joins
//! them into rows and says when to write them; [`page`] reads the rows back and joins the ones a
//! long answer was cut into, so no reader sees where a row closed.
//!
//! Writing each frame would rewrite the store for every word, and writing only at the end of a
//! turn would lose all of it when the daemon dies. So the words of a turn wait at most
//! [`KEEP_EVERY`], and a tool call, which can run for minutes, is written when it starts and when
//! it ends.
//!
//! What a client relies on: every frame of a session at or below the last kept `seq` of that
//! session is in a kept row. A client draws the kept rows and applies the live frames above that
//! `seq`, in whatever order the two arrive. That is why the rows waiting are always written
//! together, never one ahead of an earlier one.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use yunta_domain::id::Timestamp;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::RunVoiceParams;
use yunta_protocol::views::{Page, ToolCallView, VoiceCursor, VoiceMessage};
use yunta_sandbox::env::{SecretRedactor, StreamingRedactor};
use yunta_store::backend::ControlStore;
use yunta_store::traits::StoreError;
use yunta_store::voice::VoiceRecord;

use crate::engine::store_error_to_protocol;

/// The most words a stop of the daemon can lose: one second, which a person does not miss and
/// which keeps a talking agent to one write each second.
pub(crate) const KEEP_EVERY: Duration = Duration::from_secs(1);

/// Closes a row of prose at 8 KiB, about a page and a half of text, so that a long answer
/// rewrites its last page each second instead of all of it.
const ROW_BYTES: usize = 8 * 1024;

/// Messages a page holds when the caller names no limit: more than any screen shows at once.
const DEFAULT_PAGE: usize = 200;

/// What a row holds besides what the store orders and finds it by.
#[derive(Serialize, Deserialize)]
struct Body {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    turn: Option<u32>,
    text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_call: Option<Box<ToolCallView>>,
}

/// A stretch of prose, or a tool call in its latest state, with the first frame it covers. The
/// message says the last one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Row {
    first_seq: u64,
    message: VoiceMessage,
}

/// Joins the frames of one session into rows, and says when each must be written.
pub(crate) struct VoiceKeeper {
    redactor: SecretRedactor,
    prose: Option<Prose>,
    /// Rows that are complete, or in their latest state, and not written yet, by first frame.
    waiting: BTreeMap<u64, VoiceMessage>,
}

/// The prose under way.
struct Prose {
    first_seq: u64,
    /// The last frame joined, with the words of the row and the time of its first one.
    message: VoiceMessage,
    /// The end of the words, held until what follows shows that no secret starts there.
    held: StreamingRedactor,
    written: bool,
}

impl Prose {
    fn starting_at(frame: VoiceMessage, mut held: StreamingRedactor) -> Self {
        let text = held.push(&frame.text);
        Self {
            first_seq: frame.seq,
            message: VoiceMessage { text, ..frame },
            held,
            written: false,
        }
    }

    fn hear(&mut self, frame: &VoiceMessage) {
        self.message.text.push_str(&self.held.push(&frame.text));
        self.message.seq = frame.seq;
        self.written = false;
    }

    fn row(&self) -> VoiceMessage {
        let mut row = self.message.clone();
        row.text.push_str(&self.held.clone().finish());
        row
    }
}

impl VoiceKeeper {
    pub(crate) fn new(redactor: SecretRedactor) -> Self {
        Self {
            redactor,
            prose: None,
            waiting: BTreeMap::new(),
        }
    }

    /// Takes the next frame, and returns the rows to write at once: all that wait, when a tool
    /// call starts or ends or a row of prose is full, else none.
    pub(crate) fn hear(&mut self, frame: VoiceMessage) -> Vec<Row> {
        let due = match frame.tool_call.as_ref().map(|call| call.id) {
            Some(id) => {
                self.close_prose();
                let due = id == frame.seq || frame.kind != "tool_started";
                self.waiting
                    .entry(id)
                    .and_modify(|row| {
                        *row = VoiceMessage {
                            at: row.at,
                            ..frame.clone()
                        };
                    })
                    .or_insert(frame);
                due
            }
            None => self.hear_prose(frame),
        };
        if due {
            self.unwritten()
        } else {
            Vec::new()
        }
    }

    /// Joins `frame` to the prose under way. Returns whether that filled its row.
    fn hear_prose(&mut self, frame: VoiceMessage) -> bool {
        let at = frame.at;
        match &mut self.prose {
            Some(prose) if frame.cursor().continues_prose(&prose.message.cursor()) => {
                prose.hear(&frame);
            }
            _ => {
                self.close_prose();
                self.prose = Some(Prose::starting_at(frame, self.redactor.streaming()));
            }
        }
        self.close_full_row(at)
    }

    /// Closes the row of the prose under way once it is full. The words held back open the next
    /// row, and the two are written together: a secret that starts at the end of one and ends in
    /// the other is in neither.
    fn close_full_row(&mut self, at: Timestamp) -> bool {
        let Some(prose) = self
            .prose
            .as_mut()
            .filter(|prose| prose.message.text.len() >= ROW_BYTES)
        else {
            return false;
        };
        if !prose.held.holds_back() {
            self.waiting.insert(prose.first_seq, prose.message.clone());
            self.prose = None;
            return true;
        }
        let last_seq = prose.message.seq;
        if prose.first_seq == last_seq {
            // Its only frame cannot also open the next row. The next frame closes this one.
            return false;
        }
        let mut full = prose.message.clone();
        full.seq = last_seq.saturating_sub(1);
        self.waiting.insert(prose.first_seq, full);
        prose.first_seq = last_seq;
        prose.message.at = at;
        prose.message.text.clear();
        prose.written = false;
        true
    }

    fn close_prose(&mut self) {
        if let Some(prose) = self.prose.take_if(|prose| !prose.written) {
            self.waiting.insert(prose.first_seq, prose.row());
        }
        self.prose = None;
    }

    /// Whether anything heard is not written.
    pub(crate) fn has_unwritten(&self) -> bool {
        !self.waiting.is_empty() || self.prose.as_ref().is_some_and(|prose| !prose.written)
    }

    /// Every row not written, taken as written. The prose under way goes in as it stands and
    /// goes on: a later write replaces its row.
    pub(crate) fn unwritten(&mut self) -> Vec<Row> {
        let mut rows = std::mem::take(&mut self.waiting);
        if let Some(prose) = self.prose.as_mut().filter(|prose| !prose.written) {
            rows.insert(prose.first_seq, prose.row());
            prose.written = true;
        }
        rows.into_iter()
            .map(|(first_seq, message)| Row { first_seq, message })
            .collect()
    }

    /// Takes back rows that could not be written, for the next write to carry.
    pub(crate) fn keep_waiting(&mut self, rows: Vec<Row>) {
        for row in rows {
            self.waiting
                .entry(row.first_seq)
                .and_modify(|later| later.at = row.message.at)
                .or_insert(row.message);
        }
    }
}

/// Writes `rows`, all or none.
pub(crate) fn keep(store: &ControlStore, rows: &[Row]) -> Result<(), StoreError> {
    let records = rows
        .iter()
        .map(|Row { first_seq, message }| {
            Ok(VoiceRecord {
                run: message.run_id.clone(),
                session: message.session_id.clone(),
                first_seq: *first_seq,
                seq: message.seq,
                at: message.at,
                kind: message.kind.clone(),
                body: serde_json::to_string(&Body {
                    turn: message.turn,
                    text: message.text.clone(),
                    tool_call: message.tool_call.clone(),
                })?,
            })
        })
        .collect::<Result<Vec<_>, StoreError>>()?;
    store.keep_voice(&records)
}

impl TryFrom<VoiceRecord> for Row {
    type Error = StoreError;

    fn try_from(record: VoiceRecord) -> Result<Self, StoreError> {
        let body: Body = serde_json::from_str(&record.body)?;
        Ok(Self {
            first_seq: record.first_seq,
            message: VoiceMessage {
                run_id: record.run,
                session_id: record.session,
                seq: record.seq,
                at: record.at,
                turn: body.turn,
                tool_call: body.tool_call,
                kind: record.kind,
                text: body.text,
            },
        })
    }
}

/// One message of a page while its earlier rows may still join it.
struct Joined {
    /// Where its first frame is, which an earlier row joins when it ends right before.
    first: VoiceCursor,
    at: Timestamp,
    /// The texts of its rows, the last one first.
    texts: Vec<String>,
    last: VoiceMessage,
}

impl Joined {
    fn into_message(self) -> VoiceMessage {
        VoiceMessage {
            at: self.at,
            text: self.texts.into_iter().rev().collect(),
            ..self.last
        }
    }
}

/// The last messages of a session before `params.before`, oldest first, with the prose of a turn
/// joined across the rows it was cut into.
pub(crate) fn page(
    store: &ControlStore,
    params: &RunVoiceParams,
) -> Result<Page<VoiceMessage>, ProtocolError> {
    let limit = params.limit.unwrap_or(DEFAULT_PAGE);
    if limit == 0 {
        return Err(ProtocolError::invalid(
            "invalid_limit",
            "`limit` must be at least 1 when specified",
        ));
    }
    let mut before = params
        .before
        .as_deref()
        .map(|cursor| {
            cursor.trim().parse::<u64>().map_err(|_| {
                ProtocolError::invalid(
                    "invalid_cursor",
                    format!(
                        "invalid `run.voice` cursor `{cursor}`; send the `next_cursor` of the page read before"
                    ),
                )
            })
        })
        .transpose()?;
    // One row past the page says whether anything comes before it.
    let batch = limit.saturating_add(1);
    let mut newest_first: Vec<Joined> = Vec::new();
    loop {
        let rows = store
            .voice_before(&params.run_id, &params.session_id, before, batch)
            .map_err(store_error_to_protocol)?;
        let earliest = rows.len() < batch;
        for record in rows.into_iter().rev() {
            let Row { first_seq, message } =
                Row::try_from(record).map_err(store_error_to_protocol)?;
            before = Some(first_seq);
            let cursor = message.cursor();
            if let Some(later) = newest_first
                .last_mut()
                .filter(|later| later.first.continues_prose(&cursor))
            {
                later.first = cursor.at_frame(first_seq);
                later.at = message.at;
                later.texts.push(message.text);
                continue;
            }
            if newest_first.len() == limit {
                let next_cursor = newest_first.last().map(|m| m.first.sequence().to_string());
                return Ok(oldest_first(newest_first, next_cursor));
            }
            newest_first.push(Joined {
                first: cursor.at_frame(first_seq),
                at: message.at,
                texts: vec![message.text.clone()],
                last: message,
            });
        }
        if earliest {
            return Ok(oldest_first(newest_first, None));
        }
    }
}

fn oldest_first(newest_first: Vec<Joined>, next_cursor: Option<String>) -> Page<VoiceMessage> {
    Page {
        items: newest_first
            .into_iter()
            .rev()
            .map(Joined::into_message)
            .collect(),
        next_cursor,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use yunta_domain::id::{RunId, SessionId};

    fn prose(seq: u64, turn: u32, text: &str) -> VoiceMessage {
        VoiceMessage {
            run_id: RunId::example(),
            session_id: SessionId::example(),
            seq,
            at: at(seq),
            turn: Some(turn),
            tool_call: None,
            kind: "voice".to_string(),
            text: text.to_string(),
        }
    }

    fn at(seq: u64) -> Timestamp {
        Timestamp::example().saturating_add_millis(i64::try_from(seq).unwrap())
    }

    fn tool(seq: u64, id: u64, kind: &str) -> VoiceMessage {
        VoiceMessage {
            tool_call: Some(Box::new(ToolCallView {
                id,
                name: "Bash".to_string(),
                ..ToolCallView::default()
            })),
            kind: format!("tool_{kind}"),
            ..prose(seq, 1, kind)
        }
    }

    fn keeper(secrets: &[&str]) -> VoiceKeeper {
        VoiceKeeper::new(SecretRedactor::new(secrets.iter().map(ToString::to_string)))
    }

    /// `(first_seq, seq, text)` of each row.
    fn told(rows: &[Row]) -> Vec<(u64, u64, String)> {
        rows.iter()
            .map(|row| (row.first_seq, row.message.seq, row.message.text.clone()))
            .collect()
    }

    /// Whatever the order of words and tool calls, a write leaves no frame behind the last one
    /// it covers, so a client that applies the live frames above it misses nothing.
    #[test]
    fn every_frame_up_to_the_last_kept_one_is_in_a_kept_row() {
        let frames = [
            prose(1, 1, "a"),
            prose(2, 1, "b"),
            tool(3, 3, "started"),
            prose(4, 1, "c"),
            tool(5, 5, "started"),
            tool(6, 3, "started"),
            prose(7, 1, "d"),
            tool(8, 5, "finished"),
            tool(9, 3, "started"),
            prose(10, 1, "e"),
            prose(11, 2, "f"),
            tool(12, 3, "error"),
            prose(13, 2, "g"),
        ];
        let mut keeper = keeper(&[]);
        let mut kept: BTreeMap<u64, Row> = BTreeMap::new();
        let mut heard: BTreeMap<u64, u64> = BTreeMap::new();
        for frame in frames {
            // The row that must cover the frame: its call, or the prose it is part of.
            let call = frame.tool_call.as_ref().map(|call| call.id);
            heard.insert(frame.seq, call.unwrap_or(frame.seq));
            for row in keeper.hear(frame) {
                kept.insert(row.first_seq, row);
            }
            let last = kept.values().map(|row| row.message.seq).max().unwrap_or(0);
            for (seq, first) in heard.range(..=last) {
                assert!(
                    kept.values().any(|row| if row.message.tool_call.is_some() {
                        row.first_seq == *first && row.message.seq >= *seq
                    } else {
                        (row.first_seq..=row.message.seq).contains(seq)
                    }),
                    "frame {seq} is at or below the last kept one, {last}, and in no kept row"
                );
            }
        }
        assert!(keeper.has_unwritten());
        assert_eq!(told(&keeper.unwritten()), [(13, 13, "g".to_string())]);
        assert!(!keeper.has_unwritten());
    }

    #[test]
    fn prose_under_way_keeps_its_row_across_writes_and_its_first_time() {
        let mut keeper = keeper(&[]);
        assert_eq!(keeper.hear(prose(1, 1, "I read ")), []);
        assert_eq!(told(&keeper.unwritten()), [(1, 1, "I read ".to_string())]);
        assert_eq!(keeper.unwritten(), []);
        assert_eq!(keeper.hear(prose(2, 1, "the parser.")), []);
        let rows = keeper.unwritten();
        assert_eq!(told(&rows), [(1, 2, "I read the parser.".to_string())]);
        assert_eq!(rows.first().unwrap().message.at, at(1));
    }

    #[test]
    fn a_tool_call_is_one_row_in_its_latest_state_dated_when_it_started() {
        let mut keeper = keeper(&[]);
        assert_eq!(
            told(&keeper.hear(tool(1, 1, "started"))),
            [(1, 1, "started".to_string())]
        );
        // Progress alone waits, and goes with whatever is written next.
        assert_eq!(keeper.hear(tool(2, 1, "started")), []);
        assert!(keeper.has_unwritten());
        let rows = keeper.hear(tool(3, 1, "finished"));
        assert_eq!(told(&rows), [(1, 3, "finished".to_string())]);
        assert!(!keeper.has_unwritten());
    }

    /// A secret can reach the engine in pieces no fragment shows, also where one row ends and
    /// the next begins.
    #[test]
    fn a_secret_split_across_fragments_is_never_written() {
        let secret = "sk-0123456789abcdef";
        let mut keeper = keeper(&[secret]);
        let filling = "word ".repeat(ROW_BYTES / 5);
        let frames = [
            prose(1, 1, &filling),
            prose(2, 1, "the key is sk-01234"),
            prose(3, 1, "56789abcdef, in the "),
            prose(4, 1, "environment"),
        ];
        let mut rows: BTreeMap<u64, Row> = BTreeMap::new();
        for frame in frames {
            for row in keeper.hear(frame) {
                rows.insert(row.first_seq, row);
            }
        }
        for row in keeper.unwritten() {
            rows.insert(row.first_seq, row);
        }
        assert!(rows.len() > 1, "the filling closes a row");
        let written: String = rows.values().map(|row| row.message.text.as_str()).collect();
        assert_eq!(
            written,
            format!("{filling}the key is [REDACTED], in the environment")
        );
        let mut next = 1;
        for row in rows.values() {
            assert_eq!(
                row.first_seq, next,
                "a row starts where the one before ends"
            );
            next = row.message.seq + 1;
        }
    }

    #[test]
    fn rows_a_store_refused_go_with_the_next_write() {
        let mut keeper = keeper(&[]);
        let mut refused = keeper.hear(prose(1, 1, "a"));
        refused.extend(keeper.hear(tool(2, 2, "started")));
        keeper.keep_waiting(refused);
        assert!(keeper.has_unwritten());
        keeper.hear(prose(3, 1, "b"));
        let rows = keeper.hear(tool(4, 2, "finished"));
        assert_eq!(
            told(&rows),
            [
                (1, 1, "a".to_string()),
                (2, 4, "finished".to_string()),
                (3, 3, "b".to_string())
            ]
        );
        assert_eq!(rows.get(1).unwrap().message.at, at(2));
    }
}
