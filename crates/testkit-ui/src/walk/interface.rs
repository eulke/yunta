//! See [`super`]. The walk, as the interface holds it, on every surface: over every state the
//! walk reaches, and beside them a remark of each piece of work under way, which asks nothing.
//! What every state holds: an input never panics, every piece of work it asks for is one the
//! performer carries out, no work that stops, closes, removes or spends is asked but on its
//! confirmation, its screen draws on Markdown and HTML, and where its trail names a run,
//! under any stage opened over the run's, it follows the run it names last. Over each state
//! the palette is opened and every row of each palette the walk meets is taken, and help is
//! opened over each legend it meets, holding the same (`dialogs`); and where nothing is typed
//! and no prompt stands, `n` opens a new run and `q` goes down to the field (`everywhere`);
//! and a screen that shows work under way waits on that work (`under_way`).
//! Once the walk ends it has shown every screen, scrolled every page and met a palette
//! offering every command required of the place it opens the application in (`required`). A
//! state that breaks one is named with the inputs that reach it. Among the inputs is what a
//! terminal of a few rows laid out of the state's screen, so every page a stage shows
//! scrolls.
//!
//! The rules stand here, beside the walk, and not in a test of `yunta-ui`: each test that
//! walks holds them beside a terminal's layout, so the states are reached once for both.

pub(crate) mod dialogs;
mod everywhere;
mod required;
mod under_way;

use std::collections::HashSet;
use std::panic::{catch_unwind, AssertUnwindSafe};

use surco::components::{Screen, Sight};
use surco::surface::{Html, Markdown};
use yunta_core::RunId;
use yunta_ui::{Input, ItsRun, Request, State};

use super::{Checks, Reached};
use crate::recorded::Recordings;
use dialogs::nothing_unconfirmed;
use everywhere::keys_everywhere_hold;
use required::{MUST_OFFER, MUST_REACH, MUST_SCROLL};
use under_way::under_way_waited_on;

/// What every piece of work under way remarks, in the walk.
const REMARKED: &str = "the work under way remarks this as it works";

/// What the interface holds over the walk, and the screens it has yet to show: the
/// recordings its work is answered from, the runs of the walk's home, which a trail names
/// by their handles, each palette taken row by row by its rows, and each help opened
/// by the keys it lists. Not a terminal's layout, which each test that walks holds beside it.
pub struct InterfaceChecks<'r> {
    recordings: &'r Recordings,
    runs: Vec<RunId>,
    unreached: Vec<(&'static str, &'static str)>,
    unscrolled: Vec<(&'static str, &'static str)>,
    palettes: HashSet<u64>,
    unoffered: Vec<(&'static str, &'static str)>,
    helps: HashSet<u64>,
}

impl<'r> InterfaceChecks<'r> {
    /// Checks that have met nothing, with every screen the walk must reach yet to show, every
    /// page it must scroll yet to scroll and every command a palette must offer yet to be
    /// offered, as required of the place `recordings` were made for, over `runs`, the runs of
    /// the walk's home, its work answered from `recordings`.
    pub fn new(recordings: &'r Recordings, runs: Vec<RunId>) -> Self {
        let opened_in = recordings.opened_in();
        InterfaceChecks {
            recordings,
            runs,
            unreached: required::of(&MUST_REACH, opened_in),
            unscrolled: required::of(&MUST_SCROLL, opened_in),
            palettes: HashSet::new(),
            unoffered: required::of(&MUST_OFFER, opened_in),
            helps: HashSet::new(),
        }
    }

    /// How many palettes the walk met and took row by row, each told apart by its rows.
    pub fn palettes_taken(&self) -> usize {
        self.palettes.len()
    }

    /// How many helps the walk opened, each over a legend told apart by its keys, and at the
    /// field by what it is asked to show.
    pub fn helps_opened(&self) -> usize {
        self.helps.len()
    }

    /// Holds what the walk, once it ends, must have met: every screen it must reach shown,
    /// every command a palette must offer offered, and every page it must scroll scrolled;
    /// panics naming what it never met.
    pub fn met_all_it_must(&self) {
        assert!(
            self.unreached.is_empty(),
            "the walk never reaches {:?}",
            self.unreached
                .iter()
                .map(|(_, what)| what)
                .collect::<Vec<_>>()
        );
        assert!(
            self.unoffered.is_empty(),
            "no palette the walk met offers {:?}",
            self.unoffered
        );
        assert!(
            self.unscrolled.is_empty(),
            "the walk never scrolls {:?}",
            self.unscrolled
                .iter()
                .map(|(_, what)| what)
                .collect::<Vec<_>>()
        );
    }
}

impl Checks for InterfaceChecks<'_> {
    fn reached(&mut self, state: &State, markdown: &str, reached: &Reached<'_>) {
        let html = catch_unwind(AssertUnwindSafe(|| {
            Html.screen(&state.screen(&Html.look()))
        }));
        if html.is_err() {
            panic!(
                "its screen panicked as HTML draws it, reached by:\n{}",
                reached.inputs()
            );
        }
        self.unreached
            .retain(|(shown, _)| !markdown.contains(shown));
        let screen = state.screen(&Markdown.look());
        if let Some(page) = scrolled(&screen, state) {
            self.unscrolled.retain(|(at, _)| *at != page);
        }
        follows_the_run_it_names(state, &screen.trail, &self.runs, reached);
        keys_everywhere_hold(state, &screen, reached);
        under_way_waited_on(state, reached);
        self.palette_taken(state, reached);
        self.help_taken(state, &screen, reached);
        remarks_hold(state, reached);
    }

    fn handed(&mut self, from: &State, input: &Input, asked: &[Request], reached: &Reached<'_>) {
        nothing_unconfirmed(asked, from, input, reached);
    }
}

/// Where the page `screen`, `state`'s, shows scrolled past its first line stands: the last
/// place on the trail, by its last word where a page about a run or a workflow names it
/// before its own, or the run's handle before it where that place is a node of the run in
/// view, which a run's screen names after the run; none where nothing was scrolled, or where
/// the main region reads at its end. A region beside the main one is a list that follows its
/// pointer, which no key scrolls.
fn scrolled<'s>(screen: &'s Screen, state: &State) -> Option<&'s str> {
    if screen.main.sight == Sight::at_the_end() || screen.main.sight.top == 0 {
        return None;
    }
    let in_view = state.followed_runs().in_view.as_ref();
    let of_the_run = |place: &String| {
        in_view.is_some_and(|in_view| {
            let mut nodes = in_view.run.manifest().workflow.iter_nodes();
            nodes.any(|node| node.id.as_str() == place)
        })
    };
    match screen.trail.as_slice() {
        [.., run, node] if of_the_run(node) => Some(run.as_str()),
        [.., last] => last.rsplit(' ').next(),
        [] => None,
    }
}

/// Where `trail`, `state`'s, reached as `reached` says, names one of `runs` by its handle, a
/// place of its own or the first word of a page about the run (`Q78GRR stats`), the run it
/// names last is the one the stage the person is at stands to as it says
/// ([`ItsRun`]): a stage that shows a run as it moves, the run's screen, its numbers, its
/// whole chronicle, under the palette and help too, names the run the state follows, so
/// what it shows is what the run comes to, a child shown in its parent's place named after
/// the parent and the node that bore it, and followed; a stage that holds what was written
/// for a run names that run still where a successor took its place under it. The graph over
/// a run names its workflow, not the run.
fn follows_the_run_it_names(
    state: &State,
    trail: &[String],
    runs: &[RunId],
    reached: &Reached<'_>,
) {
    let named = trail.iter().rev().find_map(|place| {
        let first = place.split(' ').next()?;
        runs.iter()
            .any(|run| run.handle() == first)
            .then_some(first)
    });
    let Some(handle) = named else {
        return;
    };
    let (its, stands) = match state.its_run() {
        Some(ItsRun::WroteFor(run)) => (Some(run), "holds what was written for"),
        Some(ItsRun::Shows(_)) | None => (state.followed().run, "follows"),
    };
    assert!(
        its.as_ref().is_some_and(|run| run.handle() == handle),
        "the trail names the run {handle} and the stage {stands} {its:?}, reached by:\n{}",
        reached.inputs()
    );
}

/// A remark of each piece of work `state`, reached as `reached` says, waits on, handed to
/// a copy of it: it never panics and asks nothing, whichever stage stands. Not walked on:
/// a stage that keeps what work remarks keeps every remark, so the states it makes never
/// end.
fn remarks_hold(state: &State, reached: &Reached<'_>) {
    for (ticket, operation) in state.waiting_on() {
        let remarking = reached.then(format!("a remark of {operation:?}"));
        let mut remarked = state.clone();
        let said = REMARKED.to_string();
        let remark = Input::Remark(ticket, yunta_api::Remark::Unstopped { said });
        let asked = catch_unwind(AssertUnwindSafe(|| remarked.update(remark)))
            .unwrap_or_else(|_| panic!("a remark panicked, after:\n{}", remarking.inputs()));
        assert!(
            asked.is_empty(),
            "a remark asked {asked:?}, after:\n{}",
            remarking.inputs()
        );
    }
}
