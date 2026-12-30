//! Another model in the window of a run, for what no case of its script says: the sign of a row at
//! rest, the line beside each kind of thing, who wrote an answer, how a relay comes in, and the
//! way to who takes over the next time and back.

use gpui::{point, px, Bounds, Modifiers, MouseButton, Pixels, Point};
use serde_json::json;
use yunta_domain::config::AgentProfileIcon;
use yunta_domain::id::{RunId, SessionId, Timestamp};
use yunta_domain::session_model::{RelayCause, StandInView};
use yunta_protocol::methods::Role;
use yunta_protocol::thread::{ThreadEntry, ThreadEntryBody, VisitState};
use yunta_protocol::views::VoiceMessage;

use crate::daemon::ScriptDaemon;
use crate::desk::{Desk, Outcome, Painted, TALL, WIDE};
use crate::window::{Seen, SMALLEST};

/// The session that caps the delay, and the entry of its step.
pub const CAP: &str = "01J000000000000000000S0CAP";
const STEP: &str = "step:build:cap";

const RELAY: &str = "Opus 5.6 then Opus 4.8, flagged request";
const WHY: &str = "Opus 5.6 does not take requests flagged as unsafe. Claude Code chose Opus 4.8.";
const CHOOSE: &str = "Choose who takes over";

/// Every step holds its words this far in, past its mark.
const INSIDE: f32 = 24.;

/// The run where an agent caps the delay, which says what a test has it say.
struct Cap {
    desk: Desk,
    run: RunId,
    said: u64,
    /// The commands it ran, each of which is one call whatever is said of it.
    ran: Vec<String>,
}

impl Cap {
    /// The run at `moment`, in front of a person with `role`.
    fn at(moment: &str, role: Role) -> Outcome<Self> {
        Self::after(moment, role, |_| {})
    }

    /// The same, once `prepares` changed what the daemon has.
    fn after(moment: &str, role: Role, prepares: impl FnOnce(&ScriptDaemon)) -> Outcome<Self> {
        let mut seen = Seen::away_as(role, moment, TALL, prepares)?;
        seen.goes_to_the_run(&seen.run.clone())?;
        let Seen { desk, run } = seen;
        Ok(Self {
            desk,
            run,
            said: 0,
            ran: Vec::new(),
        })
    }

    /// The agent sends `frame`, by the model `by` where another one than the person's does it.
    fn sends(&mut self, frame: VoiceMessage, by: Option<&StandInView>) -> Outcome {
        self.said += 1;
        self.desk.daemon.push_voice(VoiceMessage {
            seq: self.said,
            first_seq: self.said,
            stand_in: by.cloned().map(Box::new),
            ..frame
        })?;
        self.desk.settle()
    }

    fn frame(&self, kind: &str, text: &str) -> VoiceMessage {
        VoiceMessage {
            run_id: self.run.clone(),
            session_id: cap(),
            seq: 0,
            first_seq: 0,
            at: Timestamp::from_millis(1_766_570_380_000),
            turn: Some(1),
            tool_call: None,
            kind: kind.to_string(),
            text: text.to_string(),
            stand_in: None,
        }
    }

    fn says(&mut self, text: &str, by: Option<&StandInView>) -> Outcome {
        self.sends(self.frame("voice", text), by)
    }

    /// The agent runs `command`, which ended or goes on as `kind` says.
    fn runs(&mut self, kind: &str, command: &str, by: Option<&StandInView>) -> Outcome {
        let ran = self.ran.iter().position(|ran| ran == command);
        let id = ran.unwrap_or_else(|| {
            self.ran.push(command.to_string());
            self.ran.len() - 1
        });
        let call = json!({ "id": id, "name": "bash", "command": command, "exit_code": 0 });
        let call = serde_json::from_value(call).map_err(|error| error.to_string())?;
        let frame = VoiceMessage {
            tool_call: Some(Box::new(call)),
            ..self.frame(kind, "")
        };
        self.sends(frame, by)
    }

    fn moves(&mut self, moment: &str) -> Outcome {
        self.desk.daemon.goes_to(moment)?;
        let run = self.desk.daemon.served().at.run.clone();
        self.desk.daemon.push_run(&run)?;
        self.desk.settle()
    }

    /// The relays that `column` paints, in order.
    fn relays(&mut self, column: &str) -> Vec<Painted> {
        let painted = self.desk.painted().into_iter();
        let is_one = |at: &Painted| at.role == "Button" && at.id.contains("/relay:");
        painted
            .filter(|at| is_one(at) && at.is_under(column))
            .collect()
    }

    fn relay(&mut self) -> Outcome<Painted> {
        self.relays("run-thread").pop().ok_or("no relay".into())
    }

    fn link(&mut self) -> Option<Painted> {
        self.desk.find(|at| at.role == "Link" && at.label == CHOOSE)
    }

    fn bounds(&mut self, selector: &str) -> Outcome<Bounds<Pixels>> {
        let bounds = self.desk.bounds(selector);
        bounds.ok_or_else(|| format!("`{selector}` is not painted"))
    }

    /// Turns the wheel down until the link of the relay shows, whole.
    fn scrolls_to_the_link(&mut self) -> Outcome<Painted> {
        let bottom = self.bounds("run-thread")?.bottom();
        for _ in 0..40 {
            if let Some(link) = self.link() {
                if self.bounds(&link.id)?.bottom() <= bottom {
                    return Ok(link);
                }
            }
            self.desk.turns_the_wheel("run-thread", -20.)?;
        }
        Err("who can change it has the link".into())
    }

    /// Goes over the words between two places with the button down.
    fn drags(&mut self, from: Point<Pixels>, to: Point<Pixels>) -> Outcome {
        let cx = &mut self.desk.cx;
        cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(to, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::none());
        self.desk.settle()
    }

    /// What the window tells whoever does not see a relay come in.
    fn told(&mut self) -> Vec<String> {
        let painted = self.desk.painted().into_iter();
        let told = painted.filter(|at| at.role == "Status" && at.id.starts_with("run-relay-"));
        told.map(|at| at.says().to_string()).collect()
    }
}

fn cap() -> SessionId {
    CAP.parse().expect("the script has a session that caps")
}

/// The thread shows the plan, whose first step is the work of the session that caps.
fn has_the_plan(daemon: &ScriptDaemon) {
    let gate = daemon.script().moment("plan_gate");
    let gate = gate.expect("the script has the plan");
    let is_the_plan = |entry: &ThreadEntry| matches!(entry.body, ThreadEntryBody::Plan { .. });
    let plan = gate.thread.entries.into_iter().find(is_the_plan);
    let mut served = daemon.served();
    let after_the_step = 2;
    let entries = &mut served.at.thread.entries;
    entries.insert(after_the_step, plan.expect("the gate is about a plan"));
}

/// The name of something the agent says in its step.
fn named(name: &str) -> String {
    format!("{STEP}/{CAP}/{name}")
}

fn stand_in(from: &str, model: &str) -> StandInView {
    StandInView {
        model_name: model.to_string(),
        effort: None,
        from: from.to_string(),
        because: Some(RelayCause::Flagged),
    }
}

/// The model that Claude Code puts in the place of the one a person picked.
fn opus_4_8() -> StandInView {
    stand_in("Opus 5.6", "Opus 4.8")
}

/// A row at rest that says what came of it has no room for who worked in it, so a sign says that
/// its model changed, and says both to whoever stops over it. One that says who works there needs
/// none, and an open one has the relay inside.
///
/// Reached by: `crates/protocol/src/thread.rs`, `crates/engine/src/thread/**`
#[test]
fn a_row_at_rest_says_with_a_sign_that_its_model_changed() -> Outcome {
    let changed = "It changed 3 files.";
    let then = "builder · Opus 5.6 → Opus 4.8";
    let and = "builder · Opus 5.6 + Opus 4.8";
    for (says, who, model_changes, sign) in [
        (
            changed,
            then,
            true,
            Some("builder · Opus 5.6 then Opus 4.8"),
        ),
        (changed, and, true, Some("builder · Opus 5.6 and Opus 4.8")),
        ("", then, true, None),
        (changed, "builder · Opus 5.6", false, None),
    ] {
        let mut run = Cap::after("building", Role::Approver, |daemon| {
            let mut served = daemon.served();
            let mut entries = served.at.thread.entries.iter_mut();
            let entry = entries.find(|entry| entry.id == STEP).expect("it caps");
            let at = entry.at;
            if let ThreadEntryBody::Step {
                by,
                state,
                summary,
                ended_at,
                model_changed,
                ..
            } = &mut entry.body
            {
                *by = Some(who.to_string());
                *state = VisitState::Done;
                *summary = says.to_string();
                *ended_at = Some(at);
                *model_changed = model_changes;
            }
        })?;
        let told = run.desk.at(STEP)?.description;
        let both = told.contains("Opus 5.6 then") || told.contains("Opus 5.6 and");
        assert_eq!(both, sign.is_some(), "`{says}` of {who}: {told}");
        let mark = run.desk.bounds(&format!("{STEP}/changed"));
        assert_eq!(mark.is_some(), sign.is_some(), "`{says}` of {who}");
        if let (Some(mark), Some(sign)) = (mark, sign) {
            assert!(told.contains(sign), "{told}");
            assert_eq!(run.desk.bounds("tip"), None);
            run.desk
                .cx
                .simulate_mouse_move(mark.center(), None, Modifiers::none());
            run.desk.passes(600)?;
            let tip = run.desk.find(|at| at.role == "Tooltip");
            assert_eq!(tip.map(|at| at.label).as_deref(), Some(sign));
        }
        run.desk.click(STEP)?;
        assert!(run.desk.at(STEP)?.open);
        assert_eq!(run.desk.bounds(&format!("{STEP}/changed")), None);
    }
    Ok(())
}

/// The line leaves the node under the mark of the step and goes without a gap beside everything
/// the other model does, down to what it is at, clear of the words. It ends with the last thing
/// that one did when the model of the person is back.
///
/// Reached by: `crates/render/src/relay.rs`, `crates/render/src/run_window/listening.rs`
#[test]
fn a_line_runs_beside_everything_the_other_model_does() -> Outcome {
    let mut run = Cap::at("building", Role::Approver)?;
    let other = opus_4_8();
    run.says("I read the policy first.", None)?;
    run.says("The limit lives in one place.", Some(&other))?;
    for command in ["ls src", "cat src/retry.rs", "cargo test cap"] {
        run.runs("tool_finished", command, Some(&other))?;
    }
    run.runs("tool_started", "cargo test", Some(&other))?;
    // The group shows its calls while one of them runs.
    run.desk.click(&named("tools:2/1"))?;
    // The relay has come in.
    run.desk.passes(1_000)?;

    let relay = run.relay()?.id;
    let mut beside = vec![named("say:2:0"), named("tools:2")];
    beside.extend([named("tools:2/0"), named("tools:2/1")]);
    for fact in ["Tool", "Command", "Exit code", "Result"] {
        let fact = named(&format!("tools:2/1/{fact}"));
        beside.extend([fact.clone(), format!("{fact}/text:0")]);
    }
    beside.push(named("tools:2/2"));
    let mut above = run.bounds(&format!("line:{relay}"))?;
    let step = run.bounds(STEP)?;
    let node = run.bounds(&format!("{relay}/node"))?;
    assert_eq!(node.size.width, px(20.));
    assert_eq!(above.top(), node.bottom(), "it leaves the node");
    // The mark of a step is 16 pixels wide, and its row reaches 6 past it.
    let axis = step.left() + px(6. + 8.);
    assert_eq!(node.center().x, axis, "under the mark of the step");
    let off = (above.center().x - axis).abs();
    assert!(off < px(0.5), "a pixel and a half on the same axis: {off}");
    let words = step.left() + px(6. + INSIDE);
    for name in &beside {
        let line = run.bounds(&format!("line:{name}"))?;
        assert_eq!(line.top(), above.bottom(), "a gap over `{name}`");
        assert_eq!(line.left(), above.left(), "`{name}`");
        assert!(line.right() + px(10.) < words, "`{name}`");
        above = line;
    }
    let live = run.bounds(&format!("line-fades:{}", named("live")))?;
    assert_eq!(
        live.top(),
        above.bottom(),
        "it goes on beside what it is at"
    );
    assert_eq!(run.desk.bounds(&format!("line:{}", named("say:1:0"))), None);

    run.runs("tool_finished", "cargo test", Some(&other))?;
    run.says("I cap it there.", None)?;
    for name in ["say:8:0", "live"] {
        for line in ["line", "line-fades"] {
            let line = format!("{line}:{}", named(name));
            assert_eq!(run.desk.bounds(&line), None, "the person's is back");
        }
    }
    // Every call ended, so the group folds.
    let calls = run.bounds(&format!("line:{}", named("tools:2")))?;
    let after = run.bounds(&format!("row:{}", named("say:8:0")))?;
    assert_eq!(calls.bottom(), after.top());
    Ok(())
}

/// Who wrote an answer stands after its words, at the right: on the last line when it fits there,
/// and on one of its own when it does not. Nobody copies it with the answer.
///
/// Reached by: `crates/render/src/run_window/listening.rs`, `crates/desktop/src/views/run_window/paint/relay.rs`
#[test]
fn who_wrote_an_answer_stands_after_its_words() -> Outcome {
    let mut run = Cap::after("building", Role::Approver, |daemon| {
        let mut served = daemon.served();
        let mut sessions = served.at.run.sessions.iter_mut();
        let session = sessions
            .find(|session| session.id == cap())
            .expect("it caps");
        session.icon = Some(AgentProfileIcon::Owl);
    })?;
    let other = opus_4_8();
    run.says("I read the policy first.", None)?;
    run.says("The limit lives in one place.", Some(&other))?;
    run.runs("tool_finished", "cargo test cap", Some(&other))?;
    let painted = run.desk.painted();
    let talk = |at: &Painted| at.id.starts_with(&named("talk#")) || at.id.ends_with("/by");
    let read: Vec<_> = painted.iter().filter(|at| talk(at)).collect();
    let read: Vec<_> = read.iter().map(|at| at.says()).collect();
    assert_eq!(
        read,
        [
            "I read the policy first.",
            "The limit lives in one place.",
            "Opus 4.8"
        ]
    );
    let (own, other_words) = (named("talk#0"), named("talk#1"));
    let name = run.bounds(&named("say:2:0/by"))?;
    assert_eq!(
        run.desk.label(&named("say:2:0/by/agent-profile")),
        "Agent profile: builder"
    );
    let words = run.bounds(&other_words)?;
    assert!(name.top() < words.bottom() && name.bottom() <= words.bottom() + px(1.));

    let from = run.bounds(&own)?;
    let to = run.bounds(&other_words)?;
    let start = from.origin + point(px(1.), px(4.));
    let end = point(name.right() - px(1.), to.bottom() - px(4.));
    run.drags(start, end)?;
    run.desk.press(&crate::desk::primary("c"))?;
    let copied = run.desk.cx.read_from_clipboard();
    let copied = copied.and_then(|item| item.text());
    let both = "I read the policy first.\nThe limit lives in one place.";
    assert_eq!(copied.as_deref(), Some(both));
    Ok(())
}

/// Every length of an answer keeps the name clear of its words, and both places come up.
#[test]
fn the_name_of_who_wrote_it_never_covers_the_words() -> Outcome {
    let (mut beside, mut under) = (false, false);
    // Enough words for the last line to go from nearly empty to full.
    for words in 14..34 {
        let mut run = Cap::at("building", Role::Approver)?;
        let text = vec!["limit"; words].join(" ");
        run.says(&text, None)?;
        run.says(&text, Some(&opus_4_8()))?;
        let alone = run.bounds(&named("talk#0"))?.size.height;
        let signed = run.bounds(&named("talk#1"))?.size.height;
        beside |= signed == alone;
        under |= signed > alone;
        let name = run.bounds(&named("say:2:0/by"))?;
        let row = run.bounds(&format!("row:{}", named("say:2:0")))?;
        assert!(name.right() <= row.right() && name.bottom() <= row.bottom());
        // Whoever goes over the name goes over no word.
        run.drags(name.origin, name.bottom_right())?;
        run.desk.press(&crate::desk::primary("c"))?;
        assert_eq!(run.desk.cx.read_from_clipboard(), None, "{words} words");
    }
    assert!(beside && under, "beside {beside}, under {under}");
    Ok(())
}

/// The keyboard goes to a relay, opens it, comes to its link and goes back.
///
/// Reached by: `crates/render/src/relay.rs`
#[test]
fn a_relay_opens_with_the_keyboard() -> Outcome {
    let mut run = Cap::at("capping_on_opus_4_8", Role::Admin)?;
    run.says("The limit lives in one place.", Some(&opus_4_8()))?;
    let relay = run.relay()?;
    assert_eq!((relay.label.as_str(), relay.open), (RELAY, false));
    assert_eq!(run.desk.times_told(WHY), 0, "nothing says it before");
    assert!(run.link().is_none());
    run.desk.press("home")?;
    // More presses than the window has controls.
    for _ in 0..80 {
        if run.relay()?.focused {
            break;
        }
        run.desk.press("tab")?;
    }
    run.desk.press("enter")?;
    let relay = run.relay()?;
    assert!(relay.open && relay.focused);
    assert_eq!(run.desk.label(&format!("{}/why", relay.id)), WHY);
    run.desk.press("tab")?;
    assert_eq!(run.desk.focused()?.label, CHOOSE);
    run.desk.press("shift-tab")?;
    run.desk.press("space")?;
    let relay = run.relay()?;
    assert!(!relay.open && relay.focused);
    assert!(run.link().is_none());
    Ok(())
}

/// A relay on the last row in sight opens its sentence there, and not under the edge, where a
/// person sees nothing happen. By mouse and by keyboard.
#[test]
fn a_relay_at_the_edge_opens_in_sight() -> Outcome {
    for by_mouse in [true, false] {
        let mut run = Cap::at("capping_on_opus_4_8", Role::Admin)?;
        run.says(
            &"The limit lives in one place. ".repeat(60),
            Some(&opus_4_8()),
        )?;
        run.desk.is_this_big(WIDE, 420.)?;
        run.desk.press("home")?;
        let edge = run.bounds("run-thread")?.bottom();
        let mut relay = None;
        for _ in 0..80 {
            relay = run.relay().ok().map(|relay| relay.id);
            let bottom = relay.as_ref().and_then(|id| run.desk.bounds(id));
            if bottom.is_some_and(|at| at.bottom() <= edge) {
                break;
            }
            run.desk.turns_the_wheel("run-thread", -4.)?;
        }
        let relay = relay.ok_or("no relay in sight")?;
        assert!(edge - run.bounds(&relay)?.bottom() < px(8.), "at the edge");
        if by_mouse {
            run.desk.click(&relay)?;
        } else {
            run.desk.press("shift-tab")?;
            assert!(run.relay()?.focused);
            run.desk.press("enter")?;
        }
        assert!(run.relay()?.open);
        let link = run.link().ok_or("its link is out of sight")?;
        for part in [format!("{relay}/why"), link.id] {
            assert!(run.bounds(&part)?.bottom() <= edge, "by mouse: {by_mouse}");
        }
    }
    Ok(())
}

/// What a person opens in the evidence of a step stays closed in the thread. The talk of a step
/// starts at the same place with a relay in it or not.
///
/// Reached by: `crates/render/src/run_window/listening.rs`
#[test]
fn the_evidence_of_a_step_opens_its_own_relay() -> Outcome {
    let mut run = Cap::after("building", Role::Approver, has_the_plan)?;
    run.says("I read the policy first.", None)?;
    let step = run.desk.find(|at| at.id.ends_with("/step:cap#open"));
    run.desk.click(&step.ok_or("the plan has the step")?.id)?;
    let talk = format!("page/{CAP}/talk#0");
    let before = run.bounds(&talk)?;
    run.says("The limit lives in one place.", Some(&opus_4_8()))?;
    assert_eq!(run.bounds(&talk)?, before, "nothing moves");
    let relays = run.relays("run-evidence");
    let [relay] = relays.as_slice() else {
        return Err(format!("the evidence has {relays:?}"));
    };
    let node = run.bounds(&format!("{}/node", relay.id))?;
    assert_eq!(node.center().x, before.left() - px(INSIDE - 8.));
    run.desk.click(&relay.id)?;
    assert!(run.relays("run-evidence")[0].open);
    assert!(!run.relay()?.open);
    Ok(())
}

/// A relay that comes in while the person looks draws its node and is told once. One that was
/// there does neither, however many times its row opens.
#[test]
fn a_relay_moves_and_is_told_as_it_comes_in() -> Outcome {
    let whole = px(20.);
    let mut run = Cap::at("building", Role::Approver)?;
    run.says("I read the policy first.", None)?;
    assert_eq!(run.told(), [""; 0]);
    let other = opus_4_8();
    run.says("The limit lives", Some(&other))?;
    let node = format!("{}/node", run.relay()?.id);
    assert!(run.bounds(&node)?.size.width < whole, "it comes in");
    let told = [format!("cap: {RELAY}")];
    assert_eq!(run.told(), told);
    run.desk.passes(1_000)?;
    assert_eq!(run.bounds(&node)?.size.width, whole);

    run.moves("capping_on_opus_4_8")?;
    run.says(" in one place.", Some(&other))?;
    assert_eq!(run.bounds(&node)?.size.width, whole, "it is the same one");
    assert_eq!(run.told(), told);
    for _ in ["closes", "opens"] {
        run.desk.click(STEP)?;
    }
    assert_eq!(run.bounds(&node)?.size.width, whole);
    assert_eq!(run.told(), told);

    let mut run = Cap::at("capping_on_opus_4_8", Role::Approver)?;
    run.says("The limit lives", Some(&other))?;
    let node = format!("{}/node", run.relay()?.id);
    assert_eq!(run.bounds(&node)?.size.width, whole, "they found it there");
    assert_eq!(run.told(), [""; 0]);
    Ok(())
}

/// The relay to a session that goes on with the work of another comes in the same way.
///
/// Reached by: `crates/domain/src/relay.rs`
#[test]
fn a_relay_to_another_agent_profile_comes_in_too() -> Outcome {
    let mut run = Cap::at("building", Role::Approver)?;
    run.says("I read the policy first.", None)?;
    run.moves("capping_on_sol")?;
    let relay = run.relay()?;
    assert_eq!(relay.label, "Opus 5.6 then GPT 6.2 Sol, flagged request");
    let node = run.bounds(&format!("{}/node", relay.id))?;
    assert!(node.size.width < px(20.));
    assert_eq!(run.told().len(), 1);
    Ok(())
}

/// The incoming agent profile owns the relay, while the step and recipient keep their original role.
///
/// Reached by: `crates/render/src/relay.rs`, `crates/desktop/src/views/run_window/paint/relay.rs`
#[test]
fn a_named_fallback_takes_the_relay_and_the_recipient() -> Outcome {
    let mut run = Cap::after("capping_on_sol", Role::Approver, |daemon| {
        for session in &mut daemon.served().at.run.sessions {
            session.icon = Some(if session.agent_profile == "second" {
                AgentProfileIcon::Fox
            } else {
                AgentProfileIcon::Helmet
            });
        }
    })?;
    let relay = run.relay()?;
    assert_eq!(
        run.desk.label(&format!("{}/agent-profile", relay.id)),
        "Agent profile: second"
    );
    assert_eq!(
        run.desk.label(&format!("{STEP}/agent-profile")),
        "Agent profile: second"
    );
    let recipient = run.desk.at("run-recipient")?;
    assert_eq!(recipient.value, "To cap · builder");
    assert_eq!(recipient.description, "Agent profile: second");
    Ok(())
}

/// With less motion a relay is in its place at once, and is told all the same.
#[test]
fn a_relay_stands_still_with_less_motion() -> Outcome {
    let mut run = Cap::at("building", Role::Approver)?;
    run.desk.cx.update(|_, cx| cx.set_reduce_motion(true));
    run.says("The limit lives in one place.", Some(&opus_4_8()))?;
    let node = format!("{}/node", run.relay()?.id);
    assert_eq!(run.bounds(&node)?.size.width, px(20.));
    assert_eq!(run.told().len(), 1);
    Ok(())
}

/// The link of a relay opens the list of its role in Settings, in the main window also from a
/// window of the run's own. Whoever comes back finds the window as it was, with the relay open
/// where it stood.
///
/// Reached by: `crates/render/src/agent_profile_settings.rs`, `crates/desktop/src/connection/models.rs`
#[test]
fn who_takes_over_is_a_way_there_and_back() -> Outcome {
    for torn in [false, true] {
        let mut run = Cap::at("capping_on_opus_4_8", Role::Admin)?;
        run.says("The limit lives in one place.", Some(&opus_4_8()))?;
        let main = run.desk.window;
        if torn {
            run.desk.press(&crate::desk::primary("shift-o"))?;
            let own = run.desk.store.read_with(&run.desk.cx, |s, _| {
                let torn = s.torn_off_tabs.values().next();
                torn.and_then(|torn| torn.window_handle)
            });
            run.desk
                .look_at(own.ok_or("the run has no window of its own")?)?;
        }
        // A step at rest is open, and the thread does not fit the window.
        run.desk.click("step:plan:1")?;
        let relay = run.relay()?.id;
        run.desk.click(&relay)?;
        run.desk.is_this_big(WIDE, 420.)?;
        run.desk.press("home")?;
        let link = run.scrolls_to_the_link()?;
        let stood = run.bounds(&relay)?;
        run.desk.click(&link.id)?;

        run.desk.look_at(main)?;
        let list = run.desk.at("agent-profile-fallbacks")?;
        assert_eq!(list.label, "If builder can't run", "torn off: {torn}");
        if torn {
            continue;
        }
        run.desk.press("escape")?;
        let back = format!("sidebar-run-{}", run.run);
        run.desk.click(&back)?;
        assert_eq!(run.bounds(&relay)?, stood);
        assert!(run.relay()?.open);
        assert!(run.desk.at(&link.id)?.focused, "on the link they took");
        run.desk.press("home")?;
        assert!(run.desk.at("step:plan:1")?.open);

        // From another way in, the window starts where it always does.
        run.desk.click("nav-inbox")?;
        run.desk.click(&back)?;
        assert_ne!(run.desk.bounds(&relay), Some(stood));
    }
    Ok(())
}

/// The name a gateway gives a model is long and has no spaces. In the smallest window it breaks
/// inside the thread and inside the evidence: in a relay, at the end of an answer and in the
/// record.
///
/// Reached by: `crates/domain/src/relay.rs`
#[test]
fn a_long_name_breaks_inside_the_smallest_window() -> Outcome {
    let long = |model: &str| {
        format!("arn:aws:bedrock:eu-west-1:111122223333:inference-profile/eu.anthropic.{model}")
    };
    let other = stand_in(&long("claude-opus-5-6"), &long("claude-opus-4-8"));
    let mut run = Cap::after("building", Role::Approver, |daemon| {
        has_the_plan(daemon);
        let mut served = daemon.served();
        let mut sessions = served.at.run.sessions.iter_mut();
        let session = sessions.find(|session| session.id == cap());
        let session = session.expect("it caps");
        session.model_name = long("claude-opus-5-6");
        session.stand_in = Some(other.clone());
    })?;
    run.says("The limit lives in one place.", Some(&other))?;
    let (width, _) = SMALLEST;
    run.desk.is_this_big(width, TALL)?;
    let inside = |run: &mut Cap, column: &str, names: &[String]| -> Outcome {
        let column = run.bounds(column)?;
        for name in names {
            let at = run.bounds(name)?;
            let is_inside = at.left() >= column.left() && at.right() <= column.right();
            assert!(is_inside, "`{name}` at {at:?} of {column:?}");
            assert!(at.size.height > px(25.), "`{name}` breaks: {at:?}");
        }
        Ok(())
    };
    let relay = run.relay()?.id;
    inside(&mut run, "run-thread", &[relay, named("say:1:0/by")])?;
    let step = run.desk.find(|at| at.id.ends_with("/step:cap#open"));
    run.desk.click(&step.ok_or("the plan has the step")?.id)?;
    let relay = run.relays("run-evidence").pop().ok_or("no relay")?.id;
    let name = format!("page/{CAP}/say:1:0/by");
    inside(&mut run, "run-evidence", &[relay, name])?;
    run.desk.press("[")?;
    run.desk.click("run-record-steps")?;
    let steps = "page/step:build/model/0".to_string();
    inside(&mut run, "run-evidence", &[steps])
}
