//! The windows of the runs a person opened, among the other screens: opening one, handing it the
//! keys, the answers of the daemon and the clock, and doing what it wants from the rest of the
//! terminal.
//!
//! [`RunScreens`] keeps every window that was opened, so a text half written, what was folded and
//! where a person read to are there when they come back. One of them is on display. The others
//! still take the answers to what they had asked, and ask for nothing.
//!
//! A window wants few things from the app, each one a [`Wants`]. What it reads of the app besides
//! its own calls is the map of the run's workflow and the prices of its models, which other
//! screens read too: [`TuiApp::read_beside_the_run`] asks for them while the record shows them.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use serde_json::Value;
use surco_tty::{KeyCode, KeyEvent};
use yunta_domain::id::{DecisionId, RunId};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::Role;
use yunta_protocol::views::{RunView, VoiceMessage};
use yunta_render::plan::goes_on_lines;
use yunta_render::run_window::{Call, Link};

use super::evidence::{About, Section};
use super::{RunScreen, Turn, Wants};
use crate::intent::Effect;
use crate::run_calls::RunCall;
use crate::state::{
    Foreground, ScreenId, TuiApp, TuiExit, UpdateOutcome, WorkTab, MIN_FULL_COLS, MIN_FULL_ROWS,
};

/// Where a person starts in a window they open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StartsAt {
    Reading,
    /// In the text of the box: they started this run and go on talking to it.
    Writing,
    /// On the answer to this decision, or to the one the box shows first.
    Decision(Option<DecisionId>),
    Receipt {
        verifies: bool,
    },
}

#[derive(Debug, Clone, Default)]
pub(crate) struct RunScreens {
    opened: BTreeMap<RunId, RunScreen>,
    shown: Option<RunId>,
    /// The runs a person went through from one window to the next, which `Esc` goes back over.
    came_through: Vec<RunId>,
    /// How the terminal stood with the daemon when the windows last heard of it.
    link: Option<Link>,
    /// The run whose map was asked for, and the revision it had.
    map_asked: Option<(RunId, u64)>,
    prices_asked: bool,
}

impl RunScreens {
    pub(crate) fn shown(&self) -> Option<&RunScreen> {
        self.opened.get(self.shown.as_ref()?)
    }

    fn shown_mut(&mut self) -> Option<&mut RunScreen> {
        self.opened.get_mut(self.shown.as_ref()?)
    }

    fn shows(&self, run: &RunId) -> bool {
        self.shown.as_ref() == Some(run)
    }

    /// Takes the window on display out while it is painted, so its painter can read the app.
    /// [`Self::put_back`] ends it.
    pub(crate) fn take_shown(&mut self) -> Option<RunScreen> {
        self.opened.remove(self.shown.as_ref()?)
    }

    pub(crate) fn put_back(&mut self, screen: RunScreen) {
        self.opened.insert(screen.id.clone(), screen);
    }

    fn leave_the_shown(&mut self, now: yunta_domain::id::Timestamp) {
        if let Some(screen) = self.shown_mut() {
            screen.leave(now);
        }
        self.shown = None;
        self.map_asked = None;
        self.prices_asked = false;
    }
}

impl TuiApp {
    // Opening and leaving.

    pub(in crate::state) fn open_run(&mut self, run: &RunId, at: StartsAt) -> UpdateOutcome {
        self.detail_origin = match self.screen {
            ScreenId::Inbox => ScreenId::Inbox,
            ScreenId::Run | ScreenId::NewRun | ScreenId::EditorDiagnostics => self.detail_origin,
            _ => ScreenId::Runs,
        };
        if self.screen != ScreenId::Run {
            self.run_screens.came_through.clear();
        }
        if !self.run_screens.shows(run) {
            self.run_screens.leave_the_shown(self.now);
        }
        let (now, role, link) = (self.now, self.reader_role(), self.link());
        let listed = self.runs.iter().find(|listed| listed.id == *run);
        let screens = &mut self.run_screens;
        let screen = (screens.opened)
            .entry(run.clone())
            .or_insert_with(|| RunScreen::new(run.clone(), role, start_key(run)));
        let turn = (screen.read_as(role, now))
            .and(screen.linked(link, now))
            .and(screen.open(listed, now))
            .and(screen.start_at(at));
        screens.shown = Some(run.clone());
        self.screen = ScreenId::Run;
        self.forget_what_was_said();
        self.take_turn(run, turn)
    }

    /// Opens the run that a person started just now, which says the `warnings` of its start.
    pub(in crate::state) fn open_started_run(
        &mut self,
        run: &RunId,
        warnings: &[String],
        at: StartsAt,
    ) -> UpdateOutcome {
        let opened = self.open_run(run, at);
        if let Some(screen) = self.run_screens.shown_mut() {
            screen.window.began_with(warnings);
        }
        opened
    }

    /// Opens a listed run at the decision its row offers.
    pub(in crate::state) fn open_the_decision_of(&mut self, run: &RunView) -> UpdateOutcome {
        let decision = self.run_row(run).decision.map(|waits| waits.id.clone());
        let at = decision.map_or(StartsAt::Reading, |id| StartsAt::Decision(Some(id)));
        self.open_run(&run.id, at)
    }

    /// Lets the window go once another screen took its place. The editor of a workflow comes back
    /// to it, and so does whoever went to choose who takes over.
    pub(in crate::state) fn leave_the_run_left_behind(&mut self) {
        let stays = matches!(self.screen, ScreenId::Run | ScreenId::EditorDiagnostics)
            || self.choosing_takeover.is_some();
        if !stays && self.run_screens.shown.is_some() {
            self.run_screens.leave_the_shown(self.now);
        }
    }

    pub(in crate::state) fn come_back_to_the_run(&mut self) -> Vec<Effect> {
        let now = self.now;
        self.with_the_shown(|screen| {
            screen.now = now;
            screen.act(yunta_render::run_window::Action::Open)
        })
    }

    /// Drops the window of a run that is gone, and every other thing the app has of it.
    pub(in crate::state) fn forget_run(&mut self, run: &RunId) {
        self.runs.retain(|listed| listed.id != *run);
        self.run_graphs.remove(run);
        self.run_graph_revisions.remove(run);
        self.in_flight_run_graphs.remove(run);
        self.verifications.remove(run);
        self.run_screens.opened.remove(run);
        self.run_screens.came_through.retain(|held| held != run);
        if self.run_screens.shows(run) {
            self.run_screens.leave_the_shown(self.now);
            if self.screen == ScreenId::Run {
                self.screen = self.detail_origin;
            }
        }
    }

    // What reaches the windows.

    pub(in crate::state) fn press_in_run(&mut self, key: KeyEvent, held: bool) -> UpdateOutcome {
        // A key other than Enter proves the focus, in a terminal that never reports it.
        if !self.focus_explicitly_lost && key.code != KeyCode::Enter {
            self.terminal_focused = true;
        }
        self.forget_what_was_said();
        let too_small = self.viewport.0 < MIN_FULL_COLS || self.viewport.1 < MIN_FULL_ROWS;
        let (now, focused) = (self.now, self.terminal_focused);
        let Some(screen) = self.run_screens.shown_mut() else {
            self.screen = self.detail_origin;
            return UpdateOutcome::handled(Vec::new());
        };
        if key.code == KeyCode::Enter && screen.confirmation().is_some() {
            let stands_in_the_way = if too_small {
                Some("Nothing is confirmed in a terminal too small to show it whole.")
            } else if !focused {
                Some("This terminal may not have the focus. Press another key, then Enter.")
            } else {
                None
            };
            if let Some(says) = stands_in_the_way {
                screen.says = Some(says.to_string());
                return UpdateOutcome::handled(Vec::new());
            }
        }
        let turn = screen.key(key, held, now);
        let run = screen.id.clone();
        self.take_turn(&run, turn)
    }

    pub(in crate::state) fn paste_in_run(&mut self, raw: &str) -> UpdateOutcome {
        let now = self.now;
        UpdateOutcome::handled(self.with_the_shown(|screen| screen.paste(raw, now)))
    }

    pub(crate) fn text_of_the_run_edited(
        &mut self,
        edited: Result<String, (String, String)>,
    ) -> Vec<Effect> {
        let now = self.now;
        let (words, error) = match edited {
            Ok(words) => (words, None),
            Err((words, error)) => (words, Some(error)),
        };
        self.with_the_shown(|screen| {
            let turn = screen.text_edited(&words, now);
            screen.says = error;
            turn
        })
    }

    /// What came of something the program in the terminal did for the window on display.
    pub(crate) fn tell_the_shown_run(&mut self, words: impl Into<String>) {
        if let Some(screen) = self.run_screens.shown_mut() {
            screen.says = Some(words.into());
        }
    }

    /// Says something about `run` where the person is: in its window, or in the line every other
    /// screen has for it.
    pub(in crate::state) fn tell_about_run(&mut self, run: &RunId, words: impl Into<String>) {
        if self.screen == ScreenId::Run && self.run_screens.shows(run) {
            self.tell_the_shown_run(words);
        } else {
            self.notice = Some(words.into());
        }
    }

    /// The person can do something else than before, in every window.
    pub(in crate::state) fn read_runs_as_the_role(&mut self) -> Vec<Effect> {
        let (now, role) = (self.now, self.reader_role());
        for screen in self.run_screens.opened.values_mut() {
            // best-effort: the one on display settles below, and the others ask for nothing.
            let _ = screen.read_as(role, now);
        }
        self.with_the_shown(|screen| screen.read_as(role, now))
    }

    /// Tells the windows how the terminal stands with the daemon, when it changed. The ones that
    /// are not on display hear that a link dropped, since what they had asked gets no answer,
    /// and hear that it is back as they open again.
    pub(in crate::state) fn tell_the_runs_the_link(&mut self) -> Vec<Effect> {
        let link = self.link();
        if self.run_screens.link.as_ref() == Some(&link) {
            return Vec::new();
        }
        self.run_screens.link = Some(link.clone());
        let now = self.now;
        if link != Link::Online {
            for screen in self.run_screens.opened.values_mut() {
                // best-effort: with no link there is nothing to send.
                let _ = screen.linked(link.clone(), now);
            }
        }
        self.with_the_shown(|screen| screen.linked(link, now))
    }

    pub(in crate::state) fn tell_the_run_moved(&mut self, run: &RunView) -> Vec<Effect> {
        if !self.run_screens.shows(&run.id) {
            return Vec::new();
        }
        let now = self.now;
        self.with_the_shown(|screen| screen.run_moved(run.clone(), now))
    }

    pub(in crate::state) fn tell_the_run_heard(&mut self, frame: VoiceMessage) -> Vec<Effect> {
        if !self.run_screens.shows(&frame.run_id) {
            return Vec::new();
        }
        let now = self.now;
        self.with_the_shown(|screen| screen.heard(frame, now))
    }

    /// Gives the window of `run` the answer to a call it made, and the lists what it says.
    pub(in crate::state) fn take_run_answer(
        &mut self,
        run: &RunId,
        call: RunCall,
        answer: Result<Value, ProtocolError>,
    ) -> Vec<Effect> {
        let mut effects = Vec::new();
        if let Err(error) = &answer {
            effects.extend(self.learn_of_maintenance(error));
        }
        let asked = match &call {
            RunCall::Window(call) => Some(&**call),
            _ => None,
        };
        let deleted = matches!(asked, Some(Call::Delete(_))) && answer.is_ok();
        let started = matches!(asked, Some(Call::Start(_)));
        let verified = matches!(call, RunCall::Verify(_));
        // The list has the new run before its window asks for it.
        let next = (answer.as_ref().ok().filter(|_| started))
            .and_then(|run| serde_json::from_value::<RunView>(run.clone()).ok());
        if let Some(next) = next {
            self.upsert_run(next);
        }
        let now = self.now;
        let Some(screen) = self.run_screens.opened.get_mut(run) else {
            return effects;
        };
        let turn = screen.answered(call, answer, now);
        if let (true, Some(report)) = (verified, &screen.reads.check.here) {
            self.verifications.insert(run.clone(), report.clone());
        }
        let listed = self.runs.iter().find(|listed| listed.id == *run);
        let read = screen
            .window
            .run()
            .filter(|read| listed.is_none_or(|listed| listed.progress() < read.progress()));
        if let Some(read) = read.cloned() {
            self.upsert_run(read);
        }
        effects.extend(self.take_turn(run, turn).effects);
        if deleted {
            self.forget_run(run);
            self.notice = Some(format!("Deleted run {}.", run.short_id()));
        }
        effects
    }

    /// When the window on display has something new to show by the clock alone.
    #[must_use]
    pub fn next_tick(&self) -> Option<Duration> {
        let screen = self.run_screens.shown()?;
        let left = u64::try_from(screen.next_tick()).unwrap_or(0);
        (self.screen == ScreenId::Run).then(|| Duration::from_millis(left))
    }

    /// Time went by, and [`TuiApp::now`] says how much.
    pub fn tick(&mut self) -> Vec<Effect> {
        let now = self.now;
        self.with_the_shown(|screen| screen.tick(now))
    }

    // What a window wants.

    fn with_the_shown(&mut self, turn: impl FnOnce(&mut RunScreen) -> Turn) -> Vec<Effect> {
        let Some(screen) = self.run_screens.shown_mut() else {
            return Vec::new();
        };
        let run = screen.id.clone();
        let turn = turn(screen);
        self.take_turn(&run, turn).effects
    }

    /// Sends what the window of `run` asks for and does what it wants. A window that is not on
    /// display takes nobody anywhere.
    fn take_turn(&mut self, run: &RunId, turn: Turn) -> UpdateOutcome {
        let calls = turn.calls.into_iter().map(|call| Effect::Run {
            run_id: run.clone(),
            call,
        });
        let mut outcome = UpdateOutcome::handled(calls.collect());
        match turn.wants {
            Some(wants) if self.run_screens.shows(run) => {
                let wanted = self.do_for_the_run(run, wants);
                outcome.effects.extend(wanted.effects);
                outcome.exit = wanted.exit;
                outcome.foreground = wanted.foreground;
            }
            Some(Wants::StartedRun {
                run: next,
                warnings,
            }) => {
                let started = format!("Run {} started.", next.short_id());
                let warnings = goes_on_lines(None, &warnings);
                let says: Vec<_> = std::iter::once(started).chain(warnings).collect();
                self.notice = Some(says.join("\n"));
            }
            _ => {}
        }
        outcome.effects.extend(self.read_beside_the_run());
        outcome
    }

    fn do_for_the_run(&mut self, run: &RunId, wants: Wants) -> UpdateOutcome {
        let mut done = UpdateOutcome::handled(Vec::new());
        match wants {
            Wants::Out => match self.run_screens.came_through.pop() {
                Some(before) => return self.open_run(&before, StartsAt::Reading),
                None => self.screen = self.detail_origin,
            },
            Wants::Quit => done.exit = Some(TuiExit::Interrupted),
            Wants::Suspend => {
                self.on_suspend();
                done.foreground = Some(Foreground::Suspend);
            }
            Wants::Palette => self.open_palette(),
            Wants::Keys => self.open_help(),
            Wants::Inbox => self.screen = ScreenId::Inbox,
            Wants::Runs => {
                self.screen = ScreenId::Runs;
                self.work_tab = WorkTab::Runs;
            }
            Wants::Run(next) => {
                self.run_screens.came_through.push(run.clone());
                return self.open_run(&next, StartsAt::Reading);
            }
            Wants::StartedRun {
                run: next,
                warnings,
            } => {
                self.run_screens.came_through.push(run.clone());
                return self.open_started_run(&next, &warnings, StartsAt::Reading);
            }
            Wants::WhoTakesOver { runner } => return self.choose_who_takes_over(runner),
            Wants::NewRun { request } => {
                if let Some(read) = self.shown_run() {
                    return self.follow_in_new_run(&read, &request);
                }
            }
            Wants::EditText => {
                let text = self.run_screens.shown().map(|screen| {
                    let text = &screen.texts.text;
                    text.as_str().to_string()
                });
                done.foreground = text.map(Foreground::EditText);
            }
            Wants::OpenFile { path, line } => done.foreground = self.file_of_the_run(&path, line),
            Wants::OpenWorkflow => {
                if let Some(read) = self.shown_run() {
                    return self.request_edit_workflow_by_name(&read.workflow);
                }
            }
            Wants::CopyLink => {
                let address = self.address_of(run);
                done.foreground = Some(self.copy("the address of the run", address));
            }
            Wants::Copy { what, words } => done.foreground = Some(self.copy(what, words)),
            Wants::SaveReceipt => {
                let shown = self.run_screens.shown();
                let receipt = shown.and_then(|screen| screen.reads.receipt.here.as_ref());
                let contents = receipt.and_then(|held| serde_json::to_string_pretty(held).ok());
                done.foreground = contents.map(|contents| Foreground::Save {
                    name: format!("yunta-receipt-{}.json", run.short_id()),
                    contents,
                });
            }
            Wants::CompareInHealth => return self.jump_cockpit_screen('4'),
        }
        done
    }

    fn read_beside_the_run(&mut self) -> Vec<Effect> {
        let Some(screen) = self.run_screens.shown() else {
            return Vec::new();
        };
        let open = screen.evidence.as_ref().map(|open| &open.about);
        match (open, screen.window.run()) {
            (Some(About::Record(Section::Steps)), Some(run)) => {
                let (id, revision) = (run.id.clone(), run.revision);
                let workflow = run.workflow.clone();
                let asked = Some((id.clone(), revision));
                let here = self.run_graph_revisions.get(&id) == Some(&revision);
                if here || self.run_screens.map_asked == asked {
                    return Vec::new();
                }
                self.run_screens.map_asked = asked;
                let map = self.request_run_graph_if_idle(&workflow, &id);
                map.into_iter().collect()
            }
            (Some(About::Record(Section::Usage)), _)
                if self.health.summary.is_none() && !self.run_screens.prices_asked =>
            {
                self.run_screens.prices_asked = true;
                vec![Effect::GetMetricsSummary]
            }
            _ => Vec::new(),
        }
    }

    // What the windows read of the app.

    pub(crate) fn run_origin(&self) -> &'static str {
        match self.detail_origin {
            ScreenId::Inbox => "Inbox",
            _ => "Runs",
        }
    }

    pub(in crate::state) fn shown_run(&self) -> Option<RunView> {
        self.run_screens.shown()?.window.run().cloned()
    }

    /// Who reads. The daemon of this machine names no role to its own terminal, which may do
    /// everything.
    fn reader_role(&self) -> Role {
        let unnamed = if self.target_label == "local" {
            Role::Admin
        } else {
            Role::Viewer
        };
        self.connected_role.unwrap_or(unnamed)
    }

    fn link(&self) -> Link {
        if !self.connection.connected {
            Link::Offline
        } else if let Some(reason) = self.maintenance_reason() {
            Link::Maintenance {
                reason: reason.to_string(),
            }
        } else if self.connection.resyncing {
            Link::Resyncing
        } else {
            Link::Online
        }
    }

    /// What the last act came to, in the line every screen shares: another one goes on from here.
    fn forget_what_was_said(&mut self) {
        self.last_error = None;
        self.notice = None;
        self.connection.stale_notice = None;
    }

    fn copy(&mut self, what: &str, words: String) -> Foreground {
        self.tell_the_shown_run(format!("Copied {what}."));
        Foreground::Copy(words)
    }

    /// Where somebody else opens the run: its page in the workspace the terminal follows, or the
    /// command that opens it on this machine.
    fn address_of(&self, run: &RunId) -> String {
        if self.target_label.contains("://") {
            format!("{}/runs/{run}", self.target_label.trim_end_matches('/'))
        } else {
            format!("yunta open {run}")
        }
    }

    /// A file as the run has it, which only this machine can open.
    fn file_of_the_run(&mut self, path: &str, line: Option<u32>) -> Option<Foreground> {
        if self.target_label != "local" {
            self.tell_the_shown_run("The files of this run are on another machine.");
            return None;
        }
        let run = self.shown_run();
        let trees = run.iter().flat_map(|run| &run.trees);
        let file = trees.map(|tree| Path::new(&tree.path).join(path));
        let file = file.into_iter().find(|file| file.is_file());
        if file.is_none() {
            self.tell_the_shown_run("The run has no working copy of this file now.");
        }
        file.map(|path| Foreground::OpenFile { path, line })
    }
}

/// The key every start from one window carries, so a start sent twice makes one run.
fn start_key(run: &RunId) -> String {
    let mut bytes = [0u8; 16];
    // best-effort: without entropy the key still names the run, so a retry starts nothing twice.
    let _ = getrandom::fill(&mut bytes);
    format!("follow-{run}-{:032x}", u128::from_be_bytes(bytes))
}
