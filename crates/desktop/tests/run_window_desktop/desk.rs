//! The app's main window on a [`ScriptDaemon`], and what a person does and finds in it. Nothing
//! here knows what a step of the script means.
//!
//! What the window says is read from its accessibility tree, so words nobody but the eye gets are
//! words these tests do not find.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    point, px, size, AnyWindowHandle, AppContext as _, Bounds, Entity, Focusable as _,
    KeyDownEvent, KeyUpEvent, Keystroke, Modifiers, Pixels, ScrollDelta, ScrollEvent,
    TestAppContext, VisualTestContext,
};
use serde_json::Value;
use yunta_desktop::clock::Clock;
use yunta_desktop::workspace::ConnectionState;
use yunta_desktop::{
    build_keybindings, DaemonConnection, DaemonOption, DaemonTarget, DesktopStore,
    DesktopTransport, FactorySection, MainWindow, PersistedWorkspaceGeometry,
};
use yunta_domain::id::{RunId, Timestamp};
use yunta_domain::spend::MeterLevel;

use crate::daemon::{daemon_option, ScriptDaemon, HOME, WORKSPACE};

/// What keeps a step from holding.
pub type Outcome<T = ()> = Result<T, String>;

/// Wide enough for the evidence to lie beside the thread.
pub const WIDE: f32 = 1_700.;

/// Tall enough for every row of the longest thread of the script: a row out of sight is not
/// painted.
pub const TALL: f32 = 4_000.;

/// A window a person has, which a long thread does not fit.
pub const SHORT: f32 = 620.;

/// The screen ticks once a second.
const TICK_MS: i64 = 1_000;

/// The longest wait that somebody sits through: over a minute they go and do something else, and
/// the machine sleeps.
const WATCHED_MS: i64 = 60_000;

/// How long the window and the daemon have to say they are connected.
const CONNECTS: Duration = Duration::from_secs(5);

/// The times the window and the daemon get to move before they are taken for stuck.
const MOST_TURNS: usize = 200;

/// How far one turn of the wheel scrolls: less than a list shows, so nothing is passed over.
const WHEEL: f32 = 60.;

/// The turns in a row nothing moves in before both are taken for done.
const STILL_TURNS: usize = 3;

/// A control or words the window paints, as someone who does not see it gets them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Painted {
    pub id: String,
    pub role: String,
    pub label: String,
    pub description: String,
    pub value: String,
    pub placeholder: String,
    pub shortcut: String,
    pub on: bool,
    pub open: bool,
    pub focused: bool,
    /// The ids of what holds it, from the window down.
    pub under: Vec<String>,
}

impl Painted {
    pub fn is_text(&self) -> bool {
        matches!(self.role.as_str(), "TextInput" | "MultilineTextInput")
    }

    pub fn is_under(&self, id: &str) -> bool {
        self.under.iter().any(|above| above == id)
    }

    /// What it reads: words that are no control's are a value, and a control has a label.
    pub fn says(&self) -> &str {
        if self.label.is_empty() {
            &self.value
        } else {
            &self.label
        }
    }
}

/// The key `key` with the platform's primary modifier, as a person presses Cmd+N or Ctrl+N.
pub fn primary(key: &str) -> String {
    if cfg!(target_os = "macos") {
        format!("cmd-{key}")
    } else {
        format!("ctrl-{key}")
    }
}

pub struct Desk {
    rt: tokio::runtime::Runtime,
    pub daemon: Arc<ScriptDaemon>,
    pub store: Entity<DesktopStore>,
    pub connection: Entity<DaemonConnection>,
    /// The window the person is in: the main one, or one they tore off.
    pub window: AnyWindowHandle,
    pub cx: VisualTestContext,
    now: Arc<AtomicI64>,
}

impl Desk {
    /// The app as it is once it reached `daemon`, in a window this tall.
    pub fn open(daemon: ScriptDaemon, height: f32) -> Outcome<Self> {
        let starts = daemon.script().now;
        let mut desk = Self::start(daemon, daemon_option(HOME), starts, height)?;
        desk.connects()?;
        Ok(desk)
    }

    /// The app with its examples, which asks no daemon for anything.
    pub fn preview(daemon: ScriptDaemon, height: f32) -> Outcome<Self> {
        let preview = DaemonTarget::OfflinePreview.to_option();
        Self::start(daemon, preview, Clock::default().now(), height)
    }

    fn start(
        daemon: ScriptDaemon,
        of: DaemonOption,
        starts: Timestamp,
        height: f32,
    ) -> Outcome<Self> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        let mut app = TestAppContext::single();
        let now = Arc::new(AtomicI64::new(starts.as_millis()));
        let daemon = Arc::new(daemon);
        let is_preview = of.is_preview;
        let (store, connection) = app.update(|cx| {
            cx.bind_keys(build_keybindings());
            let store = cx.new(|_| {
                let mut store = DesktopStore::new(
                    of.clone(),
                    vec![of],
                    PersistedWorkspaceGeometry::default(),
                    None,
                );
                let now = Arc::clone(&now);
                store.clock =
                    Clock::driven_by(move || Timestamp::from_millis(now.load(Ordering::SeqCst)));
                if !is_preview {
                    // An app with nothing open goes to its first run, and here the person is still
                    // to go.
                    store.open_factory_tab(FactorySection::Inbox);
                }
                store
            });
            let transport: Arc<dyn DesktopTransport> = daemon.clone();
            let connection = cx
                .new(|cx| DaemonConnection::new(transport, rt.handle().clone(), store.clone(), cx));
            (store, connection)
        });
        let main = app.add_window(|window, cx| {
            MainWindow::new(store.clone(), connection.clone(), window, cx)
        });
        let mut desk = Self {
            rt,
            daemon,
            store,
            connection,
            window: main.into(),
            cx: VisualTestContext::from_window(main.into(), &app),
            now,
        };
        desk.is_this_big(WIDE, height)?;
        desk.cx.simulate_accessibility_activation();
        desk.comes_to_the_front()?;
        // The app focuses its workspace when the window opens.
        let workspace = main
            .read_with(&desk.cx, |window, cx| window.focus_handle(cx))
            .map_err(|error| error.to_string())?;
        let focused = desk.cx.update_window(main.into(), |_, window, cx| {
            window.focus(&workspace, cx);
        });
        focused.map_err(|error| error.to_string())?;
        desk.settle()?;
        Ok(desk)
    }

    fn connects(&mut self) -> Outcome {
        self.wait_until("the app never connected", |s| {
            s.connection_state == ConnectionState::Connected && !s.workspace_picker.items.is_empty()
        })?;
        let project = self.daemon.served().at.run.project.clone();
        self.connection.update(&mut self.cx, |connection, cx| {
            connection.select_workspace(Some(WORKSPACE.to_string()), project, cx);
        });
        self.wait_until("the run never came", |s| !s.runs.is_empty())?;
        self.settle()
    }

    fn wait_until(&mut self, why: &str, holds: impl Fn(&DesktopStore) -> bool) -> Outcome {
        let deadline = Instant::now() + CONNECTS;
        while !self.store.read_with(&self.cx, |s, _| holds(s)) {
            if Instant::now() > deadline {
                return Err(why.to_string());
            }
            self.cx.run_until_parked();
            let notify = Arc::clone(&self.daemon.notify);
            // best-effort: the daemon may have moved between the two.
            let _ = self.rt.block_on(async move {
                tokio::time::timeout(Duration::from_millis(5), notify.notified()).await
            });
        }
        Ok(())
    }

    /// Runs what the window and the daemon queued until neither moves.
    pub fn settle(&mut self) -> Outcome {
        let mut still = 0;
        for _ in 0..MOST_TURNS {
            let before = self.daemon.progress.load(Ordering::SeqCst);
            self.cx.run_until_parked();
            self.rt.block_on(async {
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
            });
            self.cx.run_until_parked();
            if self.daemon.progress.load(Ordering::SeqCst) == before {
                still += 1;
                if still == STILL_TURNS {
                    return Ok(());
                }
            } else {
                still = 0;
            }
        }
        Err("the window and the daemon never settled".to_string())
    }

    /// Of a wait that nobody sits through, only the last minute runs. Before it the machine slept,
    /// so its clock went on and nothing else did.
    pub fn passes(&mut self, ms: i64) -> Outcome {
        let slept = (ms - WATCHED_MS).max(0);
        self.now.fetch_add(slept, Ordering::SeqCst);
        let mut left = ms - slept;
        while left > 0 {
            let tick = left.min(TICK_MS);
            left -= tick;
            self.now.fetch_add(tick, Ordering::SeqCst);
            let tick = Duration::from_millis(u64::try_from(tick).unwrap_or_default());
            self.cx.executor().advance_clock(tick);
            self.settle()?;
        }
        self.store.update(&mut self.cx, |_, cx| cx.notify());
        self.settle()
    }

    pub fn is_this_big(&mut self, width: f32, height: f32) -> Outcome {
        self.cx.simulate_resize(size(px(width), px(height)));
        self.settle()
    }

    /// Goes to `window`, which is not the one in front.
    pub fn look_at(&mut self, window: AnyWindowHandle) -> Outcome {
        self.cx = VisualTestContext::from_window(window, &self.cx);
        self.window = window;
        self.cx.simulate_accessibility_activation();
        self.comes_to_the_front()
    }

    pub fn comes_to_the_front(&mut self) -> Outcome {
        let shown = self
            .cx
            .update_window(self.window, |_, window, _| window.activate_window());
        shown.map_err(|error| error.to_string())?;
        self.settle()
    }

    pub fn goes_to_the_back(&mut self) -> Outcome {
        self.cx.deactivate_window();
        self.settle()
    }

    // What the window paints.

    /// Paints again everything on show, and says how long it took.
    pub fn frame(&mut self) -> Duration {
        let window = self.window;
        let painted = self.cx.update_window(window, |_, window, cx| {
            window.refresh();
            let began = Instant::now();
            window.draw(cx).clear(cx);
            began.elapsed()
        });
        painted.expect("the window is open")
    }

    /// Everything the window paints that has a name of its own, in the order it is read.
    pub fn painted(&mut self) -> Vec<Painted> {
        self.cx.run_until_parked();
        let tree = self
            .cx
            .update_window(self.window, |_, window, _| window.debug_a11y_tree_json())
            .unwrap()
            .expect("the window has an accessibility tree");
        let tree: Value = serde_json::from_str(&tree).expect("the tree reads");
        let word = |of: &Value| of.as_str().unwrap_or_default().to_string();
        let focus = word(&tree["gpui_focus"]);
        let mut painted = Vec::new();
        let mut next = vec![(word(&tree["root"]), Vec::new())];
        while let Some((key, under)) = next.pop() {
            let node = &tree["nodes"][&key];
            let aria = &node["aria"];
            // The tree writes an id that is a name as `Name("the-id")`.
            let id = word(&node["element_id"]);
            let named = id
                .strip_prefix("Name(\"")
                .and_then(|id| id.strip_suffix("\")"));
            let id = named.unwrap_or(&id).to_string();
            let mut here: Vec<String> = under.clone();
            here.push(id.clone());
            let children = node["children"].as_array().into_iter().flatten().rev();
            next.extend(
                children.filter_map(|child| Some((child.as_str()?.to_string(), here.clone()))),
            );
            painted.push(Painted {
                id,
                role: word(&aria["role"]),
                label: word(&aria["label"]),
                description: word(&aria["description"]),
                value: word(&aria["value"]),
                placeholder: word(&aria["placeholder"]),
                shortcut: word(&aria["keyboard_shortcut"]),
                on: aria["toggled"] == "True" || aria["selected"] == true,
                open: aria["expanded"] == true,
                focused: key == focus,
                under,
            });
        }
        painted
    }

    pub fn find(&mut self, is: impl Fn(&Painted) -> bool) -> Option<Painted> {
        self.painted().into_iter().find(is)
    }

    pub fn find_id(&mut self, id: &str) -> Option<Painted> {
        self.find(|at| at.id == id)
    }

    pub fn at(&mut self, id: &str) -> Outcome<Painted> {
        self.find_id(id)
            .ok_or_else(|| format!("`{id}` is not painted"))
    }

    pub fn shows(&mut self, id: &str) -> bool {
        self.find_id(id).is_some()
    }

    /// The label of `id`, or nothing while it is not painted.
    pub fn label(&mut self, id: &str) -> String {
        self.find_id(id).map(|at| at.label).unwrap_or_default()
    }

    /// How many times the window says what starts with `words`.
    pub fn times_told(&mut self, words: &str) -> usize {
        let told = self.painted().into_iter();
        let told = told.filter(|at| at.label.starts_with(words));
        // A line is a control of its own and the text inside, `run-line-0` and `run-line-0#0`.
        told.filter(|at| !at.id.contains('#')).count()
    }

    pub fn focused(&mut self) -> Outcome<Painted> {
        self.find(|at| at.focused)
            .ok_or_else(|| "the focus is on nothing that has a name".to_string())
    }

    /// How close the meter `whose` is painted to be to its limit. One with no bar has none.
    pub fn level_of(&mut self, whose: &str) -> MeterLevel {
        let mut paints = |level: &str| self.bounds(&format!("{whose}/{level}")).is_some();
        match () {
            () if paints("near") => MeterLevel::Near,
            () if paints("reached") => MeterLevel::Reached,
            () => MeterLevel::Clear,
        }
    }

    pub fn bounds(&mut self, selector: &str) -> Option<Bounds<Pixels>> {
        self.cx.run_until_parked();
        // The test context takes a name that lives as long as the test.
        self.cx
            .debug_bounds(Box::leak(selector.to_string().into_boxed_str()))
    }

    // What a person does.

    /// Clicks `selector` once, as a person does.
    pub fn click(&mut self, selector: &str) -> Outcome {
        let at = self
            .bounds(selector)
            .ok_or_else(|| format!("`{selector}` is not painted"))?
            .center();
        let window = self.cx.update(|window, _| window.viewport_size());
        if at.y > window.height || at.y < px(0.) || at.x > window.width {
            return Err(format!("`{selector}` is out of the window, at {at:?}"));
        }
        self.cx.simulate_click(at, Modifiers::none());
        self.settle()
    }

    /// Brings the pointer over `selector` and leaves it there.
    pub fn points_at(&mut self, selector: &str) -> Outcome {
        let over = self.bounds(selector);
        let over = over.ok_or_else(|| format!("`{selector}` is not painted"))?;
        self.cx
            .simulate_mouse_move(over.center(), None, Modifiers::none());
        self.settle()
    }

    /// Turns the wheel down until what `is` it is painted under `holds`, a list that paints no row
    /// out of sight.
    pub fn goes_down_to(&mut self, holds: &str, is: impl Fn(&Painted) -> bool) -> Outcome<Painted> {
        for _ in 0..MOST_TURNS {
            if let Some(found) = self.find(|at| is(at) && at.is_under(holds)) {
                return Ok(found);
            }
            self.turns_the_wheel(holds, -WHEEL)?;
        }
        Err(format!("`{holds}` never shows it"))
    }

    /// Clicks `selector`, which the list `holds`, once it is in sight there.
    pub fn click_in(&mut self, holds: &str, selector: &str) -> Outcome {
        for _ in 0..MOST_TURNS {
            let list = self.bounds(holds);
            let list = list.ok_or_else(|| format!("`{holds}` is not painted"))?;
            let at = self.bounds(selector);
            let at = at.ok_or_else(|| format!("`{selector}` is not painted"))?;
            let turn = if at.center().y > list.bottom() {
                -WHEEL
            } else if at.center().y < list.top() {
                WHEEL
            } else {
                return self.click(selector);
            };
            self.turns_the_wheel(holds, turn)?;
        }
        Err(format!("`{selector}` never comes in sight"))
    }

    /// Opens the window of `run` as a person does: from the runs at work at the side, and one that
    /// ended by its name.
    pub fn goes_to_the_run(&mut self, run: &RunId) -> Outcome {
        let at_the_side = format!("sidebar-run-{run}");
        if self.bounds(&at_the_side).is_some() {
            return self.click(&at_the_side);
        }
        self.press(&primary("k"))?;
        self.cx.simulate_input(run.short_id());
        self.settle()?;
        self.press("enter")
    }

    /// Presses `keys` and lets each go: a control takes Enter or Space when it is let go.
    pub fn press(&mut self, keys: &str) -> Outcome {
        let os = self.cx.read(|cx| cx.platform_info().os);
        for key in keys.split(' ') {
            let keystroke = Keystroke::parse_with_os(key, os).map_err(|error| error.to_string())?;
            self.cx.simulate_keystrokes(key);
            // A key can close the window it is pressed in.
            if self.cx.windows().contains(&self.window) {
                self.cx.simulate_event(KeyUpEvent { keystroke });
            }
        }
        self.settle()
    }

    /// Presses Tab until the focus is on `id`.
    pub fn tabs_to(&mut self, id: &str) -> Outcome {
        self.tabs_until(id, |at| at.id == id)
    }

    /// Presses Tab until the focus is on the text that is called `label`.
    pub fn tabs_to_the_text(&mut self, label: &str) -> Outcome {
        self.tabs_until(label, |at| at.is_text() && at.label == label)
    }

    fn tabs_until(&mut self, what: &str, is_it: impl Fn(&Painted) -> bool) -> Outcome {
        let mut stops = Vec::new();
        for _ in 0..MOST_TURNS {
            self.press("tab")?;
            let stop = self.focused().unwrap_or_default();
            if is_it(&stop) {
                return Ok(());
            }
            stops.push((stop.id, stop.label));
        }
        stops.sort();
        stops.dedup();
        Err(format!("Tab never stops at `{what}`: {stops:?}"))
    }

    /// Goes on pressing `key`, which is down already.
    pub fn holds(&mut self, key: &str) -> Outcome {
        let os = self.cx.read(|cx| cx.platform_info().os);
        let keystroke = Keystroke::parse_with_os(key, os).map_err(|error| error.to_string())?;
        self.cx.simulate_event(KeyDownEvent {
            keystroke,
            is_held: true,
            prefer_character_input: false,
        });
        self.settle()
    }

    /// Turns the wheel over `selector`: up when `by` is more than nothing.
    pub fn turns_the_wheel(&mut self, selector: &str, by: f32) -> Outcome {
        let at = self.bounds(selector);
        let at = at.ok_or_else(|| format!("`{selector}` is not painted"))?;
        self.cx.simulate_event(ScrollEvent {
            position: at.center(),
            delta: ScrollDelta::Pixels(point(px(0.), px(by))),
            ..Default::default()
        });
        self.settle()
    }

    pub fn write(&mut self, selector: &str, text: &str) -> Outcome {
        self.click(selector)?;
        self.press(&primary("a"))?;
        self.press("backspace")?;
        for (at, line) in text.split('\n').enumerate() {
            if at > 0 {
                self.press("shift-enter")?;
            }
            if !line.is_empty() {
                self.cx.simulate_input(line);
            }
        }
        self.settle()
    }

    /// The values the list of `control` offers, with the list left open.
    pub fn offers(&mut self, control: &str) -> Outcome<Vec<Painted>> {
        if !self.at(control)?.open {
            self.click(control)?;
        }
        let prefix = format!("{control}-value-");
        let values = self.painted().into_iter();
        let values: Vec<_> = values.filter(|at| at.id.starts_with(&prefix)).collect();
        if values.is_empty() {
            return Err(format!("`{control}` opens nothing"));
        }
        Ok(values)
    }

    /// The words of the same, with the list closed again.
    pub fn reads_offers(&mut self, control: &str) -> Outcome<Vec<String>> {
        let values = self.offers(control)?;
        self.press("escape")?;
        if self.at(control)?.open {
            return Err(format!("Escape leaves the list of `{control}` open"));
        }
        Ok(values.into_iter().map(|value| value.label).collect())
    }

    pub fn pick(&mut self, control: &str, label: &str) -> Outcome {
        let values = self.offers(control)?;
        let value = values.iter().find(|value| value.label == label);
        let labels = || values.iter().map(|value| &*value.label).collect::<Vec<_>>();
        let value = value.ok_or_else(|| format!("`{control}` offers {:?}", labels()))?;
        self.click(&value.id.clone())
    }
}
