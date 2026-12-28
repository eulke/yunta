//! What a person does with their chat: read it, wait for it to change, ask, stop.
//!
//! Everything is read from the store and the run's log, so any daemon over them serves the same
//! chat, also while another one answers.

use std::sync::Arc;
use std::time::Duration;

use serde::Serialize as _;
use yunta_domain::id::{Digest, RunId, Timestamp};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::side_chat::{
    ReferenceTarget, RunReference, SideChat, SideChatRefusal, SideChatSpent,
};
use yunta_store::side_chat::{SideChatKey, SideChatLimits, SideChatOpening, SideQuestion};

use super::answering::Asked;
use super::exchange::{End, Exchange, Failure, KeptExchange, Question};
use super::gather::Whereabouts;
use super::in_flight::Stopping;
use super::references::{choice_label, line_label, task_label};
use super::spending::{day_of, room_at, DAY_MS};
use super::suggestions::suggestions;
use super::{Reader, LOST_AFTER_MS};
use crate::changes::Unread;
use crate::engine::{store_error_to_protocol, Engine};
use crate::thread::RunReader;

/// 20 s: shorter than any proxy keeps a silent request, and long enough that a quiet chat is
/// three requests a minute.
const WAITS_FOR: Duration = Duration::from_secs(20);

/// 250 ms between two looks at the store while somebody waits: an answer that grows reads as
/// typing, and a look is one read of the person's own rows.
const LOOKS_EVERY: Duration = Duration::from_millis(250);

/// 80 characters: the name of a row a client gives, which is only shown back to whoever gave it.
const LONGEST_LABEL: usize = 80;

impl Engine {
    /// The chat of `reader` about `run`. With `after`, the mark of the chat they have, waits
    /// until it differs, or a while.
    pub async fn side_chat(
        self: &Arc<Self>,
        run: &RunId,
        reader: &Reader,
        after: Option<&str>,
    ) -> Result<SideChat, ProtocolError> {
        let until = tokio::time::Instant::now() + WAITS_FOR;
        let mut seen = None;
        loop {
            let looked = self.what_a_chat_shows(run, reader)?;
            let now = tokio::time::Instant::now();
            let over = after.is_none() || now >= until;
            if over || seen.as_ref() != Some(&looked) {
                let chat = self.read_side_chat(run, reader).await?;
                if over || after != Some(chat.mark.as_str()) {
                    return Ok(chat);
                }
                seen = Some(looked);
            }
            tokio::time::sleep_until((now + LOOKS_EVERY).min(until)).await;
        }
    }

    /// Asks about `run`, and returns the chat with the question in it. The answer grows there.
    pub async fn ask_side_chat(
        self: &Arc<Self>,
        run: &RunId,
        reader: &Reader,
        question: &str,
        about: Option<RunReference>,
    ) -> Result<SideChat, ProtocolError> {
        let question = Question::parse(question)?;
        let until = tokio::time::Instant::now() + super::answering::ANSWERS_WITHIN;
        let engine = Arc::clone(self);
        let (of, by) = (run.clone(), reader.clone());
        let asked = tokio::task::spawn_blocking(move || {
            engine.open_question(&of, &by, question, about, until)
        })
        .await
        .map_err(|err| ProtocolError::internal(err.to_string()))??;
        let answering = self
            .side_sessions()
            .starts(&asked.chat, asked.id, self.data_dir());
        tokio::spawn(Arc::clone(self).answer_side_chat(asked, answering));
        self.read_side_chat(run, reader).await
    }

    /// Stops the answer `reader` waits for, whichever daemon gives it. What it said stays. With
    /// none under way, returns the chat as it is.
    pub async fn stop_side_chat(
        self: &Arc<Self>,
        run: &RunId,
        reader: &Reader,
    ) -> Result<SideChat, ProtocolError> {
        let chats = [reader.chat_about(run)];
        self.cut_side_chats(&chats, &End::Stopped);
        self.side_sessions().stop(|chat| chats.contains(chat));
        self.read_side_chat(run, reader).await
    }

    /// Ends every open exchange about `run`, whoever asked and whichever daemon answers, and
    /// tells this daemon's to go. For whatever takes the run away.
    pub(crate) fn end_side_chats_of(&self, run: &RunId) -> Stopping {
        // best-effort: one the store cannot name reads as lost once its time is over.
        let chats = self.store_arc().open_side_chats(run).unwrap_or_default();
        self.cut_side_chats(
            &chats,
            &End::Failed(Failure::new(
                "The run ended while it answered.",
                "Ask it again.",
            )),
        );
        self.side_sessions().stop(|chat| chat.run == *run)
    }

    /// Ends the answers this daemon is giving, before it stops.
    pub(crate) fn end_own_side_chats(&self) -> Stopping {
        let chats = self.side_sessions().chats();
        self.cut_side_chats(
            &chats,
            &End::Failed(Failure::new(
                "The daemon stopped while it answered.",
                "Ask it again.",
            )),
        );
        self.side_sessions().stop(|_| true)
    }

    /// Whether `ledger` is what Yunta's gateway counts an open question under.
    pub(crate) fn is_side_ledger(&self, ledger: &RunId) -> Result<bool, ProtocolError> {
        self.store_arc()
            .side_ledger_is_open(ledger, self.lost_before())
            .map_err(store_error_to_protocol)
    }

    pub(super) fn lost_before(&self) -> Timestamp {
        self.now().saturating_add_millis(-LOST_AFTER_MS)
    }

    fn cut_side_chats(&self, chats: &[SideChatKey], end: &End) {
        let lost_before = self.lost_before();
        let store = self.store_arc();
        for chat in chats {
            let open = self
                .kept_exchanges(chat)
                .unwrap_or_default()
                .into_iter()
                .rfind(KeptExchange::is_open);
            let Some(open) = open else { continue };
            let Ok(body) = serde_json::to_string(&open.exchange.cut(end.clone())) else {
                continue;
            };
            // best-effort: one that cannot be written reads as lost once its time is over.
            let _ = store.write_side_exchange(chat, open.id, &body, false, lost_before);
        }
    }

    pub(super) fn kept_exchanges(
        &self,
        chat: &SideChatKey,
    ) -> Result<Vec<KeptExchange>, ProtocolError> {
        let lost_before = self.lost_before();
        self.store_arc()
            .side_exchanges(chat)
            .map_err(store_error_to_protocol)?
            .into_iter()
            .map(|record| KeptExchange::read(record, lost_before))
            .collect()
    }

    /// What decides whether a chat reads differently, at the cost of two short reads.
    fn what_a_chat_shows(
        &self,
        run: &RunId,
        reader: &Reader,
    ) -> Result<(Vec<KeptExchange>, u64), ProtocolError> {
        let last = self
            .store_arc()
            .last_seq_for_run(run)
            .map_err(store_error_to_protocol)?
            .ok_or_else(|| ProtocolError::not_found("run", run.as_str()))?;
        Ok((self.kept_exchanges(&reader.chat_about(run))?, last.get()))
    }

    async fn read_side_chat(
        self: &Arc<Self>,
        run: &RunId,
        reader: &Reader,
    ) -> Result<SideChat, ProtocolError> {
        let engine = Arc::clone(self);
        let (run, reader) = (run.clone(), reader.clone());
        tokio::task::spawn_blocking(move || engine.side_chat_view(&run, &reader))
            .await
            .map_err(|err| ProtocolError::internal(err.to_string()))?
    }

    fn side_chat_view(
        self: &Arc<Self>,
        run: &RunId,
        reader: &Reader,
    ) -> Result<SideChat, ProtocolError> {
        let kept = self.kept_exchanges(&reader.chat_about(run))?;
        let Whereabouts {
            view,
            events,
            thread,
            stage,
            time: _,
        } = self.whereabouts(run, &reader.of_run)?;
        let mut answered_by = None;
        let unavailable = if reader.can_ask {
            match self.side_answerer(&view, &events, reader.of_run.remote) {
                Ok(answerer) => {
                    answered_by = Some(answerer.name());
                    self.day_is_over(reader, &answerer.config.host.side_chat)?
                }
                Err(refusal) => Some(refusal),
            }
        } else {
            Some(only_reads())
        };
        let suggestions = if unavailable.is_some() {
            Vec::new()
        } else {
            let here = kept
                .iter()
                .filter(|kept| kept.exchange.moment() == thread.moment)
                .map(|kept| kept.exchange.question());
            suggestions(stage, &thread, here)
        };
        let mut chat = SideChat {
            run: run.clone(),
            answered_by,
            spent: spent(&kept),
            exchanges: kept.iter().map(KeptExchange::view).collect(),
            suggestions,
            unavailable,
            mark: String::new(),
        };
        chat.mark = mark_of(&chat)?;
        Ok(chat)
    }

    fn day_is_over(
        &self,
        reader: &Reader,
        config: &yunta_domain::config::SideChatConfig,
    ) -> Result<Option<SideChatRefusal>, ProtocolError> {
        let day_start = self.now().saturating_add_millis(-DAY_MS);
        let charges = self
            .store_arc()
            .side_chat_charges(&reader.person.key(), day_start)
            .map_err(store_error_to_protocol)?;
        let room = room_at(&charges, day_of(config.weighted_tokens_per_day));
        Ok(room.map(|at| SideChatRefusal {
            code: "side_chat_day_ceiling".to_string(),
            message: "You asked as much as a day allows.".to_string(),
            fix: format!(
                "There is room again on {}. `side_chat.weighted_tokens_per_day` sets how much a day allows.",
                minute_of(at)
            ),
        }))
    }

    fn open_question(
        self: &Arc<Self>,
        run: &RunId,
        reader: &Reader,
        question: Question,
        about: Option<RunReference>,
        until: tokio::time::Instant,
    ) -> Result<Asked, ProtocolError> {
        if !reader.can_ask {
            return Err(refused(only_reads()));
        }
        let place = self.whereabouts(run, &reader.of_run)?;
        let answerer = self
            .side_answerer(&place.view, &place.events, reader.of_run.remote)
            .map_err(refused)?;
        let about = about
            .map(|about| self.that_exists(&place, about))
            .transpose()?;
        let exchange = Exchange::asked(question, about, place.thread.moment);
        let chat = reader.chat_about(run);
        let ledger = self.next_run_id();
        let now = self.now();
        let opening = self
            .store_arc()
            .open_side_exchange(&SideQuestion {
                chat: chat.clone(),
                at: now,
                body: serde_json::to_string(&exchange)
                    .map_err(|err| ProtocolError::internal(err.to_string()))?,
                ledger: ledger.clone(),
                limits: SideChatLimits {
                    lost_before: self.lost_before(),
                    day_start: now.saturating_add_millis(-DAY_MS),
                    day: day_of(answerer.config.host.side_chat.weighted_tokens_per_day),
                },
            })
            .map_err(store_error_to_protocol)?;
        match opening {
            SideChatOpening::Opened { id, reserved } => Ok(Asked {
                chat,
                id,
                exchange,
                answerer,
                ledger,
                reader: reader.clone(),
                reserved,
                until,
            }),
            SideChatOpening::Busy => Err(ProtocolError::refused(
                "side_chat_busy",
                "Your last question about this run is still being answered. Wait for it, or stop it.",
            )),
            SideChatOpening::OverCeiling => {
                let over = self.day_is_over(reader, &answerer.config.host.side_chat)?;
                Err(over.map_or_else(
                    // The day moved on between the two reads.
                    || ProtocolError::refused("side_chat_day_ceiling", "Ask it again."),
                    refused,
                ))
            }
            SideChatOpening::RunGone => Err(ProtocolError::not_found("run", run.as_str())),
        }
    }

    /// `about` in the daemon's words, when the run has such a thing. A line the change does not
    /// show is about its file: the run moves while a person writes.
    fn that_exists(
        &self,
        place: &Whereabouts,
        about: RunReference,
    ) -> Result<RunReference, ProtocolError> {
        let run = &place.view.id;
        let state = || {
            place.events.iter().fold(
                yunta_domain::fold::RunState::default(),
                yunta_domain::fold::fold,
            )
        };
        let changes = || match self.run_diff(run, &state(), &place.events) {
            Ok(files) => Ok(files),
            Err(Unread::Gone(_)) => Ok(Arc::default()),
            Err(Unread::Failed(err)) => Err(err),
        };
        let to = match about.to {
            ReferenceTarget::Line {
                path,
                line,
                removed,
            } if !changes()?
                .iter()
                .any(|file| file.path == path && file.shows(line, removed)) =>
            {
                ReferenceTarget::File { path }
            }
            to => to,
        };
        let label = match &to {
            ReferenceTarget::Record => Some("record".to_string()),
            ReferenceTarget::File { path } => {
                let known = changes()?.iter().any(|file| file.path == *path);
                known.then(|| path.clone())
            }
            ReferenceTarget::Line { path, line, .. } => Some(line_label(path, *line)),
            ReferenceTarget::Task { document, task } => {
                let plan = self.run_plan(run, document, &RunReader::default())?.plan;
                let known = plan.steps.iter().any(|known| known.id == *task);
                known.then(|| task_label(task))
            }
            ReferenceTarget::Choice { document, choice } => {
                let plan = self.run_plan(run, document, &RunReader::default())?.plan;
                let known = plan.choices.iter().any(|known| known.id == *choice);
                known.then(|| choice_label(choice))
            }
            ReferenceTarget::Finding { id } => {
                let known = place.view.findings.iter().any(|known| known.id == *id);
                known.then(|| id.clone())
            }
            // What a screen calls a row is its own, and only its person reads it back.
            ReferenceTarget::Entry { id } => {
                let known = place.thread.entries.iter().any(|entry| entry.id == *id);
                let words: Vec<&str> = about.label.split_whitespace().collect();
                known.then(|| words.join(" ").chars().take(LONGEST_LABEL).collect())
            }
        };
        let label = label.ok_or_else(|| {
            ProtocolError::invalid(
                "side_chat_about_unknown",
                "The run has nothing by that reference. Ask without `about`, or with one the run shows.",
            )
        })?;
        Ok(RunReference { label, to })
    }
}

fn only_reads() -> SideChatRefusal {
    SideChatRefusal {
        code: "side_chat_viewer".to_string(),
        message:
            "You can read this run and not act on it, and a question spends its project's tokens."
                .to_string(),
        fix: "Ask whoever runs the server for the `runner` role.".to_string(),
    }
}

fn refused(refusal: SideChatRefusal) -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Refused,
        Some(&refusal.code),
        format!("{} {}", refusal.message, refusal.fix),
    )
}

/// What the exchanges that ended cost. One still open has only reserved.
fn spent(kept: &[KeptExchange]) -> SideChatSpent {
    let ended = || kept.iter().filter(|kept| !kept.is_open());
    let weighted_tokens = ended().fold(0_u64, |sum, kept| sum.saturating_add(kept.weighted_tokens));
    // A sum that leaves one of them out would read as the whole cost.
    let costs: Option<Vec<f64>> = ended()
        .filter(|kept| kept.weighted_tokens > 0)
        .map(|kept| kept.cost_usd)
        .collect();
    SideChatSpent {
        weighted_tokens,
        cost_usd: costs
            .filter(|costs| !costs.is_empty())
            .map(|costs| costs.iter().sum()),
    }
}

fn mark_of(chat: &SideChat) -> Result<String, ProtocolError> {
    /// 16 of 64 characters: enough to tell two states of one chat apart.
    const LENGTH: usize = 16;
    let mut said = Vec::new();
    chat.serialize(&mut serde_json::Serializer::new(&mut said))
        .map_err(|err| ProtocolError::internal(err.to_string()))?;
    let digest = Digest::of_bytes(&said);
    Ok(digest.hex().chars().take(LENGTH).collect())
}

/// A moment as anybody reads it, wherever they are.
fn minute_of(at: Timestamp) -> String {
    jiff::Timestamp::from_millisecond(at.as_millis()).map_or_else(
        |_| "a later day".to_string(),
        |at| at.strftime("%Y-%m-%d at %H:%M UTC").to_string(),
    )
}
