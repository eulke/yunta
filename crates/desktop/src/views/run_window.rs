//! The window of a run: what it did and said, the box to write to it, and what opens beside them.
//!
//! [`yunta_render::run_window::RunWindow`] decides what the window holds, sends and says, and
//! [`crate::run_window`] keeps one for each run, with what a person opened in it. This view paints
//! that and turns presses and keys into its [`Action`]s. It keeps only what another window of the
//! same run would not share: where each column is scrolled to, what is selected, which control has
//! the focus and what hangs open over the page.
//!
//! The thread, the evidence and the side chat are three columns of rows. [`thread`], [`evidence`]
//! and [`side_chat`] write the rows from what the model holds, [`paint`] paints the ones on show,
//! and [`roll`] keeps each column where the person put it. Nothing is written again until what it
//! is written from moves, see [`Written`].
//!
//! [`header`], [`usage`], [`writing`], [`leeway`], [`going_on`] and [`confirming`] paint what does
//! not scroll.
//! [`keys`] holds every key and the way Tab goes, which has to cross rows that are not painted.
//!
//! The model asks for the focus with a count that grows, see [`Goal`]. The view moves its focus
//! once per count, after the frame that paints what the focus goes to.

mod amounts;
mod choose;
mod confirming;
mod evidence;
mod fields;
mod going_on;
mod header;
mod keys;
mod leeway;
mod paint;
mod pane;
mod piece;
mod plan;
mod pointing;
mod reading;
mod record;
mod relays;
mod roll;
mod side_chat;
mod text;
mod thread;
mod usage;
mod writing;

pub use keys::Key;
pub use pane::{hands_to_the_run, RunPane};

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    canvas, div, list, prelude::*, AnyElement, App, Bounds, ClipboardItem, Context, Div, Entity,
    FocusHandle, FontWeight, Pixels, Render, Role, ScrollHandle, SharedString, Stateful, Task,
    Window,
};
use jiff::tz::TimeZone;
use yunta_domain::id::RunId;
use yunta_protocol::thread::ThreadEntry;
use yunta_render::run_window::record::ReceiptStanding;
use yunta_render::run_window::{reading_says, Action, Asks, ChatAct, Focus, Quoting, WritingBox};

use super::arrival::{is_arriving, way_gone, KeptParts};
use super::components::{pane_width, Icon};
use super::model_picker::ModelPanel;
use super::picker::{focus_ring, PanelLeft};
use crate::connection::DaemonConnection;
use crate::run_window::{Evidence, Goal, Pointed, Reading, RecordSection, RunScreen};
use crate::theme::{eased, DesktopTheme};
use crate::windows::bring_main_window_forward;
use crate::workspace::{DesktopStore, DiffViewMode, FactorySection, StatusNotice, WindowOrigin};
use choose::{OpenList, Value};
use confirming::Signing;
use fields::{Field, TextField};
use pane::Around;
use piece::{Does, Piece};
use pointing::{Lit, Pointing};
use reading::{Aim, Cards};
use record::Narrowed;
use relays::{Relays, Showed};
use roll::{Roll, Row};
use text::{with_code, Selection, Words};
use thread::talk::{part_of_a_text, Talks};
use thread::Cases;

/// Under this much width the evidence and the side chat do not fit beside the thread, in pixels
/// of the design, before the zoom.
const EVIDENCE_BESIDE: f32 = 900.;

/// What the evidence takes of the window beside the thread. A line of code of eighty letters fits
/// in it on a laptop.
const EVIDENCE_SHARE: f32 = 0.46;

/// Under this much width the side chat takes the whole window.
const ONE_AT_A_TIME: f32 = 680.;

/// What the side chat takes of the window, inside [`CHAT_LEAST`] and [`CHAT_MOST`].
const CHAT_SHARE: f32 = 0.44;

/// The least width that reads an answer without breaking every line.
const CHAT_LEAST: f32 = 300.;

/// An answer in a wider column is harder to read and takes room from the thread.
const CHAT_MOST: f32 = 380.;

/// Under this much width the meter of the run leaves no room beside it for what the run is doing,
/// so both take a line under the buttons.
const ONE_LINE_HEADER: f32 = 640.;

/// Under this much width the talk of the window goes closer to its edges.
const NARROW_TALK: f32 = 520.;

/// Under this height the header, the evidence or the thread, and the box do not all fit: the header
/// gives way. A box that asks something and has its buttons takes about 200 of it.
const SHORT: f32 = 560.;

/// The height the evidence keeps over the thread: its title and about nine lines, enough to read a
/// task and choose a line of it. The box gives way in what scrolls inside it.
const EVIDENCE_LEAST: f32 = 240.;

/// The height the thread keeps while the run asks questions: a question and its answers, because
/// they are answered in the thread. Any other box is read whole before what led to it.
const THREAD_LEAST: f32 = 96.;

/// The least width of the evidence where the two sides of a change both read.
const SPLIT_FITS: f32 = 640.;

/// How long the entry a person was taken to stays marked.
const MARK: Duration = Duration::from_millis(1400);

/// How much of that it is marked whole, before it fades.
const MARK_HOLDS: f32 = 0.45;

/// How long something that comes takes to show: enough to see that it came.
const ARRIVAL: Duration = Duration::from_millis(220);

/// How far under its place it starts.
const ARRIVAL_RISE: f32 = 8.;

/// How long a button says `Copied`.
const COPIED: Duration = Duration::from_secs(2);

/// The handles kept for the controls that were painted. Past this many, the ones without the
/// focus are made again when they are painted.
const MOST_HANDLES: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Thread,
    Evidence,
    Chat,
}

/// Where something that opens beside the thread lies.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Lies {
    Closed,
    /// Beside the thread, this wide.
    Beside(f32),
    Over,
}

/// How the window shares its width, in pixels of the design.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Shares {
    /// What the header, the thread and the box have.
    talk: f32,
    evidence: Lies,
    chat: Lies,
}

impl Shares {
    /// The evidence gives way to the side chat: both beside the thread leave it no room, and over
    /// it the box stays in sight. In a `short` window a narrow talk breaks in more lines than show,
    /// so the side chat takes it whole.
    fn of(pane: f32, short: bool, evidence: bool, chat: bool) -> Self {
        let width = (pane * CHAT_SHARE).clamp(CHAT_LEAST, CHAT_MOST);
        let chat = match chat {
            false => Lies::Closed,
            true if pane < ONE_AT_A_TIME => Lies::Over,
            true if short && pane - width < NARROW_TALK => Lies::Over,
            true => Lies::Beside(width),
        };
        let evidence = match evidence {
            false => Lies::Closed,
            true if pane >= EVIDENCE_BESIDE && chat == Lies::Closed => {
                Lies::Beside(pane * EVIDENCE_SHARE)
            }
            true => Lies::Over,
        };
        let taken = [evidence, chat].into_iter().map(|side| match side {
            Lies::Beside(width) => width,
            Lies::Closed | Lies::Over => 0.,
        });
        Self {
            talk: pane - taken.sum::<f32>(),
            evidence,
            chat,
        }
    }

    const fn evidence_width(self) -> f32 {
        match self.evidence {
            Lies::Beside(width) => width,
            Lies::Closed | Lies::Over => self.talk,
        }
    }
}

/// What the rows on show were written from. They are written again when it is another.
#[derive(Clone, PartialEq)]
struct Written {
    revision: u64,
    voices: u64,
    quoting: Option<Quoting>,
    cases: Cases,
    evidence: Option<Evidence>,
    split: bool,
    narrow: Narrowed,
    receipt: ReceiptStanding,
    copied: Option<String>,
}

/// The window as it was painted, in pixels of the screen.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Measured {
    /// The width it was expected to have.
    expected: f32,
    width: f32,
    height: f32,
}

pub struct RunWindowView {
    run: RunId,
    origin: WindowOrigin,
    store: Entity<DesktopStore>,
    connection: Entity<DaemonConnection>,
    kept: KeptFrom,

    /// The window of the app around it.
    around: FocusHandle,
    /// The window around its controls. It has the focus while none of them does, so its keys work.
    focus: FocusHandle,
    thread_focus: FocusHandle,
    evidence_focus: FocusHandle,
    chat_focus: FocusHandle,
    handles: BTreeMap<SharedString, FocusHandle>,
    /// The person comes to the window: nobody painted it since they were elsewhere.
    comes: bool,
    /// The count of the last goal followed.
    followed: Option<u64>,
    /// The same for the last time the thread went to its end.
    ended: Option<u64>,
    /// The thread was not on show since the person came: it starts where the run needs them.
    starts: bool,
    /// The link the person left by for Settings. Who comes back from there finds the window as it
    /// was, and not where the run needs them.
    left_by: Option<SharedString>,
    /// A row that opened in place, until it shows whole.
    grown: Option<SharedString>,
    /// Where to go once its rows are written.
    goes_to: Option<Aim>,
    /// The control the evidence was opened from.
    opener: Option<SharedString>,
    /// The tab of the record that was pressed, until its section shows.
    tab: Option<RecordSection>,

    thread: Roll<Piece>,
    evidence: Roll<Piece>,
    chat: Roll<Piece>,
    written: Option<Written>,
    measured: Rc<Cell<Option<Measured>>>,
    shares: Shares,
    short: bool,
    zoom: f32,
    talks: Talks,
    codes: evidence::Codes,
    images: paint::Images,
    lines: record::Lines,
    narrow: Narrowed,
    /// The evidence on show has lines the arrows walk.
    reads_code: bool,
    /// The name of the evidence on show.
    page: SharedString,
    /// The rows of the thread that ask a question.
    questions: Vec<usize>,
    holds_the_question: Rc<Cell<bool>>,

    texts: Vec<TextField>,
    /// How tall the box is while a person writes in it.
    box_height: Rc<Cell<Pixels>>,
    list: Option<OpenList>,
    leeway: leeway::Leeway,
    rail: header::Rail,
    /// Where the card of what the run used is read.
    usage_scroll: ScrollHandle,
    models: ModelPanel,
    models_left: PanelLeft,
    signing: Option<Signing>,
    /// The last amount somebody raised a limit by moved a bar.
    grants_show_a_bar: bool,
    selection: Option<Selection>,

    cards: Cards,
    /// The case of each screen of a plan that a person chose to see.
    cases: Cases,
    pointing: Pointing,
    marked: Option<(Aim, Instant)>,
    arrived: BTreeMap<SharedString, Instant>,
    relays: Relays,
    copied: Option<(String, Instant)>,
    waits: Waits,
}

/// Where the parts of the New run screen of this pane were last painted.
type KeptFrom = Entity<super::new_run::NewRunView>;

/// The timers of the window, each of which paints it again.
#[derive(Default)]
struct Waits {
    copied: Option<Task<()>>,
    arming: Option<Task<()>>,
}

impl RunWindowView {
    fn new(
        run: RunId,
        around: Around,
        store: Entity<DesktopStore>,
        connection: Entity<DaemonConnection>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let theme = store.read(cx).theme;
        cx.observe(&store, |view, store, cx| {
            let shown = store.read(cx).runs_shown_in(view.origin);
            view.comes |= !shown.contains(&view.run);
            cx.notify();
        })
        .detach();
        let region = || cx.focus_handle().tab_stop(true);
        let (thread_focus, evidence_focus, chat_focus) = (region(), region(), region());
        let holds_the_question = Rc::new(Cell::new(true));
        let chat = Roll::new(false);
        let holds = Rc::clone(&holds_the_question);
        chat.list
            .set_scroll_handler(move |_, _, _| holds.set(false));
        let (thread, cards) = (Roll::new(true), Cards::default());
        let lets_go = cards.lets_go();
        (thread.list).set_scroll_handler(move |_, _, _| lets_go());
        Self {
            run,
            origin: around.origin,
            store,
            connection,
            kept: around.new_run,
            around: around.focus,
            focus: cx.focus_handle(),
            thread_focus,
            evidence_focus,
            chat_focus,
            handles: BTreeMap::new(),
            comes: true,
            followed: None,
            ended: None,
            starts: true,
            left_by: None,
            grown: None,
            goes_to: None,
            opener: None,
            tab: None,
            thread,
            evidence: Roll::new(false),
            chat,
            written: None,
            measured: Rc::default(),
            shares: Shares::of(EVIDENCE_BESIDE, false, false, false),
            short: false,
            zoom: 1.,
            talks: Talks::default(),
            codes: evidence::Codes::default(),
            images: paint::Images::default(),
            lines: record::Lines::default(),
            narrow: Narrowed::default(),
            reads_code: false,
            page: SharedString::default(),
            questions: Vec::new(),
            holds_the_question,
            texts: Vec::new(),
            box_height: Rc::default(),
            list: None,
            leeway: leeway::Leeway::default(),
            rail: header::Rail::default(),
            usage_scroll: ScrollHandle::new(),
            models: ModelPanel::new(theme, window, cx),
            models_left: PanelLeft::default(),
            signing: None,
            grants_show_a_bar: true,
            selection: None,
            cards,
            cases: Cases::default(),
            pointing: Pointing::default(),
            marked: None,
            arrived: BTreeMap::new(),
            relays: Relays::default(),
            copied: None,
            waits: Waits::default(),
        }
    }

    #[must_use]
    pub const fn run(&self) -> &RunId {
        &self.run
    }

    fn theme(&self, cx: &App) -> DesktopTheme {
        self.store.read(cx).theme
    }

    fn screen<'a>(&self, cx: &'a App) -> Option<&'a RunScreen> {
        self.store.read(cx).run_screen(&self.run)
    }

    fn entries<'a>(&self, cx: &'a App) -> &'a [ThreadEntry] {
        self.screen(cx).map_or(&[], RunScreen::entries)
    }

    const fn roll(&self, side: Side) -> &Roll<Piece> {
        match side {
            Side::Thread => &self.thread,
            Side::Evidence => &self.evidence,
            Side::Chat => &self.chat,
        }
    }

    /// The air at each side of a column, in pixels of the design.
    fn gutter(&self, side: Side) -> f32 {
        match side {
            Side::Thread if self.shares.talk < NARROW_TALK => 14.,
            Side::Thread => 20.,
            Side::Evidence | Side::Chat => 16.,
        }
    }

    /// The focus of the control `id`, the same one from paint to paint.
    fn handle(&mut self, id: &SharedString, cx: &Context<Self>) -> FocusHandle {
        self.handles
            .entry(id.clone())
            .or_insert_with(|| cx.focus_handle().tab_stop(true))
            .clone()
    }

    // What a person does.

    fn act(&self, action: Action, cx: &mut Context<Self>) {
        let run = self.run.clone();
        self.connection.update(cx, |connection, cx| {
            connection.act_on_run(&run, action, cx);
        });
    }

    fn does(&mut self, does: &Does, window: &mut Window, cx: &mut Context<Self>) {
        match does {
            Does::Act(action) => {
                let to_the_box = matches!(
                    action,
                    Action::Quote(_) | Action::GoTo(_) | Action::TakeBack(_)
                );
                if to_the_box {
                    self.uncover_the_box(cx);
                }
                self.act(action.clone(), cx);
            }
            Does::ShowTheRest { row, first } => {
                self.turn_row(row, true, cx);
                self.handle(first, cx).focus(window, cx);
            }
            Does::Turn { row, open } => {
                if !open && self.went_past(row) {
                    // It closes over the person, who stays at its line.
                    self.goes_to = Some(Aim::Entry(row.clone()));
                }
                self.turn_row(row, *open, cx);
            }
            Does::Show(evidence, at) => self.show(evidence.clone(), at.clone(), window, cx),
            Does::Section(section) => self.turn_to(*section, cx),
            Does::Point(at) => self.point(at.clone(), cx),
            Does::GoTo(entry) => self.go_to(entry.clone(), cx),
            Does::GoToPart(part) => self.go_to_part(part.clone(), cx),
            Does::Place { of, place, asks } => {
                let mut place = place.clone();
                if let Some(words) = self.selected_in(of) {
                    place.words = words;
                }
                self.selection = None;
                if *asks {
                    self.act(Action::Chat(ChatAct::About(place)), cx);
                } else {
                    self.uncover_the_box(cx);
                    self.act(Action::Quote(place), cx);
                }
            }
            Does::ShowCase { entry, block, case } => {
                let of = (entry.clone(), block.clone());
                self.cases.insert(of, case.clone());
                cx.notify();
            }
            Does::OpenRun(run) => {
                let run = run.clone();
                self.connection.update(cx, |connection, cx| {
                    connection.open_run(&run, None, None, cx);
                });
            }
            Does::Browse(address) => cx.open_url(address),
            Does::Copy(words) => self.copy_with_a_word(words.clone(), cx),
            Does::ReadAgain => {
                let run = self.run.clone();
                self.connection.update(cx, |connection, cx| {
                    connection.read_run_evidence_again(&run, cx);
                });
            }
            Does::RetryThread => {
                if self.store.read(cx).online() {
                    self.act(Action::Open, cx);
                } else {
                    self.connection
                        .update(cx, |connection, cx| connection.refresh_all(cx));
                }
            }
            Does::EarlierEvents => {
                let run = self.run.clone();
                self.connection.update(cx, |connection, cx| {
                    connection.read_earlier_events(&run, cx);
                });
            }
            Does::VerifyReceipt => self.verify_receipt(cx),
            Does::SaveReceipt(json) => self.save_receipt(json.clone(), cx),
            Does::OpenInEditor(path) => self.open_in_editor(Some(path), cx),
            Does::OpenWorkflow => self.open_workflow(cx),
            Does::CompareInHealth => self.connection.update(cx, |connection, cx| {
                connection.open_section(FactorySection::Health, cx);
            }),
            Does::Narrow(narrow) => {
                self.narrow = narrow.clone();
                cx.notify();
            }
            Does::ChooseWhoTakesOver { runner, from } => {
                self.choose_who_takes_over(runner, from, cx)
            }
        }
    }

    /// Settings are in the main window, which comes forward when this is another one.
    fn choose_who_takes_over(&mut self, runner: &str, from: &SharedString, cx: &mut Context<Self>) {
        if self.origin == WindowOrigin::Main {
            self.thread.list.pause_following_tail();
            self.left_by = Some(from.clone());
        }
        let (run, runner) = (self.run.clone(), runner.to_owned());
        self.connection.update(cx, |connection, cx| {
            connection.open_fallbacks(&run, runner, cx);
        });
        bring_main_window_forward(cx);
    }

    /// Opens or closes a row. It stays under the hand that pressed it: what it opens goes below,
    /// and a column that followed its end stops.
    fn turn_row(&mut self, row: &SharedString, open: bool, cx: &mut Context<Self>) {
        self.thread.list.pause_following_tail();
        let mut sides = [Side::Thread, Side::Evidence].into_iter();
        let grows = sides.any(|side| {
            let held = self.roll(side).rows().iter().find(|held| held.key == *row);
            held.is_some_and(|held| matches!(&*held.piece, Piece::Relay { .. }))
        });
        self.grown = (open && grows).then(|| row.clone());
        let run = self.run.clone();
        self.connection.update(cx, |connection, cx| {
            connection.turn_run_row(&run, row, open, cx);
        });
    }

    fn show(
        &mut self,
        evidence: Evidence,
        at: Option<Pointed>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let from = self.focused_control(window);
        if let Some(from) = from.filter(|id| !self.evidence.has_control(id)) {
            self.opener = Some(from);
        }
        if self.shares.chat == Lies::Over {
            self.close_chat(cx);
        }
        self.show_evidence(Some(evidence), at, cx);
    }

    fn show_evidence(
        &self,
        evidence: Option<Evidence>,
        at: Option<Pointed>,
        cx: &mut Context<Self>,
    ) {
        let run = self.run.clone();
        self.connection.update(cx, |connection, cx| {
            connection.show_run_evidence(&run, evidence, at, cx);
        });
    }

    /// Shows `section` of the record, with the person at its tab.
    fn turn_to(&mut self, section: RecordSection, cx: &mut Context<Self>) {
        self.tab = Some(section);
        self.show_evidence(Some(Evidence::Record(section)), None, cx);
    }

    fn close_evidence(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.list = None;
        self.show_evidence(None, None, cx);
        let opener = self.opener.take();
        let row = opener.as_ref().and_then(|id| self.thread.row_of(id));
        if let Some(row) = row {
            self.thread.reveal(row);
        }
        match opener {
            Some(opener) => self.handle(&opener, cx).focus(window, cx),
            None => self.focus.focus(window, cx),
        }
    }

    fn close_chat(&self, cx: &mut Context<Self>) {
        self.act(Action::Chat(ChatAct::Close), cx);
    }

    fn point(&self, at: Option<Pointed>, cx: &mut Context<Self>) {
        let run = self.run.clone();
        self.connection.update(cx, |connection, cx| {
            connection.point_in_run(&run, at, cx);
        });
    }

    /// On a narrow window the side chat lies over the box.
    fn uncover_the_box(&self, cx: &mut Context<Self>) {
        if self.shares.chat == Lies::Over {
            self.close_chat(cx);
        }
    }

    /// On a narrow window the side chat and the evidence lie over the thread.
    fn uncover_the_thread(&self, cx: &mut Context<Self>) {
        self.uncover_the_box(cx);
        if self.shares.evidence == Lies::Over {
            self.show_evidence(None, None, cx);
        }
    }

    /// Takes the person to a row of the thread, open if it is a step, also where another holds it.
    fn go_to(&mut self, entry: SharedString, cx: &mut Context<Self>) {
        self.uncover_the_thread(cx);
        let run = self.run.clone();
        self.connection.update(cx, |connection, cx| {
            connection.bring_run_row(&run, &entry, cx);
        });
        self.goes_to = Some(Aim::Entry(entry));
        cx.notify();
    }

    /// Copies `words` and says so for a moment on the button that did it.
    fn copy_with_a_word(&mut self, words: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(words.clone()));
        self.copied = Some((words, cx.background_executor().now()));
        self.waits.copied = Some(cx.spawn(async move |view, cx| {
            cx.background_executor().timer(COPIED).await;
            // best-effort: a window that closed says nothing.
            let _ = view.update(cx, |view, cx| {
                view.copied = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub fn verify_receipt(&self, cx: &mut Context<Self>) {
        let run = self.run.clone();
        self.connection
            .update(cx, |connection, cx| connection.verify_receipt(run, cx));
    }

    fn save_receipt(&self, json: String, cx: &mut Context<Self>) {
        let folders = directories::UserDirs::new();
        let folder = folders.map(|folders| {
            let downloads = folders.download_dir();
            downloads.unwrap_or(folders.home_dir()).to_path_buf()
        });
        let name = format!("yunta-receipt-{}.json", self.run.short_id());
        let place = cx.prompt_for_new_path(&folder.unwrap_or_default(), Some(&name));
        let store = self.store.clone();
        cx.spawn(async move |_, cx| {
            // The person closed the panel, or the system has none to show.
            let Ok(Ok(Some(path))) = place.await else {
                return;
            };
            let wrote = cx
                .background_spawn(async move {
                    // blocking: one small file, on a thread that paints nothing.
                    std::fs::write(&path, json).map_err(|error| (path, error))
                })
                .await;
            if let Err((path, error)) = wrote {
                eprintln!(
                    "yunta-desktop: failed to write receipt file {}: {error}",
                    path.display()
                );
                store.update(cx, |s, cx| {
                    s.status_notice = Some(StatusNotice {
                        message: format!(
                            "Could not write receipt file to {}. Check permissions and disk space.",
                            path.display()
                        ),
                        is_error: true,
                    });
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Opens `path` of the run's worktree in the editor of the machine, at the line pointed at, or
    /// the worktree itself.
    fn open_in_editor(&self, path: Option<&str>, cx: &mut Context<Self>) {
        let s = self.store.read(cx);
        let tree = s.local_worktree_for_run(&self.run);
        let pointed = s.run_screen(&self.run).and_then(RunScreen::pointed);
        let line = pointed
            .filter(|pointed| path.is_some() && !pointed.removed)
            .and_then(|pointed| pointed.passage)
            .map(|passage| passage.start);
        let whole = match (&tree, path) {
            (Some(tree), Some(path)) => tree.join(path),
            (Some(tree), None) => tree.clone(),
            (None, Some(path)) => path.into(),
            (None, None) => return,
        };
        self.connection.update(cx, |connection, cx| {
            connection.open_local_file_in_worktree(whole, line, tree, cx);
        });
    }

    fn open_workflow(&self, cx: &mut Context<Self>) {
        let run = self.screen(cx).and_then(|screen| screen.window.run());
        let Some(workflow) = run.map(|run| run.workflow.clone()) else {
            return;
        };
        self.connection
            .update(cx, |connection, cx| connection.open_workflow(workflow, cx));
    }

    // Writing the rows.

    fn write(&mut self, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let s = store.read(cx);
        let Some(screen) = s.run_screen(&self.run) else {
            return;
        };
        let evidence = screen.evidence().cloned();
        let run = screen.window.run();
        let written = Written {
            revision: screen.revision(),
            voices: screen.voices_revision(),
            quoting: screen.window.quoting(),
            cases: self.cases.clone(),
            split: s.diff_mode == DiffViewMode::Split && self.shares.evidence_width() >= SPLIT_FITS,
            narrow: self.narrow.clone(),
            receipt: run.map_or(ReceiptStanding::NotVerified, |run| {
                s.inbox.receipt_of(run).0
            }),
            copied: self.copied.as_ref().map(|(words, _)| words.clone()),
            evidence,
        };
        let before = self.written.as_ref();
        if before == Some(&written) {
            return;
        }
        let another_page = before.is_none_or(|before| before.evidence != written.evidence);
        if another_page {
            self.codes.clear();
        }

        let had: BTreeSet<SharedString> = (self.thread.rows().iter())
            .map(|row| row.of.clone())
            .collect();
        let thread_showed = Showed::of(self.thread.rows());
        let page_showed = (!another_page).then(|| Showed::of(self.evidence.rows()));
        let quoting = written.quoting.as_ref();
        let rows = thread::rows(screen, quoting, &mut self.talks, &written.cases);
        self.thread.lay(rows, cx);
        let rows = self.thread.rows().iter().enumerate();
        self.questions = rows
            .filter(|(_, row)| matches!(&*row.piece, Piece::Question { .. }))
            .map(|(at, _)| at)
            .collect();
        if !self.starts {
            let now = cx.background_executor().now();
            for row in self.thread.rows() {
                if row.begins && !had.contains(&row.of) {
                    self.arrived.insert(row.of.clone(), now);
                }
            }
        }

        let page = match &written.evidence {
            Some(evidence) => {
                let mut desk = evidence::Desk {
                    store: s,
                    codes: &mut self.codes,
                    talks: &mut self.talks,
                    split: written.split,
                    lines: &mut self.lines,
                    narrow: &written.narrow,
                };
                evidence::rows(screen, evidence, quoting, &mut desk)
            }
            None => Vec::new(),
        };
        self.reads_code = page.iter().any(|row| row.piece.has_lines());
        let evidence = written.evidence.as_ref();
        self.page = evidence
            .map(|evidence| evidence::title(screen, evidence))
            .unwrap_or_default();
        self.pointing.beside =
            evidence.and_then(|evidence| Lit::beside(evidence, screen.entries()));
        self.evidence.lay(page, cx);
        if another_page {
            let pointed = screen.pointed();
            let at = pointed.and_then(|pointed| self.evidence.place_where(|p| p.is_at(pointed)));
            self.evidence.go_to(at.unwrap_or_default());
        }
        if !self.starts {
            let mut columns = vec![(thread_showed, self.thread.rows())];
            columns.extend(page_showed.map(|showed| (showed, self.evidence.rows())));
            let now = cx.background_executor().now();
            self.relays.come(&columns, screen, now);
        }
        self.relays.know(screen);

        let asked = side_chat::questions(self.chat.rows());
        let copied = written.copied.as_deref();
        self.chat.lay(side_chat::rows(screen, copied), cx);
        if side_chat::questions(self.chat.rows()) != asked {
            self.holds_the_question.set(true);
        }
        self.hold_the_question();

        self.talks
            .keep(|session| screen.listens_to().contains(session));
        self.written = Some(written);
    }

    /// The last question of the side chat rises to the top as its answer grows and stays there:
    /// an answer is read from its first line. A person who scrolls keeps the place they chose.
    fn hold_the_question(&self) {
        if !self.holds_the_question.get() {
            return;
        }
        let last = self.chat.rows().iter().rposition(|row| row.begins);
        self.chat.go_to(last.unwrap_or_default());
    }

    // Following.

    fn start(&mut self, cx: &App) {
        let starts = self.screen(cx).and_then(|screen| screen.window.starts_at());
        let Some(at) = starts.and_then(|entry| self.thread.first_of(entry)) else {
            return;
        };
        self.thread.go_to(at);
    }

    fn follow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(aim) = self.goes_to.take() {
            self.arrive_at(aim, window, cx);
        }
        let end = self.screen(cx).and_then(RunScreen::to_the_end);
        if end.is_some() && end != self.ended {
            self.ended = end;
            self.thread.go_to_the_end();
        }
        let goal = self.screen(cx).and_then(|screen| screen.goal().cloned());
        let Some((count, goal)) = goal else {
            return;
        };
        if self.followed == Some(count) {
            return;
        }
        self.followed = Some(count);
        let handle = match goal {
            Goal::Evidence => {
                self.list = None;
                match self.tab.take() {
                    Some(section) => self.handle(&record::tab(section), cx),
                    None => self.evidence_focus.clone(),
                }
            }
            Goal::Card(part) => {
                let view = cx.entity();
                // It changes what lies over the thread, which this paint already read.
                window.defer(cx, move |_, cx| {
                    view.update(cx, |view, cx| view.go_to_part(part, cx));
                });
                return;
            }
            Goal::Asked(focus) => self.handle_of(&focus, cx),
            Goal::Answered(focus) => {
                // Nobody who went on with something else loses their place to an answer.
                let free = window.focused(cx).is_none() || self.focus.is_focused(window);
                if !free && !self.is_in_the_box(window, cx) {
                    return;
                }
                self.handle_of(&focus, cx)
            }
        };
        window.defer(cx, move |window, cx| handle.focus(window, cx));
    }

    fn handle_of(&mut self, focus: &Focus, cx: &Context<Self>) -> FocusHandle {
        match focus {
            Focus::Text => self.text_focus(&Field::Text, cx),
            Focus::ChatText => self.text_focus(&Field::ChatText, cx),
            Focus::Confirmation => self.handle(&confirming::CONFIRMATION.into(), cx),
        }
    }

    fn arrive_at(&mut self, aim: Aim, window: &Window, cx: &mut Context<Self>) {
        let at = match &aim {
            Aim::Entry(entry) => self.thread.first_of(entry),
            Aim::Part(part) => self.row_of_part(part),
        };
        let Some(at) = at else {
            return;
        };
        match &aim {
            Aim::Entry(_) => self.thread.go_to(at),
            Aim::Part(part) => self.settle_on(part, at),
        }
        let rows = self.thread.rows().iter().skip(at);
        let control = (rows.take_while(|row| aim.holds(row)))
            .find_map(|row| row.controls.first())
            .cloned();
        self.marked = Some((aim, cx.background_executor().now()));
        let handle = match control {
            Some(control) => self.handle(&control, cx),
            None => self.thread_focus.clone(),
        };
        window.defer(cx, move |window, cx| handle.focus(window, cx));
    }

    // What moves.

    /// How strongly `row` is marked, while it is.
    fn marked_now(&self, side: Side, row: &Row<Piece>, cx: &App) -> Option<f32> {
        let (aim, since) = self.marked.as_ref()?;
        if side != Side::Thread || !aim.is_at(row) {
            return None;
        }
        let gone = (cx.background_executor().now())
            .duration_since(*since)
            .div_duration_f32(MARK);
        if gone >= 1. {
            return None;
        }
        let fades = (gone - MARK_HOLDS).max(0.) / (1. - MARK_HOLDS);
        Some(if cx.reduce_motion() { 1. } else { 1. - fades })
    }

    /// How much something that comes shows, and how far under its place it is.
    fn arrival_of(&self, side: Side, of: &SharedString, cx: &App) -> (f32, f32) {
        let since = self.arrived.get(of).filter(|_| side == Side::Thread);
        let Some(since) = since.filter(|_| !cx.reduce_motion()) else {
            return (1., 0.);
        };
        let gone = (cx.background_executor().now())
            .duration_since(*since)
            .div_duration_f32(ARRIVAL);
        if gone >= 1. {
            return (1., 0.);
        }
        let curve = self.theme(cx).tokens.motion.standard;
        let shows = eased(curve, gone);
        (shows, ARRIVAL_RISE * (1. - shows))
    }

    fn keep_moving(&mut self, window: &Window, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        self.arrived
            .retain(|_, since| now.duration_since(*since) < ARRIVAL);
        let marks = |(_, since): &(Aim, Instant)| now.duration_since(*since) < MARK;
        if !self.marked.as_ref().is_some_and(marks) {
            self.marked = None;
        }
        let relays_come = self.relays.go_on(now) && !cx.reduce_motion();
        if self.marked.is_some() || !self.arrived.is_empty() || relays_come {
            window.request_animation_frame();
        }
    }

    // The columns.

    fn is_on_show(&self, does: &Does, cx: &App) -> bool {
        match does {
            Does::Show(evidence, _) => {
                self.screen(cx).and_then(RunScreen::evidence) == Some(evidence)
            }
            _ => false,
        }
    }

    fn column(
        &self,
        side: Side,
        id: &'static str,
        role: Role,
        label: impl Into<SharedString>,
        focus: &FocusHandle,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let t = self.theme(cx);
        let rows =
            cx.processor(move |view: &mut Self, at, _: &mut Window, cx| view.row(side, at, cx));
        div()
            .id(id)
            .role(role)
            .aria_label(label)
            .debug_selector(move || id.to_string())
            .track_focus(focus)
            .tab_group()
            .size_full()
            .min_h_0()
            .focus_visible(|column| column.shadow(focus_ring(&t)))
            .relative()
            .child(self.roll(side).holds_its_height())
            .child(list(self.roll(side).list.clone(), rows).size_full())
            .children(self.shows_what_grew(side, cx))
            .children((side == Side::Thread).then(|| self.looks_at_what_shows(cx)))
    }

    /// What a relay says opens in its own row, so one at the edge of the column would open out of
    /// sight. It goes after the list, which gives the row its height.
    fn shows_what_grew(&self, side: Side, cx: &Context<Self>) -> Option<impl IntoElement> {
        let at = self.roll(side).row_of(self.grown.as_ref()?)?;
        let view = cx.entity().downgrade();
        let shows = move |_: Bounds<Pixels>, _: &mut Window, cx: &mut App| {
            cx.defer(move |cx| {
                // best-effort: a window that closed shows nothing.
                let _ = view.update(cx, |view, cx| {
                    view.grown = None;
                    view.roll(side).reveal(at);
                    cx.notify();
                });
            });
        };
        Some(canvas(shows, |_, (), _, _| {}).absolute())
    }

    /// The list learns that the person is back at its end while it is laid out, after the window
    /// told who reads it and counted what came. It goes after the list.
    fn hears_who_came_back(&self, cx: &Context<Self>) -> impl IntoElement {
        let list = self.thread.list.clone();
        let followed = list.is_following_tail();
        let view = cx.entity().downgrade();
        let hears = move |_: Bounds<Pixels>, _: &mut Window, cx: &mut App| {
            if list.is_following_tail() != followed {
                cx.defer(move |cx| {
                    // best-effort: a window that closed counts nothing.
                    let _ = view.update(cx, |_, cx| cx.notify());
                });
            }
        };
        canvas(hears, |_, (), _, _| {}).absolute()
    }

    fn thread(&mut self, t: &DesktopTheme, cx: &Context<Self>) -> Div {
        let fresh = self.thread.fresh();
        let column = self.column(
            Side::Thread,
            "run-thread",
            Role::Log,
            "What the run did",
            &self.thread_focus,
            cx,
        );
        let header = self.header_over_the_thread(t, cx);
        let mut middle = div()
            .relative()
            .size_full()
            .min_h_0()
            .child(column)
            .children(header)
            .child(self.hears_who_came_back(cx));
        if fresh > 0 {
            let words = SharedString::from(format!("{fresh} new"));
            let handle = self.handle(&"run-fresh".into(), cx);
            let pill = div()
                .id("run-fresh")
                .role(Role::Button)
                .aria_label(words.clone())
                .aria_description("Goes to the end of the thread")
                .debug_selector(|| "run-fresh".to_string())
                .track_focus(&handle)
                .occlude()
                .cursor_pointer()
                .flex()
                .items_center()
                .gap(t.scaled(6.))
                .h(t.scaled(30.))
                .px(t.scaled(12.))
                .rounded_full()
                .border_1()
                .border_color(t.border_default())
                .bg(t.surface_overlay())
                .shadow(t.shadow(t.tokens.shadows.md))
                .text_size(t.scaled(13.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(t.ink_primary())
                .hover(|pill| pill.bg(t.control_highlight()))
                .focus_visible(|pill| pill.shadow(focus_ring(t)))
                .on_click(cx.listener(|view, _, window, cx| {
                    view.thread.go_to_the_end();
                    // The button goes away with the click.
                    view.thread_focus.focus(window, cx);
                    cx.notify();
                }))
                .child(Icon::Down.draw(t, 14., t.ink_muted()))
                .child(words);
            middle = middle.child(
                div()
                    .absolute()
                    .bottom(t.scaled(10.))
                    .left_0()
                    .right_0()
                    .flex()
                    .justify_center()
                    .child(pill),
            );
        }
        middle
    }

    fn evidence_pane(&mut self, t: &DesktopTheme, cx: &mut Context<Self>) -> AnyElement {
        let shown = self.screen(cx).and_then(RunScreen::evidence).cloned();
        let Some(evidence) = shown else {
            return div().into_any_element();
        };
        let title = self.page.clone();
        let heard = Words::coded(&title).plain;
        let bar = match &evidence {
            Evidence::Record(section) => Some(self.record_bar(*section, t, cx)),
            _ => None,
        };
        let role = if self.reads_code {
            Role::ListBox
        } else {
            Role::Region
        };
        let body = self.column(
            Side::Evidence,
            "run-evidence",
            role,
            heard.clone(),
            &self.evidence_focus,
            cx,
        );
        div()
            .id("run-side")
            .role(Role::Complementary)
            .aria_label(heard)
            .debug_selector(|| "run-side".to_string())
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(t.surface_base())
            .child(self.side_header(title, "run-close-evidence", "Close", t, cx))
            .children(bar)
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }

    fn side_header(
        &mut self,
        title: impl Into<SharedString>,
        closes: &'static str,
        label: &'static str,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Div {
        let (title, painted) = with_code(&title.into(), t);
        let id = SharedString::from(closes);
        let handle = self.handle(&id, cx);
        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(t.scaled(12.))
            .min_h(t.scaled(46.))
            .pl(t.scaled(16.))
            .pr(t.scaled(8.))
            .py(t.scaled(6.))
            .border_b_1()
            .border_color(t.border_subtle())
            .child(
                div()
                    .id(SharedString::from(format!("{closes}-title")))
                    .role(Role::Heading)
                    .aria_level(2)
                    .aria_label(title.clone())
                    .flex_1()
                    .min_w_0()
                    .text_size(t.scaled(14.))
                    .line_height(t.scaled(20.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.ink_primary())
                    .child(painted),
            )
            .child(
                div()
                    .id(id)
                    .role(Role::Button)
                    .aria_label(label)
                    .aria_keyshortcuts("Escape")
                    .debug_selector(move || closes.to_string())
                    .track_focus(&handle)
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .h(t.scaled(34.))
                    .px(t.scaled(8.))
                    .rounded(t.scaled(6.))
                    .cursor_pointer()
                    .text_size(t.scaled(13.))
                    .text_color(t.ink_body())
                    .hover(|button| button.bg(t.control_highlight()))
                    .focus_visible(|button| button.shadow(focus_ring(t)))
                    .on_click(cx.listener(move |view, _, window, cx| {
                        if closes == "run-close-evidence" {
                            view.close_evidence(window, cx);
                        } else {
                            view.close_chat(cx);
                        }
                    }))
                    .child(label),
            )
    }

    fn record_bar(
        &mut self,
        section: RecordSection,
        t: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut tabs = div()
            .id("run-record-sections")
            .role(Role::TabList)
            .aria_label("Sections of the record")
            .flex()
            .flex_wrap()
            .gap(t.scaled(2.));
        for each in RecordSection::ALL {
            let here = each == section;
            let shows = Does::Section(each);
            let tab = self
                .control(&record::tab(each), Role::Tab, each.label(), &shows, t, cx)
                .aria_selected(here)
                .flex()
                .items_center()
                .h(t.scaled(30.))
                .px(t.scaled(9.))
                .rounded(t.scaled(6.))
                .text_size(t.scaled(13.))
                .map(|tab| {
                    if here {
                        tab.bg(t.control_selected())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.ink_primary())
                    } else {
                        tab.text_color(t.ink_muted())
                            .hover(|tab| tab.bg(t.control_highlight()))
                    }
                })
                .child(each.label());
            tabs = tabs.child(tab);
        }
        let filters = (section == RecordSection::Events).then(|| self.event_filters(t, cx));
        div()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap(t.scaled(8.))
            .px(t.scaled(12.))
            .py(t.scaled(8.))
            .border_b_1()
            .border_color(t.border_subtle())
            .child(tabs)
            .children(filters)
    }

    fn event_filters(&mut self, t: &DesktopTheme, cx: &Context<Self>) -> Div {
        let (steps, kinds) = self.screen(cx).map(record::filters).unwrap_or_default();
        let narrow = self.narrow.clone();
        let every = |all: &'static str, some: Vec<SharedString>| {
            let some = some.into_iter().map(|one| (one.clone(), Some(one)));
            [(all.into(), None)].into_iter().chain(some)
        };
        let steps = every("All steps", steps).map(|(label, step)| Value {
            label,
            picked: step == narrow.step,
            does: Does::Narrow(Narrowed {
                step,
                ..narrow.clone()
            }),
        });
        let kinds = every("All events", kinds).map(|(label, kind)| Value {
            label,
            picked: kind == narrow.kind,
            does: Does::Narrow(Narrowed {
                kind,
                ..narrow.clone()
            }),
        });
        let steps = self.select("run-events-step", "Step", steps.collect(), t, cx);
        let kinds = self.select("run-events-kind", "Event type", kinds.collect(), t, cx);
        div()
            .flex()
            .flex_wrap()
            .gap(t.scaled(8.))
            .child(steps)
            .child(kinds)
    }

    fn part_of_a_text(&self, text: &SharedString, part: usize) -> Option<SharedString> {
        let sides = [Side::Thread, Side::Evidence, Side::Chat].into_iter();
        let mut parts = sides.map(|side| part_of_a_text(self.roll(side).rows(), text, part));
        parts.find_map(|part| part)
    }

    /// Who opened the window from New run sees its box and its rail travel to their places here.
    fn way_gone(&self, t: &DesktopTheme, cx: &App) -> Option<f32> {
        way_gone(self.store.read(cx).became_run_at(&self.run), t, cx)
    }

    fn kept_parts<'a>(&self, cx: &'a App) -> &'a KeptParts {
        self.kept.read(cx).kept_parts()
    }

    /// How wide the window is, in pixels of the screen. What the store says is right as soon as a
    /// dock moves; what was painted is right about everything else.
    fn width(&self, window: &Window, cx: &App) -> f32 {
        let expected = pane_width(self.store.read(cx), self.origin, window);
        let measured = self.measured.get();
        let measured = measured.filter(|was| (was.expected - expected).abs() < 1.);
        measured.map_or(expected, |was| was.width)
    }

    fn measures_itself(&self, window: &Window, cx: &Context<Self>) -> impl IntoElement {
        let expected = pane_width(self.store.read(cx), self.origin, window);
        let used = self.width(window, cx);
        let (short, zoom) = (self.short, self.zoom);
        let measured = Rc::clone(&self.measured);
        let view = cx.entity().downgrade();
        let measures = move |bounds: Bounds<Pixels>, _: &mut Window, cx: &mut App| {
            let (width, height) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
            measured.set(Some(Measured {
                expected,
                width,
                height,
            }));
            if (width - used).abs() >= 1. || is_short(height, zoom) != short {
                cx.defer(move |cx| {
                    // best-effort: a window that closed shares nothing.
                    let _ = view.update(cx, |_, cx| cx.notify());
                });
            }
        };
        canvas(measures, |_, (), _, _| {}).absolute().size_full()
    }

    /// Whether the title stands over the thread, with what is wrong under it. In a short window what
    /// covers the thread takes its place.
    fn shows_its_title(&self) -> bool {
        !(self.short && self.shares.evidence == Lies::Over)
    }

    fn reading_the_run(&self, t: &DesktopTheme) -> Div {
        let says = SharedString::from(reading_says("the run"));
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .id("run-waits")
                    .role(Role::Status)
                    .aria_label(says.clone())
                    .text_size(t.scaled(13.))
                    .text_color(t.ink_muted())
                    .child(says),
            )
    }
}

/// Whether a window `height` pixels of the screen tall is a short one.
fn is_short(height: f32, zoom: f32) -> bool {
    height / zoom < SHORT
}

impl gpui::Focusable for RunWindowView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for RunWindowView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme(cx);
        let shown = self.screen(cx).map(|screen| {
            let now = self.store.read(cx).clock.now();
            (
                screen.window.header(now, &TimeZone::system()),
                screen.window.writing_box(now),
                screen.evidence().is_some(),
                screen.window.side_chat_is_open(),
            )
        });
        let confirms = matches!(shown, Some((_, WritingBox::Confirming(_), ..)));
        if !confirms {
            self.signing = None;
            self.waits.arming = None;
        }
        let page = self
            .keyed(confirms, cx)
            .size_full()
            .min_h_0()
            .flex()
            .overflow_hidden()
            .bg(t.surface_base())
            .text_color(t.ink_body())
            .text_size(t.scaled(14.))
            .line_height(t.scaled(21.));
        let Some((header, writing, evidence, chat)) = shown else {
            return page.child(self.reading_the_run(&t));
        };

        if self.handles.len() > MOST_HANDLES {
            self.handles.retain(|_, handle| handle.is_focused(window));
        }
        let height = (self.measured.get())
            .map_or(f32::from(window.viewport_size().height), |was| was.height);
        self.short = is_short(height, t.zoom);
        let width = self.width(window, cx) / t.zoom;
        self.shares = Shares::of(width, self.short, evidence, chat);
        let on = self.focused_control(window);
        let on = on.and_then(|on| self.thread.row(self.thread.row_of(&on)?));
        let reading = Reading {
            over_the_end: !self.thread.list.is_following_tail(),
            on: on.map(|row| row.of.to_string()),
        };
        let run = self.run.clone();
        self.store
            .update(cx, |s, _| s.reading_run_thread(&run, reading));
        if (self.zoom - t.zoom).abs() > f32::EPSILON {
            self.zoom = t.zoom;
            for side in [Side::Thread, Side::Evidence, Side::Chat] {
                self.roll(side).measure_again();
            }
        }
        let comes = std::mem::take(&mut self.comes);
        let back_to = self.left_by.take().filter(|_| comes);
        self.starts |= comes;
        self.write(cx);
        if self.starts && !self.entries(cx).is_empty() {
            self.starts = false;
            if back_to.is_none() {
                self.start(cx);
            }
        }
        self.hold_texts(&writing, &t, window, cx);
        if comes {
            // Who wrote the task of a run goes on in its box. Anyone else begins with its keys.
            let became = self.store.read(cx).became_run_at(&self.run);
            let begins = match (back_to, became.filter(|at| is_arriving(*at, cx))) {
                (Some(link), _) => self.handle(&link, cx),
                (None, Some(_)) => self.text_focus(&Field::Text, cx),
                (None, None) => self.focus.clone(),
            };
            window.defer(cx, move |window, cx| begins.focus(window, cx));
        } else if self.around.is_focused(window) {
            // Whoever comes back to a run finds its keys at work, wherever they pressed.
            let (around, inside) = (self.around.clone(), self.focus.clone());
            window.defer(cx, move |window, cx| {
                if around.is_focused(window) {
                    inside.focus(window, cx);
                }
            });
        }
        self.follow(window, cx);
        self.keep_moving(window, cx);
        self.looks_where_a_person_points(window);

        let gone = self.way_gone(&t, cx);
        let covers = self.shares.evidence == Lies::Over;
        let head =
            (self.shows_its_title()).then(|| self.header(header.as_ref(), gone, &t, window, cx));
        let untold = (header.as_ref()).and_then(|header| self.untold(header, &t, cx));
        let writes = untold.is_none() || !matches!(writing, WritingBox::Reading);
        let middle = if covers {
            div().size_full().child(self.evidence_pane(&t, cx))
        } else if let Some(untold) = untold {
            untold
        } else {
            self.thread(&t, cx).opacity(gone.unwrap_or(1.))
        };
        let least = match &writing {
            _ if covers => EVIDENCE_LEAST,
            WritingBox::Writing(writing) if writing.asks == Asks::Questions => THREAD_LEAST,
            _ => 0.,
        };
        // A thread nobody can tell has nothing to write about.
        let foot = writes.then(|| self.foot(&writing, gone, &t, window, cx));
        let talk = div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .children(head)
            .child(div().flex_1().min_h(t.scaled(least)).child(middle))
            .children(foot);
        let line = t.border_subtle();
        let beside = move |width: f32, side: AnyElement| {
            div()
                .flex_shrink_0()
                .h_full()
                .w(t.scaled(width))
                .border_l_1()
                .border_color(line)
                .child(side)
        };
        let page = page
            .child(self.measures_itself(window, cx))
            .children(self.relays.tells());
        let page = match self.shares.chat {
            Lies::Over => return page.child(self.side_chat(header.as_ref(), &t, window, cx)),
            _ => page.child(talk),
        };
        let page = match self.shares.evidence {
            Lies::Beside(width) => page.child(beside(width, self.evidence_pane(&t, cx))),
            _ => page,
        };
        match self.shares.chat {
            Lies::Beside(width) => page.child(beside(width, self.side_chat(None, &t, window, cx))),
            _ => page,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn beside(side: Lies) -> f32 {
        match side {
            Lies::Beside(width) => width.round(),
            Lies::Closed => 0.,
            Lies::Over => -1.,
        }
    }

    #[test]
    fn what_opens_stands_beside_the_thread_while_there_is_room() {
        let shares = |pane: f32, evidence: bool, chat: bool| {
            let shares = Shares::of(pane, false, evidence, chat);
            let sides = (beside(shares.evidence), beside(shares.chat));
            (shares.talk.round(), sides.0, sides.1)
        };
        assert_eq!(shares(1200., false, false), (1200., 0., 0.));
        assert_eq!(shares(1200., true, false), (648., 552., 0.));
        assert_eq!(shares(899., true, false), (899., -1., 0.));
        assert_eq!(shares(1200., false, true), (820., 0., 380.));
        assert_eq!(shares(1200., true, true), (820., -1., 380.));
        assert_eq!(shares(700., false, true), (392., 0., 308.));
        assert_eq!(shares(679., false, true), (679., 0., -1.));
    }

    #[test]
    fn a_short_window_shows_one_thing_whole_before_two_in_part() {
        let chat = |pane: f32| beside(Shares::of(pane, true, false, true).chat);
        assert_eq!(chat(728.), -1.);
        assert_eq!(chat(1200.), 380.);
    }
}
