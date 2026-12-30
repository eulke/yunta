//! What happens in the runs, told in Slack.
//!
//! A run that somebody asked for in a channel gets a message of its own there. The thread that this
//! message begins is where people talk to that run and to no other. A run that nobody asked for in
//! Slack is told in the default channel, and its thread begins at the first message about it.
//!
//! The bridge ties each run to its thread on the server, and keeps no table of threads. The rejected
//! way was one, in a file: commands and events wrote in it at once, and when it was behind a reply
//! went to another run.
//!
//! So whoever writes a message that begins a thread is one: the loop that hears what happens, one
//! event after the other. A command that starts a run says nothing in the channel by itself, and its
//! run is introduced also when Slack hung up on the command, or was away.

use backon::{ExponentialBuilder, Retryable};
use slack_blocks::Block;
use yunta_bridge::domain::event::{DecisionKind, RunStatus};
use yunta_bridge::domain::id::{DecisionId, RunId};
use yunta_bridge::domain::mark::Answerer;
use yunta_bridge::event_name;
use yunta_bridge::links;
use yunta_bridge::protocol::error::ProtocolError;
use yunta_bridge::protocol::methods::{PublicEventRecord, RunIdParams};
use yunta_bridge::protocol::views::{DecisionView, RunView};
use yunta_bridge::refusal::is_for_later;
use yunta_bridge::render::views::{checks_failed, failure_with_visits};
use yunta_bridge::written_command::run_name;

use super::blocks::{
    build_decision_card, build_receipt_blocks, build_run_message, escape_slack_text,
    markdown_section_block, truncate_mrkdwn_block,
};
use super::place::Place;
use super::{decision_params, SlackServerState};

/// The events of a run that are told.
#[derive(Clone, Copy)]
enum News {
    Started,
    Asks,
    Answered,
    Finished,
    /// Stopped, or closed.
    Halted,
}

impl News {
    /// `None` for the kind of an event that nobody in Slack waits for.
    fn of(kind: &str) -> Option<Self> {
        Some(match kind {
            "run_started" => Self::Started,
            "decision_opened" => Self::Asks,
            "decision_resolved" => Self::Answered,
            "run_finished" => Self::Finished,
            "run_stopped" | "run_closed" => Self::Halted,
            _ => return None,
        })
    }
}

/// What the channel shows, and what a notification of it says.
struct Message {
    plain: String,
    blocks: Vec<Block<'static>>,
}

impl Message {
    fn of(text: String) -> Self {
        Self {
            blocks: vec![markdown_section_block(text.clone())],
            plain: text,
        }
    }

    fn opens_with(mut self, line: &str) -> Self {
        self.plain = format!("{line}\n{}", self.plain);
        self.blocks.insert(0, markdown_section_block(line));
        self
    }
}

impl From<(String, Vec<Block<'static>>)> for Message {
    fn from((plain, blocks): (String, Vec<Block<'static>>)) -> Self {
        Self { plain, blocks }
    }
}

impl SlackServerState {
    /// Tells what `event` brings to the people who read its run in Slack. Nothing of a run of a team,
    /// also when the team lets this bridge read it: more people read a channel than work in the team.
    pub(super) async fn tell(&self, event: PublicEventRecord) -> Result<(), ProtocolError> {
        let (Some(api), Some(news)) = (&self.api, News::of(&event.kind)) else {
            return Ok(());
        };
        if self.bridge.has_workspaces().await? {
            return Ok(());
        }
        let of_run = RunIdParams {
            run_id: event.run_id.clone(),
        };
        let run: RunView = self.bridge.call("run.get", &of_run).await?;
        let Some(place) = self.place_for(news, &run) else {
            return Ok(());
        };
        let Some(Message { plain, blocks }) = self.message(news, &event, &run).await? else {
            return Ok(());
        };
        let begins_a_thread = place.thread().is_none() && !run.status.is_final();
        let posting = async {
            let _begins = if begins_a_thread {
                Some(self.thread_begins.lock().await)
            } else {
                None
            };
            let posted = api.post_message(place.channel(), place.thread(), &plain, &blocks);
            let time = posted.await?;
            if begins_a_thread {
                self.tie(&run.id, &place.thread_from(&time)).await;
            }
            Ok(())
        };
        self.deliveries.once(&event_name(&event), posting).await
    }

    /// Where `news` of `run` goes: to its thread, or to the channel where its thread begins.
    ///
    /// Only whoever asked for a run waits to hear that it started. One that is over by then takes no
    /// thread any more, so its end is all that is told of it.
    fn place_for(&self, news: News, run: &RunView) -> Option<Place> {
        let own = Place::of_run(&self.bridge, run);
        let place = match news {
            News::Started => own.filter(|own| own.thread().is_none() && !run.status.is_final()),
            _ => own.or_else(|| self.config.default_channel.clone()),
        }?;
        // Slack posts by channel ID alone. Check the team before dropping that part.
        self.config
            .workspace
            .as_ref()
            .is_none_or(|workspace| workspace.team_id == place.team())
            .then_some(place)
    }

    /// Ties `run` to the `thread` that its message began, so that a reply there finds it. The message
    /// is in Slack by now, and the same event again would write it twice. So a failure here is only
    /// logged, and the next message of the run begins another thread.
    async fn tie(&self, run: &RunId, thread: &Place) {
        let link = || self.bridge.link(run, thread);
        let waits = ExponentialBuilder::default().with_jitter();
        if let Err(error) = link.retry(waits).when(is_for_later).await {
            tracing::warn!(%run, %thread, %error, "a thread of Slack does not lead to its run");
        }
    }

    /// The message that tells `event`. `None` when what it says is no longer so.
    async fn message(
        &self,
        news: News,
        event: &PublicEventRecord,
        run: &RunView,
    ) -> Result<Option<Message>, ProtocolError> {
        let decision = event.payload.get("decision").and_then(|id| id.as_str());
        let decision = decision.and_then(|id| DecisionId::parse(id).ok());
        Ok(match (news, decision) {
            (News::Started, _) => Some(Message::of(introduction(run))),
            (News::Asks, Some(decision)) => self.question(run, &decision).await?,
            (News::Answered, Some(decision)) => self.answer(run, &decision),
            (News::Asks | News::Answered, None) => None,
            (News::Finished, _) => Some(match self.bridge.receipt(&run.id).await? {
                Some(receipt) => {
                    let told = build_receipt_blocks(&receipt).into();
                    self.with_page(told, run, true)
                }
                None => self.how_it_goes(run),
            }),
            (News::Halted, _) => {
                let mut told = self.how_it_goes(run);
                if run.status == RunStatus::Stopped {
                    told = told.opens_with("Run stopped. Inspect the cause before resuming. To test a new commit, prepare a correction.");
                }
                Some(told)
            }
        })
    }

    /// How `run` goes, with the buttons that open it.
    fn how_it_goes(&self, run: &RunView) -> Message {
        build_run_message(run, None, self.config.public_url.as_deref()).into()
    }

    /// The card of `decision`, which has a button for each answer.
    async fn question(
        &self,
        run: &RunView,
        decision: &DecisionId,
    ) -> Result<Option<Message>, ProtocolError> {
        let wanted = decision_params(&run.id, decision);
        let decision: DecisionView = self.bridge.call("decision.get", &wanted).await?;
        if !decision.asks_person() {
            return Ok(None);
        }
        let anchor = links::Anchor::of(&decision);
        let link = |at: &String| links::decision(at, &run.id, &decision.id, &anchor).ok();
        let link = self.config.public_url.as_ref().and_then(link);
        let card = build_decision_card(&decision, link.as_deref());
        let revision = format!("Run {} · revision r{}", run.id.short_id(), run.revision);
        let mut told = Message::from((card.plain_fallback, card.blocks)).opens_with(&revision);
        if decision.kind == DecisionKind::Failure {
            let checks = checks_failed(&decision.node, decision.about_the_checks);
            told = told.opens_with(&checks.unwrap_or_else(|| {
                let step = failure_with_visits(run, Some(&decision.node));
                let unknown = || "Diagnostic unavailable. Inspect this step in Yunta.".into();
                format!("Step failed · {}", step.unwrap_or_else(unknown))
            }));
        }
        if let Some(link) = link {
            // The card has a button for it, which a notification has not.
            told.plain = format!("Review in Yunta {link}\n{}", told.plain);
        }
        Ok(Some(told))
    }

    /// What was answered to `decision`, and how the run is since.
    fn answer(&self, run: &RunView, decision: &DecisionId) -> Option<Message> {
        let mut answered = run.decisions.iter().filter(|it| !it.open);
        let answered = answered.find(|it| it.id == *decision)?;
        let told = format!(
            "Decision recorded · {} · {}. Run {} is {}. Check the receipt for verification.",
            answered.node,
            answered.resolved_option.as_ref()?,
            run.id,
            Answerer::Unknown.word_of(&run.status)
        );
        Some(self.with_page(Message::of(told), run, run.receipt.is_some()))
    }

    /// `told`, with a link to `run`, or to its receipt when it `has_receipt`.
    fn with_page(&self, mut told: Message, run: &RunView, has_receipt: bool) -> Message {
        let page = if has_receipt {
            links::receipt
        } else {
            links::run
        };
        let words = if has_receipt {
            "Verify receipt"
        } else {
            "Open run"
        };
        let public_url = self.config.public_url.as_deref();
        if let Some(link) = public_url.and_then(|at| page(at, &run.id).ok()) {
            told.plain = format!("{words} {link}\n{}", told.plain);
            let link = markdown_section_block(format!("<{link}|{words}>"));
            told.blocks.push(link);
        }
        told
    }
}

/// The message that begins the thread of `run`.
fn introduction(run: &RunView) -> String {
    let mut text = format!("Started Yunta run {}", run_name(run));
    if let Some(request) = &run.request {
        text = format!("{text}: {}", escape_slack_text(request));
    }
    truncate_mrkdwn_block(&mut text);
    text
}
