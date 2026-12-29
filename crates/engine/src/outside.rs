//! What one session may do with the files its plan does not name ([`Outside`]): what comes of a
//! request, and what the session still owes when it ends.
//!
//! The tool a step asks with and the closing of its session ask here, so an edit made without
//! asking gets the answer it would have had before. Neither keeps what was let in: both read it
//! from the log ([`OutsideRecord`]), with the events they already hold.
//!
//! A file that the plan names needs nothing. For the others there are two questions, and a wide
//! scope tells them apart: whether the step may write it, which the choices in force answer
//! ([`Leeway`]), and why it does, which it always says.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use yunta_contract::rules::{RuleId, ToolRefusal};
use yunta_domain::document::SpecDocument;
use yunta_domain::event::{Event, EventBody};
use yunta_domain::fold::RunState;
use yunta_domain::id::{DecisionId, NodePath, Seq, TaskId};
use yunta_domain::outline::enumeration;
use yunta_domain::outside_plan::{
    named_by_a_plan, named_by_a_step, AnsweredBy, AskedUnder, Asker, Leeway, OutsideFile,
    OutsidePlan, OutsideRecord, StepScope, Verdict,
};
use yunta_domain::path_pattern::PathPattern;
use yunta_domain::plan::work::PlanWork;
use yunta_domain::plan::{PlanDocument, PlanStep};
use yunta_domain::protected::OpenedSettings;
use yunta_domain::workflow::{NodeKind, TaskPlanSource, Workflow};
use yunta_protocol::error::ProtocolError;
use yunta_sandbox::confinement::{canonicalize_best_effort, normalize_lexical};

use crate::engine::Engine;
use crate::exec_loop::prompt::{PlanSource, ResolvedPlanAndSpec};
use crate::tools::validate::is_safe_tree_relative_path;

/// What one session was given, before it asks for anything.
#[derive(Debug, Clone)]
pub struct Outside {
    pub asker: Asker,
    pub scope: StepScope,
    pub leeway: Leeway,
}

/// Files of one request that got the same answer from the same one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Taken {
    pub files: Vec<OutsideFile>,
    pub by: AnsweredBy,
}

impl Taken {
    #[must_use]
    pub fn paths(&self) -> Vec<String> {
        paths_of(&self.files)
    }
}

/// Where each of `files` is.
#[must_use]
pub fn paths_of(files: &[OutsideFile]) -> Vec<String> {
    files.iter().map(|file| file.path.clone()).collect()
}

/// The name that Git has for the file or folder an agent `wrote`, from the root of `tree`. A folder
/// ends in `/`, and so does one that is not there and was written as one. `None` when it names
/// nothing of the tree.
///
/// What is closed, what a choice asks about and what a session changed go by the names of Git. A
/// disk opens a file by others too: `Docs/limits.md` on a Mac, and the name of a link. To write in
/// a link changes what it leads to, so it is a file of its own only once the session changed it.
#[must_use]
pub(crate) fn name_in(
    tree: &Path,
    wrote: &str,
    is_changed: impl Fn(&str) -> bool,
) -> Option<String> {
    let wrote = wrote.trim();
    let name = wrote.strip_suffix("/**").unwrap_or(wrote);
    let is_a_pattern = name.contains(['*', '?']) || (name.contains('{') && name.contains(','));
    if is_a_pattern || name.starts_with('~') || !is_safe_tree_relative_path(name) {
        return None;
    }
    let tree = canonicalize_best_effort(tree);
    let from_the_root = |path: &Path| Some(path.strip_prefix(&tree).ok()?.to_str()?.to_string());
    let at = normalize_lexical(&tree.join(name));
    if at.is_symlink() {
        if let Some(link) = from_the_root(&at).filter(|link| is_changed(link)) {
            return Some(link);
        }
    }
    let found = canonicalize_best_effort(&at);
    let is_a_folder = if found.exists() {
        found.is_dir()
    } else {
        name != wrote || name.ends_with('/')
    };
    let end = if is_a_folder { "/" } else { "" };
    let name = from_the_root(&found).filter(|name| !name.is_empty());
    name.map(|name| name + end)
}

/// What a person is asked when `who` needs `files`.
#[must_use]
pub(crate) fn question(who: &str, files: &[OutsideFile]) -> String {
    format!("Let {who} change {}?", enumeration(&paths_of(files), "and"))
}

/// What a person looks at before they answer about `files`.
#[must_use]
pub(crate) fn look_first(files: &[OutsideFile], for_a_setting: bool) -> Option<String> {
    let named = |which: Vec<String>, one: &str, many: &str| match which.as_slice() {
        [] => None,
        [_] if files.len() == 1 => Some(format!("It is {one}")),
        [file] => Some(format!("{file} is {one}")),
        _ => Some(format!("{} are {many}", enumeration(&which, "and"))),
    };
    let tests = files.iter().filter(|file| file.test.is_some());
    let tests = tests.map(|file| file.path.clone()).collect();
    let nothing_opened = OpenedSettings::default();
    let settings = paths_of(files).into_iter();
    let settings = settings.filter(|file| for_a_setting && nothing_opened.are_widened_by(file));
    let said = [
        named(tests, "an existing test.", "existing tests."),
        named(
            settings.collect(),
            "a setting of your tools, and what it says runs on your machine.",
            "settings of your tools, and what they say runs on your machine.",
        ),
    ];
    let said: Vec<String> = said.into_iter().flatten().collect();
    (!said.is_empty()).then(|| said.join(" "))
}

/// How a person knows `step` of `plan`: `step 3`.
#[must_use]
pub(crate) fn numbered(plan: &PlanDocument, step: &TaskId) -> Option<String> {
    Some(format!("step {}", plan.number(step)?))
}

/// How a person knows a step of the workflow in the middle of a sentence: `the change step`. One
/// can be called by a verb, and nobody reads `Let change change src/a.rs?` at once.
#[must_use]
pub(crate) fn named(step: &str) -> String {
    format!("the {step} step")
}

/// What comes of a request that nothing refuses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// What the step takes now, without the files that its plan names.
    pub taken: Vec<Taken>,
    /// The question where a person already has some of the files. Nobody is asked for them again.
    pub waits: Option<DecisionId>,
    pub rest: Rest,
}

/// The files of a request that the step does not take now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rest {
    Nothing,
    /// A person says whether it takes them.
    Ask {
        files: Vec<OutsideFile>,
        /// They are asked only because one is a setting of their tools.
        for_a_setting: bool,
    },
    /// Nobody is asked, and it does without them.
    DoWithout(Vec<OutsideFile>),
}

/// Why nothing of a request is taken or asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// Nobody can say yes to these.
    Closed(Vec<String>),
    /// The project keeps its agents to the tests, and these are not among them.
    ShutOut(Vec<String>),
    /// These tests were there before the run, and the request does not say what they expected, or
    /// what they expect now.
    Untold(Vec<String>),
    /// A person already told this step to do without these.
    SaidNo(Vec<String>),
}

impl From<Refusal> for ToolRefusal {
    fn from(refusal: Refusal) -> Self {
        let (rule, why, remedy) = match refusal {
            Refusal::Closed(files) => (
                RuleId::ProtectedPaths,
                format!(
                    "nobody can say yes to: {}. Nothing was taken",
                    files.join(", ")
                ),
                "Do without them, and ask for the other files in another call. A folder is closed \
                 when something in it is: name the files you need of it.",
            ),
            Refusal::ShutOut(files) => (
                RuleId::ScopeAllowed,
                format!(
                    "this project lets an agent change only its tests (`workspace.test_paths`), \
                     and these are none: {}",
                    files.join(", ")
                ),
                "Do without them and say so in your summary.",
            ),
            Refusal::Untold(files) => (
                RuleId::ScopeAllowed,
                format!(
                    "these tests were there before the run: {}",
                    files.join(", ")
                ),
                "Name each one as `{ path, expected, expects }`: what it checked, and what it \
                 checks now. Leave `expects` out only when you remove the test.",
            ),
            Refusal::SaidNo(files) => (
                RuleId::ScopeAllowed,
                format!(
                    "a person told this step to do without: {}",
                    files.join(", ")
                ),
                "Do without them and say so in your summary.",
            ),
        };
        Self {
            rule,
            why,
            remedy: remedy.to_string(),
        }
    }
}

/// The files a session changed and cannot leave as they are.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Owed {
    /// Nobody said why they changed.
    pub unsaid: Vec<String>,
    /// The step was told to do without them.
    pub without: Vec<String>,
    /// Tests from before the run, with nothing said of what they expected or expect now.
    pub untold: Vec<String>,
    /// The project keeps its agents to the tests.
    pub shut_out: Vec<String>,
}

impl Owed {
    /// All of them, once each.
    #[must_use]
    pub fn files(&self) -> Vec<String> {
        let kinds = [&self.unsaid, &self.without, &self.untold, &self.shut_out];
        kinds.into_iter().flatten().cloned().collect()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// What the agent reads, with the ways out of each kind.
    #[must_use]
    pub fn says(&self) -> String {
        let mut lines = Vec::new();
        if !self.unsaid.is_empty() {
            lines.push(format!(
                "neither your plan nor your scope names these files, and you did not say why they \
                 change: {}. Say why with `go_outside_plan`, one call for all of them, or put them \
                 back.",
                self.unsaid.join(", ")
            ));
        }
        if !self.untold.is_empty() {
            lines.push(format!(
                "these tests were there before the run: {}. Say with `go_outside_plan` why they \
                 change, what each one expected and what it expects now, or put them back.",
                self.untold.join(", ")
            ));
        }
        if !self.without.is_empty() {
            lines.push(format!(
                "you were told to do without these files: {}. Put them back, and say so in your \
                 summary.",
                self.without.join(", ")
            ));
        }
        if !self.shut_out.is_empty() {
            lines.push(format!(
                "this project lets an agent change only its tests. Put these files back: {}.",
                self.shut_out.join(", ")
            ));
        }
        lines.join("\n")
    }
}

/// What a session works on.
#[derive(Debug, Clone)]
pub(crate) struct Assignment<'a> {
    pub state: &'a RunState,
    pub workflow: &'a Workflow,
    pub node: &'a NodePath,
    pub tree: &'a Path,
}

impl Assignment<'_> {
    /// For a step of the workflow with `scope`, beside the plan of the run when it has one.
    pub(crate) fn of_the_workflow(
        &self,
        engine: &Engine,
        scope: &[String],
        plan: Option<PlanInForce>,
    ) -> Result<Outside, ProtocolError> {
        let (under, named) = plan.map(|plan| (plan.under, plan.named)).unzip();
        let scope = StepScope::of_the_workflow(scope, named);
        let under = under.unwrap_or(AskedUnder::Accepted(None));
        self.with(engine, scope, None, under, &[])
    }

    /// For `step` of the plan that came in `plan`. `proofs` are the ones that another step of the
    /// workflow wrote ahead, and `ahead` where those of this step are in the tree.
    pub(crate) fn of_a_plan(
        &self,
        engine: &Engine,
        step: &PlanStep,
        plan: Option<Seq>,
        proofs: Option<&SpecDocument>,
        ahead: &[PathBuf],
    ) -> Result<Outside, ProtocolError> {
        let named = named_by_a_step(step, proofs);
        // An agent kept to the tests writes any of them, whatever its step names.
        let scope = match self.only_tests() {
            Some(tests) => StepScope::of_the_workflow(tests, Some(named)),
            None => StepScope::of_a_plan(named),
        };
        let under = AskedUnder::Accepted(plan);
        self.with(engine, scope, Some(&step.id), under, ahead)
    }

    /// For a step that makes the plan it builds.
    pub(crate) fn of_its_own_plan(&self, engine: &Engine) -> Result<Outside, ProtocolError> {
        let anywhere = ["**".to_string()];
        let scope = StepScope::of_the_workflow(self.only_tests().unwrap_or(&anywhere), None);
        self.with(engine, scope, None, AskedUnder::ItsOwn, &[])
    }

    /// The only places an agent writes in, while the project keeps its agents to the tests.
    fn only_tests(&self) -> Option<&[String]> {
        let is_level_0 = self.state.effective_level == Some(0);
        is_level_0.then_some(self.state.config.workspace.test_paths.as_slice())
    }

    fn with(
        &self,
        engine: &Engine,
        scope: StepScope,
        task: Option<&TaskId>,
        plan: AskedUnder,
        ahead: &[PathBuf],
    ) -> Result<Outside, ProtocolError> {
        let accepted = plan.plan();
        let proofs = within(self.tree, ahead);
        Ok(Outside {
            asker: Asker {
                node: self.node.clone(),
                task: task.cloned(),
                plan,
            },
            scope: scope
                .only_in(self.only_tests().map(<[String]>::to_vec))
                .with_tests(self.tests_from_before(engine)?),
            leeway: Leeway::of(
                self.state,
                self.workflow,
                &self.node.leaf(),
                accepted,
                &proofs,
            ),
        })
    }

    /// The tests in the tree of the commit the run started from. A tree outside Git has none that
    /// anything can tell.
    fn tests_from_before(&self, engine: &Engine) -> Result<BTreeSet<String>, ProtocolError> {
        let start = &self.state.base_sha;
        let is_a_commit = start.bytes().any(|digit| digit != b'0');
        if !is_a_commit || !self.tree.join(".git").exists() {
            return Ok(BTreeSet::new());
        }
        let found = engine.found_in(self.state, || Ok(self.tree.to_path_buf()))?;
        Ok(found.tests.clone())
    }
}

/// `files` from the root of `tree`.
pub(crate) fn within(tree: &Path, files: &[PathBuf]) -> Vec<String> {
    let files = files.iter().filter_map(|file| file.strip_prefix(tree).ok());
    files
        .map(|file| file.to_string_lossy().replace('\\', "/"))
        .collect()
}

/// The plan of the run beside which a step of the workflow works.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlanInForce {
    under: AskedUnder,
    named: Vec<String>,
}

impl PlanInForce {
    /// The one `docs` hold, once the run works on it. A plan that some step of the workflow still
    /// has to build is a proposal until that step starts: a person may send it back.
    pub(crate) fn find(
        docs: &ResolvedPlanAndSpec,
        workflow: &Workflow,
        node: &NodePath,
        events: &[Event],
    ) -> Option<Self> {
        let (_, _, plan) = docs.plan.as_ref()?;
        let source = docs.plan_source.as_ref()?;
        let call = node.parent();
        let builds_it = |step: &NodeKind| match step {
            NodeKind::Tasks(tasks) => match &tasks.plan {
                TaskPlanSource::Ref(from) => {
                    PlanSource::from_plan_ref(call.as_ref(), from).as_ref() == Some(source)
                }
                TaskPlanSource::SelfPlan => false,
            },
            _ => false,
        };
        let builders = workflow
            .nodes
            .iter()
            .filter(|(_, step)| builds_it(&step.kind));
        let builders: Vec<NodePath> = builders
            .map(|(id, _)| match &call {
                Some(call) => call.join(id),
                None => NodePath::from_node(id),
            })
            .collect();
        let handed_in = docs.plan_origin.unwrap_or_default();
        let has_started = events.iter().any(|event| {
            matches!(&event.body, EventBody::NodeStarted { node, .. }
                if event.seq.get() > handed_in && builders.contains(node))
        });
        if !builders.is_empty() && !has_started {
            return None;
        }
        let handed_in = Seq::new(handed_in).ok();
        let maker = match source {
            PlanSource::NodeOutput(maker, _) => Some(maker),
            PlanSource::CallInput(_) => None,
        };
        let maker = maker.filter(|maker| {
            let step = workflow.nodes.get(&maker.leaf()).map(|step| &step.kind);
            matches!(step, Some(NodeKind::Tasks(tasks)) if tasks.plan == TaskPlanSource::SelfPlan)
        });
        let under = match (maker.cloned(), handed_in) {
            (Some(step), Some(plan)) => AskedUnder::MadeBy { step, plan },
            _ => AskedUnder::Accepted(handed_in),
        };
        let spec = docs.spec.as_ref().map(|(_, _, spec)| spec);
        // A step that some builder still does is in the plan.
        let builders = builders.iter().chain(maker);
        let left_out = handed_in.and_then(|accepted| {
            let of_each =
                builders.map(|node| PlanWork::logged(plan, node, accepted, events).left_undone());
            of_each.reduce(|every, one| &every & &one)
        });
        Some(Self {
            under,
            named: named_by_a_plan(plan, spec, &left_out.unwrap_or_default()),
        })
    }
}

impl Outside {
    /// The same session once it handed in `plan`, when it is one that plans for itself.
    #[must_use]
    pub fn with_its_plan(&self, plan: Option<&PlanDocument>) -> Self {
        let own = plan.filter(|_| self.asker.plan == AskedUnder::ItsOwn);
        let scope = own.map_or_else(
            || self.scope.clone(),
            |plan| {
                let named = named_by_a_plan(plan, None, &BTreeSet::new());
                self.scope.planning(named)
            },
        );
        Self {
            scope,
            ..self.clone()
        }
    }

    /// What the prompt of a session says of the files it writes, a line each. `let_in` are the
    /// places it was let into before.
    #[must_use]
    pub fn told(&self, let_in: &[String]) -> Vec<String> {
        let own = self.scope.writes();
        let plan = self.scope.plan();
        let mut lines = Vec::new();
        if plan == Some(own.as_slice()) {
            lines.push(format!("Your plan names these files: {}", own.join(", ")));
        } else {
            lines.push(format!("Allowed write scope: {}", own.join(", ")));
            lines.extend(plan.map(|named| format!("The plan names: {}", named.join(", "))));
        }
        if !let_in.is_empty() {
            lines.push(format!("You were let into: {}", let_in.join(", ")));
        }
        if self.scope.is_kept_in() {
            lines.push("Nobody can let you write outside your scope.".to_string());
        }
        let has_a_plan = plan.is_some() || self.asker.plan == AskedUnder::ItsOwn;
        let writes_all = own.iter().any(|place| place == "**");
        if has_a_plan || !writes_all {
            let other = if has_a_plan {
                "the plan does not name"
            } else {
                "outside your scope"
            };
            lines.push(self.way_out(other));
        }
        if has_a_plan && self.scope.has_tests() {
            lines.push(
                "When the plan changes what a test from before the run expects, change the test \
                 and name it in that call as `{ path, expected, expects }`: what it checked, and \
                 what it checks now. Leave `expects` out when you remove it."
                    .to_string(),
            );
        }
        lines
    }

    /// What to do about a file that is `other`, in the words of the choice in force.
    fn way_out(&self, other: &str) -> String {
        let call = format!(
            "When the work needs a file {other}, call `go_outside_plan` with the file and why"
        );
        match self.leeway.as_one() {
            OutsidePlan::GoOn => format!("{call}, and go on."),
            OutsidePlan::AskSome(cases) => {
                let mut asked = Vec::new();
                if !cases.ask_in().is_empty() {
                    asked.push(format!("for {}", listed(cases.ask_in())));
                }
                asked.extend(cases.most_files().map(|most| format!("after {most}")));
                format!(
                    "{call}, and go on. A person answers first {}: end your turn then.",
                    asked.join(" and ")
                )
            }
            OutsidePlan::Ask { go_on_in } if go_on_in.is_empty() => {
                format!("{call}, and end your turn: a person answers first.")
            }
            OutsidePlan::Ask { go_on_in } => format!(
                "{call}. In {} go on; for any other end your turn: a person answers first.",
                listed(&go_on_in)
            ),
            OutsidePlan::Never => {
                format!("{call}, do without it, and say so in your summary.")
            }
        }
    }

    /// What comes of asking for `files`, when `record` is what the log holds. `is_changed` says
    /// whether the session already changed a file that is still there.
    pub fn asks_for(
        &self,
        files: &[OutsideFile],
        record: &OutsideRecord,
        is_changed: impl Fn(&str) -> bool,
    ) -> Result<Outcome, Refusal> {
        let paths = paths_of(files);
        let is_given = |file: &str| !self.scope.needs_leave_for(file);
        let closed = self.leeway.closed(&paths, is_given);
        if !closed.is_empty() {
            return Err(Refusal::Closed(
                closed.into_iter().map(String::from).collect(),
            ));
        }
        let shut_out = paths.iter().filter(|path| self.scope.is_shut_out(path));
        let shut_out: Vec<String> = shut_out.cloned().collect();
        if !shut_out.is_empty() {
            return Err(Refusal::ShutOut(shut_out));
        }

        let outside = files.iter().filter(|file| {
            self.scope.owes_a_reason_for(&file.path) || self.scope.needs_leave_for(&file.path)
        });
        let scope = self.scope.let_into(record.let_in());
        let mut waits = None;
        let (mut taken, mut new, mut untold) = (Vec::new(), Vec::new(), Vec::new());
        for file in outside {
            let mut file = file.clone();
            if self.scope.is_existing_test(&file.path) {
                let is_told = file.test.as_ref().is_some_and(|words| {
                    // Nothing says what it expects now, so the step removes it.
                    words.expects.is_some() || !is_changed(&file.path)
                });
                if !is_told {
                    untold.push(file.path.clone());
                }
            } else {
                file.test = None;
            }
            if scope.needs_leave_for(&file.path) {
                match self.question_about(&file.path, record) {
                    Some(question) => waits = Some(question.clone()),
                    None => new.push(file),
                }
                continue;
            }
            let before = record.let_into(&file.path);
            let by = before.and_then(|said| said.answer.as_ref());
            let by = by.map_or(AnsweredBy::Rule, |(_, by)| by.clone());
            take(&mut taken, vec![file], by);
        }
        if !untold.is_empty() {
            return Err(Refusal::Untold(untold));
        }
        let rest = self.rest(new, record, &mut taken)?;
        Ok(Outcome { taken, waits, rest })
    }

    /// The open question whose yes lets the step into `file`.
    fn question_about<'a>(&self, file: &str, record: &'a OutsideRecord) -> Option<&'a DecisionId> {
        record.question_of(file).or_else(|| {
            let mut open = record.open_questions();
            let about = open.find(|(place, _)| self.scope.is_opened_by(place, file));
            about.map(|(_, question)| question)
        })
    }

    /// What becomes of the files that the step may not write yet. The ones it takes go in `taken`.
    fn rest(
        &self,
        new: Vec<OutsideFile>,
        record: &OutsideRecord,
        taken: &mut Vec<Taken>,
    ) -> Result<Rest, Refusal> {
        if new.is_empty() {
            return Ok(Rest::Nothing);
        }
        let paths = paths_of(&new);
        if let Some(decision) = record.all_allowed() {
            if self.has_a_setting_nobody_named(&paths) {
                return Ok(Rest::Ask {
                    files: new,
                    for_a_setting: true,
                });
            }
            let decision = decision.clone();
            take(taken, new, AnsweredBy::Person { decision });
            return Ok(Rest::Nothing);
        }
        let refused = paths
            .iter()
            .filter(|path| record.refused_by(path).is_some());
        let refused: Vec<String> = refused.cloned().collect();
        if !refused.is_empty() {
            return Err(Refusal::SaidNo(refused));
        }
        let by_itself = record.taken();
        Ok(match self.leeway.verdict(&paths, &by_itself) {
            Verdict::LetIn => {
                take(taken, new, AnsweredBy::Rule);
                Rest::Nothing
            }
            Verdict::Ask => Rest::Ask {
                files: new,
                for_a_setting: self.leeway.asks_only_for_a_setting(&paths, &by_itself),
            },
            Verdict::DoWithout => Rest::DoWithout(new),
            Verdict::Closed => return Err(Refusal::Closed(paths)),
        })
    }

    /// Whether one of `paths` is a setting of a person's tools that no place to go on in names. A
    /// yes to everything is a wide place, and none opens one of those.
    fn has_a_setting_nobody_named(&self, paths: &[String]) -> bool {
        let opened = OpenedSettings::by(&self.leeway.goes_on_in());
        paths.iter().any(|path| opened.are_widened_by(path))
    }

    /// What the session owes for the files it `changed` in `tree`. While it repairs what did not
    /// integrate, a file it may take owes no reason: the integration changed it, not the step.
    #[must_use]
    pub fn owes(
        &self,
        changed: &[String],
        record: &OutsideRecord,
        tree: &Path,
        repairs: bool,
    ) -> Owed {
        let scope = self.scope.let_into(record.let_in());
        let mut owed = Owed::default();
        let mut unsaid = Vec::new();
        for file in changed {
            let needs_leave = scope.needs_leave_for(file);
            let was_there = self.scope.is_existing_test(file);
            if self.scope.is_shut_out(file) {
                owed.shut_out.push(file.clone());
                continue;
            }
            if !needs_leave && !self.scope.owes_a_reason_for(file) {
                continue;
            }
            let said = if was_there {
                record.said_of(file)
            } else {
                record.let_into(file)
            };
            match said.filter(|said| !needs_leave && said.answer.is_some()) {
                Some(said) => {
                    let now = said.test.as_ref().and_then(|words| words.expects.as_ref());
                    if was_there && now.is_none() && tree.join(file).exists() {
                        owed.untold.push(file.clone());
                    }
                }
                None if record.is_refused(file) => owed.without.push(file.clone()),
                None => unsaid.push(file.clone()),
            }
        }
        if !repairs || !self.may_take(&unsaid, record) {
            let (untold, unsaid) = (unsaid.into_iter())
                .partition::<Vec<_>, _>(|file| self.scope.is_existing_test(file));
            owed.untold.extend(untold);
            owed.unsaid = unsaid;
        }
        owed
    }

    /// Whether nobody would have to be asked for `files`.
    fn may_take(&self, files: &[String], record: &OutsideRecord) -> bool {
        let scope = self.scope.let_into(record.let_in());
        let new = files.iter().filter(|file| scope.needs_leave_for(file));
        let new: Vec<String> = new.cloned().collect();
        let is_all_allowed = record.all_allowed().is_some();
        new.is_empty()
            || match self.leeway.verdict(&new, &record.taken()) {
                Verdict::LetIn => true,
                Verdict::Closed => false,
                Verdict::Ask | Verdict::DoWithout => {
                    is_all_allowed && !self.has_a_setting_nobody_named(&new)
                }
            }
    }
}

fn listed(places: &[PathPattern]) -> String {
    let places = places.iter().map(|place| format!("`{place}`"));
    places.collect::<Vec<_>>().join(", ")
}

/// Puts `files` with the others that got their answer from the same one.
fn take(taken: &mut Vec<Taken>, files: Vec<OutsideFile>, by: AnsweredBy) {
    match taken.iter_mut().find(|taken| taken.by == by) {
        Some(same) => same.files.extend(files),
        None => taken.push(Taken { files, by }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_domain::config::RunConfig;
    use yunta_domain::event::Actor;
    use yunta_domain::id::{NodeId, RunId, SessionId, Timestamp};
    use yunta_domain::outside_plan::{OutsideAnswer, TestWords};
    use yunta_domain::workflow::parse_workflow;

    fn owned(places: &[&str]) -> Vec<String> {
        places.iter().map(ToString::to_string).collect()
    }

    /// A step whose plan names `src/limit.rs` and all the tests, in a run that found
    /// `tests/old.sh`, where the project says `choice`.
    fn step(choice: &str) -> Outside {
        let mut config = RunConfig::default();
        config.permissions.outside_plan.project = Some(choice.parse().unwrap());
        let workflow = "version: 1\nnodes:\n  work: { kind: tasks, plan: plan.tasks }\n";
        let workflow = parse_workflow(workflow).unwrap();
        let node = NodeId::parse("work").unwrap();
        let scope = StepScope::of_a_plan(owned(&["src/limit.rs", "tests/**"]));
        Outside {
            asker: Asker {
                node: NodePath::from_node(&node),
                task: None,
                plan: AskedUnder::Accepted(None),
            },
            scope: scope.with_tests(["tests/old.sh".to_string()].into()),
            leeway: Leeway::before_a_run(&config, &workflow, &node),
        }
    }

    fn test(path: &str, expects: Option<&str>) -> OutsideFile {
        OutsideFile {
            path: path.to_string(),
            test: Some(TestWords {
                expected: "The wait has no limit.".to_string(),
                expects: expects.map(ToString::to_string),
            }),
        }
    }

    /// What the log holds once `step` asked for each of `files` and got this answer.
    fn answered(
        step: &Outside,
        files: &[(OutsideFile, OutsideAnswer)],
        by: &AnsweredBy,
    ) -> OutsideRecord {
        let decision = match by {
            AnsweredBy::Rule => None,
            AnsweredBy::Person { decision } => Some(decision.clone()),
        };
        let session = SessionId::example();
        let mut log = Vec::new();
        let mut says = |body| {
            let seq = Seq::new(log.len() as u64 + 1).unwrap();
            log.push(Event {
                run: RunId::example(),
                seq,
                at: Timestamp::from_millis(0),
                actor: Actor::engine(),
                body,
            });
        };
        for (file, answer) in files {
            says(EventBody::OutsideAsked {
                decision: decision.clone(),
                session: session.clone(),
                node: step.asker.node.clone(),
                task: None,
                plan: None,
                files: vec![file.clone()],
                why: "The work needs it.".to_string(),
                for_a_setting: false,
            });
            says(EventBody::OutsideDecided {
                session: session.clone(),
                answer: *answer,
                by: by.clone(),
            });
        }
        OutsideRecord::of(&log, &step.asker)
    }

    /// What is closed or asked about goes by the names of Git, and an agent writes others.
    ///
    /// Reached by: `crates/sandbox/src/confinement.rs`
    #[test]
    fn a_request_names_a_file_or_a_folder_as_git_does() {
        let (tree, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        for folder in ["docs", "app/[id]"] {
            std::fs::create_dir_all(tree.path().join(folder)).unwrap();
        }
        for file in ["docs/Limits.md", "Cargo.lock"] {
            std::fs::write(tree.path().join(file), "").unwrap();
        }
        let links = |to: &Path, name| {
            std::os::unix::fs::symlink(to, tree.path().join(name)).unwrap();
        };
        links(Path::new("Cargo.lock"), "lock");
        links(Path::new("docs"), "manual");
        links(other.path(), "out");

        for (wrote, name) in [
            ("docs/Limits.md", Some("docs/Limits.md")),
            (" ./docs//./Limits.md ", Some("docs/Limits.md")),
            ("docs/Limits.md/", Some("docs/Limits.md")),
            ("docs", Some("docs/")),
            ("./docs/", Some("docs/")),
            ("docs/**", Some("docs/")),
            ("app/[id]", Some("app/[id]/")),
            ("app/[id]/page.tsx", Some("app/[id]/page.tsx")),
            // Not there yet: only the way it is written tells a folder.
            ("web", Some("web")),
            ("web/", Some("web/")),
            ("web/**", Some("web/")),
            // A link is what it leads to.
            ("lock", Some("Cargo.lock")),
            ("manual/new.md", Some("docs/new.md")),
            ("manual", Some("docs/")),
            ("out", None),
            ("out/new.md", None),
            // None of these names one file or one folder.
            ("docs/*.md", None),
            ("docs/Limits.m?", None),
            ("docs/{a,b}.md", None),
            ("**", None),
            ("*/**", None),
            (".", None),
            ("./", None),
            ("", None),
            ("~/notes.md", None),
            ("/etc/hosts", None),
            ("docs/../../x", None),
        ] {
            let named = name_in(tree.path(), wrote, |_| false);
            assert_eq!(named.as_deref(), name, "{wrote:?}");
        }
        // The step leads it somewhere else.
        for link in ["lock", "manual", "out"] {
            let named = name_in(tree.path(), link, |changed| changed == link);
            assert_eq!(named.as_deref(), Some(link));
        }
        // Where the disk opens a file whatever its letters, it is that file.
        let named = name_in(tree.path(), "DOCS/limits.md", |_| false).unwrap();
        let is_one_file = tree.path().join("DOCS/limits.md").exists();
        let (one, other) = ("docs/Limits.md", "DOCS/limits.md");
        assert_eq!(named, if is_one_file { one } else { other });
    }

    #[test]
    fn a_question_names_its_files_and_what_to_look_at_first() {
        let limits = OutsideFile::at("docs/limits.md");
        let tasks = OutsideFile::at(".vscode/tasks.json");
        let old = test("tests/old.sh", None);
        let one = std::slice::from_ref;
        assert_eq!(
            question("step 3", one(&limits)),
            "Let step 3 change docs/limits.md?"
        );
        assert_eq!(
            question("step 3", &[limits.clone(), old.clone(), tasks.clone()]),
            "Let step 3 change docs/limits.md, tests/old.sh and .vscode/tasks.json?"
        );
        let is_a_setting = "a setting of your tools, and what it says runs on your machine.";
        let mixed = [limits.clone(), old.clone(), tasks.clone()];
        for (files, for_a_setting, says) in [
            (one(&limits), false, None),
            (
                one(&old),
                false,
                Some("It is an existing test.".to_string()),
            ),
            (one(&tasks), true, Some(format!("It is {is_a_setting}"))),
            // The choice in force asks about every file, so this one is as any other.
            (one(&tasks), false, None),
            (
                mixed.as_slice(),
                true,
                Some(format!(
                    "tests/old.sh is an existing test. .vscode/tasks.json is {is_a_setting}"
                )),
            ),
        ] {
            assert_eq!(look_first(files, for_a_setting), says, "{files:?}");
        }
    }

    /// Under each choice the agent reads whether its turn goes on, ends, or does without.
    #[test]
    fn a_prompt_says_how_to_go_outside_in_the_words_of_the_choice_in_force() {
        let call = "When the work needs a file the plan does not name, call `go_outside_plan` \
                    with the file and why";
        for (choice, says) in [
            ("go_on", ", and go on."),
            (
                "{ ask_in: [migrations/**], ask_after_files: 4 }",
                ", and go on. A person answers first for `migrations/**` and after 4 files: end \
                 your turn then.",
            ),
            ("ask", ", and end your turn: a person answers first."),
            (
                "{ go_on_in: [docs/**] }",
                ". In `docs/**` go on; for any other end your turn: a person answers first.",
            ),
            ("never", ", do without it, and say so in your summary."),
        ] {
            let told = step(choice).told(&[]);
            assert_eq!(
                told[0],
                "Your plan names these files: src/limit.rs, tests/**"
            );
            assert_eq!(told[1], format!("{call}{says}"));
            assert!(told[2].contains("`{ path, expected, expects }`"));
        }
        let told = step("go_on").told(&owned(&["docs/limits.md"]));
        assert_eq!(told[1], "You were let into: docs/limits.md");
    }

    /// A step of the workflow in a run with no plan that writes the whole tree has nothing to be
    /// outside of.
    #[test]
    fn a_step_with_no_plan_reads_of_a_way_out_only_when_its_scope_ends_somewhere() {
        for (scope, reads) in [("tree", false), ("docs/**", true)] {
            let of_the_workflow = Outside {
                scope: StepScope::of_the_workflow(&owned(&[scope]), None),
                ..step("go_on")
            };
            let told = of_the_workflow.told(&[]).join("\n");
            assert_eq!(told.contains("go_outside_plan"), reads, "{told}");
        }
    }

    /// What a setting of a person's tools says runs on their machine, so a person says yes to it by
    /// its name, or somebody names its place in the choice.
    #[test]
    fn a_yes_to_all_opens_a_setting_of_a_tool_only_where_the_choice_names_it() {
        let by = AnsweredBy::Person {
            decision: DecisionId::example(),
        };
        let allowed = |choice| {
            let step = step(choice);
            let asked = OutsideFile::at("src/first.rs");
            let record = answered(&step, &[(asked, OutsideAnswer::AllowRun)], &by);
            (step, record)
        };
        let asks = |choice, file: &OutsideFile| {
            let (step, record) = allowed(choice);
            let files = std::slice::from_ref(file);
            step.asks_for(files, &record, |_| false).unwrap()
        };
        let taken = |file: &OutsideFile| Outcome {
            taken: vec![Taken {
                files: vec![file.clone()],
                by: by.clone(),
            }],
            waits: None,
            rest: Rest::Nothing,
        };

        let limits = OutsideFile::at("docs/limits.md");
        assert_eq!(asks("ask", &limits), taken(&limits));
        let tasks = OutsideFile::at(".vscode/tasks.json");
        let waits = Outcome {
            taken: Vec::new(),
            waits: None,
            rest: Rest::Ask {
                files: vec![tasks.clone()],
                for_a_setting: true,
            },
        };
        assert_eq!(asks("ask", &tasks), waits);
        let named = "{ go_on_in: [.vscode/**] }";
        assert_eq!(asks(named, &tasks), taken(&tasks));

        // A session that repairs what did not integrate owes no reason for what it may take.
        let owes = |choice, file: &OutsideFile| {
            let (step, record) = allowed(choice);
            let changed = paths_of(std::slice::from_ref(file));
            step.owes(&changed, &record, Path::new("/"), true).unsaid
        };
        assert!(owes("ask", &limits).is_empty());
        assert_eq!(owes("ask", &tasks), [".vscode/tasks.json"]);
        assert!(owes(named, &tasks).is_empty());
    }

    #[test]
    fn a_session_owes_a_reason_for_each_file_that_nothing_names() {
        let tree = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tree.path().join("tests")).unwrap();
        std::fs::write(tree.path().join("tests/old.sh"), "thirty").unwrap();
        let step = step("go_on");
        let owes = |changed: &[&str], record: &OutsideRecord, repairs| {
            step.owes(&owned(changed), record, tree.path(), repairs)
        };

        let changed = [
            "src/limit.rs",
            "tests/new.sh",
            "docs/limits.md",
            "tests/old.sh",
        ];
        let nothing = OutsideRecord::default();
        let owed = owes(&changed, &nothing, false);
        assert_eq!(owed.unsaid, ["docs/limits.md"]);
        assert_eq!(owed.untold, ["tests/old.sh"]);
        assert!(
            owes(&["docs/limits.md"], &nothing, true).is_empty(),
            "the engine's repair"
        );

        let limits = OutsideFile::at("docs/limits.md");
        let expects = |now| (test("tests/old.sh", now), OutsideAnswer::Allow);
        let said = answered(
            &step,
            &[
                (limits.clone(), OutsideAnswer::Allow),
                expects(Some("It stops at thirty seconds.")),
            ],
            &AnsweredBy::Rule,
        );
        assert!(owes(&changed, &said, false).is_empty());

        // It said that it removes the test, and the test is there.
        let removes = answered(&step, &[expects(None)], &AnsweredBy::Rule);
        assert_eq!(
            owes(&["tests/old.sh"], &removes, false).untold,
            ["tests/old.sh"]
        );
        std::fs::remove_file(tree.path().join("tests/old.sh")).unwrap();
        assert!(owes(&["tests/old.sh"], &removes, false).is_empty());

        let refused = answered(
            &step,
            &[(limits, OutsideAnswer::Without)],
            &AnsweredBy::Rule,
        );
        assert_eq!(
            owes(&["docs/limits.md"], &refused, false).without,
            ["docs/limits.md"]
        );
    }
}
