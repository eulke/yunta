//! Every command a reader is told to type, written once: each [`NextStep`] as
//! the line a person or an agent types, what each does, and each action a run
//! offers as that line beside what it does to the run.
//!
//! Every surface that tells a reader what to type next writes it here: a page, a
//! refusal, a pull request's body, the JSON an agent reads. So a phrase met on
//! one surface is the phrase met on the next, and renaming a subcommand is a
//! change to this file. The CLI's clap declaration is what accepts each line.
//!
//! Every act is said in one register, as a person would ask for it, on every
//! surface: an order for an act that changes something (`stop it and everything
//! under it`), a noun phrase for one that shows something (`the whole page, in a
//! browser`). An act the palette offers is said in the palette's words, and every
//! page that offers the same act says those words beside its line: one act, one
//! phrase. A page's next steps are made of [`SaidStep`]s, which a step or an action
//! makes, never words a page brings.
//!
//! A line carries what the run is called by — its handle on a line a person
//! reads, its whole id on one an agent copies — and nothing else a reader
//! would have to invent: an option a reader picks stays `<option>`, because an
//! option id printed as an example gets pasted.

use surco::components::Next;
use surco::doc::Depth;
use yunta_core::events::GateWaitingPayload;
use yunta_core::step::{Arg, Choice, NextStep, Reach};
use yunta_core::{NodeId, OptionId, PackScope, RunId, WorkflowShape};
use yunta_replay::frame::{Action, Effect};

/// Who copies a command off a line: a person, who reads a run by its handle,
/// or an agent, which copies its whole id. Not who a page is for: both read
/// the same page, and only how a line names a run differs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reader {
    Person,
    Agent,
}

impl Reader {
    /// The run as this reader names it on a line: its handle for a person,
    /// its whole id for an agent.
    pub fn name_of(self, run: &RunId) -> &str {
        match self {
            Reader::Person => run.handle(),
            Reader::Agent => run.as_str(),
        }
    }
}

/// The command line a person types for `step`.
pub fn line(step: &NextStep) -> String {
    line_for(step, Reader::Person)
}

/// The command line `reader` types for `step`, the run named the way it
/// copies it.
pub fn line_for(step: &NextStep, reader: Reader) -> String {
    match step {
        NextStep::Status { run, node, depth } => status(reader.name_of(run), node.as_ref(), *depth),
        NextStep::Needs => "yunta status needs".to_string(),
        NextStep::Follow { run } => format!("yunta status {} --follow", reader.name_of(run)),
        NextStep::Resume { run } => format!("yunta resume {}", reader.name_of(run)),
        NextStep::Cancel { run } => format!("yunta cancel {}", reader.name_of(run)),
        NextStep::Close { run } => format!("yunta close {}", reader.name_of(run)),
        NextStep::Review { run } => format!("yunta review {}", reader.name_of(run)),
        NextStep::Open { run } => format!("yunta open {}", reader.name_of(run)),
        NextStep::Receipt { run } => format!("yunta receipt {}", reader.name_of(run)),
        NextStep::Stats { run } => format!("yunta stats {}", reader.name_of(run)),
        NextStep::History { workflow } => format!("yunta stats --workflow {workflow}"),
        NextStep::Graph { workflow } => format!("yunta graph {}", given(workflow, "<workflow>")),
        NextStep::RunGraph { run } => format!("yunta graph --run {}", reader.name_of(run)),
        NextStep::Verify { run } => format!("yunta verify {}", reader.name_of(run)),
        NextStep::ResolveGate { run, choice } => resolve_gate(reader.name_of(run), choice),
        NextStep::Run { workflow } => format!("yunta run {}", given(workflow, "<workflow>")),
        NextStep::Check { workflow } => format!("yunta check {}", given(workflow, "<workflow>")),
        NextStep::List => "yunta list".to_string(),
        NextStep::ListRuns { reach } => list_runs(*reach),
        NextStep::Schemas => "yunta schema".to_string(),
        NextStep::Schema { document, json } => schema(document, *json),
        NextStep::Doctor { sessions, full } => doctor(*sessions, *full),
        NextStep::Test { dir: None } => "yunta test".to_string(),
        NextStep::Test { dir: Some(dir) } => format!("yunta test --dir {dir}"),
        NextStep::Init { interactive } => format!("yunta init{}", flag(*interactive, " -i")),
        NextStep::NewWorkflow { name, shape } => new_workflow(name, *shape),
        NextStep::PackAdd { source, scope } => {
            pack_line("add", *scope, &[given(source, "<source>")])
        }
        NextStep::PackUpdate {
            pack,
            reference,
            from,
            scope,
        } => pack_update(*scope, pack, reference.as_ref(), from.as_ref()),
        NextStep::PackRemove { pack, scope } => pack_line("remove", *scope, &[&pack.to_string()]),
        NextStep::PackNew { pack } => format!("yunta pack new {pack}"),
        NextStep::PackList { scope } => pack_line("list", *scope, &[]),
        NextStep::PackAudit { pack, scope } => pack_line("audit", *scope, &[&pack.to_string()]),
        NextStep::Gc { dry_run } => format!("yunta gc{}", flag(*dry_run, " --dry-run")),
        NextStep::Help => "yunta --help".to_string(),
        NextStep::ShowCommit { commit } => format!("git show {commit}"),
    }
}

/// What stopping a run does, as the palette and every page that offers it say it.
const STOP: &str = "stop it and everything under it";

/// What closing a run does, as the palette and every page that offers it say it.
const CLOSE: &str = "close it for good";

/// What resuming a stalled run does, as the palette and every page that offers it say
/// it.
const CONTINUE: &str = "continue it from its log";

/// What resuming a run a person stopped does, as the glance at it and every page that offers
/// it say it.
const CONTINUE_WHERE_STOPPED: &str = "continue it where it stopped";

/// What answering a question a run asks does, as the palette over the run and the glance at it
/// say it.
pub(crate) const ANSWER_WHAT_IT_ASKS: &str = "answer what it asks";

/// What the receipt of a run that ended does, as the palette and every page that
/// offers it say it.
const WRITE_THE_RECEIPT: &str = "write the receipt";

/// What verifying a run does, as the palette and every page that offers it say it.
const VERIFY: &str = "verify its evidence";

/// What reviewing the plan a run waits on does, as every page that offers it says it: the
/// `review` step and the action a parked run offers are one command, `yunta review <run>`,
/// so they say one phrase.
const REVIEW_THE_PLAN: &str = "read the plan it waits on, and answer it there";

/// What following a run does, as the field's palette and every page that offers it say
/// it.
const FOLLOW: &str = "follow it as it moves";

/// What drawing a graph does, as an order: the palette over a run says it of the run's graph,
/// and the workflows' panel of the workflow pointed at. Not what a printed page's next step
/// says of `yunta graph`, which [`does`] says of [`NextStep::Graph`].
pub(crate) const DRAW_ITS_GRAPH: &str = "draw its graph";

/// What opening a run's whole chronicle does, as a run's palette says it: an act of its own
/// whose command, `yunta status <run> --follow`, following the run shares, so its row says
/// these words where [`does`] says following's. Not following, which the field's `enter`
/// takes.
pub const WHOLE_CHRONICLE: &str = "the run's whole chronicle";

/// What `step` does, as an order where it changes something and as what it shows where
/// it shows something, in the palette's words where a palette offers it; every page that
/// offers the step says the same beside its line, as help does. Not what an action does
/// to the run it names ([`effect`]), which a run's page says, in these words where the
/// palette words the act.
pub fn does(step: &NextStep) -> &'static str {
    if let Some(words) = users_pack_does(step) {
        return words;
    }
    match step {
        NextStep::Status { node, depth, .. } => status_does(node.is_some(), *depth),
        NextStep::Needs => surco::words::TO_WHAT_NEEDS_YOU,
        NextStep::Follow { .. } => FOLLOW,
        NextStep::Resume { .. } => CONTINUE,
        NextStep::Cancel { .. } => STOP,
        NextStep::Close { .. } => CLOSE,
        NextStep::Review { .. } => REVIEW_THE_PLAN,
        NextStep::Open { .. } => "the whole page, in a browser",
        NextStep::Receipt { .. } => WRITE_THE_RECEIPT,
        NextStep::Verify { .. } => VERIFY,
        NextStep::Stats { .. } => "what it cost, and where its time went",
        NextStep::History { .. } => "what the workflow's past runs cost",
        NextStep::Graph { .. } => "draw the workflow's graph",
        NextStep::RunGraph { .. } => DRAW_ITS_GRAPH,
        NextStep::ResolveGate { choice, .. } => resolve_gate_does(choice),
        NextStep::Run { .. } => "start a new run",
        NextStep::Check { .. } => "check the workflow, each broken rule named",
        NextStep::List => crate::screen::WORKFLOWS_YOU_CAN_RUN,
        NextStep::ListRuns { reach } => list_runs_does(*reach),
        NextStep::Schemas => "the shape of every document yunta reads",
        NextStep::Schema { json, .. } => schema_does(*json),
        NextStep::Doctor { sessions, full } => doctor_does(*sessions, *full),
        NextStep::Test { .. } => "run the project's workflow test cases",
        NextStep::Init { .. } => "prepare the repository for yunta",
        NextStep::NewWorkflow { .. } => "write a new workflow from a skeleton",
        NextStep::PackAdd { .. } => "install a pack",
        NextStep::PackUpdate { .. } => "update a pack to another reference",
        NextStep::PackRemove { .. } => "remove a pack",
        NextStep::PackNew { .. } => "write the skeleton a new pack starts from",
        NextStep::PackList { .. } => "the installed packs, each checked against the lock",
        NextStep::PackAudit { .. } => "audit everything a pack holds and asks for",
        NextStep::Gc { dry_run } => gc_does(*dry_run),
        NextStep::Help => "what yunta does, and every command it takes",
        NextStep::ShowCommit { .. } => "the commit the run's work is held in",
    }
}

/// What a step on the user's packs, which every project reads, does, in the register
/// [`does`] says every step in; `None` for every other step.
fn users_pack_does(step: &NextStep) -> Option<&'static str> {
    use PackScope::User;
    Some(match step {
        NextStep::PackAdd { scope: User, .. } => "install a pack every project reads",
        NextStep::PackUpdate { scope: User, .. } => {
            "update one of the user's packs to another reference"
        }
        NextStep::PackRemove { scope: User, .. } => "remove one of the user's packs",
        NextStep::PackList { scope: User } => "the user's packs, each checked against the lock",
        NextStep::PackAudit { scope: User, .. } => {
            "audit everything one of the user's packs holds and asks for"
        }
        _ => return None,
    })
}

/// What a `status` step does: one node whole, or the run at `depth`.
fn status_does(one_node: bool, depth: Depth) -> &'static str {
    match (one_node, depth) {
        (true, _) => "one node of the run, whole",
        (false, Depth::Glance) => "where the run stands",
        (false, Depth::Full) => "the run's whole story",
        (false, Depth::Dig) => "its story, with every trace it keeps",
    }
}

/// What a `resolve-gate` step does, as it chooses.
fn resolve_gate_does(choice: &Choice) -> &'static str {
    match choice {
        Choice::Asked => ANSWER_WHAT_IT_ASKS,
        Choice::Blank | Choice::Picked { .. } => "answer the decision it waits on",
    }
}

/// What listing the runs as far as `reach` does, in the field's palette's words, worded for
/// what it lists: a reach that leaves the closed runs out says the runs, and one with them
/// says every run or the closed too.
fn list_runs_does(reach: Reach) -> &'static str {
    match reach {
        Reach::Repository => "this repository's runs",
        Reach::WithClosed => "this repository's runs, the closed too",
        Reach::Machine => "the runs on this machine",
        Reach::MachineWithClosed => "every run on this machine, the closed too",
    }
}

/// What a `schema` step shows: the document's shape, or its JSON Schema.
fn schema_does(json: bool) -> &'static str {
    match json {
        true => "the JSON Schema an editor validates against",
        false => "a document's shape",
    }
}

/// What a `doctor` step does, as far as its flags reach.
fn doctor_does(sessions: bool, full: bool) -> &'static str {
    match (sessions, full) {
        (true, _) => "open a session on each agent binding",
        (false, true) => "check this machine, every check unfolded",
        (false, false) => "check adapters, git, forge, packs",
    }
}

/// What a `gc` step does, or would.
fn gc_does(dry_run: bool) -> &'static str {
    match dry_run {
        true => "what reclaiming would remove; nothing is removed",
        false => "remove orphaned checkouts",
    }
}

/// `yunta schema`, for `document`, or the JSON Schema of it with `json`.
fn schema(document: &Arg<String>, json: bool) -> String {
    format!(
        "yunta schema {}{}",
        given(document, "<document>"),
        flag(json, " --json")
    )
}

/// `yunta doctor`, a session opened per binding with `sessions`, every check unfolded
/// with `full`.
fn doctor(sessions: bool, full: bool) -> String {
    format!(
        "yunta doctor{}{}",
        flag(sessions, " --session"),
        flag(full, " --full")
    )
}

/// `yunta new`, for the workflow `name`, from the skeleton of `shape` when one is named.
fn new_workflow(name: &Arg<String>, shape: Option<WorkflowShape>) -> String {
    let shape = shape
        .map(|shape| format!(" --shape {}", shape.label()))
        .unwrap_or_default();
    format!("yunta new {}{shape}", given(name, "<name>"))
}

/// `yunta status`, for the run named `run`, one of its nodes, at a depth.
fn status(run: &str, node: Option<&NodeId>, depth: Depth) -> String {
    let node = node
        .map(|node| format!(" --node {node}"))
        .unwrap_or_default();
    let depth = match depth {
        Depth::Glance => "",
        Depth::Full => " --full",
        Depth::Dig => " --dig",
    };
    format!("yunta status {run}{node}{depth}")
}

/// `yunta resolve-gate` for the run named `run`, choosing as `choice` says.
fn resolve_gate(run: &str, choice: &Choice) -> String {
    match choice {
        Choice::Asked => format!("yunta resolve-gate {run}"),
        Choice::Blank => format!("yunta resolve-gate {run} <option>"),
        Choice::Picked { option, words } => {
            let words = flag(*words, " --text \"<answer>\"");
            format!("yunta resolve-gate {run} {option}{words}")
        }
    }
}

/// `yunta pack <verb>` on the store `scope` names, then `operands`: the user's
/// store carries `--global` right after the verb, this project's nothing.
fn pack_line(verb: &str, scope: PackScope, operands: &[&str]) -> String {
    let global = flag(scope == PackScope::User, " --global");
    let mut line = format!("yunta pack {verb}{global}");
    for operand in operands {
        line.push(' ');
        line.push_str(operand);
    }
    line
}

/// `yunta pack update` for `pack`, with optional target ref and `--from` source.
fn pack_update(
    scope: PackScope,
    pack: &yunta_core::PackRef,
    reference: Option<&Arg<String>>,
    from: Option<&Arg<String>>,
) -> String {
    let pack_name = pack.to_string();
    let mut operands: Vec<&str> = vec![&pack_name];
    if let Some(reference) = reference {
        operands.push(given(reference, "<ref>"));
    }
    if let Some(from) = from {
        operands.push("--from");
        operands.push(given(from, "<source>"));
    }
    pack_line("update", scope, &operands)
}

/// `yunta list --runs`, as far as `reach` reaches.
fn list_runs(reach: Reach) -> String {
    match reach {
        Reach::Repository => "yunta list --runs".to_string(),
        Reach::WithClosed => "yunta list --runs --full".to_string(),
        Reach::Machine => "yunta list --runs --all".to_string(),
        Reach::MachineWithClosed => "yunta list --runs --all --full".to_string(),
    }
}

/// `words` when `on`, and nothing otherwise: a flag a line carries or leaves out.
fn flag(on: bool, words: &str) -> &str {
    if on {
        words
    } else {
        ""
    }
}

/// What `effect` does to the run its action names, in the words beside its line and in the
/// register [`does`] says a step in: an order where it changes something, what it shows
/// where it shows something. The palette's words where the palette offers the act, the
/// glance's where only the glance at a run does, the step's where the action takes a
/// command [`does`] already words (reviewing a plan), and its own where none does.
pub fn effect(effect: Effect) -> &'static str {
    match effect {
        Effect::ContinuesFromLog => CONTINUE,
        Effect::ContinuesWhereStopped => CONTINUE_WHERE_STOPPED,
        Effect::WaitsForReset => "wait for the reset, then drive on",
        Effect::HandsBackOnceSettled => "hand it back once that is settled",
        Effect::RetriesOnceTreeChanged => "retry it once the run's tree changed",
        Effect::ReadsPlan => REVIEW_THE_PLAN,
        Effect::ShowsWhatItWaitsOn => "what it is waiting on",
        Effect::Stops => STOP,
        Effect::Closes => CLOSE,
        Effect::Certifies => WRITE_THE_RECEIPT,
        Effect::Verifies => VERIFY,
    }
}

/// An action as a reader meets it beside a run: its line, as `reader` types
/// it, and what it does.
pub fn said(action: &Action, reader: Reader) -> (String, &'static str) {
    SaidStep::of_action(action, reader).pair()
}

/// A command a reader is told to type, beside what it does in this module's words: a step
/// in [`does`]'s, an action a run offers in what it does to the run ([`effect`]). Made only
/// from a step or an action, so a page that tells a reader what to type next says it in the
/// words every other page does; [`next`] makes a page's next steps of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaidStep {
    line: String,
    does: &'static str,
}

impl SaidStep {
    /// `step`, as a person types it, beside what it does.
    pub fn of(step: &NextStep) -> Self {
        Self::for_reader(step, Reader::Person)
    }

    /// `step`, as `reader` types it, beside what it does.
    pub fn for_reader(step: &NextStep, reader: Reader) -> Self {
        SaidStep {
            line: line_for(step, reader),
            does: does(step),
        }
    }

    /// The step `action` takes, as `reader` types it, beside what it does to its run.
    pub fn of_action(action: &Action, reader: Reader) -> Self {
        SaidStep {
            line: line_for(&action.step, reader),
            does: effect(action.effect),
        }
    }

    /// The line and what it does, as a block or a document carries them.
    pub fn pair(self) -> (String, &'static str) {
        (self.line, self.does)
    }
}

/// The next steps a page ends on: each of `steps`, in order, a line beside what it does.
pub fn next(steps: impl IntoIterator<Item = SaidStep>) -> Next {
    Next {
        steps: steps.into_iter().map(SaidStep::pair).collect(),
    }
}

/// An argument as a line writes it: the value given, or the blank `name` a
/// reader fills in.
fn given<'a>(argument: &'a Arg<String>, name: &'a str) -> &'a str {
    match argument {
        Arg::Given(value) => value,
        Arg::Blank => name,
    }
}

/// The command that chooses each option `escalation` offers for `run_id`, in the menu's
/// order, with the option it chooses.
pub fn answering(run_id: &RunId, escalation: &GateWaitingPayload) -> Vec<(OptionId, String)> {
    escalation
        .options()
        .iter()
        .map(|option| {
            let step = NextStep::ResolveGate {
                run: run_id.clone(),
                choice: Choice::Picked {
                    option: option.id.clone(),
                    words: option.asks().is_some(),
                },
            };
            (option.id.clone(), line(&step))
        })
        .collect()
}

#[cfg(test)]
mod tests;
