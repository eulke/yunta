//! A question from the moment it is recorded until what came of it is.
//!
//! It runs on its own, so whoever asked can go. Every write goes over the exchange only while it
//! is open: once somebody stopped it, closed its run or took too long, nothing more is said in
//! it, and what it cost is still charged.

use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;
use yunta_domain::id::RunId;
use yunta_protocol::error::ProtocolError;
use yunta_store::side_chat::SideChatKey;

use super::answerer::Answerer;
use super::brief::Brief;
use super::exchange::{Exchange, Failure};
use super::in_flight::Answering;
use super::places::Places;
use super::prompt::message;
use super::references::Answer;
use super::session::{Ask, Listener, Told};
use super::Reader;
use crate::engine::Engine;
use crate::thread::RunReader;

/// 110 s for the answer. The ten seconds until the exchange counts as lost are for its end: an
/// interrupted CLI says what it cost, and that is written.
pub(super) const ANSWERS_WITHIN: Duration = Duration::from_secs(110);

/// A question on record, with what it takes to answer it.
pub(super) struct Asked {
    pub(super) chat: SideChatKey,
    pub(super) id: u64,
    pub(super) exchange: Exchange,
    pub(super) answerer: Answerer,
    pub(super) ledger: RunId,
    pub(super) reader: Reader,
    pub(super) reserved: u64,
    pub(super) until: Instant,
}

/// Writes a growing answer over its exchange.
struct Keeper {
    engine: Arc<Engine>,
    chat: SideChatKey,
    id: u64,
    exchange: Exchange,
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
}

impl Engine {
    /// Answers `asked` and writes what came of it.
    pub(super) async fn answer_side_chat(self: Arc<Self>, asked: Asked, mut answering: Answering) {
        let Asked {
            chat,
            id,
            exchange,
            answerer,
            ledger,
            reader,
            reserved,
            until,
        } = asked;
        let mut keeper = Keeper {
            engine: Arc::clone(&self),
            chat: chat.clone(),
            id,
            exchange: exchange.clone(),
        };
        let engine = Arc::clone(&self);
        let (of, before) = (chat.clone(), id);
        let (asks, by) = (exchange.clone(), reader.of_run.clone());
        let written =
            tokio::task::spawn_blocking(move || engine.write_question(&of, before, &asks, &by));
        let told = match tokio::time::timeout_at(until, written).await {
            Ok(Ok(Ok((brief, message)))) => {
                if keeper.hears(&Answer::default(), Some("the run")) {
                    let ask = Ask {
                        run: chat.run.clone(),
                        answerer,
                        brief,
                        message,
                        ledger,
                        reserved,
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
        if let Some(charge) = told.charge {
            // best-effort: a charge that cannot be written leaves the reservation in its place.
            let _ = self.store_arc().charge_side_exchange(&chat, id, charge);
        }
        if let Some(end) = told.end {
            keeper.writes(&exchange.ended(end, told.said), false);
        }
    }

    /// The page about the run as it is, and the message that asks about it, with no secret and
    /// no directory of this machine in either.
    fn write_question(
        self: &Arc<Self>,
        chat: &SideChatKey,
        id: u64,
        exchange: &Exchange,
        reader: &RunReader,
    ) -> Result<(Brief, String), ProtocolError> {
        let redactor = self.active_redactor();
        let tree = self.run_worktree_path(&chat.run);
        let places = Places::of(
            tree.as_deref()
                .into_iter()
                .chain([self.project_root(), self.data_dir()]),
        );
        let clean = |text: &str| redactor.redact(&places.left_out(text));
        let brief = Brief::of(&self.run_record(&chat.run, reader)?).with_each_text(&clean);
        let kept = self.kept_exchanges(chat)?;
        let earlier: Vec<&Exchange> = kept
            .iter()
            .filter(|kept| kept.id < id)
            .map(|kept| &kept.exchange)
            .collect();
        let message = message(&brief, &earlier, exchange);
        Ok((brief, message))
    }
}

impl Told {
    /// Somebody closed the exchange before anything was sent.
    fn closed() -> Self {
        Self {
            end: None,
            ..Self::unsent(Failure::new("", ""))
        }
    }
}
