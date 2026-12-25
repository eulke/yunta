//! Every step of the workflow, the ones the run left out too, and what became of each.

use std::collections::BTreeMap;

use yunta_domain::event::{DecisionKind, Event, EventBody, RunStatus};
use yunta_protocol::views::{DecisionSummaryView, NodeRouteView, RunView};
use yunta_render::run_window::{Action, LineTone};

use super::on_the_clock;
use crate::views::run_window::piece::{short_commit, Aside, Does, Piece, Telling, Voice, SECTION};

pub(super) fn steps(tell: &mut Telling, run: &RunView) {
    let events = &tell.screen.shelf.events.held;
    let map = Does::OpenWorkflow;
    tell.buttons("map", 10., vec![("Open the workflow".into(), map)]);
    let mut began: BTreeMap<&str, u64> = BTreeMap::new();
    for event in events.iter() {
        if let EventBody::NodeStarted { node, .. } = &event.body {
            began.entry(node.as_str()).or_insert(event.seq.get());
        }
    }
    let mut nodes: Vec<&NodeRouteView> = run.route.nodes.iter().collect();
    nodes.sort_by_key(|node| began.get(node.path.as_str()).copied().unwrap_or(u64::MAX));
    for node in nodes {
        one_step(tell, run, node, events);
    }
    for (at, task) in run.tasks.iter().enumerate() {
        if at == 0 {
            let title = format!("Tasks {}", run.tasks.len());
            tell.heading("tasks", SECTION, title);
        }
        let commit = task.commit.as_ref().map(|commit| short_commit(commit));
        let says = [Some(task.id.clone()), Some(task.status.clone()), commit];
        let says: Vec<String> = says.into_iter().flatten().collect();
        listed(
            tell,
            &format!("tasks/{}", task.id),
            &task.title,
            &says.join(" · "),
        );
    }
    for (at, failure) in run.failures.iter().enumerate() {
        if at == 0 {
            let title = format!("Failed attempts {}", run.failures.len());
            tell.heading("failures", SECTION, title);
        }
        let title = format!("{} · attempt {}", failure.node, failure.visit);
        let kind = failure.kind.as_str().replace('_', " ");
        let exit = failure.exit_code.map(|code| format!(" · exit {code}"));
        let says = format!(
            "{} · {kind}{}",
            on_the_clock(failure.at),
            exit.unwrap_or_default()
        );
        listed(tell, &format!("failures/{at}"), &title, &says);
    }
}

/// Something with a line under it.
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
    let visits = (node.visits > 1).then(|| format!("{} visits", node.visits));
    let says = [
        Some(state_says(run, node)),
        visits,
        node.excluded_reason.clone(),
    ];
    let says: Vec<String> = says.into_iter().flatten().collect();
    let says = says.join(" · ");
    tell.say(&format!("{name}/state"), 0., Voice::Soft, says);
    let began: Vec<String> = (events.iter())
        .filter_map(|event| match &event.body {
            EventBody::NodeStarted {
                node: held, visit, ..
            } if *held == node.path => Some(format!("Visit {visit} at event {}", event.seq.get())),
            _ => None,
        })
        .collect();
    if began.len() > 1 {
        let says = began.join(" · ");
        tell.say(&format!("{name}/began"), 0., Voice::Soft, says);
    }
    let of_it = run.decisions.iter().filter(|held| held.node == node.path);
    for decision in of_it {
        one_decision(tell, &name, decision, events);
    }
}

fn one_decision(tell: &mut Telling, step: &str, decision: &DecisionSummaryView, events: &[Event]) {
    let label = match &decision.resolved_option {
        _ if decision.open => "Open decision".to_string(),
        Some(option) => format!("Decided: {option}"),
        None => "Decided: closed".to_string(),
    };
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
        let words = format!("at event {}", event.seq.get());
        says.push(Aside::Words(words.into()));
    }
    let tone = LineTone::Plain;
    let name = format!("{step}/decision:{}", decision.id);
    let mut row = tell.row(&name, 0., Piece::Under { tone, says });
    if opens {
        row = row.control(tell.key(&format!("{name}/0")));
    }
    tell.add(row);
}

/// How a step stands, in the words the Inbox and the list of runs use for the same.
fn state_says(run: &RunView, node: &NodeRouteView) -> String {
    let decision = (run.decisions.iter()).find(|held| {
        held.open && (held.node == node.path || node.parked_by.as_ref() == Some(&held.id))
    });
    if decision.is_some_and(|held| held.kind == DecisionKind::Failure) {
        return "Failed · review".to_string();
    }
    if decision.is_some() || node.parked_by.is_some() {
        return "Awaiting review".to_string();
    }
    let failed = (run.failures.iter())
        .any(|failure| failure.node == node.path && failure.visit == node.visits);
    let ended = matches!(run.status, RunStatus::Finished | RunStatus::Closed);
    let says = if failed && node.status != "finished" {
        "Last attempt failed"
    } else if !node.in_walk && node.visits == 0 {
        "Optional"
    } else if node.visits == 0 && ended {
        "Not visited"
    } else if run.status == RunStatus::Stopped && node.status == "running" {
        "Stopped"
    } else {
        return node.status.replace('_', " ");
    };
    says.to_string()
}
