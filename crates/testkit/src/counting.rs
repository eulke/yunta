//! Agents that only count: a turn says what it used, and that is all it does. They are for a test
//! that reads what a run spends and where it stops, and not what its agents deliver.
//!
//! - [`agents`]: The factory of an engine, whose agents do what a closure says of each turn.
//! - [`priced`]: Prices that go with them, so a test knows what a million tokens cost.

use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::{mpsc, Barrier};
use yunta_domain::launch::SandboxBackend;
use yunta_domain::prices::{PriceList, UnreadableList};
use yunta_providers::declaration::{CapabilitySet, ProviderKind};
use yunta_providers::port::{
    BoxFuture, ProviderError, ProviderRuntime, RequestUsage, Session, SessionControl, SessionEvent,
    SessionSpec, StopReason, Turn, TurnUsage,
};

/// The events of an agent that wait for a session to read them: more than a turn has.
const EVENTS: usize = 64;

/// What an agent does in a turn.
pub enum Does {
    /// Ends it, and its CLI says that it used this.
    Ends(TurnUsage),
    /// Hears the answer to a request that used this, and goes on until it is interrupted.
    IsAtWork(RequestUsage),
    /// The same, and its CLI counts the whole turn once it is interrupted, which it ends in `stop`.
    IsCountedOnceCut {
        heard: RequestUsage,
        stop: StopReason,
        whole: TurnUsage,
    },
    /// Hears the answer to a request that used this, and ends it before an interrupt gets there.
    EndsWith(RequestUsage),
    /// Does it once all the turns that the barrier counts started.
    Together(Arc<Barrier>, Box<Does>),
}

impl Does {
    /// How its CLI ends the turn when it is interrupted, and what it says that it used.
    fn once_cut(&self) -> (StopReason, Option<TurnUsage>) {
        match self {
            Self::IsCountedOnceCut { stop, whole, .. } => (stop.clone(), Some(whole.clone())),
            Self::Ends(_) | Self::IsAtWork(_) | Self::EndsWith(_) => {
                (StopReason::Interrupted, None)
            }
            Self::Together(_, does) => does.once_cut(),
        }
    }
}

/// A turn that an agent takes.
pub struct Asked<'a> {
    pub spec: &'a SessionSpec,
    pub prompt: &'a str,
    /// Which turn of its session it is, from 1.
    pub turn: usize,
}

type Plays = dyn Fn(&Asked<'_>) -> Does + Send + Sync;

/// What `Engine::set_provider_factory` takes.
pub type ProviderFactory = Arc<dyn Fn(ProviderKind) -> Box<dyn ProviderRuntime> + Send + Sync>;

/// Agents of every provider, each of whose turns does what `plays` says.
#[must_use]
pub fn agents(plays: impl Fn(&Asked<'_>) -> Does + Send + Sync + 'static) -> ProviderFactory {
    let plays: Arc<Plays> = Arc::new(plays);
    Arc::new(move |kind| {
        let plays = Arc::clone(&plays);
        Box::new(Counting { kind, plays })
    })
}

/// The list where a million tokens of any kind sent to each of `models` cost its dollars.
///
/// # Errors
/// What is wrong with the list, such as that it names no model.
pub fn priced(models: &[(&str, f64)]) -> Result<PriceList, UnreadableList> {
    let of_model = |(model, dollars): &(&str, f64)| {
        let each = dollars / 1e6;
        let price = serde_json::json!({
            "litellm_provider": "anthropic", "mode": "chat",
            "input_cost_per_token": each, "output_cost_per_token": each,
        });
        ((*model).to_owned(), price)
    };
    let list: serde_json::Map<_, _> = models.iter().map(of_model).collect();
    let list = serde_json::Value::Object(list).to_string();
    PriceList::read(list.as_bytes())
}

struct Counting {
    kind: ProviderKind,
    plays: Arc<Plays>,
}

struct Agent {
    plays: Arc<Plays>,
    spec: SessionSpec,
    /// The ones it was sent, by ID.
    turns: Mutex<Vec<String>>,
    /// What its CLI says of the last one when an interrupt ends it.
    cut: Mutex<(StopReason, Option<TurnUsage>)>,
    /// Until the session closes, which ends its events as the end of a process does.
    events: Mutex<Option<mpsc::Sender<SessionEvent>>>,
}

impl Agent {
    fn does(&self, turn: String, does: Does) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async move {
            match does {
                Does::Ends(usage) => {
                    let ended = ends(turn, StopReason::EndTurn, Some(usage));
                    self.says(ended).await
                }
                Does::IsAtWork(heard) | Does::IsCountedOnceCut { heard, .. } => {
                    self.says(SessionEvent::Usage(heard)).await?;
                    let delta = "at work\n".to_owned();
                    self.says(SessionEvent::Voice { delta }).await
                }
                Does::EndsWith(heard) => {
                    self.says(SessionEvent::Usage(heard)).await?;
                    self.says(ends(turn, StopReason::EndTurn, None)).await
                }
                Does::Together(turns, does) => {
                    turns.wait().await;
                    self.does(turn, *does).await
                }
            }
        })
    }

    async fn says(&self, event: SessionEvent) -> Result<(), ProviderError> {
        let lock = self.events.lock();
        let events = lock.unwrap_or_else(PoisonError::into_inner).clone();
        let Some(events) = events else {
            return Ok(());
        };
        let heard = events.send(event).await;
        heard.map_err(|_| ProviderError::Protocol("nobody reads this session".to_owned()))
    }
}

fn ends(turn_id: String, stop_reason: StopReason, usage: Option<TurnUsage>) -> SessionEvent {
    SessionEvent::TurnEnded {
        turn_id,
        stop_reason,
        usage,
        response_text: String::new(),
    }
}

impl ProviderRuntime for Counting {
    fn kind(&self) -> ProviderKind {
        self.kind
    }

    fn open(&self, spec: SessionSpec) -> BoxFuture<'_, Result<Session, ProviderError>> {
        let (events_in, events) = mpsc::channel(EVENTS);
        let control = Arc::new(Agent {
            plays: Arc::clone(&self.plays),
            spec,
            turns: Mutex::new(Vec::new()),
            cut: Mutex::new((StopReason::Interrupted, None)),
            events: Mutex::new(Some(events_in)),
        });
        Box::pin(async move {
            Ok(Session {
                control,
                events,
                capabilities: CapabilitySet {
                    resume: true,
                    ..CapabilitySet::default()
                },
                backend: SandboxBackend::External,
            })
        })
    }
}

impl SessionControl for Agent {
    fn send(&self, turn: Turn) -> BoxFuture<'_, Result<(), ProviderError>> {
        let which = {
            let mut turns = self.turns.lock().unwrap_or_else(PoisonError::into_inner);
            turns.push(turn.id.clone());
            turns.len()
        };
        let does = (self.plays)(&Asked {
            spec: &self.spec,
            prompt: &turn.prompt,
            turn: which,
        });
        *self.cut.lock().unwrap_or_else(PoisonError::into_inner) = does.once_cut();
        self.does(turn.id, does)
    }

    fn interrupt(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        let turn = {
            let turns = self.turns.lock().unwrap_or_else(PoisonError::into_inner);
            turns.last().cloned()
        };
        let (stop, usage) = {
            let cut = self.cut.lock().unwrap_or_else(PoisonError::into_inner);
            cut.clone()
        };
        Box::pin(async move {
            match turn {
                Some(turn) => self.says(ends(turn, stop, usage)).await,
                None => Ok(()),
            }
        })
    }

    fn close(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        *self.events.lock().unwrap_or_else(PoisonError::into_inner) = None;
        Box::pin(async { Ok(()) })
    }

    fn resume_handle(&self) -> Option<String> {
        Some("the-conversation".to_owned())
    }
}
