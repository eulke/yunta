//! What happens in the runs, told on GitHub.
//!
//! A run can start on an issue and open a pull request in another repository. An independent
//! bridge can report on either. A GitHub App listener also checks that the run carries a
//! reference from its own connection in the repository it serves.

use yunta_bridge::domain::event::RunStatus;
use yunta_bridge::domain::id::DecisionId;
use yunta_bridge::event_name;
use yunta_bridge::links::{self, Anchor};
use yunta_bridge::protocol::error::ProtocolError;
use yunta_bridge::protocol::methods::{DecisionGetParams, PublicEventRecord, RunIdParams};
use yunta_bridge::protocol::views::{DecisionView, RunView};
use yunta_bridge::written_command::run_name;

use crate::comment::{self, comment};
use crate::ticket::{Repository, Ticket};
use crate::GitHub;

/// The events of a run that are told.
#[derive(Clone, Copy)]
enum News {
    PullRequestOpened,
    Merged,
    Evicted,
    Asks,
    Stopped,
    Resumed,
    Finished,
}

impl News {
    /// `None` for the kind of an event that nobody on GitHub waits for.
    fn of(kind: &str) -> Option<Self> {
        Some(match kind {
            "pull_request_opened" => Self::PullRequestOpened,
            "merge_queue_merged" => Self::Merged,
            "merge_queue_evicted" => Self::Evicted,
            "decision_opened" => Self::Asks,
            "run_stopped" => Self::Stopped,
            "run_resumed" => Self::Resumed,
            "run_finished" => Self::Finished,
            _ => return None,
        })
    }
}

/// The pull request `run` opened, when it is one of GitHub.
pub(crate) fn opened_by(run: &RunView) -> Option<Ticket> {
    Ticket::from_url(&run.pull_request.as_ref()?.url)
}

/// Where this bridge can say something of a run.
struct Places {
    /// What asked for it.
    ticket: Option<Ticket>,
    opened: Option<Ticket>,
}

impl Places {
    /// Those of `ticket` and `opened` that are in `own`, the repository of the bridge. One that was
    /// given none is of the repository of the ticket, which came through it.
    fn of(own: Option<&Repository>, ticket: Option<Ticket>, opened: Option<Ticket>) -> Self {
        let known = ticket.as_ref().or(opened.as_ref()).map(Ticket::repository);
        let own = own.or(known).cloned();
        let is_here = |place: &Ticket| own.as_ref() == Some(place.repository());
        Self {
            ticket: ticket.filter(is_here),
            opened: opened.filter(is_here),
        }
    }

    /// The pull request, where the work is reviewed, or the ticket until there is one here.
    fn first(&self) -> Option<&Ticket> {
        self.opened.as_ref().or(self.ticket.as_ref())
    }
}

impl GitHub {
    /// Tells what `event` brings to the people who read its run on GitHub. Nothing of a run of a team,
    /// also when the team lets this bridge read it: more people read GitHub than work in the team.
    pub(crate) async fn tell(&self, event: PublicEventRecord) -> Result<(), ProtocolError> {
        let Some(news) = News::of(&event.kind) else {
            return Ok(());
        };
        if self.bridge.has_workspaces().await? {
            return Ok(());
        }
        let Some((place, text)) = self.update(news, &event).await? else {
            return Ok(());
        };
        self.comment_once(&event_name(&event), place.number(), text)
            .await
    }

    /// The comment that tells `event`, and where it goes. `None` when there is nothing to tell here.
    async fn update(
        &self,
        news: News,
        event: &PublicEventRecord,
    ) -> Result<Option<(Ticket, String)>, ProtocolError> {
        let of_run = RunIdParams {
            run_id: event.run_id.clone(),
        };
        let run: RunView = self.bridge.call("run.get", &of_run).await?;
        if !self.handles(&run) {
            return Ok(None);
        }
        let ticket = self.bridge.things_of(&run).find_map(Ticket::parse);
        let places = Places::of(self.config.repository.as_ref(), ticket, opened_by(&run));
        let Some(place) = places.first().cloned() else {
            return Ok(None);
        };
        let said = |field: &str| event.payload.get(field).and_then(|said| said.as_str());
        let of_queue = |what: &str| {
            let opened = opened_by(&run).map_or_else(
                || "the pull request".to_owned(),
                |opened| format!("PR {}", place.name_of(&opened)),
            );
            format!("Merge queue {what} {opened}")
        };
        let text = match news {
            News::PullRequestOpened => {
                // The pull request says it by itself, so only the ticket behind it is told.
                let opened = said("url").and_then(|url| Some((url, Ticket::from_url(url)?)));
                let (Some((url, opened)), Some(ticket)) = (opened, places.ticket) else {
                    return Ok(None);
                };
                if opened == ticket {
                    return Ok(None);
                }
                let (opened, run) = (ticket.name_of(&opened), run_name(&run));
                let text = format!("Yunta opened pull request {opened} for run {run}: {url}");
                return Ok(Some((ticket, comment(&text, None))));
            }
            News::Merged => {
                let (merged, commit) = (of_queue("merged"), said("merge_sha").unwrap_or("merged"));
                let text = format!("{merged} (`{commit}`) of run {}.", run_name(&run));
                Some(comment(&text, None))
            }
            News::Evicted => {
                let (evicted, why) = (of_queue("evicted"), said("reason").unwrap_or("evicted"));
                let text = format!("{evicted} of run {}: {why}", run_name(&run));
                Some(comment(&text, None))
            }
            News::Asks => {
                let decision = said("decision").and_then(|id| DecisionId::parse(id).ok());
                match decision {
                    Some(decision) => self.question(&run, decision).await?,
                    None => None,
                }
            }
            News::Stopped => self.on_run(&run, comment::stopped(&run)),
            News::Resumed => self.on_run(&run, comment::resumed(&run)),
            News::Finished => {
                let receipt = self.bridge.receipt(&run.id).await?;
                let link = self.link(|at| links::receipt(at, &run.id));
                let text = comment::finished(&run, receipt.as_ref());
                text.map(|text| with_link(&text, "Open receipt in Yunta", link))
            }
        };
        Ok(text.map(|text| (place, text)))
    }

    /// What `decision` of `run` asks, while it can be answered.
    async fn question(
        &self,
        run: &RunView,
        decision: DecisionId,
    ) -> Result<Option<String>, ProtocolError> {
        if run.status.is_final() || run.status == RunStatus::Stopped {
            return Ok(None);
        }
        let of_run = DecisionGetParams {
            run_id: run.id.clone(),
            decision_id: decision,
            text: None,
            notes: Vec::new(),
        };
        let decision: DecisionView = self.bridge.call("decision.get", &of_run).await?;
        if !decision.asks_person() {
            return Ok(None);
        }
        let anchor = Anchor::of(&decision);
        let link = self.link(|at| links::decision(at, &run.id, &decision.id, &anchor));
        let text = comment::asked(&decision, run);
        Ok(Some(with_link(&text, "Review and decide in Yunta", link)))
    }

    /// `text`, with a link to the page of `run`.
    fn on_run(&self, run: &RunView, text: Option<String>) -> Option<String> {
        let link = self.link(|at| links::run(at, &run.id));
        text.map(|text| with_link(&text, "Inspect run in Yunta", link))
    }

    /// The address `to` builds, when somebody said where people open Yunta.
    fn link(&self, to: impl FnOnce(&str) -> Result<String, ProtocolError>) -> Option<String> {
        to(self.config.public_url.as_deref()?).ok()
    }
}

fn with_link(text: &str, words: &str, address: Option<String>) -> String {
    comment(text, address.as_deref().map(|address| (words, address)))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Reached by: `crates/bridge-github/src/ticket.rs`
    #[test]
    fn a_run_is_told_only_in_the_repository_of_the_bridge() {
        let ticket = |written| Ticket::parse(written).unwrap();
        let (asked, opened) = (ticket("acme/app#7"), ticket("acme/mobile#8"));
        let first = |own: Option<&str>, asked: Option<&Ticket>, opened: Option<&Ticket>| {
            let own = own.map(|own| Repository::parse(own).unwrap());
            let places = Places::of(own.as_ref(), asked.cloned(), opened.cloned());
            places.first().cloned()
        };
        for (own, first_here) in [
            (Some("Acme/App"), Some(&asked)),
            (Some("acme/mobile"), Some(&opened)),
            (Some("acme/other"), None),
            (None, Some(&asked)),
        ] {
            let told = first(own, Some(&asked), Some(&opened));
            assert_eq!(told.as_ref(), first_here, "{own:?}");
        }
        assert_eq!(first(None, None, Some(&opened)).as_ref(), Some(&opened));
        let same = ticket("acme/app#9");
        assert_eq!(first(None, Some(&asked), Some(&same)).as_ref(), Some(&same));
        assert_eq!(first(None, None, None), None);
    }
}
