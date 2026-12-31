//! A step of a plan that waits for a person or a day, while the rest of the run goes on: what the
//! fold keeps of it and what the scheduler does with it.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::collections::BTreeMap;

use yunta_domain::check::{check_workflow, CheckContext, CheckedWorkflow};
use yunta_domain::config::{parse_single_config, Config, RunConfig};
use yunta_domain::document::DocumentKind;
use yunta_domain::event::{
    Actor, CriterionJudgment, DeadlineKind, DecisionKind, DecisionResolutionHow, Event, EventBody,
    Failure, HoldCause, RunStatus, StopReason, TaskCloser, TaskRef,
};
use yunta_domain::fold::{fold, RunState, Work};
use yunta_domain::id::{
    DecisionId, Digest, LeaseId, NodePath, OptionId, OutputName, ProjectId, RunId, Seq, SessionId,
    StepId, StepKind, TaskId, Timestamp, WorkflowName,
};
use yunta_domain::scheduler::{next, next_for_call, prefix_step, project_call_state, Step};
use yunta_domain::workflow::parse_workflow;

/// A plan two nodes build, beside a check that reads the plan and one that reads nothing.
const TWO_BUILDS: &str = r#"
version: 1
defaults: {role: builder, on_failure: {"*": ask}}
nodes:
  plan: {kind: agent, prompt: Plan, outputs: {tasks: tasks}}
  build: {kind: tasks, plan: nodes.plan.tasks, prompt: Build}
  other: {kind: tasks, plan: nodes.plan.tasks, prompt: Build}
  lint: {kind: command, script: "true"}
  ship: {kind: command, after: [build, other, lint], script: "true"}
"#;

fn checked(source: &str) -> CheckedWorkflow {
    let config: Config = parse_single_config(include_str!("fixtures/pack-config.yaml")).unwrap();
    let workflow = parse_workflow(source).unwrap();
    check_workflow(workflow, &config, &CheckContext::default()).unwrap()
}

fn path(node: &str) -> NodePath {
    NodePath::parse(node).unwrap()
}

fn decision(number: u128) -> DecisionId {
    DecisionId::from_parts(1_767_225_600_000, number)
}

/// A log written one event at a time, with the state it folds to.
struct Log {
    state: RunState,
    seq: Seq,
    /// The sequence of the plan the steps are of.
    plan: Seq,
}

impl Log {
    /// A run whose plan is accepted.
    fn planned() -> Self {
        let mut log = Self::created();
        log.plans("plan", 1);
        log
    }

    fn created() -> Self {
        let mut log = Self {
            state: RunState::default(),
            seq: Seq::FIRST,
            plan: Seq::FIRST,
        };
        log.write(EventBody::RunCreated {
            project: ProjectId::example(),
            target: None,
            workflow: WorkflowName::example(),
            workflow_digest: Digest::example(),
            config: Box::new(RunConfig::default()),
            base_sha: "a".repeat(40),
            inputs: BTreeMap::new(),
            given_gates: BTreeMap::new(),
            work_item_fingerprint: None,
            effective_level: None,
            spend_project: None,
            ask_always: false,
            agent_profile_overrides: BTreeMap::new(),
            models: Default::default(),
            merge_repair_item_id: None,
            workflow_pack: None,
            workflow_pack_digest: None,
            project_config_blob: None,
            remote_caller: false,
        });
        log
    }

    fn write(&mut self, body: EventBody) -> Seq {
        let at = self.seq;
        let event = Event {
            run: RunId::example(),
            seq: at,
            at: Timestamp::example(),
            actor: Actor::engine(),
            body,
        };
        self.state = fold(std::mem::take(&mut self.state), &event);
        self.seq = at.next();
        at
    }

    fn plans(&mut self, node: &str, visit: u32) {
        self.starts(node, visit);
        self.plan = self.write(EventBody::DocumentAccepted {
            node: path(node),
            visit,
            output: OutputName::parse("tasks").unwrap(),
            doc_kind: DocumentKind::Tasks,
            digest: Digest::example(),
            session: None,
            origin_seq: None,
        });
        self.finishes(node, visit);
    }

    fn starts(&mut self, node: &str, visit: u32) {
        self.write(EventBody::NodeStarted {
            node: path(node),
            visit,
            base_commit: "a".repeat(40),
            reads: vec![],
            run_changed_digest: None,
        });
    }

    fn finishes(&mut self, node: &str, visit: u32) {
        self.write(EventBody::NodeFinished {
            node: path(node),
            visit,
            outputs: BTreeMap::new(),
        });
    }

    fn fails(&mut self, node: &str, visit: u32) {
        self.write(EventBody::NodeFailed {
            node: path(node),
            visit,
            failure: Failure::Command {
                exit_code: Some(1),
                output: None,
            },
        });
    }

    fn step(&self, node: &str, task: &str) -> TaskRef {
        TaskRef {
            node: path(node),
            task: TaskId::parse(task).unwrap(),
            plan: self.plan,
        }
    }

    fn asks_about(&mut self, number: u128, step: TaskRef, parked_session: Option<SessionId>) {
        self.opens(number, step.node.clone(), Some(step), parked_session);
    }

    fn asks_about_the_run(&mut self, number: u128, node: &str) {
        self.opens(number, path(node), None, None);
    }

    fn opens(
        &mut self,
        number: u128,
        node: NodePath,
        about: Option<TaskRef>,
        parked_session: Option<SessionId>,
    ) {
        self.write(EventBody::DecisionOpened {
            decision: decision(number),
            decision_kind: match about {
                Some(_) => DecisionKind::StartStep,
                None => DecisionKind::Failure,
            },
            node,
            menu: vec![],
            commit: None,
            expires_at: None,
            parked_session,
            discarded_auto: None,
            allowed_approvers: None,
            about,
        });
    }

    fn answers(&mut self, number: u128) {
        self.write(EventBody::DecisionResolved {
            decision: decision(number),
            option: OptionId::parse("retry").unwrap(),
            text: None,
            how: DecisionResolutionHow::Person,
            checked_revision: None,
            outside_plan: None,
        });
    }

    fn holds(&mut self, step: TaskRef) -> Seq {
        self.write(EventBody::TaskHeld {
            task: step,
            until: Timestamp::from_millis(1_800_000_000_000),
            because: HoldCause::Day,
        })
    }

    fn day_comes(&mut self, held: Seq) {
        self.write(EventBody::DeadlineReached {
            source_seq: held,
            deadline_kind: DeadlineKind::TaskHold,
        });
    }

    fn rests(&mut self, node: &str, visit: u32) {
        self.write(EventBody::TasksRested {
            node: path(node),
            visit,
        });
    }

    fn takes_up(&mut self, node: &str, visit: u32) {
        self.write(EventBody::TasksTakenUp {
            node: path(node),
            visit,
        });
    }

    fn leases_the_tree(&mut self) {
        self.write(EventBody::TreeLeased {
            lease_id: LeaseId::example(),
            tree: "runs/one".into(),
            commit: "a".repeat(40),
            writable: true,
            warm: false,
        });
    }

    /// An agent begins to work on a step, in a tree of its own or in the one of the run.
    fn begins(&mut self, node: &str, task: &str, isolated: bool) {
        self.write(EventBody::TaskStarted {
            node: path(node),
            task: TaskId::parse(task).unwrap(),
            visit: 1,
            base_commit: "a".repeat(40),
            isolated,
            binding_seq: None,
            repair: None,
        });
    }

    fn closes(&mut self, node: &str, task: &str) {
        self.write(EventBody::TaskClosed {
            node: path(node),
            task: TaskId::parse(task).unwrap(),
            passed: true,
            commit: Some("b".repeat(40)),
            plan_digest: None,
            plan_origin: Some(self.plan.get()),
            spec_digest: None,
            spec_origin: None,
            closed_by: TaskCloser::Engine,
        });
    }

    fn work(&self, node: &str) -> Work {
        let visit = self.state.nodes.get(&path(node));
        visit.map_or(Work::None, |visit| visit.work)
    }

    /// What a list of runs reads: the status and whether the run holds a place.
    fn stands(&self) -> (RunStatus, bool) {
        (self.state.status, self.state.holds_place())
    }
}

fn tasks_of(node: &str, visit: u32) -> Step {
    let node = path(node);
    Step::RunTasks {
        step: StepId::derive(&node, visit, None, StepKind::Turn, 1),
        node,
        visit,
    }
}

fn names(steps: &[Step]) -> Vec<String> {
    let mut names = Vec::new();
    for step in steps {
        names.push(match step {
            Step::RunTasks { node, visit, .. }
            | Step::RunCommand { node, visit, .. }
            | Step::RunAgent { node, visit, .. } => format!("{node}@{visit}"),
            Step::OpenGate { node, .. } => format!("{node} asks"),
            Step::OpenFailureDecision { node, .. } => format!("asks about {node}"),
            Step::RouteFailure { from, to, .. } => format!("{from} to {to}"),
            other => format!("{other:?}"),
        });
    }
    names
}

/// The answer closes the question and lets go of the session that asked it. The step beside it
/// goes on, with the tree it writes.
#[test]
fn an_answer_about_a_step_cuts_nothing_that_works() {
    for asked_at in ["build", "other"] {
        let mut log = Log::planned();
        log.starts("other", 1);
        log.leases_the_tree();
        let before = log.state.nodes.clone();
        let session = SessionId::example();
        log.asks_about(1, log.step(asked_at, "one"), Some(session.clone()));
        assert_eq!(log.stands(), (RunStatus::Waiting, true), "{asked_at}");
        assert!(log.state.parked_sessions.contains_key(&session));

        log.answers(1);
        assert_eq!(log.state.nodes, before, "{asked_at}");
        assert_eq!(log.work("other"), Work::InFlight, "{asked_at}");
        assert_eq!(log.state.writer_lease_held_by, Some(path("other")));
        assert!(log.state.parked_sessions.is_empty());
        assert!(log.state.open_decisions.is_empty());
        assert_eq!(log.stands(), (RunStatus::Running, true), "{asked_at}");
    }
}

/// Asleep until the first thing that comes, whichever it is. What wakes the node takes it back to
/// the same visit.
#[test]
fn a_node_at_rest_goes_on_with_the_first_answer_or_day() {
    let plan = checked(TWO_BUILDS);
    let answer: fn(&mut Log, Option<Seq>) = |log, _| log.answers(1);
    let day: fn(&mut Log, Option<Seq>) = |log, held| log.day_comes(held.unwrap());
    // Whether a person is asked and whether a day has to come, then what comes first.
    for (asks, holds, first, left) in [
        (true, false, answer, RunStatus::Running),
        (false, true, day, RunStatus::Running),
        (true, true, answer, RunStatus::Running),
        (true, true, day, RunStatus::Waiting),
    ] {
        let mut log = Log::planned();
        log.starts("build", 1);
        log.leases_the_tree();
        if asks {
            log.asks_about(1, log.step("build", "one"), None);
        }
        let held = holds.then(|| log.holds(log.step("build", "two")));
        assert!(log.state.holds_place(), "it works until it rests");
        log.rests("build", 1);

        let resting = if asks {
            RunStatus::Waiting
        } else {
            RunStatus::Held
        };
        assert_eq!(log.stands(), (resting, false));
        assert_eq!(log.work("build"), Work::Asleep);
        assert_eq!(log.state.writer_lease_held_by, None);
        let beside = next(&log.state, &plan);
        assert!(
            !names(&beside).iter().any(|name| name.starts_with("build")),
            "{beside:?}"
        );

        first(&mut log, held);
        assert_eq!(log.work("build"), Work::Woken);
        assert_eq!(log.stands(), (left, true));
        assert_eq!(next(&log.state, &plan), [tasks_of("build", 1)]);

        log.takes_up("build", 1);
        assert_eq!(log.work("build"), Work::InFlight);
        assert_eq!(log.stands(), (left, true));
    }
}

/// Six questions one after another are one visit: only a new one spends from `limits.visits`.
#[test]
fn going_back_to_a_node_that_rested_spends_no_visit() {
    let plan = checked(TWO_BUILDS);
    let mut log = Log::planned();
    log.starts("build", 1);
    let spent = log.state.total_node_visits;
    log.state.config.limits.visits = spent;
    for number in 1..=6 {
        log.asks_about(number, log.step("build", "one"), None);
        log.rests("build", 1);
        log.answers(number);
        assert_eq!(next(&log.state, &plan), [tasks_of("build", 1)]);
        log.takes_up("build", 1);
    }
    assert_eq!(log.state.total_node_visits, spent);
    assert_eq!(log.state.nodes[&path("build")].visits, 1);
}

#[test]
fn of_two_nodes_at_rest_only_the_one_asked_about_goes_on() {
    let plan = checked(TWO_BUILDS);
    let mut log = Log::planned();
    for (number, node) in [(1, "build"), (2, "other")] {
        log.starts(node, 1);
        log.asks_about(number, log.step(node, "one"), None);
        log.rests(node, 1);
    }
    log.starts("lint", 1);
    assert_eq!(log.stands(), (RunStatus::Waiting, true), "lint works");
    log.finishes("lint", 1);
    assert_eq!(log.stands(), (RunStatus::Waiting, false));
    assert_eq!(next(&log.state, &plan), [], "`ship` waits and nothing ends");

    log.answers(2);
    assert_eq!(log.work("build"), Work::Asleep);
    assert_eq!(log.stands(), (RunStatus::Waiting, true));
    assert_eq!(next(&log.state, &plan), [tasks_of("other", 1)]);

    log.takes_up("other", 1);
    log.finishes("other", 1);
    assert_eq!(log.stands(), (RunStatus::Waiting, false));
    assert_eq!(next(&log.state, &plan), []);
}

/// A question about the run holds all of it, also the node an answer about its step woke.
#[test]
fn a_question_about_the_run_holds_what_rests_too() {
    let plan = checked(TWO_BUILDS);
    let mut log = Log::planned();
    log.starts("build", 1);
    log.asks_about(1, log.step("build", "one"), None);
    log.rests("build", 1);
    log.starts("lint", 1);
    log.fails("lint", 1);
    log.asks_about_the_run(2, "lint");
    log.answers(1);
    assert_eq!(log.work("build"), Work::Woken);
    assert_eq!(log.stands(), (RunStatus::Waiting, false));
    assert_eq!(next(&log.state, &plan), []);

    log.answers(2);
    assert_eq!(log.stands(), (RunStatus::Running, true));
    assert_eq!(next(&log.state, &plan), [tasks_of("build", 1)]);
}

/// With a step of `build` asked about, a failed `lint` goes to a person or tries again. Only a
/// route that writes the plan again waits, because the answer would be about a plan that is gone.
#[test]
fn a_failed_node_waits_for_the_answers_about_the_plan_its_route_writes_again() {
    let workflow = |route: &str| {
        checked(&format!(
            r#"
version: 1
defaults: {{role: builder, on_failure: {{"*": ask}}}}
nodes:
  read: {{kind: agent, prompt: Read, outputs: {{summary: text}}}}
  plan: {{kind: agent, prompt: Plan, context: [nodes.read.summary], outputs: {{tasks: tasks}}}}
  build: {{kind: tasks, plan: nodes.plan.tasks, prompt: Build}}
  repair: {{kind: agent, standby: true, prompt: Repair}}
  lint: {{kind: command, after: [plan], script: "true", on_failure: {{"*": {route}}}}}
"#
        ))
    };
    for (route, at_once, answered) in [
        ("ask", "asks about lint", "asks about lint"),
        ("{retry: 2}", "lint@2", "lint@2"),
        ("{to: repair, max: 2}", "lint to repair", "lint to repair"),
        ("{to: plan, max: 2}", "", "lint to plan"),
        ("{to: read, max: 2}", "", "lint to read"),
    ] {
        let plan = workflow(route);
        let mut log = Log::created();
        log.starts("read", 1);
        log.finishes("read", 1);
        log.plans("plan", 1);
        log.starts("build", 1);
        log.asks_about(1, log.step("build", "one"), None);
        log.rests("build", 1);
        log.starts("lint", 1);
        log.fails("lint", 1);
        assert_eq!(
            names(&next(&log.state, &plan)).join(", "),
            at_once,
            "{route}"
        );
        log.answers(1);
        assert_eq!(
            names(&next(&log.state, &plan)).join(", "),
            answered,
            "{route}"
        );
    }
}

/// What an agent left half done in the tree of the run is in the way of whoever works there next,
/// so its node goes on before anybody else starts. One that left nothing there is in nobody's way.
///
/// Reached by: `crates/engine/src/exec_loop/steps.rs`
#[test]
fn who_left_a_step_half_done_in_the_tree_of_the_run_keeps_it() {
    let plan = checked(TWO_BUILDS);
    let looks =
        "  look: {kind: gate, after: [plan], ask: always, options: [{id: fine, label: Fine}]}\n";
    let looked_at = checked(&(TWO_BUILDS.to_owned() + looks));
    let cases = [
        (true, vec!["other@1"], "other@1"),
        (false, vec![], "look asks"),
    ];
    for (isolated, meanwhile, with_a_gate) in cases {
        let mut log = Log::planned();
        log.starts("lint", 1);
        log.finishes("lint", 1);
        log.starts("build", 1);
        log.begins("build", "one", isolated);
        let session = Some(SessionId::example());
        log.asks_about(1, log.step("build", "one"), session);
        log.rests("build", 1);
        assert_eq!(names(&next(&log.state, &plan)), meanwhile, "{isolated}");
        // Somebody can be asked meanwhile, who works in no tree.
        let asks = names(&next(&log.state, &looked_at));
        assert_eq!(asks, [with_a_gate], "{isolated}");

        log.answers(1);
        assert_eq!(names(&next(&log.state, &plan))[0], "build@1", "{isolated}");
        log.takes_up("build", 1);
        log.closes("build", "one");
        log.asks_about(2, log.step("build", "two"), None);
        log.rests("build", 1);
        assert_eq!(names(&next(&log.state, &plan)), ["other@1"], "{isolated}");
    }
}

/// A plan written again is another plan, and building it is another visit. What the first one
/// waited for is over, whether or not somebody answers it.
#[test]
fn a_node_at_rest_begins_again_with_the_next_plan() {
    let plan = checked(TWO_BUILDS);
    for answered in [false, true] {
        let mut log = Log::planned();
        log.starts("build", 1);
        log.begins("build", "one", false);
        log.asks_about(1, log.step("build", "one"), None);
        log.rests("build", 1);
        log.plans("plan", 2);
        if answered {
            log.answers(1);
        }
        log.starts("lint", 1);
        log.finishes("lint", 1);
        assert_eq!(names(&next(&log.state, &plan)), ["build@2"], "{answered}");
        log.starts("build", 2);
        assert_eq!(log.work("build"), Work::InFlight);
        assert_eq!(log.state.tree_kept_by(), None, "{answered}");
    }
}

/// A called workflow reads its own nodes, questions and times under the names it knows them by,
/// and what it answers names them by their whole path again.
#[test]
fn a_node_of_a_called_workflow_rests_and_goes_on() {
    let inside = checked(TWO_BUILDS);
    let call = path("inner");
    let mut log = Log::planned();
    log.starts("inner", 1);
    log.write(EventBody::CallEntered {
        node: call.clone(),
        visit: 1,
        workflow: WorkflowName::example(),
        workflow_digest: Digest::example(),
        inputs: BTreeMap::new(),
        given_gates: BTreeMap::new(),
        call_depth: 1,
        workflow_pack: None,
        workflow_pack_digest: None,
        input_documents: BTreeMap::new(),
        prompt_files: BTreeMap::new(),
    });
    log.plans("inner/plan", 1);
    log.starts("inner/lint", 1);
    log.finishes("inner/lint", 1);
    log.starts("inner/other", 1);
    log.finishes("inner/other", 1);
    log.starts("inner/build", 1);
    log.asks_about(1, log.step("inner/build", "one"), None);
    let held = log.holds(log.step("inner/build", "two"));
    log.rests("inner/build", 1);
    assert_eq!(
        log.stands(),
        (RunStatus::Waiting, false),
        "a call is no work"
    );
    assert_eq!(log.work("inner"), Work::InFlight);

    let of_the_call = |log: &Log| {
        let frame = &log.state.active_calls[&call];
        let steps = next_for_call(&project_call_state(&log.state, &call, frame), &inside);
        let steps = steps.into_iter();
        let steps: Vec<_> = steps
            .map(|step| prefix_step(&call, frame.visit, step))
            .collect();
        steps
    };
    let within = project_call_state(&log.state, &call, &log.state.active_calls[&call]);
    let asked = within.open_decisions[&decision(1)].about.as_ref();
    assert_eq!(asked.unwrap().node, path("build"));
    assert_eq!(within.held_tasks[&held].task.node, path("build"));
    assert_eq!(of_the_call(&log), []);

    log.day_comes(held);
    assert_eq!(log.stands(), (RunStatus::Waiting, true));
    assert_eq!(of_the_call(&log), [tasks_of("inner/build", 1)]);
    log.takes_up("inner/build", 1);
    log.rests("inner/build", 1);
    log.answers(1);
    assert_eq!(log.stands(), (RunStatus::Running, true));
    assert_eq!(of_the_call(&log), [tasks_of("inner/build", 1)]);

    // The question of another call holds nothing here, and keeps the name the run knows.
    log.takes_up("inner/build", 1);
    log.finishes("inner/build", 1);
    log.asks_about(2, log.step("elsewhere/build", "one"), None);
    let within = project_call_state(&log.state, &call, &log.state.active_calls[&call]);
    let asked = within.open_decisions[&decision(2)].about.as_ref();
    assert_eq!(asked.unwrap().node, path("elsewhere/build"));
    assert_eq!(names(&of_the_call(&log)), ["inner/ship@1"]);
}

/// The end of a call ends what goes on beneath it, so nothing of it holds the run afterwards.
#[test]
fn a_call_that_ends_leaves_nothing_at_rest() {
    let ends: [fn(&mut Log); 2] = [|log| log.finishes("inner", 1), |log| log.fails("inner", 1)];
    for end in ends {
        let mut log = Log::planned();
        log.starts("inner", 1);
        log.starts("inner/build", 1);
        log.holds(log.step("inner/build", "one"));
        log.rests("inner/build", 1);
        end(&mut log);
        assert_eq!(log.work("inner/build"), Work::None);
        assert!(log.state.held_tasks.is_empty());
        assert_eq!(log.stands(), (RunStatus::Running, true));
    }
}

/// The plan is written again while a step of the old one waits for a day. That day wakes nobody:
/// the new plan has steps of its own, and the same name is not the same step.
#[test]
fn the_day_of_a_step_of_an_older_plan_wakes_nobody() {
    let says_something: [fn(&mut Log); 2] = [
        |log| {
            log.holds(log.step("build", "one"));
        },
        |log| log.asks_about(1, log.step("build", "one"), None),
    ];
    for new_plan_waits in says_something {
        let mut log = Log::planned();
        log.starts("build", 1);
        let old = log.holds(log.step("build", "one"));
        log.fails("build", 1);
        log.plans("plan", 2);
        log.starts("build", 2);
        new_plan_waits(&mut log);
        log.rests("build", 2);
        let before = log.state.clone();

        log.day_comes(old);
        assert_eq!(log.work("build"), Work::Asleep);
        assert_eq!(log.stands(), (before.status, false));
        assert_eq!(log.state.held_tasks, before.held_tasks);
    }
    // While the node works, its day changes nothing either.
    let mut log = Log::planned();
    log.starts("build", 1);
    let old = log.holds(log.step("build", "one"));
    log.plans("plan", 2);
    log.starts("build", 2);
    log.day_comes(old);
    assert_eq!(log.work("build"), Work::InFlight);
}

/// A stop takes the place away and nothing of what waits: the run goes on where it rested. Its
/// end leaves nothing.
#[test]
fn a_run_at_rest_is_stopped_resumed_and_ended() {
    let plan = checked(TWO_BUILDS);
    let at_rest = || {
        let mut log = Log::planned();
        for node in ["lint", "other"] {
            log.starts(node, 1);
            log.finishes(node, 1);
        }
        log.starts("build", 1);
        log.holds(log.step("build", "two"));
        log.asks_about(1, log.step("build", "one"), Some(SessionId::example()));
        log.rests("build", 1);
        log
    };
    let stops = [
        EventBody::RunStopped {
            reason: StopReason::Person,
        },
        EventBody::EngineFault {
            fault_id: "fault".into(),
            detail: "detail".into(),
        },
    ];
    for stop in stops {
        let mut log = at_rest();
        log.write(stop);
        assert_eq!(log.stands(), (RunStatus::Stopped, false));
        let resumed = EventBody::RunResumed {
            agent_profile_override: None,
            step: None,
            versions: BTreeMap::new(),
        };
        log.write(resumed.clone());
        assert_eq!(log.stands(), (RunStatus::Waiting, false));
        assert_eq!(log.work("build"), Work::Asleep);
        assert_eq!(next(&log.state, &plan), []);

        // An answer that comes while the run is stopped is read when it goes on.
        log.write(EventBody::RunStopped {
            reason: StopReason::Person,
        });
        log.answers(1);
        assert_eq!(log.stands(), (RunStatus::Stopped, false));
        log.write(resumed);
        assert_eq!(log.stands(), (RunStatus::Running, true));
        assert_eq!(next(&log.state, &plan), [tasks_of("build", 1)]);
    }
    let ends = [
        EventBody::RunClosed,
        EventBody::RunFinished {
            outcome: yunta_domain::event::RunOutcome::Delivered,
            receipt: Digest::example(),
        },
    ];
    for end in ends {
        let mut log = at_rest();
        log.write(end);
        assert!(!log.state.holds_place());
        assert_eq!(log.work("build"), Work::None);
        assert!(log.state.held_tasks.is_empty());
        assert!(log.state.open_decisions.is_empty());
        assert!(log.state.parked_sessions.is_empty());
    }
}

/// Delivery proves the steps of the plan, so a step left out makes it judge the same commit again.
#[test]
fn a_step_left_out_has_the_delivery_judged_again() {
    let plan = checked(TWO_BUILDS);
    let mut log = Log::planned();
    log.write(EventBody::CommitRecorded {
        sha: "b".repeat(40),
        node: path("build"),
        task: None,
        step: StepId::example(),
    });
    for node in ["build", "other", "lint", "ship"] {
        log.starts(node, 1);
        log.finishes(node, 1);
    }
    let judged = EventBody::DeliveryJudged {
        step: StepId::example(),
        commit: "b".repeat(40),
        delivery_point: "end".into(),
        results: Vec::<CriterionJudgment>::new(),
        includes_enclosing_invariants: true,
    };
    log.write(judged);
    assert!(matches!(next(&log.state, &plan)[..], [Step::Finish { .. }]));
    log.write(EventBody::TaskLeftOut {
        task: log.step("build", "one"),
        decision: decision(1),
    });
    assert!(matches!(
        next(&log.state, &plan)[..],
        [Step::DeliveryJudge { .. }]
    ));
}

/// What a log without steps that wait says is written as it always was, so its events and the
/// digest of its receipt stay the same.
#[test]
fn an_event_that_names_no_step_and_no_person_says_nothing_of_them() {
    let closed = EventBody::TaskClosed {
        node: path("build"),
        task: TaskId::parse("one").unwrap(),
        passed: true,
        commit: None,
        plan_digest: None,
        plan_origin: None,
        spec_digest: None,
        spec_origin: None,
        closed_by: TaskCloser::Engine,
    };
    let written = serde_json::to_value(&closed).unwrap();
    assert!(written.get("closed_by").is_none(), "{written}");
    assert_eq!(
        serde_json::from_value::<EventBody>(written).unwrap(),
        closed
    );

    let mut log = Log::planned();
    log.asks_about_the_run(1, "build");
    let asked = serde_json::to_value(&log.state.open_decisions[&decision(1)]).unwrap();
    assert!(asked.get("about").is_none(), "{asked}");
}
