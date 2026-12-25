//! Every step of the workflow in the order of its route, the ones the run left out too: what became
//! of each, and which model works in it.

use yunta_domain::config::KnownCli;
use yunta_domain::event::{DecisionKind, Event, EventBody, RunStatus};
use yunta_protocol::views::{DecisionSummaryView, NodeRouteView, RunView, SessionView};
use yunta_render::run_window::{Action, LineTone};
use yunta_render::views::session_model;

use super::on_the_clock;
use crate::views::run_window::piece::{short_commit, Aside, Does, Piece, Telling, Voice, SECTION};

pub(super) fn steps(tell: &mut Telling, run: &RunView) {
    let events = &tell.screen.shelf.events.held;
    let map = Does::OpenWorkflow;
    tell.buttons("map", 10., vec![("Open the workflow".into(), map)]);
    for node in in_order(run) {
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

/// The steps as the route names them. One it does not name, like the ones a choice left out, goes
/// after them.
fn in_order(run: &RunView) -> Vec<&NodeRouteView> {
    let stops = &run.route.stops;
    let at = |node: &NodeRouteView| {
        stops
            .iter()
            .position(|it| it.node.as_ref() == Some(&node.path))
    };
    let mut nodes: Vec<&NodeRouteView> = run.route.nodes.iter().collect();
    nodes.sort_by_key(|node| at(node).unwrap_or(stops.len()));
    nodes
}

/// A model that works in a step.
#[derive(Debug, PartialEq, Eq)]
struct ModelAtWork {
    cli: Option<KnownCli>,
    /// `Opus 5.6 · High`, after the reviewer or the task it is of where the step has several.
    says: String,
}

/// The models of the sessions `node` opened the last time it ran. A session nobody opened yet
/// counts with the model it starts on.
fn models(run: &RunView, node: &NodeRouteView) -> Vec<ModelAtWork> {
    let of_it = || {
        run.sessions
            .iter()
            .filter(|session| session.node == node.path)
    };
    let last = of_it().map(|session| session.visit).max();
    let ran: Vec<&SessionView> = of_it()
        .filter(|session| Some(session.visit) == last)
        .collect();
    let of = |whose: &str, cli, model: &str| ModelAtWork {
        cli,
        says: format!("{whose}: {model}"),
    };
    if node.seats.len() > 1 {
        let reviewers = node.seats.iter().map(|seat| {
            let role = seat.role.as_str();
            // One that had to start again works in the last of its sessions.
            let mut latest_first = ran.iter().rev();
            match latest_first.find(|session| reviews_as(session) == Some(role)) {
                Some(session) => of(role, session.cli, &session_model(session)),
                None => of(role, seat.cli, &seat.model),
            }
        });
        return reviewers.collect();
    }
    let mut alike: Vec<ModelAtWork> = Vec::new();
    let started = ran
        .iter()
        .map(|session| (session.cli, session_model(session)));
    let starts = node.seats.iter().map(|seat| (seat.cli, seat.model.clone()));
    for (cli, says) in started.chain(starts.filter(|_| ran.is_empty())) {
        let model = ModelAtWork { cli, says };
        if !alike.contains(&model) {
            alike.push(model);
        }
    }
    if alike.len() < 2 {
        return alike;
    }
    let each = ran.iter().map(|session| {
        let own = session.accounting.as_ref();
        let task = own.and_then(|own| own.task.as_deref());
        of(
            task.unwrap_or(&session.runner),
            session.cli,
            &session_model(session),
        )
    });
    each.collect()
}

/// The reviewer whose place `session` has, which a fallback's runner is not.
fn reviews_as(session: &SessionView) -> Option<&str> {
    session.accounting.as_ref()?.review_role.as_deref()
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
    for (at, ModelAtWork { cli, says }) in models(run, node).into_iter().enumerate() {
        let words = says.into();
        tell.put(
            &format!("{name}/model/{at}"),
            0.,
            Piece::Model { cli, words },
        );
    }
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
    } else if node.status == "stopped" {
        "Stopped"
    } else {
        return node.status.replace('_', " ");
    };
    says.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_domain::id::{NodePath, RunnerName};
    use yunta_protocol::views::{SeatView, SessionAccounting, TookOverView};
    use yunta_testkit::run_thread::RecordedRun;

    fn recorded(state: &str) -> RunView {
        RecordedRun::in_state(state).expect("a recorded state").run
    }

    fn says(run: &RunView, path: &str) -> Vec<String> {
        let mut nodes = run.route.nodes.iter();
        let node = nodes.find(|node| node.path.as_str() == path);
        let models = models(run, node.expect("a step of the run"));
        models.into_iter().map(|model| model.says).collect()
    }

    #[test]
    fn the_steps_go_in_the_order_of_the_route() {
        let mut run = recorded("ship");
        let route: Vec<NodePath> = (run.route.stops.iter())
            .filter_map(|stop| stop.node.clone())
            .collect();
        run.route.nodes.reverse();
        let mut left_out = run.route.nodes[0].clone();
        left_out.path = NodePath::parse("a-step-left-out").expect("a path");
        run.route.nodes.insert(0, left_out);
        let told: Vec<NodePath> = (in_order(&run).into_iter())
            .map(|node| node.path.clone())
            .collect();
        assert_eq!(told[..route.len()], route);
        assert_eq!(told.last().expect("a step").as_str(), "a-step-left-out");
    }

    #[test]
    fn a_step_says_the_model_it_starts_with_until_its_session_opens() {
        let mut run = recorded("planning");
        assert_eq!(says(&run, "spec"), ["Opus 5.6 · High"]);
        assert_eq!(says(&run, "approve-plan"), [""; 0]);
        let session = &mut run.sessions[0];
        session.model_name = "GPT 6.3 Astra".to_string();
        session.effort = None;
        session.took_over = Some(TookOverView {
            from: "Opus 5.6".to_string(),
            because: "ran out of quota".to_string(),
        });
        assert_eq!(
            says(&run, "plan"),
            ["GPT 6.3 Astra, because Opus 5.6 ran out of quota"]
        );
    }

    #[test]
    fn each_reviewer_has_its_own_model() {
        let mut run = recorded("ship");
        let both = [
            "reviewer: Opus 5.6 · High",
            "reviewer-alt: Sonnet 5.6 · High",
        ];
        assert_eq!(says(&run, "review"), both);
        let mut reviews = run.sessions.iter_mut();
        let alt = reviews.find(|session| session.runner == "reviewer-alt");
        let alt = alt.expect("the session of the second reviewer");
        // A fallback has the runner of another one, and keeps the place it took.
        alt.runner = "reviewer".to_string();
        alt.model_name = "Opus 5.6".to_string();
        assert_eq!(says(&run, "review")[1], "reviewer-alt: Opus 5.6 · High");
        run.sessions
            .retain(|session| session.node.as_str() != "review");
        assert_eq!(says(&run, "review"), both, "what they start with");
    }

    #[test]
    fn tasks_say_whose_a_model_is_once_they_differ() {
        let mut run = recorded("building");
        assert_eq!(says(&run, "implement"), ["Opus 5.6 · High"]);
        let mut tasks = (run.sessions.iter_mut()).filter(|it| it.node.as_str() == "implement");
        let first = tasks.next().expect("the session of a task");
        first.accounting = Some(SessionAccounting {
            task: Some("overflow".to_string()),
            ..first.accounting.clone().unwrap_or_default()
        });
        first.model_name = "Sonnet 5.6".to_string();
        let told = says(&run, "implement");
        assert_eq!(told[0], "overflow: Sonnet 5.6 · High");
        assert!(told[1].ends_with(": Opus 5.6 · High"), "{told:?}");
    }

    #[test]
    fn reviewers_of_one_model_are_told_apart() {
        let mut run = recorded("planning");
        let node = &mut run.route.nodes[1];
        let seat = |role: &str| SeatView {
            role: RunnerName::parse(role).expect("a role"),
            ..node.seats[0].clone()
        };
        let two = vec![seat("first"), seat("second")];
        let path = node.path.to_string();
        node.seats = two;
        assert_eq!(
            says(&run, &path),
            ["first: Opus 5.6 · High", "second: Opus 5.6 · High"]
        );
    }
}
