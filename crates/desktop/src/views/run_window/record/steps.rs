//! Every step of the workflow in the order of its route, the ones the run left out too: what became
//! of each, and which model works in it.

use yunta_domain::event::{Event, EventBody};
use yunta_protocol::views::{DecisionSummaryView, NodeRouteView, RunView};
use yunta_render::relay::{step_agents, StepAgent};
use yunta_render::run_window::record::{
    at_event, decision_came, failed_attempt, failed_attempts_title, how_it_failed, step_says,
    steps_facts, steps_in_order, task_says, tasks_title, visits_say,
};
use yunta_render::run_window::{Action, LineTone};

use super::{named, on_the_clock};
use crate::views::run_window::evidence::entries;
use crate::views::run_window::paint::relay::heard;
use crate::views::run_window::piece::{Aside, Does, Piece, Telling, Voice, Who, SECTION};

pub(super) fn steps(tell: &mut Telling, run: &RunView) {
    let events = &tell.screen.shelf.events.held;
    let map = Does::OpenWorkflow;
    tell.buttons("map", 10., vec![("Open the workflow".into(), map)]);
    let facts = steps_facts(run);
    if !facts.is_empty() {
        tell.values("facts", 10., named(facts));
    }
    for node in steps_in_order(run) {
        one_step(tell, run, node, events);
    }
    if let Some(title) = tasks_title(run) {
        tell.heading("tasks", SECTION, title);
    }
    for task in &run.tasks {
        let name = format!("tasks/{}", task.id);
        listed(tell, &name, &task.title, &task_says(task));
    }
    if let Some(title) = failed_attempts_title(run) {
        tell.heading("failures", SECTION, title);
    }
    for (at, failure) in run.failures.iter().enumerate() {
        let title = failed_attempt(failure);
        let says = format!("{} · {}", on_the_clock(failure.at), how_it_failed(failure));
        listed(tell, &format!("failures/{at}"), &title, &says);
    }
}

fn listed(tell: &mut Telling, name: &str, title: &str, says: &str) {
    tell.say(name, 6., Voice::Body, title.to_string());
    tell.say(&format!("{name}/says"), 0., Voice::Soft, says.to_string());
}

fn one_step(tell: &mut Telling, run: &RunView, node: &NodeRouteView, events: &[Event]) {
    let path = node.path.as_str();
    let name = format!("step:{path}");
    match tell.screen.window.entry_of(&node.path) {
        Some(entry) => {
            let label = path.to_string().into();
            let does = Does::GoTo(entry.to_string().into());
            tell.press(&name, 10., Piece::Link { label, does });
        }
        None => tell.say(&name, 10., Voice::Strong, path.to_string()),
    }
    let says = step_says(run, node);
    tell.say(&format!("{name}/state"), 0., Voice::Soft, says);
    let agents = step_agents(&run.sessions, node).into_iter();
    for (at, StepAgent { role, figure }) in agents.enumerate() {
        let before = role.map(|role| format!("{role}:")).unwrap_or_default();
        let heard = [before.clone(), heard(&figure)].join(" ");
        let who = Who {
            before: before.into(),
            titles: false,
            after: figure.label().unwrap_or_default().to_string().into(),
            heard: heard.trim_start().to_string().into(),
            figure,
        };
        tell.put(&format!("{name}/model/{at}"), 0., Piece::Who(Box::new(who)));
    }
    let began = events.iter().filter_map(|event| match &event.body {
        EventBody::NodeStarted {
            node: held, visit, ..
        } if *held == node.path => Some((u64::from(*visit), event.seq.get())),
        _ => None,
    });
    if let Some(says) = visits_say(&began.collect::<Vec<_>>()) {
        tell.say(&format!("{name}/began"), 0., Voice::Soft, says);
    }
    let of_it = run.decisions.iter().filter(|held| held.node == node.path);
    for decision in of_it {
        one_decision(tell, &name, decision, events);
    }
}

fn one_decision(tell: &mut Telling, step: &str, decision: &DecisionSummaryView, events: &[Event]) {
    let label = decision_came(decision, entries(tell.screen));
    let resolved = events.iter().find(|event| {
        matches!(&event.body, EventBody::DecisionResolved { decision: at, .. } if *at == decision.id)
    });
    let entry = tell.screen.entry_of_decision(&decision.id);
    let does = if decision.open {
        Some(Does::Act(Action::GoTo(decision.id.clone())))
    } else {
        entry.map(|entry| Does::GoTo(entry.id.clone().into()))
    };
    let label = label.into();
    let opens = does.is_some();
    let mut says = vec![match does {
        Some(does) => Aside::Press { label, does },
        None => Aside::Words(label),
    }];
    if let Some(event) = resolved {
        says.push(Aside::Words(at_event(event.seq.get()).into()));
    }
    let tone = LineTone::Plain;
    let name = format!("{step}/decision:{}", decision.id);
    let mut row = tell.row(&name, 0., Piece::Under { tone, says });
    if opens {
        row = row.control(tell.key(&format!("{name}/0")));
    }
    tell.add(row);
}
