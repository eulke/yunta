//! A question from the moment it is recorded until what came of it is.
//!
//! It runs on its own, so whoever asked can go. Every write goes over the exchange only while it
//! is open: once somebody stopped it, closed its run or took too long, nothing more is said in
//! it, and what it cost is still charged.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;
use yunta_domain::id::RunId;
use yunta_domain::spend::{SpendLimit, Used};
use yunta_protocol::error::ProtocolError;
use yunta_store::side_chat::SideChatKey;

use super::answerer::Answerer;
use super::brief::Brief;
use super::exchange::{Exchange, Failure};
use super::in_flight::Answering;
use super::places::Places;
use super::prompt::message;
use super::references::{Answer, MarkerKey};
use super::session::{Ask, Listener, Told};
use super::spending::room_words;
use super::Reader;
use crate::engine::Engine;
use crate::thread::RunReader;

/// 110 s for the answer. The ten seconds until the exchange counts as lost are for its end: an
/// interrupted CLI says what it cost, and that is written.
pub(super) const ANSWERS_WITHIN: Duration = Duration::from_secs(110);

pub(super) struct Asked {
    pub(super) chat: SideChatKey,
    pub(super) id: u64,
    pub(super) exchange: Exchange,
    pub(super) answerer: Answerer,
    pub(super) ledger: RunId,
    pub(super) reader: Reader,
    /// What the person's day allows them, and the tokens it has left.
    pub(super) day: SpendLimit,
    pub(super) tokens_left: Option<u64>,
    pub(super) until: Instant,
}

/// What one question sends, and the directories of this machine it was written without.
struct Written {
    brief: Brief,
    message: String,
    places: Places,
}

struct Keeper {
    engine: Arc<Engine>,
    chat: SideChatKey,
    id: u64,
    exchange: Exchange,
    day: SpendLimit,
}

impl Keeper {
    /// Returns whether the exchange was still open.
    fn writes(&self, exchange: &Exchange, open: bool) -> bool {
        let Ok(body) = serde_json::to_string(exchange) else {
            return false;
        };
        self.engine
            .store_arc()
            .write_side_exchange(&self.chat, self.id, &body, open, self.engine.lost_before())
            // A store that fails once does not take the answer from whoever waits for it.
            .unwrap_or(true)
    }
}

impl Listener for Keeper {
    fn hears(&mut self, said: &Answer, reading: Option<&str>) -> bool {
        let grown = self
            .exchange
            .answering(said.clone(), reading.map(str::to_string));
        self.writes(&grown, true)
    }

    fn charges(&mut self, used: &Used) -> Option<Failure> {
        let store = self.engine.store_arc();
        // best-effort: what this one cannot write, the next charge writes whole.
        let _ = store.charge_side_exchange(&self.chat, self.id, used);
        let room = self.engine.side_chat_room(&self.chat.person, self.day);
        let at = room.ok().flatten()?;
        Some(Failure::new(
            "The answer stopped where your day reached its limit.",
            room_words(at),
        ))
    }
}

impl Engine {
    pub(super) async fn answer_side_chat(self: Arc<Self>, asked: Asked, mut answering: Answering) {
        let Asked {
            chat,
            id,
            exchange,
            answerer,
            ledger,
            reader,
            day,
            tokens_left,
            until,
        } = asked;
        let mut keeper = Keeper {
            engine: Arc::clone(&self),
            chat: chat.clone(),
            id,
            exchange: exchange.clone(),
            day,
        };
        let engine = Arc::clone(&self);
        let (of, before) = (chat.clone(), id);
        let (asks, by) = (exchange.clone(), reader.of_run.clone());
        let written =
            tokio::task::spawn_blocking(move || engine.write_question(&of, before, &asks, &by));
        let told = match tokio::time::timeout_at(until, written).await {
            Ok(Ok(Ok(Written {
                brief,
                message,
                places,
            }))) => {
                if keeper.hears(&Answer::default(), Some("the run")) {
                    let ask = Ask {
                        run: chat.run.clone(),
                        answerer,
                        brief,
                        message,
                        places,
                        ledger,
                        tokens_left,
                        person: reader.person,
                        remote: reader.of_run.remote,
                        until,
                    };
                    self.side_session(&ask, &mut answering.stop, &mut keeper)
                        .await
                } else {
                    Told::closed()
                }
            }
            _ => Told::unsent(Failure::new(
                "The run could not be read.",
                "Ask it again. If it repeats, run `yunta doctor`.",
            )),
        };
        // best-effort: a charge that cannot be written leaves the question free of it.
        let _ = self.store_arc().charge_side_exchange(&chat, id, &told.used);
        if let Some(end) = told.end {
            keeper.writes(&exchange.ended(end, told.said), false);
        }
    }

    /// The page about the run as it is, and the message that asks about it, with no secret in
    /// either. The one directory of this machine they name is the run's own tree, where the CLI
    /// finds the code, and the answer is shown without it.
    fn write_question(
        self: &Arc<Self>,
        chat: &SideChatKey,
        id: u64,
        exchange: &Exchange,
        reader: &RunReader,
    ) -> Result<Written, ProtocolError> {
        let redactor = self.active_redactor();
        let tree = self.run_worktree_path(&chat.run);
        let places = self.places_around(tree.as_deref());
        let clean = |text: &str| redactor.redact(&places.left_out(text));
        let record = self.run_record(&chat.run, reader)?;
        let brief = Brief::of(&record, tree.as_deref(), MarkerKey::drawn()?, &clean);
        let kept = self.kept_exchanges(chat)?;
        let earlier: Vec<&Exchange> = kept
            .iter()
            .filter(|kept| kept.id < id)
            .map(|kept| &kept.exchange)
            .collect();
        let message = message(&brief, &earlier, exchange);
        Ok(Written {
            brief,
            message,
            places,
        })
    }

    /// The directories of this machine nothing about a run is told with: its own tree, the
    /// project, Yunta's data, and the checkout the project belongs to when it is a linked tree
    /// itself, which the `.git` of every tree names.
    fn places_around(&self, tree: Option<&Path>) -> Places {
        let shared = self.workspace().shared_git_dir().ok();
        let checkout = shared
            .as_deref()
            .and_then(|dir| match dir.ends_with(".git") {
                true => dir.parent(),
                false => Some(dir),
            });
        let known = [self.project_root(), self.data_dir()];
        Places::of(known.into_iter().chain(tree).chain(checkout))
    }
}
