//! The changes of model of the runs on screen: which ones a person opened, and which ones happened
//! while they were there.
//!
//! [`yunta_render::relay`] reads the changes of a run from its sessions and its answers. A page
//! that is painted for the first time has some already, so the store compares the ones of a run
//! before and after each event of the daemon: only one that an event brings moves into its place
//! and is told to someone who does not see it, see [`Teller`].

use std::collections::BTreeSet;
use std::time::Instant;

use yunta_domain::id::{RunId, SessionId};
use yunta_domain::relay::conversations;
use yunta_render::relay::{conversation_of, role_of, Relay, Thread, ThreadLine};

use crate::workspace::{ConfigScope, DesktopStore};

/// Which change of model: the session where another one answers, and which of its changes.
pub(crate) type RelayKey = (SessionId, usize);

pub(crate) fn key_of(relay: &Relay) -> RelayKey {
    (relay.session.clone(), relay.nth)
}

/// `GPT 6.2 Sol then GPT 6.1 Terra, flagged request`, for someone who does not see the figure.
pub(crate) fn says(relay: &Relay) -> String {
    let label = relay.figure.label().unwrap_or_default();
    format!("{}, {label}", relay.figure.spoken())
}

/// The state of the changes of model, for every window.
#[derive(Debug, Default)]
pub(crate) struct Relays {
    open: BTreeSet<RelayKey>,
    /// In the order they happened.
    happened: Vec<Happened>,
}

#[derive(Debug)]
struct Happened {
    run: RunId,
    key: RelayKey,
    at: Instant,
    says: String,
}

impl Relays {
    /// Whether a person asked what happened there.
    pub(crate) fn is_open(&self, relay: &RelayKey) -> bool {
        self.open.contains(relay)
    }

    pub(crate) fn toggle(&mut self, relay: RelayKey) {
        if !self.open.remove(&relay) {
            self.open.insert(relay);
        }
    }

    /// When it happened. `None` for one that was there when its run came on screen.
    pub(crate) fn happened_at(&self, relay: &RelayKey) -> Option<Instant> {
        let mut happened = self.happened.iter().rev();
        happened.find(|it| it.key == *relay).map(|it| it.at)
    }

    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }
}

impl DesktopStore {
    /// The changes of model of `run`, each with the words that tell it.
    pub(crate) fn relays_of(&self, run: &RunId) -> Vec<(RelayKey, String)> {
        let Some(run) = self.runs.iter().find(|held| held.id == *run) else {
            return Vec::new();
        };
        let stream = self.voice_streams.get(&run.id).into_iter().flatten();
        let entries = stream.enumerate();
        let entries: Vec<_> = entries
            .filter_map(|(at, entry)| entry.of_conversation(at))
            .collect();
        let of_each = conversations(&run.sessions)
            .into_iter()
            .flat_map(|conversation| {
                let role = role_of(&conversation).to_owned();
                let lines = Thread::of(&conversation, &entries).lines.into_iter();
                lines.filter_map(move |line| match line {
                    ThreadLine::Relay(relay) => {
                        Some((key_of(&relay), format!("{role}: {}", says(&relay))))
                    }
                    ThreadLine::Said(_) => None,
                })
            });
        of_each.collect()
    }

    /// Notes the changes that `run` has now and did not have `before`.
    pub(crate) fn note_relays(&mut self, run: &RunId, before: &[(RelayKey, String)], now: Instant) {
        for (key, says) in self.relays_of(run) {
            if !before.iter().any(|(had, _)| *had == key) {
                self.relays.happened.push(Happened {
                    run: run.clone(),
                    key,
                    at: now,
                    says,
                });
            }
        }
    }

    /// The runner whose list of who takes over a person can change from `relay`. `None` where a
    /// list would change nothing, for someone who cannot edit it, and for a project out of their
    /// reach.
    pub(crate) fn list_behind(&self, run: &RunId, relay: &Relay) -> Option<String> {
        if !relay.offers_choice || !self.can_edit_config(ConfigScope::Project) {
            return None;
        }
        let run = self.runs.iter().find(|held| held.id == *run)?;
        let target = run.target.as_ref();
        let place = target.and_then(|it| Some((it.workspace.as_ref()?, &it.project_id)));
        let is_reachable = place.is_none_or(|(workspace, project)| {
            let mut all = self.workspace_picker.items.iter();
            all.any(|it| it.id == *workspace && it.projects.contains(project))
        });
        // The role of a reviewer is not the name of its runner.
        let conversation = conversation_of(&run.sessions, &relay.session)?;
        is_reachable.then(|| conversation.first().runner.clone())
    }
}

impl DesktopStore {
    /// The run whose changes the main window tells: the one of its page or of its agent dock. One
    /// with a window of its own is told there, and once.
    pub(crate) fn told_in_the_main_window(&self, has_dock: bool) -> Option<&RunId> {
        let run = &self.active_run()?.id;
        let mut torn = self.torn_off_tabs.values();
        let is_out = torn.any(|it| it.tab.page_of() == Some(run));
        let shows = has_dock || self.main_window_shows_run(run);
        (shows && !is_out).then_some(run)
    }
}

/// What one window tells of the changes of model in the run it shows. It says the ones that happen
/// while the run is there, and forgets them when the run goes away.
#[derive(Debug, Default)]
pub(crate) struct Teller {
    run: Option<RunId>,
    /// How many changes had happened when the run came on screen.
    heard: usize,
}

impl Teller {
    /// The last change of `shows` to tell, with its place among all of them.
    pub(crate) fn tells<'a>(
        &mut self,
        shows: Option<&RunId>,
        store: &'a DesktopStore,
    ) -> Option<(usize, &'a str)> {
        let happened = &store.relays.happened;
        if self.run.as_ref() != shows {
            self.run = shows.cloned();
            self.heard = happened.len();
        }
        let new = happened.iter().enumerate().skip(self.heard);
        let mut of_run = new.filter(|(_, it)| Some(&it.run) == shows);
        of_run.next_back().map(|(at, it)| (at, it.says.as_str()))
    }
}
