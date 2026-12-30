//! Every step of the workflow in the order of its route, the ones the run left out too: what became
//! of each, and which model works in it.

use yunta_domain::event::{Event, EventBody};
use yunta_domain::visits::ordinal;
use yunta_protocol::thread::VisitLine;
use yunta_protocol::views::{DecisionSummaryView, NodeRouteView, RunView};
use yunta_render::relay::{step_agents, StepAgent};
use yunta_render::run_window::record::{
    at_event, decision_came, step_says, steps_facts, steps_in_order, task_says, visits_of,
    PLAN_STEPS,
};
use yunta_render::run_window::{Action, LineTone};
use yunta_render::views::tasks_of;

use super::{named, on_the_clock};
use crate::views::components::AgentProfileMark;
use crate::views::run_window::paint::relay::heard;
use crate::views::run_window::paint::{FILLED, VISITED};
use crate::views::run_window::piece::{
    Aside, Does, Piece, Stands, Telling, VisitOfStep, Voice, Who, SECTION,
};
use crate::views::signs;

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
    if !run.tasks.is_empty() {
        let stands = Stands::Filled {
            of: tasks_of(run),
            things: signs::STEPS,
        };
        let title = Piece::Heading {
            words: PLAN_STEPS.into(),
            stands: Some(stands),
        };
        let title = tell.row("tasks", SECTION, title);
        let counts = format!("{}/{FILLED}", title.key);
        tell.add(title.control(counts));
    }
    for task in &run.tasks {
        let name = format!("tasks/{}", task.id);
        listed(tell, &name, &task.title, &task_says(run, task));
    }
}

fn listed(tell: &mut Telling, name: &str, title: &str, says: &str) {
    tell.say(name, 6., Voice::Body, title.to_string());
    tell.say(&format!("{name}/says"), 0., Voice::Soft, says.to_string());
}

fn one_step(tell: &mut Telling, run: &RunView, node: &NodeRouteView, events: &[Event]) {
    let path = node.path.as_str();
    let name = format!("step:{path}");
    let row = tell.screen.window.row_of(&node.path);
    let does = row.map(|row| Does::GoTo(row.to_string().into()));
    let goes = does.is_some();
    let step = Piece::StepOfRecord {
        label: path.to_string().into(),
        does,
        visits: node.sign.clone(),
    };
    let mut row = tell.row(&name, 10., step);
    let controls = [
        (row.key.to_string(), goes),
        (format!("{}/{VISITED}", row.key), node.sign.is_some()),
    ];
    for (id, _) in controls.into_iter().filter(|(_, is_there)| *is_there) {
        row = row.control(id);
    }
    tell.add(row);
    let says = step_says(run, node);
    tell.say(&format!("{name}/state"), 0., Voice::Soft, says);
    let agents = step_agents(&run.sessions, node).into_iter();
    for (
        at,
        StepAgent {
            role,
            figure,
            agent_profile,
            icon,
        },
    ) in agents.enumerate()
    {
        let agent_profile = agent_profile
            .as_deref()
            .and_then(|name| AgentProfileMark::new(name, icon));
        let before = role.map(|role| format!("{role}:")).unwrap_or_default();
        let heard = [before.clone(), heard(&figure)].join(" ");
        let who = Who {
            before: before.into(),
            agent_profile,
            after: figure.label().unwrap_or_default().to_string().into(),
            heard: heard.trim_start().to_string().into(),
            figure,
        };
        tell.put(&format!("{name}/model/{at}"), 0., Piece::Who(Box::new(who)));
    }
    let thread = tell.screen.window.thread();
    let visits = thread.map_or(&[][..], |thread| visits_of(thread, &node.path));
    for visit in visits {
        let of = format!("{name}/visit:{}", visit.number);
        tell.put(&of, 0., Piece::VisitOfStep(one_visit(visit)));
    }
    let of_it = run.decisions.iter().filter(|held| held.node == node.path);
    for decision in of_it {
        one_decision(tell, &name, decision, events);
    }
}

fn one_visit(visit: &VisitLine) -> VisitOfStep {
    let rest = visit.more.iter().map(|more| format!(" · {more}"));
    let at = on_the_clock(visit.started.at);
    VisitOfStep {
        nth: ordinal(visit.number).into(),
        ended: visit.went.clone().into(),
        rest: rest.collect::<String>().into(),
        at: format!("{at} · event {}", visit.started.seq.get()).into(),
    }
}

fn one_decision(tell: &mut Telling, step: &str, decision: &DecisionSummaryView, events: &[Event]) {
    let label = decision_came(decision, tell.screen.entries());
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
