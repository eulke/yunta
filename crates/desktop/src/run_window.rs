//! The windows of the runs this app shows, one per run and daemon, and what the rules they share
//! with the web and the terminal cannot know: which runs are on show, how the app reaches their
//! daemon, who reads them, and what lies open beside the thread.
//!
//! [`RunWindow`] holds every rule of the window. [`RunWindows`] keeps one for each [`RunPlace`],
//! so what a person wrote about one run never shows on another, waits for them while they are
//! elsewhere, and is there again when they come back to its daemon.
//!
//! A window learns from [`DesktopStore::attend_run_windows`] alone that a person came to it or left
//! it, that the run moved and that the link dropped. It compares what the store holds with what
//! the window was last told, so no writer of the runs, the role or the open tabs has to know it.
//! The alternative, a call at each of those places, misses the next one somebody adds.
//!
//! What a person opened stays open: [`RunScreen`] keeps it by the ids of the thread, which do not
//! change while the run moves. What they have in front of them stays as it is while more comes, see
//! [`RunScreen::keeps`]. A later visit to a step takes the other rows of the earlier ones inside its
//! own, in a list that rests closed, so whatever looks for a row looks there too: see
//! [`RunScreen::row`].
//!
//! The calls themselves are `connection::run_window`'s, and the paint is `views::run_window`'s.

mod evidence;
pub(crate) mod plan;

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{BuildHasher, RandomState};

use yunta_domain::event::RunStatus;
use yunta_domain::id::{DecisionId, RunId, SessionId, Timestamp};
use yunta_domain::workspaces::Access;
use yunta_protocol::methods::Role;
use yunta_protocol::thread::{RunThread, ThreadEntry, ThreadEntryBody};
use yunta_protocol::views::{RunView, VoiceMessage};
use yunta_render::run_window::{
    held_open, opens_by_itself, rows_kept, Action, Audience, ChatAct, Focus, KeptNote, Link,
    MenuAct, NoteStanding, Press, Reaction, RunWindow, WritingBox,
};

use crate::workspace::{
    ConnectionState, DaemonProblem, DesktopStore, EditorTab, OperationalState, TabKind,
    WindowOrigin,
};

pub use evidence::{Evidence, Paper, PlanPage, Pointed, RecordSection};
pub(crate) use evidence::{EvidenceRead, Shelf};
pub use plan::CardPart;

/// What a row calls the list of the ones it holds, among its own parts.
pub(crate) const VISITS: &str = "visits";

/// The run a window is about. Two daemons can hold a run of the same id.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RunPlace {
    pub daemon: String,
    pub run: RunId,
}

/// Where a window takes the person besides the text it writes in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Goal {
    /// What an act of the person asks for.
    Asked(Focus),
    /// What an answer of the daemon asks for. It takes the focus from nobody who went on with
    /// something else.
    Answered(Focus),
    /// What lies beside the thread, at the line pointed at.
    Evidence,
    /// A part of a plan's card, which the thread brings.
    Card(CardPart),
}

/// Where the person is in the thread, as it was painted last.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Reading {
    /// They went up from its end.
    pub(crate) over_the_end: bool,
    /// The row that has the keyboard, which can be inside another one.
    pub(crate) on: Option<String>,
}

/// One run's window, with what a person opened in it.
pub struct RunScreen {
    pub window: RunWindow,
    /// On show, as the window was last told.
    open: bool,
    link: Link,
    /// Grows with every change of what the window paints.
    revision: u64,
    /// Grows with every change of what one session says, which happens many times a second.
    voices: BTreeMap<SessionId, u64>,
    /// The rows a person opened or closed, by id. A row in neither follows its own rule.
    rows: BTreeMap<String, bool>,
    /// The rows that are over and stay open, because the person reads them.
    held_open: BTreeSet<String>,
    listens: BTreeSet<SessionId>,
    evidence: Option<Evidence>,
    pointed: Option<Pointed>,
    pub(crate) shelf: Shelf,
    /// The place of a decision to open once the thread says which plan it is of.
    opens_place: Option<(DecisionId, String)>,
    /// The part of a plan's card that place is, until the person is sent there.
    goes_to_part: Option<CardPart>,
    goal: Option<(u64, Goal)>,
    /// The last time the thread was sent to its end, by the same count as the goals.
    to_the_end: Option<u64>,
    reading: Reading,
    /// How many times the link dropped.
    drops: u64,
    /// What a list asked of the run before its window had read it.
    asks: Option<Action>,
}

/// What a window asks for after [`DesktopStore::attend_run_windows`].
pub(crate) struct Attended {
    pub(crate) place: RunPlace,
    pub(crate) reactions: Vec<Reaction>,
    pub(crate) read: Option<EvidenceRead>,
    /// The daemon answers again.
    pub(crate) catches_up: bool,
}

#[derive(Default)]
pub(crate) struct RunWindows {
    screens: BTreeMap<RunPlace, RunScreen>,
    /// Whether the person keeps the side chat open while they go from run to run.
    side_chat: bool,
    /// Grows every time a window sends the person somewhere, over all the windows and through a
    /// daemon switch, so a view that applies each once never takes one for another.
    goals: u64,
}

impl RunScreen {
    fn new(run: RunId, role: Role) -> Self {
        // The seed differs at each call, so no two windows name what they send alike.
        let sends_as = format!("window-{run}-{:016x}", RandomState::new().hash_one(&run));
        Self {
            window: RunWindow::new(run, role, sends_as),
            open: false,
            link: Link::Online,
            revision: 0,
            voices: BTreeMap::new(),
            rows: BTreeMap::new(),
            held_open: BTreeSet::new(),
            listens: BTreeSet::new(),
            evidence: None,
            pointed: None,
            shelf: Shelf::default(),
            opens_place: None,
            goes_to_part: None,
            goal: None,
            to_the_end: None,
            reading: Reading::default(),
            drops: 0,
            asks: None,
        }
    }

    pub(crate) const fn listens_to(&self) -> &BTreeSet<SessionId> {
        &self.listens
    }

    /// A number that moves when what the window paints does, apart from what its agents say.
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// The same for one session.
    #[must_use]
    pub fn voice_revision(&self, session: &SessionId) -> u64 {
        self.voices.get(session).copied().unwrap_or_default()
    }

    /// The same for all of them together.
    #[must_use]
    pub fn voices_revision(&self) -> u64 {
        self.voices
            .values()
            .fold(0, |all, one| all.wrapping_add(*one))
    }

    #[must_use]
    pub const fn link(&self) -> &Link {
        &self.link
    }

    #[must_use]
    pub const fn evidence(&self) -> Option<&Evidence> {
        self.evidence.as_ref()
    }

    /// The lines the person chose in the evidence.
    #[must_use]
    pub const fn pointed(&self) -> Option<&Pointed> {
        self.pointed.as_ref()
    }

    #[must_use]
    pub const fn goal(&self) -> Option<&(u64, Goal)> {
        self.goal.as_ref()
    }

    #[must_use]
    pub const fn to_the_end(&self) -> Option<u64> {
        self.to_the_end
    }

    /// Whether a row of the thread is open. `rests` is how it is when nobody touched it.
    #[must_use]
    pub fn is_row_open(&self, row: &str, rests: bool) -> bool {
        self.rows.get(row).copied().unwrap_or(rests)
    }

    #[must_use]
    pub fn is_entry_open(&self, entry: &ThreadEntry) -> bool {
        let by_itself = opens_by_itself(entry) || self.held_open.contains(&entry.id);
        self.is_row_open(&entry.id, by_itself)
    }

    /// The same for a row that another one holds. None opens by itself: its line says what came
    /// of it.
    #[must_use]
    pub fn is_held_row_open(&self, held: &ThreadEntry) -> bool {
        self.is_row_open(&held.id, false)
    }

    /// Whether the rows that `holder` holds are listed.
    #[must_use]
    pub fn lists_held_rows(&self, holder: &ThreadEntry) -> bool {
        self.is_row_open(&visits_of(&holder.id), false)
    }

    pub(crate) fn entries(&self) -> &[ThreadEntry] {
        (self.window.thread()).map_or(&[], |thread| thread.entries.as_slice())
    }

    /// The row `id` of the thread, and the one that holds it when another does.
    fn row(&self, id: &str) -> Option<(&ThreadEntry, Option<&ThreadEntry>)> {
        self.entries().iter().find_map(|entry| {
            if entry.id == id {
                return Some((entry, None));
            }
            let held = entry.inside().iter().find(|held| held.id == id)?;
            Some((held, Some(entry)))
        })
    }

    /// The rows that show what they have inside, also the ones in the lists that are open.
    fn open_rows(&self) -> impl Iterator<Item = &ThreadEntry> {
        let open = self
            .entries()
            .iter()
            .filter(|entry| self.is_entry_open(entry));
        open.flat_map(|entry| {
            let listed = self.lists_held_rows(entry).then(|| entry.inside());
            let held = listed.into_iter().flatten();
            let held = held.filter(|held| self.is_held_row_open(held));
            std::iter::once(entry).chain(held)
        })
    }

    /// Puts the row `id` in sight: open when it is a step, and with whatever holds it open.
    fn bring(&mut self, id: &str) {
        let Some((row, holder)) = self.row(id) else {
            return;
        };
        let is_a_step = matches!(row.body, ThreadEntryBody::Step { .. });
        let holder = holder.map(|holder| holder.id.clone());
        let row = is_a_step.then(|| id.to_string());
        let opens = holder
            .into_iter()
            .flat_map(|holder| [visits_of(&holder), holder])
            .chain(row);
        let opens: Vec<String> = opens.collect();
        self.rows.extend(opens.into_iter().map(|row| (row, true)));
        self.changed();
    }

    /// The entry that says how `decision` went.
    pub(crate) fn entry_of_decision(&self, decision: &DecisionId) -> Option<&ThreadEntry> {
        self.entries().iter().find(|entry| {
            matches!(&entry.body, ThreadEntryBody::Decision { decision: at, .. } if at == decision)
        })
    }

    pub(crate) const fn link_drops(&self) -> u64 {
        self.drops
    }

    fn goes(&mut self, link: Link, now: Timestamp) -> Vec<Reaction> {
        if link != Link::Online && self.link == Link::Online {
            self.drops += 1;
        }
        self.link = link.clone();
        if link == Link::Online {
            self.shelf.retry();
        }
        self.answer(now, |window| window.linked(link))
    }

    fn leave(&mut self, now: Timestamp) {
        self.open = false;
        self.asks = None;
        // best-effort: leaving asks the daemon for nothing.
        let _ = self.window.act(Action::Leave, now);
        // best-effort: a session nobody listens to asks for nothing either.
        let _ = self.listen(now);
        self.changed();
    }

    pub(crate) fn changed(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    fn sessions_on_show(&self) -> BTreeSet<SessionId> {
        let of_rows = self.open_rows().filter_map(|entry| match &entry.body {
            ThreadEntryBody::Step { sessions, .. } => Some(sessions),
            _ => None,
        });
        let mut on_show: BTreeSet<SessionId> = of_rows.flatten().cloned().collect();
        if let Some(evidence @ Evidence::Step { step, .. }) = &self.evidence {
            let plan = evidence.plan_in(self.entries());
            let work = plan.map(|plan| plan::work_on(self.entries(), plan.entry, step));
            on_show.extend(work.unwrap_or_default().sessions);
        }
        on_show
    }

    fn listen(&mut self, now: Timestamp) -> Vec<Reaction> {
        let on_show = if self.open {
            self.sessions_on_show()
        } else {
            BTreeSet::new()
        };
        if on_show == self.listens {
            return Vec::new();
        }
        let before = std::mem::replace(&mut self.listens, on_show);
        let gone = before.difference(&self.listens);
        let mut acts: Vec<Action> = gone.cloned().map(Action::StopListening).collect();
        let came = self.listens.difference(&before);
        acts.extend(came.cloned().map(Action::ListenTo));
        self.changed();
        acts.into_iter()
            .map(|act| self.window.act(act, now))
            .collect()
    }

    /// Whether `entry` stays as it is, whatever arrives: any of them for somebody who reads over the
    /// end of the thread, and at its end the one with the keyboard and the ones they opened
    /// something in.
    fn keeps(&self, entry: &ThreadEntry) -> bool {
        let is_in_use = |row: &ThreadEntry| {
            let mut opened = self.rows.iter().filter(|(_, is_open)| **is_open);
            self.reading.on.as_ref() == Some(&row.id) || opened.any(|(id, _)| is_in(id, &row.id))
        };
        self.reading.over_the_end || entry.with_inside().any(is_in_use)
    }

    pub(crate) fn thread_read(&mut self, thread: RunThread, now: Timestamp) -> Vec<Reaction> {
        let before = self.window.thread();
        let keeps = |entry: &ThreadEntry| self.keeps(entry);
        let thread = rows_kept(before, thread, keeps);
        self.held_open = held_open(before, &self.held_open, &thread, keeps);
        self.answer(now, |window| window.thread_read(thread))
    }

    pub(crate) fn answer(
        &mut self,
        now: Timestamp,
        tell: impl FnOnce(&mut RunWindow) -> Reaction,
    ) -> Vec<Reaction> {
        let reaction = tell(&mut self.window);
        self.changed();
        let mut reactions = vec![reaction];
        reactions.extend(self.open_the_place_asked_for(now));
        reactions.extend(self.do_what_was_asked(now));
        reactions.extend(self.listen(now));
        reactions
    }

    /// Does what a list asked, once the window knows the run and which models can run. The window
    /// does nothing with what the run no longer takes.
    fn do_what_was_asked(&mut self, now: Timestamp) -> Option<Reaction> {
        let reads = matches!(self.window.writing_box(now), WritingBox::Reading);
        if reads || self.window.waits_for_models() || self.link != Link::Online {
            return None;
        }
        let act = self.asks.take()?;
        Some(self.window.act(act, now))
    }

    fn open_the_place_asked_for(&mut self, now: Timestamp) -> Option<Reaction> {
        let (decision, place) = self.opens_place.as_ref()?;
        self.window.thread()?;
        let of = self.window.plan_of(decision);
        let evidence = Evidence::of_place(decision, of, place);
        self.goes_to_part = plan::card_part_of(self.entries(), of, place);
        self.opens_place = None;
        let evidence = evidence?;
        self.show(evidence, None, now)
    }

    fn show(
        &mut self,
        evidence: Evidence,
        at: Option<Pointed>,
        now: Timestamp,
    ) -> Option<Reaction> {
        let part = evidence.part();
        let document = evidence.document().cloned();
        self.evidence = Some(evidence);
        self.pointed = at;
        self.changed();
        let part = part?;
        Some(self.window.act(Action::Opened { part, document }, now))
    }
}

/// The name of the list of the rows that the row `id` holds.
fn visits_of(id: &str) -> String {
    format!("{id}/{VISITS}")
}

/// Whether `id` names the row `row`, or something in it.
fn is_in(id: &str, row: &str) -> bool {
    id.strip_prefix(row)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// What a list offers to do to a run. The run's window asks before it does it.
#[derive(Debug, Clone, PartialEq)]
pub struct RunAsk {
    /// Names its entry in the ids of a view.
    pub name: &'static str,
    pub label: &'static str,
    pub act: Action,
}

impl DesktopStore {
    /// What this person can do to `run` from a list, by the rules its window offers it with.
    #[must_use]
    pub fn asks_of(&self, run: &RunView) -> Vec<RunAsk> {
        let stopped = run.status == RunStatus::Stopped;
        let ended = run.status.is_final();
        let controls = self.can_control_run(&run.id);
        let ask = |offered: bool, name, label, act| offered.then_some(RunAsk { name, label, act });
        [
            ask(
                controls && !ended && !stopped,
                "stop",
                "Stop run…",
                Action::Pick(MenuAct::Stop),
            ),
            ask(
                controls && stopped,
                "resume",
                "Resume run…",
                Action::Press(Press::Resume),
            ),
            ask(
                controls && !ended,
                "close",
                "Close run…",
                Action::Pick(MenuAct::Close),
            ),
            ask(
                self.can_delete_run(&run.id) && (ended || stopped),
                "delete",
                "Delete run…",
                Action::Pick(MenuAct::Delete),
            ),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    #[must_use]
    pub fn run_place(&self, run: &RunId) -> RunPlace {
        RunPlace {
            daemon: self.active_daemon.id.clone(),
            run: run.clone(),
        }
    }

    /// The window of `run`, once a person came to it.
    #[must_use]
    pub fn run_screen(&self, run: &RunId) -> Option<&RunScreen> {
        self.run_windows.screens.get(&self.run_place(run))
    }

    pub(crate) fn run_screen_at(&mut self, place: &RunPlace) -> Option<&mut RunScreen> {
        self.run_windows.screens.get_mut(place)
    }

    /// The runs a window shows: in the main one, beside its tab, or torn off.
    #[must_use]
    pub fn runs_on_show(&self) -> BTreeSet<RunId> {
        let mut shown = self.runs_torn_off();
        shown.extend(self.runs_shown_in(WindowOrigin::Main));
        shown
    }

    pub(crate) fn runs_torn_off(&self) -> BTreeSet<RunId> {
        let torn = self.torn_off_tabs.values().map(|torn| &torn.tab);
        torn.filter_map(run_of).cloned().collect()
    }

    fn run_link(&self) -> Link {
        if let Some(reason) = &self.maintenance_reason {
            return Link::Maintenance {
                reason: reason.clone(),
            };
        }
        if let OperationalState::Error(problem) = &self.operational_state {
            return match problem {
                DaemonProblem::Maintenance(info) => Link::Maintenance {
                    reason: info.problem.clone(),
                },
                _ => Link::Offline,
            };
        }
        match self.connection_state {
            ConnectionState::Connected | ConnectionState::Preview => Link::Online,
            ConnectionState::Connecting | ConnectionState::Disconnected(_) => Link::Offline,
        }
    }

    /// What the person may do in `run`: the role this daemon gave, no higher than the grant on
    /// the run's project. The daemon judges every call again: this only spares a person an act
    /// it would refuse.
    fn run_role(&self, run: &RunId) -> Option<Role> {
        let role = self.connected_role?;
        Some(if self.is_read_only() {
            Role::Viewer
        } else if self.project_allows(run, Access::Approve) {
            role
        } else if self.project_allows(run, Access::Run) {
            lower(role, Role::Runner)
        } else {
            Role::Viewer
        })
    }

    /// Tells every window what changed since it was last told: the ones on show, and the others
    /// that nobody is on them. What it returns is for the connection to send.
    pub(crate) fn attend_run_windows(&mut self) -> Vec<Attended> {
        let now = self.clock.now();
        let on_show = self.runs_on_show();
        let here = self.active_daemon.id.clone();
        for (place, screen) in &mut self.run_windows.screens {
            if screen.open && !(place.daemon == here && on_show.contains(&place.run)) {
                screen.leave(now);
                screen.reading = Reading::default();
                // Whoever comes back starts where the run needs them, not where they went before.
                screen.goal = None;
                screen.to_the_end = None;
            }
        }
        let mut attended = Vec::new();
        for run in on_show {
            attended.extend(self.attend_run_window(run, now));
        }
        attended
    }

    fn attend_run_window(&mut self, run: RunId, now: Timestamp) -> Option<Attended> {
        let role = self.run_role(&run)?;
        let link = self.run_link();
        let side_chat = self.run_windows.side_chat;
        let place = self.run_place(&run);
        let held = self.runs.iter().find(|held| held.id == run);
        let screens = &mut self.run_windows.screens;
        let screen = (screens.entry(place.clone())).or_insert_with(|| RunScreen::new(run, role));

        let mut reactions = Vec::new();
        if screen.window.role() != role {
            screen.window.read_as(role);
            screen.changed();
        }
        let catches_up = link == Link::Online && matches!(screen.link, Link::Offline);
        let told = if catches_up {
            Link::Resyncing
        } else if link == Link::Online && screen.link == Link::Resyncing {
            // The run is on its way. Its answer says the window caught up.
            Link::Resyncing
        } else {
            link
        };
        if screen.link != told {
            reactions.extend(screen.goes(told, now));
        }
        if let Some(held) = held.filter(|held| moved(screen.window.run(), held)) {
            let held = held.clone();
            reactions.extend(screen.answer(now, |window| window.run_read(held, now)));
        }
        if !screen.open {
            screen.open = true;
            reactions.extend(screen.answer(now, |window| window.act(Action::Open, now)));
            if screen.window.side_chat_is_open() != side_chat {
                let act = if side_chat {
                    ChatAct::Open
                } else {
                    ChatAct::Close
                };
                // It is as the person left it: nobody asked for it here, so it takes no focus.
                let mut reaction = screen.window.act(Action::Chat(act), now);
                reaction.focus = None;
                reactions.push(reaction);
            }
        }
        reactions.retain(|reaction| *reaction != Reaction::default());
        let read = screen.evidence_to_read();
        if let Some(part) = screen.goes_to_part.take() {
            self.send_to(&place, Goal::Card(part));
        }
        Some(Attended {
            place,
            reactions,
            read,
            catches_up,
        })
    }

    /// The daemon said how the run is after the link came back: the window can sign again.
    pub(crate) fn run_window_caught_up(&mut self, place: &RunPlace) -> Vec<Reaction> {
        let now = self.clock.now();
        let online = self.run_link() == Link::Online && self.active_daemon.id == place.daemon;
        let Some(screen) = self.run_screen_at(place) else {
            return Vec::new();
        };
        if !online || screen.link != Link::Resyncing {
            return Vec::new();
        }
        screen.goes(Link::Online, now)
    }

    pub(crate) fn act_on_run(&mut self, run: &RunId, action: Action) -> Vec<Reaction> {
        let now = self.clock.now();
        let place = self.run_place(run);
        let Some(screen) = self.run_screen_at(&place) else {
            return Vec::new();
        };
        if matches!(action, Action::Press(Press::Interrupt | Press::Send))
            && matches!(screen.window.writing_box(now), WritingBox::Writing(boxed)
                if boxed.audience() == Some(Audience::SideChat))
        {
            return Vec::new();
        }
        if action != Action::Open {
            // What a list asked for gives way to what the person does since.
            screen.asks = None;
        }
        let was_open = screen.window.side_chat_is_open();
        let reactions = screen.answer(now, |window| window.act(action, now));
        let is_open = screen.window.side_chat_is_open();
        if was_open != is_open {
            self.run_windows.side_chat = is_open;
        }
        reactions
    }

    pub(crate) fn tick_run_windows(&mut self) -> Vec<(RunPlace, Vec<Reaction>)> {
        let now = self.clock.now();
        let on_show = self.run_windows.screens.iter_mut();
        let ticked = on_show.filter(|(_, screen)| screen.open);
        ticked
            .map(|(place, screen)| (place.clone(), vec![screen.window.tick(now)]))
            .collect()
    }

    pub(crate) fn shows_a_run(&self) -> bool {
        self.run_windows.screens.values().any(|screen| screen.open)
    }

    /// Only the row that shows its session is painted again.
    pub(crate) fn heard_in_run(&mut self, run: &RunId, frame: VoiceMessage) -> Vec<Reaction> {
        let now = self.clock.now();
        let place = self.run_place(run);
        let Some(screen) = self.run_screen_at(&place) else {
            return Vec::new();
        };
        let session = frame.session_id.clone();
        let reaction = screen.window.heard(frame, now);
        screen.voice_changed(&session);
        vec![reaction]
    }

    /// Frames of this daemon got lost on their way: every open session is read again.
    pub(crate) fn run_windows_lagged(&mut self) -> Vec<(RunPlace, Vec<Reaction>)> {
        let here = self.active_daemon.id.clone();
        let of_here = (self.run_windows.screens.iter_mut())
            .filter(|(place, screen)| place.daemon == here && screen.open);
        of_here
            .map(|(place, screen)| (place.clone(), vec![screen.window.lagged()]))
            .collect()
    }

    pub(crate) fn send_to(&mut self, place: &RunPlace, goal: Goal) {
        let count = self.run_windows.goals.wrapping_add(1);
        if let Some(screen) = self.run_screen_at(place).filter(|screen| screen.open) {
            screen.goal = Some((count, goal));
            screen.changed();
            self.run_windows.goals = count;
        }
    }

    pub(crate) fn send_to_the_end(&mut self, place: &RunPlace) {
        let count = self.run_windows.goals.wrapping_add(1);
        if let Some(screen) = self.run_screen_at(place).filter(|screen| screen.open) {
            screen.to_the_end = Some(count);
            screen.changed();
            self.run_windows.goals = count;
        }
    }

    pub(crate) fn turn_run_row(&mut self, run: &RunId, row: &str, open: bool) -> Vec<Reaction> {
        let now = self.clock.now();
        let place = self.run_place(run);
        let Some(screen) = self.run_screen_at(&place) else {
            return Vec::new();
        };
        screen.rows.insert(row.to_string(), open);
        screen.changed();
        screen.listen(now)
    }

    pub(crate) fn bring_run_row(&mut self, run: &RunId, row: &str) -> Vec<Reaction> {
        let now = self.clock.now();
        let place = self.run_place(run);
        let Some(screen) = self.run_screen_at(&place) else {
            return Vec::new();
        };
        screen.bring(row);
        screen.listen(now)
    }

    pub(crate) fn reading_run_thread(&mut self, run: &RunId, reading: Reading) {
        let place = self.run_place(run);
        if let Some(screen) = self.run_screen_at(&place) {
            screen.reading = reading;
        }
    }

    pub(crate) fn show_run_evidence(
        &mut self,
        run: &RunId,
        evidence: Option<Evidence>,
        at: Option<Pointed>,
    ) -> Vec<Reaction> {
        let now = self.clock.now();
        let place = self.run_place(run);
        let Some(screen) = self.run_screen_at(&place) else {
            return Vec::new();
        };
        let mut reactions = Vec::new();
        match evidence {
            Some(evidence) => reactions.extend(screen.show(evidence, at, now)),
            None => {
                screen.evidence = None;
                screen.pointed = None;
                screen.changed();
            }
        }
        reactions.extend(screen.listen(now));
        reactions
    }

    pub(crate) fn point_in_run(&mut self, run: &RunId, at: Option<Pointed>) {
        let place = self.run_place(run);
        if let Some(screen) = self.run_screen_at(&place) {
            screen.pointed = at;
            screen.changed();
        }
    }

    /// Opens the window of `run` at `decision`, and at `place` of what it shows, by the name the
    /// daemon marks it opened with.
    pub(crate) fn open_run_at(
        &mut self,
        run: &RunId,
        decision: Option<&DecisionId>,
        place: Option<String>,
    ) {
        let Some(tab) = (self.runs.iter())
            .find(|held| held.id == *run)
            .map(EditorTab::run)
        else {
            return;
        };
        self.switch_session(run.as_str());
        self.active_session_mut().open_or_focus_tab(tab);
        let (Some(role), Some(decision)) = (self.run_role(run), decision) else {
            return;
        };
        let now = self.clock.now();
        let at = self.run_place(run);
        let screen = (self.run_windows.screens.entry(at))
            .or_insert_with(|| RunScreen::new(run.clone(), role));
        // best-effort: the window reads the decision when it shows, which is after this.
        let _ = (screen.window).act(Action::GoTo(decision.clone()), now);
        screen.opens_place = place.map(|place| (decision.clone(), place));
        screen.changed();
    }

    /// Has the window of `run` ask before it does `act`, as soon as it knows the run.
    pub(crate) fn ask_in_run(&mut self, run: &RunId, act: Action) -> Vec<Reaction> {
        let now = self.clock.now();
        let place = self.run_place(run);
        let Some(screen) = self.run_screen_at(&place) else {
            return Vec::new();
        };
        screen.asks = Some(act);
        screen.changed();
        screen.do_what_was_asked(now).into_iter().collect()
    }

    /// How many things a person wrote for `decision` and did not send: the text of the box, and
    /// the notes no daemon keeps. It knows of the decision the box answers, the one that a person
    /// comes back to.
    #[must_use]
    pub fn unsent_for(&self, run: &RunId, decision: &DecisionId) -> usize {
        let Some(screen) = self.run_screen(run) else {
            return 0;
        };
        if screen.window.decision_in_the_box() != Some(decision) {
            return 0;
        }
        let WritingBox::Writing(writing) = screen.window.writing_box(self.clock.now()) else {
            return 0;
        };
        let unkept = |note: &&KeptNote| !matches!(note.standing, NoteStanding::Kept { .. });
        let notes = writing.notes.iter().filter(unkept).count();
        notes + usize::from(!writing.text.trim().is_empty())
    }

    /// The runs `origin` shows: in the main window, beside its tab, or in a torn-off one.
    #[must_use]
    pub fn runs_shown_in(&self, origin: WindowOrigin) -> Vec<RunId> {
        let tabs: Vec<&EditorTab> = match origin {
            WindowOrigin::Main => {
                let session = self.active_session().into_iter();
                session
                    .flat_map(|session| {
                        let beside = session.split_right_tab.as_ref();
                        session.active_tab().into_iter().chain(beside)
                    })
                    .collect()
            }
            WindowOrigin::TearOff(id) => {
                let torn = self.torn_off_tabs.get(&id);
                torn.map(|torn| &torn.tab).into_iter().collect()
            }
        };
        tabs.into_iter().filter_map(run_of).cloned().collect()
    }

    /// Puts `next` where a person reads `before`: the run that follows it was started from there.
    pub(crate) fn show_run_after(&mut self, before: &RunId, next: &RunId) {
        let Some(tab) = (self.runs.iter())
            .find(|run| run.id == *next)
            .map(EditorTab::run)
        else {
            return;
        };
        if self.runs_shown_in(WindowOrigin::Main).contains(before) {
            self.show_run(next.as_str());
            return;
        }
        for torn in self.torn_off_tabs.values_mut() {
            if run_of(&torn.tab) == Some(before) {
                torn.tab = tab.clone();
                torn.session_id = next.to_string();
            }
        }
    }

    /// A person started the run of `place` just now. Its window says the `warnings` of the start
    /// when they come to it.
    pub(crate) fn run_began_with(&mut self, place: RunPlace, warnings: &[String]) {
        if warnings.is_empty() {
            return;
        }
        let role = self.run_role(&place.run).unwrap_or(Role::Viewer);
        let run = place.run.clone();
        let screens = &mut self.run_windows.screens;
        let screen = screens
            .entry(place)
            .or_insert_with(|| RunScreen::new(run, role));
        screen.window.began_with(warnings);
        screen.changed();
    }

    /// `run` is gone, and nothing written about it has anywhere to go.
    pub(crate) fn forget_run_window(&mut self, run: &RunId) {
        let place = self.run_place(run);
        self.run_windows.screens.remove(&place);
    }

    /// The daemon runs of another place are no longer reached.
    pub(crate) fn leave_run_windows(&mut self) {
        let now = self.clock.now();
        for screen in self.run_windows.screens.values_mut() {
            // best-effort: a link that drops asks the daemon for nothing.
            let _ = screen.goes(Link::Offline, now);
            screen.leave(now);
        }
    }

    pub fn toggle_diff_mode(&mut self) {
        self.diff_mode = self.diff_mode.toggle();
    }
}

impl RunScreen {
    fn voice_changed(&mut self, session: &SessionId) {
        let held = self.voices.entry(session.clone()).or_default();
        *held = held.wrapping_add(1);
    }

    pub(crate) fn hear_page(
        &mut self,
        session: &SessionId,
        tell: impl FnOnce(&mut RunWindow) -> Reaction,
    ) -> Vec<Reaction> {
        let reaction = tell(&mut self.window);
        self.voice_changed(session);
        self.changed();
        vec![reaction]
    }
}

/// Whether the store holds the run otherwise than the window was told. A window can know a newer
/// one: it reads the run by itself.
fn moved(told: Option<&RunView>, held: &RunView) -> bool {
    told.is_none_or(|told| told.progress() <= held.progress() && told != held)
}

fn lower(role: Role, most: Role) -> Role {
    match role {
        Role::Admin | Role::Approver => most,
        other => other,
    }
}

pub(crate) fn run_of(tab: &EditorTab) -> Option<&RunId> {
    match &tab.kind {
        TabKind::Run { run_id } => Some(run_id),
        _ => None,
    }
}

// The crate that keeps the recorded runs builds on Unix alone.
#[cfg(unix)]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::PersistedWorkspaceGeometry;
    use crate::workspace::DaemonOption;
    use yunta_testkit::run_thread::RecordedRun;

    /// A daemon of somebody who may do everything, with the recorded run in the state `state`.
    fn store_of(state: &str) -> (DesktopStore, RunView) {
        let daemon = DaemonOption {
            id: "studio".to_string(),
            label: "studio".to_string(),
            is_remote: false,
            is_preview: false,
        };
        let geometry = PersistedWorkspaceGeometry::default();
        let mut store = DesktopStore::new(daemon.clone(), vec![daemon], geometry, None);
        store.connected_role = Some(Role::Admin);
        store.connection_state = ConnectionState::Connected;
        let run = RecordedRun::in_state(state).expect("a recorded state").run;
        store.runs = vec![run.clone()];
        (store, run)
    }

    fn named(store: &DesktopStore, run: &RunView) -> Vec<&'static str> {
        store.asks_of(run).into_iter().map(|ask| ask.name).collect()
    }

    #[test]
    fn a_list_offers_what_the_run_can_take() {
        let offers = [
            ("building", vec!["stop", "close"]),
            ("plan_gate", vec!["stop", "close"]),
            ("stopped", vec!["resume", "close", "delete"]),
            ("delivered", vec!["delete"]),
            ("closed", vec!["delete"]),
        ];
        for (state, offered) in offers {
            let (store, run) = store_of(state);
            assert_eq!(named(&store, &run), offered, "{state}");
        }
    }

    #[test]
    fn a_list_offers_only_what_the_person_may_do() {
        for (role, offered) in [
            (Role::Approver, vec!["resume", "close"]),
            (Role::Runner, vec!["resume", "close"]),
            (Role::Viewer, vec![]),
        ] {
            let (mut store, run) = store_of("stopped");
            store.connected_role = Some(role);
            assert_eq!(named(&store, &run), offered, "{role:?}");
        }
    }

    /// A step can have ten visits, and the name of the last one begins like that of the first.
    #[test]
    fn what_opens_in_a_row_is_of_no_other() {
        let row = "step:check:1";
        assert!(is_in(row, row) && is_in("step:check:1/visits", row));
        assert!(!is_in("step:check:10/visits", row));
    }

    /// Somebody else can resume the run while its window opens.
    #[test]
    fn what_a_list_asked_is_gone_once_the_run_does_not_take_it() {
        let (mut store, stopped) = store_of("stopped");
        let run = stopped.id.clone();
        store.show_run(run.as_str());
        let _ = store.attend_run_windows();
        assert!(store
            .ask_in_run(&run, Action::Press(Press::Resume))
            .is_empty());

        let at_work = RecordedRun::in_state("building")
            .expect("a recorded state")
            .run;
        let at_work = RunView {
            id: run.clone(),
            ..at_work
        };
        let stops_again = RunView {
            revision: at_work.revision + 1,
            ..stopped
        };
        let now = store.clock.now();
        let place = store.run_place(&run);
        let screen = store.run_screen_at(&place).expect("the run's window");
        for read in [at_work, stops_again] {
            // What it asks of the daemon has nobody to go to here.
            drop(screen.answer(now, |window| window.run_read(read, now)));
            let shows = screen.window.writing_box(now);
            assert!(!matches!(shows, WritingBox::Confirming(_)), "{shows:?}");
        }
    }

    /// The inbox says that an answer waits half written, and only on the decision it is for.
    #[test]
    fn what_is_written_for_a_decision_counts_until_it_goes() {
        let (mut store, run) = store_of("plan_gate");
        let thread = RecordedRun::in_state("plan_gate")
            .expect("a recorded state")
            .thread;
        let decision = run.decisions.first().expect("a decision").id.clone();
        assert_eq!(store.unsent_for(&run.id, &decision), 0, "nobody came to it");

        store.show_run(run.id.as_str());
        let _ = store.attend_run_windows();
        assert_eq!(store.unsent_for(&run.id, &decision), 0);

        let now = store.clock.now();
        let place = store.run_place(&run.id);
        let window = &mut store
            .run_screen_at(&place)
            .expect("the run's window")
            .window;
        // What each asks of the daemon has nobody to go to here.
        drop([
            window.run_read(run.clone(), now),
            window.thread_read(thread),
            window.act(Action::Write("Add a proof".to_string()), now),
        ]);
        assert_eq!(store.unsent_for(&run.id, &decision), 1);
        let other = DecisionId::from_parts(1, 1);
        assert_eq!(store.unsent_for(&run.id, &other), 0);
    }
}
