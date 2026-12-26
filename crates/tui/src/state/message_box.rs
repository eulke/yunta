//! The box a person writes to an agent in, at the bottom of a run's conversation.
//!
//! A text is for one visit of one agent. When that visit ends the text stays as its draft and
//! never goes to the agent that comes next; a box with nothing written turns to that agent. A run
//! that just started has no agent yet, and its box opens all the same: the text written meanwhile
//! is for the first agent that takes messages.

use std::collections::BTreeMap;

use surco_tty::{KeyCode, KeyEvent};
use yunta_domain::event::RunStatus;
use yunta_domain::id::{RunId, SessionId};
use yunta_domain::outline::RouteStop;
use yunta_protocol::methods::Method;
use yunta_protocol::views::SessionView;
use yunta_render::session_model::SessionModelWords;

use super::{RunDetailTab, RunWords, TuiApp, UpdateOutcome};
use crate::intent::{Effect, TextEditBuffer};

/// The rows the box shows of a message before it scrolls: the conversation above keeps most of
/// the smallest terminal.
pub(crate) const MESSAGE_ROWS: usize = 4;

/// The cells the box spends on each side of its text: the border and two of padding.
pub(crate) const MESSAGE_SIDE: usize = 3;

#[derive(Debug, Clone, Default)]
pub(crate) struct MessageBox {
    /// Whether it is on display and the keys write in it.
    pub(crate) open: bool,
    pub(crate) text: TextEditBuffer,
    to: Option<Addressee>,
    drafts: BTreeMap<Addressee, TextEditBuffer>,
    /// Whom the run on display starts first, once a person started one here.
    first: Option<Recipient>,
}

/// Who a message is for.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Addressee {
    /// The first agent of a run, while none takes messages.
    First(RunId),
    Visit(RunId, SessionId, u32),
}

/// The words on the box: whom the message goes to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Recipient {
    pub(crate) step: String,
    pub(crate) runner: Option<String>,
    /// `Opus 5.6 · High`, once the run says it.
    pub(crate) model: Option<String>,
    /// Which visit of the step this is, from 1.
    pub(crate) visit: u32,
    /// A sentence for each model that took the place of that one.
    pub(crate) others: Vec<String>,
}

impl MessageBox {
    /// Turns the box to `to`, with the draft it left there. A text written for the first agent of
    /// a run goes to the first visit that takes it.
    fn address(&mut self, to: Addressee) {
        if self.to.as_ref() == Some(&to) {
            return;
        }
        if let Some(left) = self.to.take() {
            let text = std::mem::take(&mut self.text);
            if !text.is_empty() {
                self.drafts.insert(left, text);
            }
        }
        let waiting = match &to {
            Addressee::First(_) => None,
            Addressee::Visit(run, ..) => self.drafts.remove(&Addressee::First(run.clone())),
        };
        self.text = self.drafts.remove(&to).or(waiting).unwrap_or_default();
        self.to = Some(to);
    }
}

impl TuiApp {
    /// Opens the box of `run`, which just started, before the agent of `first` takes messages.
    pub(super) fn open_first_message(&mut self, run: &RunId, first: &RouteStop) {
        self.message_box.address(Addressee::First(run.clone()));
        self.message_box.first = Some(Recipient {
            step: first.label.clone(),
            runner: first.only_runner().map(ToString::to_string),
            model: self.first_model(first),
            visit: 1,
            others: Vec::new(),
        });
        self.message_box.open = true;
        self.run_detail_tab = RunDetailTab::Voice;
        self.follow_the_agent();
    }

    /// Turns the box to the agent at work: with the text written for the first agent of the run
    /// on display, or empty when the visit it was for ended. A text written for a visit that ended
    /// stays with it.
    pub(super) fn follow_the_agent(&mut self) {
        let Some(run) = &self.active_run else {
            return;
        };
        let waited = self.message_box.to == Some(Addressee::First(run.id.clone()));
        let left_empty = self.message_box.open
            && self.message_box.text.is_empty()
            && self.draft_agent().is_none();
        if !waited && !left_empty {
            return;
        }
        let step = self.message_box.first.as_ref().map(|first| &first.step);
        let takes = |session: &&SessionView| {
            run.status == RunStatus::Running && session.active && !session.parked
        };
        let mut live = run.sessions.iter().filter(takes);
        let at_step = live
            .clone()
            .find(|session| step.is_some_and(|step| session.node.as_str() == step));
        if let Some(session) = at_step.or_else(|| live.next()) {
            let to = Addressee::Visit(run.id.clone(), session.id.clone(), session.visit);
            self.message_box.address(to);
        }
    }

    /// Opens the box to talk to the live agent, or with `interrupt` asks it to stop its turn.
    pub(super) fn session_action(&mut self, interrupt: bool) -> UpdateOutcome {
        let live = self
            .active_run
            .as_ref()
            .zip(self.live_target())
            .map(|(run, session)| (run.id.clone(), session.id.clone(), session.visit));
        match live {
            Some((run_id, session_id, _)) if interrupt => {
                return UpdateOutcome::handled(vec![Effect::InterruptSession {
                    run_id,
                    session_id,
                }]);
            }
            Some((run_id, session_id, visit)) => {
                self.message_box
                    .address(Addressee::Visit(run_id, session_id, visit));
            }
            None if !interrupt && self.awaits_first_agent() => {}
            None => {
                self.notice = Some("Select one active agent in the run map first.".into());
                return UpdateOutcome::handled(Vec::new());
            }
        }
        self.message_box.open = true;
        self.run_detail_tab = RunDetailTab::Voice;
        UpdateOutcome::handled(Vec::new())
    }

    /// Whether the run on display started here and none of its agents has yet.
    pub(crate) fn awaits_first_agent(&self) -> bool {
        self.active_run.as_ref().is_some_and(|run| {
            matches!(run.status, RunStatus::Running | RunStatus::Waiting)
                && run.sessions.is_empty()
                && self.message_box.to == Some(Addressee::First(run.id.clone()))
        })
    }

    /// Whether an agent of the run on display is starting or at work, so its first words are to
    /// come.
    pub(crate) fn awaits_an_agent(&self) -> bool {
        self.awaits_first_agent()
            || self.active_run.as_ref().is_some_and(|run| {
                run.status == RunStatus::Running
                    && run.sessions.iter().any(|session| session.active)
            })
    }

    /// The model the one agent of `first` starts with.
    fn first_model(&self, first: &RouteStop) -> Option<String> {
        let mut nodes = self.active_run.as_ref()?.route.nodes.iter();
        let node = nodes.find(|node| node.path.as_str() == first.label)?;
        match node.seats.as_slice() {
            [seat] => Some(seat.model.clone()),
            _ => None,
        }
    }

    /// Whom the message goes to: the visit it is for while that visit takes messages, or the
    /// agent the run is about to start.
    pub(crate) fn recipient(&self) -> Option<Recipient> {
        if self.awaits_first_agent() {
            return self.message_box.first.clone();
        }
        self.draft_agent().map(|session| {
            let SessionModelWords { pick, others } = SessionModelWords::of(session);
            Recipient {
                step: session.node.to_string(),
                runner: Some(session.runner.clone()),
                model: Some(pick),
                visit: session.visit,
                others,
            }
        })
    }

    fn draft_agent(&self) -> Option<&SessionView> {
        let Some(Addressee::Visit(id, target, visit)) = &self.message_box.to else {
            return None;
        };
        let run = self.active_run.as_ref()?;
        run.sessions.iter().find(|session| {
            &run.id == id
                && run.status == RunStatus::Running
                && session.active
                && !session.parked
                && &session.id == target
                && session.visit == *visit
        })
    }

    pub(super) fn handle_message_key(&mut self, key: KeyEvent) -> UpdateOutcome {
        match key.code {
            KeyCode::Esc => self.message_box.open = false,
            KeyCode::Enter => return self.send_message(),
            _ => {
                let cells = message_cells(usize::from(self.viewport.0));
                let text = &mut self.message_box.text;
                if text.press(key, Some(cells)) {
                    text.keep_in_view(cells, MESSAGE_ROWS);
                }
            }
        }
        UpdateOutcome::handled(Vec::new())
    }

    pub(super) fn paste_message(&mut self, raw: &str) {
        let cells = message_cells(usize::from(self.viewport.0));
        self.message_box.text.insert_lines(raw);
        self.message_box.text.keep_in_view(cells, MESSAGE_ROWS);
    }

    /// Sends the message and leaves the box open for the next one. A message nobody can take now
    /// stays written.
    fn send_message(&mut self) -> UpdateOutcome {
        let text = self.message_box.text.as_str().trim().to_string();
        if text.is_empty() {
            return UpdateOutcome::handled(Vec::new());
        }
        let Some(run_id) = self.active_run.as_ref().map(|run| run.id.clone()) else {
            return UpdateOutcome::handled(Vec::new());
        };
        if !self.session_control(Method::SessionSteer) {
            self.notice = Some("Check your access and connection before sending.".into());
            return UpdateOutcome::handled(Vec::new());
        }
        let Some(session_id) = self.draft_agent().map(|session| session.id.clone()) else {
            let words = if self.awaits_first_agent() {
                "The agent is still starting. Draft kept."
            } else {
                "This visit ended. Draft kept. Press Esc to return to the map."
            };
            self.say_about_run(&run_id, RunWords::said(words));
            return UpdateOutcome::handled(Vec::new());
        };
        self.message_box.text.clear();
        UpdateOutcome::handled(vec![Effect::SteerSession {
            session_id,
            run_id,
            text,
        }])
    }
}

/// The width a message wraps at, in a terminal of `cols`.
pub(crate) fn message_cells(cols: usize) -> usize {
    cols.saturating_sub(2 * MESSAGE_SIDE).max(1)
}
