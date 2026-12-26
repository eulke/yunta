//! A change of model as a person meets it: on the page of a run, in the agent dock and in a window
//! of its own. What each one reads as is held by the cases of `yunta_render::relay`.

use yunta_domain::session_model::TookOverView;
use yunta_protocol::views::{Distinct, ToolCallView};
use yunta_testkit::model_picker::SettingsPlace;

use super::model_picker_script::Layer;
use super::*;

const PAGE: &str = "run-talk";
const DOCK: &str = "voice";
const SWAP: &str = "GPT 6.2 Sol then GPT 6.1 Terra, flagged request";
const SENTENCE: &str =
    "GPT 6.2 Sol does not take requests flagged as unsafe. Codex chose GPT 6.1 Terra.";
const CHOOSE: &str = "Choose who takes over";

/// The model that Codex puts in the place of the one of [`agent`].
fn terra(because: RelayCause) -> StandInView {
    StandInView {
        model_name: "GPT 6.1 Terra".to_string(),
        effort: None,
        from: "GPT 6.2 Sol".to_string(),
        because: Some(because),
    }
}

/// A run where `builder` works on `plan`, and what a person sees of it.
struct Talk {
    desk: Desk,
    run: RunView,
}

impl Talk {
    /// On the page of the run.
    fn open(cx: &mut TestAppContext) -> Self {
        let (desk, run) = Desk::start_a_fix(cx);
        Self::of(desk, run)
    }

    fn of(desk: Desk, mut run: RunView) -> Self {
        run.route.stops[0].mark = RouteStopMark::Running;
        run.sessions.push(agent("plan", "builder", 1));
        let mut talk = Self { desk, run };
        talk.push();
        talk
    }

    fn push(&mut self) {
        self.run.revision += 1;
        self.desk.push_run(self.run.clone());
    }

    fn says(&mut self, seq: u64, text: &str, by: Option<&StandInView>) {
        let session = self.run.sessions.last().unwrap().id.clone();
        self.desk.push_answer(&self.run, &session, seq, text, by);
    }

    /// The agent uses `tool`, and nothing came of it yet.
    fn calls(&mut self, seq: u64, tool: &str) {
        self.desk.push(SubscriptionEvent::RunVoice {
            topic: format!("run:{}/voice", self.run.id),
            run_id: self.run.id.clone(),
            message: VoiceMessage {
                run_id: self.run.id.clone(),
                session_id: self.run.sessions.last().unwrap().id.clone(),
                seq,
                turn: Some(1),
                kind: "tool_started".to_string(),
                text: tool.to_string(),
                tool_call: Some(Box::new(ToolCallView {
                    id: seq,
                    name: tool.to_string(),
                    ..ToolCallView::default()
                })),
                stand_in: None,
            },
        });
    }

    /// The CLI of the agent goes on with another model.
    fn swaps(&mut self, because: RelayCause) -> StandInView {
        let stand_in = terra(because);
        self.run.sessions.last_mut().unwrap().stand_in = Some(stand_in.clone());
        self.push();
        stand_in
    }

    /// The model it was asked to run is back.
    fn gives_back(&mut self) {
        let session = self.run.sessions.last_mut().unwrap();
        session.earlier_stand_ins.extend(session.stand_in.take());
        self.push();
    }

    /// One answer of each model, with the change between them.
    fn changes(&mut self, because: RelayCause) -> StandInView {
        self.says(1, "Sol wrote this", None);
        let stand_in = self.swaps(because);
        self.says(2, "Terra wrote this", Some(&stand_in));
        stand_in
    }

    /// The relays that `place` paints, in order.
    fn relays(&mut self, place: &str) -> Vec<Painted> {
        let id = format!("{place}-relay-");
        let painted = self.desk.painted().into_iter();
        let relays = painted.filter(|at| at.role == "Button" && at.id.starts_with(&id));
        relays.collect()
    }

    fn relay(&mut self, place: &str) -> Painted {
        let mut relays = self.relays(place);
        assert_eq!(relays.len(), 1, "one model changed: {relays:?}");
        relays.remove(0)
    }

    /// What the relay of `place` says while it is open.
    fn sentence(&mut self, place: &str) -> Option<String> {
        let id = format!("{}-why", self.relay(place).id);
        self.desk.find(&id).map(|at| at.says().to_string())
    }

    fn link(&mut self, place: &str) -> Option<Painted> {
        let id = format!("{}-choose", self.relay(place).id);
        self.desk.find(&id)
    }

    fn opens(&mut self, place: &str) {
        let relay = self.relay(place).id;
        self.desk.click(&relay);
        assert!(self.relay(place).open);
    }

    /// The pieces of the dashed line from the relay of `place` along `entries`.
    fn line(
        &mut self,
        place: &str,
        entries: std::ops::RangeInclusive<usize>,
    ) -> Vec<Bounds<Pixels>> {
        let under = format!("{}-line", self.relay(place).id);
        let along = entries.map(|at| format!("{place}-line-{at}"));
        let pieces: Vec<_> = std::iter::once(under).chain(along).collect();
        let painted = pieces.iter().map(|piece| {
            let bounds = self.desk.bounds(piece);
            bounds.unwrap_or_else(|| panic!("`{piece}` is not painted"))
        });
        painted.collect()
    }

    /// What the window tells a person who does not see it.
    fn told(&mut self) -> Vec<String> {
        let painted = self.desk.painted().into_iter();
        let told = painted.filter(|at| at.role == "Status" && at.id.contains("relay-heard"));
        told.map(|at| at.says().to_string()).collect()
    }

    /// How wide the node of the relay is painted.
    fn node(&mut self, place: &str) -> Pixels {
        let id = format!("{}-node", self.relay(place).id);
        self.desk
            .bounds(&id)
            .expect("the node is painted")
            .size
            .width
    }

    fn opens_the_dock(&mut self) {
        self.desk.store.update(&mut self.desk.cx, |s, cx| {
            s.right_dock_open = true;
            cx.notify();
        });
        self.desk.settle();
    }
}

/// A line where another model comes in is a button, closed until somebody asks what happened. It
/// says the change and why, and opens on the whole sentence, with the pointer and with the keys.
///
/// Reached by: `crates/render/src/relay.rs`, `crates/domain/src/session_model.rs`
#[gpui::test]
fn a_relay_opens_on_what_happened(cx: &mut TestAppContext) {
    let mut talk = Talk::open(cx);
    talk.changes(RelayCause::Flagged);
    let relay = talk.relay(PAGE);
    assert_eq!((relay.label.as_str(), relay.open), (SWAP, false));
    assert_eq!(talk.sentence(PAGE), None);

    talk.opens(PAGE);
    assert_eq!(talk.sentence(PAGE).as_deref(), Some(SENTENCE));
    let link = talk
        .link(PAGE)
        .expect("a flagged request offers the choice");
    assert_eq!((link.role.as_str(), link.label.as_str()), ("Link", CHOOSE));

    // More presses than the window has controls.
    for _ in 0..80 {
        if talk.relay(PAGE).focused {
            break;
        }
        talk.desk.press("tab");
    }
    assert!(talk.relay(PAGE).focused, "Tab comes to it");
    talk.desk.press("enter");
    assert!(!talk.relay(PAGE).open);
    assert_eq!(talk.sentence(PAGE), None);
}

/// Every answer says its role, its step and the model that wrote it.
///
/// Reached by: `crates/render/src/relay.rs`
#[gpui::test]
fn every_answer_says_who_wrote_it(cx: &mut TestAppContext) {
    let mut talk = Talk::open(cx);
    talk.changes(RelayCause::Flagged);
    talk.gives_back();
    talk.says(3, "Sol wrote this too", None);
    talk.opens_the_dock();
    for place in [PAGE, DOCK] {
        let id = format!("{place}-author");
        let painted = talk.desk.painted().into_iter();
        let authors = painted.filter(|at| at.id.contains(&id));
        let authors: Vec<_> = authors.map(|at| at.says().to_string()).collect();
        assert_eq!(
            authors,
            [
                "builder plan · GPT 6.2 Sol",
                "builder plan · GPT 6.1 Terra",
                "builder plan · GPT 6.2 Sol",
            ],
            "{place}"
        );
    }
}

/// The dashed line leaves the node and runs without a gap beside everything of the stretch, clear
/// of its words. It ends at the last answer of the other model, and goes on under it while that
/// one is at work.
///
/// Reached by: `crates/render/src/relay.rs`
#[gpui::test]
fn a_dashed_line_runs_along_what_the_other_model_writes(cx: &mut TestAppContext) {
    let mut talk = Talk::open(cx);
    let terra = talk.changes(RelayCause::Flagged);
    talk.says(3, "Terra wrote this too", Some(&terra));
    talk.opens_the_dock();
    for place in [PAGE, DOCK] {
        let line = talk.line(place, 1..=2);
        for pieces in line.windows(2) {
            assert_eq!(pieces[0].left(), pieces[1].left(), "{place}");
            assert_eq!(pieces[0].bottom(), pieces[1].top(), "{place}");
        }
        for at in [1, 2] {
            let words = format!("{place}-words-{at}");
            let words = talk.desk.bounds(&words).expect("the answer is painted");
            assert!(words.left() > line[at].right() + px(12.), "{place}");
            assert!(words.bottom() <= line[at].bottom(), "{place}");
        }
        let before = format!("{place}-line-0");
        assert_eq!(talk.desk.bounds(&before), None, "{place}");
    }

    talk.gives_back();
    talk.says(4, "Sol is back", None);
    for place in [PAGE, DOCK] {
        let last = talk.line(place, 1..=2)[2];
        let words = format!("{place}-words-2");
        let words = talk.desk.bounds(&words).expect("the answer is painted");
        assert!(last.bottom() <= words.top(), "{place}: it ends at the mark");
        let after = format!("{place}-line-3");
        assert_eq!(talk.desk.bounds(&after), None, "{place}");
    }
}

/// The agent dock opens the same relay, before the first answer of the other model.
///
/// Reached by: `crates/render/src/relay.rs`
#[gpui::test]
fn the_agent_dock_opens_a_relay_too(cx: &mut TestAppContext) {
    let mut talk = Talk::open(cx);
    talk.changes(RelayCause::Down);
    talk.opens_the_dock();
    let relay = talk.relay(DOCK);
    let says = "GPT 6.2 Sol then GPT 6.1 Terra, no answer";
    assert_eq!((relay.label.as_str(), relay.open), (says, false));
    talk.opens(DOCK);
    let why = "GPT 6.2 Sol did not answer. Codex chose GPT 6.1 Terra.";
    assert_eq!(talk.sentence(DOCK).as_deref(), Some(why));
    assert_eq!(
        talk.link(DOCK),
        None,
        "a list of Yunta comes after this one"
    );
    let node = talk.desk.bounds(&relay.id).unwrap();
    let words = |talk: &mut Talk, at: usize| {
        let words = format!("{DOCK}-words-{at}");
        talk.desk.bounds(&words).expect("the answer is painted")
    };
    assert!(words(&mut talk, 0).bottom() <= node.top());
    assert!(node.bottom() <= words(&mut talk, 1).top());
}

/// The work goes on in the same conversation when another runner takes over: a message still goes
/// to the role, and what the one that stopped was doing is over.
///
/// Reached by: `crates/render/src/relay.rs`
#[gpui::test]
fn whoever_takes_over_goes_on_as_the_role(cx: &mut TestAppContext) {
    let mut talk = Talk::open(cx);
    talk.says(1, "Sol wrote this", None);
    talk.calls(2, "Grep");
    let call = |talk: &mut Talk| {
        let said = talk.desk.talk_of_run();
        said.iter().any(|words| words.starts_with("Grep"))
    };
    assert!(call(&mut talk), "it is at work");

    let before = talk.run.sessions.last_mut().unwrap();
    before.active = false;
    let next = SessionView {
        id: SessionId::from_parts(7, 1),
        goes_on_from: Some(before.id.clone()),
        took_over: Some(TookOverView {
            from: before.model_name.clone(),
            because: RelayCause::OutOfQuota,
        }),
        model: "opus-5-6".to_string(),
        model_name: "Opus 5.6".to_string(),
        ..agent("plan", "reviewer", 1)
    };
    talk.run.sessions.push(next);
    talk.push();
    assert_eq!(
        talk.relay(PAGE).label,
        "GPT 6.2 Sol then Opus 5.6, out of quota"
    );
    assert!(!call(&mut talk), "the one that called it stopped");
    let (_, foot) = talk.desk.message_box().expect("the run has a box");
    assert_eq!(foot, "To plan · builder");
}

/// Nobody takes over from a reviewer that must differ from the others, so its relay offers no
/// choice. Neither does the one of a person who cannot change the configuration.
///
/// Reached by: `crates/render/src/relay.rs`
#[gpui::test]
fn a_relay_offers_the_choice_to_who_has_it(cx: &mut TestAppContext) {
    let mut talk = Talk::open(cx);
    talk.run.sessions.last_mut().unwrap().distinct = Some(Distinct::Model);
    talk.changes(RelayCause::Flagged);
    talk.opens(PAGE);
    assert_eq!(talk.sentence(PAGE).as_deref(), Some(SENTENCE));
    assert_eq!(talk.link(PAGE), None);

    talk.run.sessions.last_mut().unwrap().distinct = None;
    talk.push();
    assert!(talk.link(PAGE).is_some());
    talk.desk.store.update(&mut talk.desk.cx, |s, cx| {
        s.connected_role = Some(Role::Viewer);
        cx.notify();
    });
    talk.desk.settle();
    assert_eq!(talk.link(PAGE), None);
}

/// The link of a relay lands on the list of who takes over from the role of its conversation, open
/// in Settings with its row in sight, from the main window and from one of its own.
///
/// Reached by: `crates/render/src/runner_settings.rs`
#[gpui::test]
fn the_link_of_a_relay_opens_the_list_of_its_role(cx: &mut TestAppContext) {
    let script = yunta_testkit::model_picker::ModelPickerScript::load();
    let script = script.expect("the model picker script parses");
    // More rows before the one of the role than a small window shows.
    let mut runners = serde_json::Map::new();
    for name in (1..=8).map(|n| format!("assistant-{n}")) {
        runners.insert(name, json!({ "provider": "claude", "model": "opus" }));
    }
    let builder = json!({ "provider": "codex", "model": "gpt-6.2-sol", "effort": "medium" });
    runners.insert("builder".to_string(), builder);
    let place: SettingsPlace = SettingsPlace {
        project: Some(super::script().project.name),
        runners: serde_json::from_value(Value::Object(runners)).unwrap(),
        inherited: serde_json::Map::new(),
        stops: BTreeMap::new(),
    };
    for torn in [false, true] {
        let layer = Layer::new(&script, &place);
        let daemon = ScriptDaemon {
            config: Some(Box::new(move |method, params| layer.answer(method, params))),
            ..ScriptDaemon::new(super::script())
        };
        let (desk, run) = Desk::start_a_fix_on(cx, daemon);
        let mut talk = Talk::of(desk, run);
        talk.desk.cx.simulate_resize(gpui::size(px(728.), px(640.)));
        talk.changes(RelayCause::Flagged);
        let main = talk.desk.window;
        if torn {
            let (store, connection) = (talk.desk.store.clone(), talk.desk.connection.clone());
            talk.desk.cx.update(|_, cx| {
                execute_canonical_tear_off(None, WindowOrigin::Main, &store, &connection, cx);
            });
            talk.desk.settle();
            let window = talk.desk.store.read_with(&talk.desk.cx, |s, _| {
                let torn = s
                    .torn_off_tabs
                    .values()
                    .next()
                    .expect("the run has a window");
                torn.window_handle.expect("the window is open")
            });
            talk.desk.look_at(window);
        }
        talk.opens(PAGE);
        let link = talk
            .link(PAGE)
            .expect("a flagged request offers the choice");
        talk.desk.click(&link.id);
        talk.desk.look_at(main);
        let list = talk.desk.at("runner-fallbacks");
        assert_eq!(list.label, "If builder can't run", "torn off: {torn}");
        let first = talk.desk.focused().id;
        assert_eq!(first, "fallback-add-assistant-1", "torn off: {torn}");
        talk.desk.next_frame(Duration::from_millis(16));
        let bounds = |talk: &mut Talk, at: &str| talk.desk.bounds(at).expect("it is painted");
        let row = bounds(&mut talk, "runner-fallback-builder");
        let under = bounds(&mut talk, "status-row");
        assert!(row.bottom() <= under.top(), "torn off: {torn}");
        talk.desk.press("escape");
        assert_eq!(talk.desk.find("runner-fallbacks"), None);
    }
}

/// A change that happens while a person is there moves into its place and is told once. One that
/// was there when they came does neither, however many times the page is drawn.
#[gpui::test]
fn a_change_moves_and_is_told_once(cx: &mut TestAppContext) {
    let whole = px(24.);
    let mut talk = Talk::open(cx);
    talk.says(1, "Sol wrote this", None);
    assert_eq!(talk.told(), [""; 0]);
    let terra = talk.swaps(RelayCause::Flagged);
    let told = [format!("builder: {SWAP}")];
    assert_eq!(talk.told(), told);
    assert!(talk.node(PAGE) < whole, "it comes in");
    talk.desk.next_frame(Duration::from_secs(1));
    assert_eq!(talk.node(PAGE), whole);

    talk.says(2, "Terra wrote this", Some(&terra));
    assert_eq!(talk.told(), told, "the answer after it is no other change");
    assert_eq!(talk.node(PAGE), whole);

    talk.desk.store.update(&mut talk.desk.cx, |s, cx| {
        s.open_file_tab("README.md".to_string(), None);
        cx.notify();
    });
    talk.desk.settle();
    assert_eq!(talk.desk.bounds("run-title"), None);
    let page = format!("center-tab-session:{}", talk.run.id);
    talk.desk.click(&page);
    assert_eq!(talk.node(PAGE), whole);
    assert_eq!(talk.told(), [""; 0], "whoever comes back heard it");
}

/// With less motion a change is in its place at once, and is told all the same.
#[gpui::test]
fn a_change_stands_still_with_less_motion(cx: &mut TestAppContext) {
    cx.update(|cx| cx.set_reduce_motion(true));
    let mut talk = Talk::open(cx);
    talk.changes(RelayCause::Overloaded);
    assert_eq!(talk.node(PAGE), px(24.));
    assert_eq!(talk.told().len(), 1);
}

/// The name a gateway gives a model is long and has no spaces. In the narrowest window it stays
/// inside the page and the dock.
///
/// Reached by: `crates/domain/src/relay.rs`
#[gpui::test]
fn a_long_name_stays_inside_a_narrow_window(cx: &mut TestAppContext) {
    const GATEWAY: &str = "corp/anthropic-claude-opus-5-6-eu-west";
    let mut talk = Talk::open(cx);
    talk.desk.cx.simulate_resize(gpui::size(px(728.), px(560.)));
    let session = talk.run.sessions.last_mut().unwrap();
    session.model_name = GATEWAY.to_string();
    let stand_in = StandInView {
        model_name: "corp/anthropic-claude-opus-4-8-eu-west".to_string(),
        from: GATEWAY.to_string(),
        ..terra(RelayCause::Flagged)
    };
    session.stand_in = Some(stand_in.clone());
    talk.push();
    talk.says(1, "It wrote this", Some(&stand_in));
    talk.opens(PAGE);
    let place = |talk: &mut Talk, place: &str| {
        let relay = talk.relay(place).id;
        let row = talk.desk.bounds(&relay).unwrap();
        let line = talk.desk.bounds(&format!("{relay}-figure")).unwrap();
        (row, line)
    };
    let (row, figure) = place(&mut talk, PAGE);
    assert!(row.right() <= px(728.) && figure.right() <= row.right());
    talk.opens_the_dock();
    let (row, figure) = place(&mut talk, DOCK);
    assert!(row.right() <= px(728.) && figure.right() <= row.right());
    let head = |talk: &mut Talk, at: &str| talk.desk.bounds(at).expect("it is in the head");
    let head = ["agent-dock-model", "agent-interrupt-btn", "agent-dock-head"]
        .map(|at| head(&mut talk, at));
    let [figure, interrupt, whole] = head;
    assert!(figure.right() <= interrupt.left() && interrupt.right() <= px(728.));
    assert!(whole.top() <= figure.top() && figure.bottom() <= whole.bottom());
}

/// A notice longer than the status row wraps, up to three lines, and the rest of the row stays on
/// one.
#[gpui::test]
fn a_long_notice_wraps_in_the_status_row(cx: &mut TestAppContext) {
    let (mut desk, _) = Desk::start_a_fix(cx);
    desk.cx.simulate_resize(gpui::size(px(728.), px(560.)));
    let mut heights = |words: String| {
        desk.store.update(&mut desk.cx, |s, cx| {
            s.status_notice = Some(yunta_desktop::workspace::StatusNotice {
                message: words,
                is_error: false,
            });
            cx.notify();
        });
        desk.settle();
        let height =
            |desk: &mut Desk, at: &str| desk.bounds(at).expect("it is painted").size.height;
        let row = desk.bounds("status-row").expect("the row is painted");
        assert!(row.bottom() <= px(560.));
        (
            height(&mut desk, "status-notice"),
            height(&mut desk, "titlebar-daemon-chip"),
            row.size.height,
        )
    };
    let (line, chip, row) = heights("Saved".to_string());
    let (long, same_chip, taller) = heights("Claude Code does not list this model. ".repeat(4));
    assert!(long > line && taller > row);
    assert_eq!(chip, same_chip);
    let (most, _, tallest) = heights("Claude Code does not list this model. ".repeat(40));
    assert_eq!(most, line * 3.);
    assert!(tallest < row * 3.);
}
