//! A card that changes while a person reads it: what they read stays where it is, what they opened
//! and chose stays so, and a round that another one replaced is a line only for who was not
//! reading it. Its header goes along with them.

use gpui::{point, px, ScrollDelta, ScrollEvent};
use yunta_domain::id::{SessionId, Timestamp};
use yunta_domain::plan::card::{PlanCard, PlanStanding, PlanStepState, StepRow};
use yunta_protocol::thread::ThreadEntryBody;

use super::presses::index_of;
use super::{
    has, names_of, painted_in, says, shows, shows_at_work, step_of, steps_in, PLAN, WHOLE,
};
use crate::cards::card;
use crate::daemon::ScriptDaemon;
use crate::desk::{Outcome, SHORT};
use crate::relay::CAP;
use crate::window::{line, Seen};

/// How far into a part the person is.
const INTO: f32 = 30.;

/// The most the card takes from side to side.
const COLUMN: f32 = 760.;

/// More than any thread here is long.
const TO_THE_TOP: f32 = 100_000.;

/// Enough turns of the wheel to go by every name of a header.
const NAMES: usize = 40;

/// Enough lines for the end of the card to be able to go up out of the window.
const AFTER: usize = 60;

/// The names that are marked in `header`: the one of the card, or the one over the thread.
fn marked(seen: &mut Seen, header: &str) -> Vec<String> {
    let names = format!("{header}#index:");
    let painted = seen.desk.painted().into_iter();
    let marked = painted.filter(|at| at.on && at.id.starts_with(&names));
    marked.map(|at| at.id).collect()
}

/// Presses the name of `block` in the header that shows: the one over the thread, once it is there.
/// The names that do not fit in it scroll by.
fn goes_to(seen: &mut Seen, block: &str) -> Outcome {
    let names = [format!("over/{}", index_of(block)), index_of(block)];
    let shows = names.iter().find(|name| seen.desk.bounds(name).is_some());
    let name = shows.ok_or(format!("the header has no `{block}`"))?;
    let thread = seen.desk.bounds("run-thread").ok_or("the thread shows")?;
    // The column of the thread stands in the middle of it.
    let ends = thread.center().x + px(COLUMN / 2.);
    for _ in 0..NAMES {
        let at = seen.desk.bounds(name).ok_or("the name stays")?;
        if at.right() <= ends {
            return seen.desk.click(name);
        }
        seen.desk.cx.simulate_event(ScrollEvent {
            position: point(ends - px(COLUMN / 4.), at.center().y),
            delta: ScrollDelta::Pixels(point(px(-INTO), px(0.))),
            ..Default::default()
        });
        seen.desk.settle()?;
    }
    Err(format!("`{block}` never comes in sight"))
}

/// The person goes to `block` and a bit into it. Says the row they read and where it stands.
fn reads(seen: &mut Seen, block: &str) -> Outcome<(String, f32)> {
    goes_to(seen, block)?;
    seen.desk.turns_the_wheel("run-thread", -INTO)?;
    let painted = painted_in(&mut seen.desk, block);
    let rows = painted.iter().map(|at| super::row_of(&at.id).to_string());
    let thread = seen.desk.bounds("run-thread").ok_or("the thread shows")?;
    let within = |top: f32| top > f32::from(thread.top()) && top < f32::from(thread.bottom());
    for row in rows {
        if let Some((top, _)) = seen.row(&row).filter(|(top, _)| within(*top)) {
            return Ok((row, top));
        }
    }
    Err(format!("the person reads nothing of `{block}`"))
}

/// What the header that shows says first.
fn title(seen: &mut Seen) -> String {
    let headers = [format!("over/{PLAN}"), PLAN.to_string()].into_iter();
    let mut titles = headers.flat_map(|of| ["title", "fold"].map(|name| format!("{of}#{name}")));
    let title = titles.find(|id| seen.desk.shows(id));
    title.map(|id| seen.desk.label(&id)).unwrap_or_default()
}

/// The plan is approved while a person reads its risks: its steps come up to the beginning, what to
/// look at first goes, and the risks stay under their eyes. So they do when a step that ends says
/// more than before.
///
/// Reached by: `crates/testkit/data/plan_cards.json`, `crates/domain/src/plan/card.rs`.
#[test]
fn what_a_person_reads_stays_under_their_eyes() -> Outcome {
    let mut seen = shows("fix/proposed", SHORT)?;
    let (row, stood) = reads(&mut seen, "risks")?;
    assert_eq!(title(&mut seen), "Plan");
    seen.goes_on(|daemon| has(daemon, "fix/building"))?;
    assert_eq!(title(&mut seen), "Plan in progress");
    assert_eq!(seen.row(&row).map(|(top, _)| top), Some(stood));

    let mut grown = card("fix/building").card.clone();
    let step = step_of(&mut grown, "cap");
    step.also = vec!["Also changed a file, and another one, and one more".repeat(4); 5];
    seen.goes_on(|daemon| says(daemon, grown))?;
    assert_eq!(seen.row(&row).map(|(top, _)| top), Some(stood));
    Ok(())
}

/// A step ends while a person reads it beside the card: the card says so, and what they unfolded
/// and where their keyboard is stay.
#[test]
fn a_step_that_ends_closes_nothing() -> Outcome {
    let mut seen = shows_at_work("fix/building", WHOLE)?;
    let open = format!("{PLAN}/block:steps/step:attempt#open");
    seen.desk.click(&open)?;
    let proof = seen
        .desk
        .find(|at| at.id.ends_with("#proof") && at.is_under("run-evidence"));
    let proof = proof.ok_or("the step has a proof")?;
    assert!(!proof.open, "the proof is a line");
    seen.desk.click(&proof.id)?;
    assert!(seen.desk.at(&proof.id)?.open);
    let (at, says_before) = (seen.desk.focused()?.id, seen.desk.at(&open)?.description);
    assert!(!says_before.contains("done"), "{says_before}");

    let mut ended = card("fix/building").card.clone();
    step_of(&mut ended, "attempt").state = PlanStepState::Done;
    seen.goes_on(|daemon| says(daemon, ended))?;
    assert!(seen.desk.at(&open)?.description.contains("done"));
    assert!(seen.desk.at(&proof.id)?.open, "the proof stays open");
    assert_eq!(seen.desk.focused()?.id, at);
    Ok(())
}

/// The row of a step goes from the thread once the step is done. What its agent said opens beside
/// the card as it did while it worked.
///
/// Reached by: `crates/engine/src/thread/plan.rs`.
#[test]
fn a_finished_step_still_shows_what_its_agent_said() -> Outcome {
    let mut seen = shows_at_work("fix/building", WHOLE)?;
    seen.goes_on(|daemon| {
        let mut served = daemon.served();
        let agent: SessionId = CAP.parse().expect("the script has a session that caps");
        served
            .voices
            .insert(agent.clone(), "reads_first".to_string());
        let entries = &mut served.at.thread.entries;
        entries.retain(|entry| entry.id != "step:build:cap");
        for entry in entries {
            if let ThreadEntryBody::Plan { sessions, .. } = &mut entry.body {
                let step = "cap".parse().expect("the plan has a step that caps");
                sessions.insert(step, vec![agent.clone()]);
            }
        }
    })?;
    seen.desk
        .click(&format!("{PLAN}/block:steps/step:cap#open"))?;
    let said = seen.desk.at(&format!("page/{CAP}/talk#0"))?;
    assert_eq!(said.label, "I read the policy first.");
    Ok(())
}

/// A person chose a case of a screen to look at, and the card says one thing more.
#[test]
fn the_case_a_person_chose_stays() -> Outcome {
    let mut seen = shows("page/proposed", WHOLE)?;
    let painted = painted_in(&mut seen.desk, "picture").into_iter();
    let cases: Vec<_> = painted.filter(|at| at.id.contains("#case:")).collect();
    let last = cases.last().ok_or("the page has cases")?;
    assert!(!last.on, "another one shows first");
    seen.desk.click(&last.id)?;
    let mut another = card("page/proposed").card.clone();
    another.says = Some("round 2".to_string());
    seen.goes_on(|daemon| says(daemon, another))?;
    assert!(seen.desk.at(&last.id)?.on);
    assert_eq!(seen.desk.label(&format!("{PLAN}#says")), "round 2");
    Ok(())
}

/// Another round takes the place of the one on show.
fn is_replaced(daemon: &ScriptDaemon) {
    let replaced = PlanCard {
        title: "Plan, round 1".to_string(),
        says: Some("replaced by round 2".to_string()),
        standing: PlanStanding::Replaced,
        ..card("fix/proposed").card.clone()
    };
    says(daemon, replaced);
    let mut served = daemon.served();
    let entries = &mut served.at.thread.entries;
    let mut next = entries.iter().find(|entry| entry.id == PLAN).cloned();
    let next = next.as_mut().expect("the thread has the plan");
    next.id = "plan:plan:2".to_string();
    if let ThreadEntryBody::Plan {
        round, card: of, ..
    } = &mut next.body
    {
        *round = 2;
        *of = card("fix/round-2").card.clone();
    }
    entries.push(next.clone());
}

/// A round is replaced under somebody who reads it: it stays as it is until they go back to the
/// end and on to their answer, and then it is a line once something else comes.
#[test]
fn a_round_stays_open_while_it_is_read() -> Outcome {
    let mut seen = shows("fix/proposed", SHORT)?;
    let (row, stood) = reads(&mut seen, "outcomes")?;
    seen.goes_on(is_replaced)?;
    assert_eq!(title(&mut seen), "Plan, round 1 · replaced by round 2");
    assert_eq!(seen.row(&row).map(|(top, _)| top), Some(stood));

    seen.desk.press("end")?;
    seen.desk.click("run-text")?;
    seen.goes_on(|_| {})?;
    seen.desk.turns_the_wheel("run-thread", TO_THE_TOP)?;
    assert!(!seen.desk.at(&format!("{PLAN}#fold"))?.open);
    Ok(())
}

/// For somebody who was at the end of the thread it is a line, which says what became of it, opens
/// when it is pressed and stays open as the run goes on.
#[test]
fn a_replaced_round_is_a_line_that_opens() -> Outcome {
    let mut seen = Seen::after("plan_gate", SHORT, |daemon| {
        has(daemon, "fix/proposed");
        is_replaced(daemon);
    })?;
    seen.desk.press("home")?;
    let fold = format!("{PLAN}#fold");
    let line = seen.desk.at(&fold)?;
    assert_eq!(line.label, "Plan, round 1 · replaced by round 2");
    assert!(!line.open);
    let claim = format!("{PLAN}/block:claim#says:claim#0");
    assert!(!seen.desk.shows(&claim), "nothing of it shows");
    assert!(
        !seen.desk.shows(&index_of("risks")),
        "nor the names of its parts"
    );

    seen.desk.click(&fold)?;
    assert!(seen.desk.at(&fold)?.open);
    assert!(seen.desk.shows(&claim));
    seen.goes_on(|_| {})?;
    assert!(seen.desk.shows(&claim), "it stays open");
    seen.desk.click(&fold)?;
    assert!(!seen.desk.shows(&claim), "a second press folds it");
    Ok(())
}

/// The header stays over the thread while any of the card shows, with the part that is read marked,
/// and each name of it brings its part right under it.
#[test]
fn the_header_goes_along_with_who_reads() -> Outcome {
    let mut seen = Seen::after("plan_gate", SHORT, |daemon| {
        has(daemon, "move/proposed");
        let mut served = daemon.served();
        let lines = (0..AFTER).map(|at| line(&format!("after-{at}"), "Something happened"));
        served.at.thread.entries.extend(lines);
    })?;
    let over = format!("over/{PLAN}");
    seen.desk.press("home")?;
    assert!(
        !seen.desk.shows(&format!("{over}#names")),
        "the card has its own"
    );
    for (at, block) in names_of("move/proposed").into_iter().enumerate() {
        goes_to(&mut seen, block)?;
        // The header of the card itself stands over its first part.
        let header = if at == 0 { PLAN } else { &over };
        let name = format!("{header}#index:{block}");
        let names = seen.desk.bounds(&name);
        let names = names.ok_or(format!("it stays over `{block}`"))?;
        let (top, _) = seen
            .row(&format!("{PLAN}/block:{block}"))
            .ok_or("the part shows")?;
        let away = top - f32::from(names.bottom());
        assert!(
            (0. ..4.).contains(&away),
            "`{block}` stands {away} under it"
        );
        assert_eq!(marked(&mut seen, header), [name]);
    }
    seen.desk.press("end")?;
    assert!(
        !seen.desk.shows(&format!("{over}#names")),
        "the card went by"
    );
    Ok(())
}

/// The name a person presses is the one marked, also when the thread ends before its part can come
/// up to the header. Once they scroll by hand, with the wheel or with a key, it is the part they
/// read.
#[test]
fn a_name_that_was_pressed_is_marked_until_the_person_scrolls() -> Outcome {
    /// The last part fits in it with room to spare, so the thread ends before it comes up.
    const HIGH: f32 = 1_400.;
    let mut seen = shows("fix/proposed", HIGH)?;
    let last = names_of("fix/proposed").pop().ok_or("the card has names")?;
    let over = format!("over/{PLAN}");
    let of = |block: &str| [format!("over/{}", index_of(block))];
    for scrolls in ["the wheel", "up"] {
        seen.desk.press("home")?;
        goes_to(&mut seen, last)?;
        let (top, _) = seen
            .row(&format!("{PLAN}/block:{last}"))
            .ok_or("the part shows")?;
        let header = seen.desk.bounds(&of(last)[0]).ok_or("the header shows")?;
        assert!(
            top > f32::from(header.bottom()) + INTO,
            "the thread ends before `{last}` comes up"
        );
        assert_eq!(marked(&mut seen, &over), of(last), "the one they pressed");
        seen.goes_on(|_| {})?;
        assert_eq!(marked(&mut seen, &over), of(last), "and it stays");
        if scrolls == "the wheel" {
            seen.desk.turns_the_wheel("run-thread", 1.)?;
        } else {
            seen.desk.click("run-thread")?;
            seen.desk.press(scrolls)?;
        }
        let read = marked(&mut seen, &over);
        assert!(
            read.len() == 1 && read != of(last),
            "after {scrolls} it is what they read, and not {read:?}"
        );
    }
    Ok(())
}

/// How long is left until a moment goes on by itself, while nobody touches the window and with
/// nothing asked of the daemon.
#[test]
fn the_time_that_is_left_goes_on_by_itself() -> Outcome {
    let mut seen = shows_at_work("move/waits", WHOLE)?;
    let now = seen
        .desk
        .store
        .read_with(&seen.desk.cx, |s, _| s.clock.now());
    let waits_until = |moment: i64, is_past: bool| -> Outcome<PlanCard> {
        let mut soon = card("move/waits").card.clone();
        let person = steps_in(&mut soon).iter_mut().filter_map(|row| match row {
            StepRow::Person { until, past, .. } => until.as_mut().zip(Some(past)),
            _ => None,
        });
        let (until, past) = person.last().ok_or("a person waits until a moment")?;
        *until = Timestamp::from_millis(now.as_millis() + moment);
        *past = is_past;
        Ok(soon)
    };
    let soon = waits_until(125_000, false)?;
    seen.goes_on(|daemon| says(daemon, soon))?;
    let left = |seen: &mut Seen| {
        let painted = painted_in(&mut seen.desk, "steps").into_iter();
        let mut left = painted.filter_map(|at| Some(at.label.rsplit_once(" · in ")?.1.to_string()));
        left.next()
    };
    assert_eq!(left(&mut seen).as_deref(), Some("2 m"));
    seen.desk.daemon.served().holds = true;
    seen.desk.passes(10_000)?;
    assert_eq!(left(&mut seen).as_deref(), Some("1 m"));
    let asked = seen.desk.daemon.served().reads.clone();
    assert!(asked.is_empty(), "the daemon was asked for {asked:?}");

    seen.desk.daemon.served().holds = false;
    let answered = waits_until(125_000, true)?;
    seen.goes_on(|daemon| says(daemon, answered))?;
    assert_eq!(
        left(&mut seen),
        None,
        "nothing is left of what they answered"
    );
    Ok(())
}
