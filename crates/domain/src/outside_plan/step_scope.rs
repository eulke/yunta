//! Where one step writes before it asks for anything, and which of the files it changed owe a
//! reason ([`StepScope`]).
//!
//! Two questions that a wide scope tells apart. A step of the workflow with `scope: tree` may
//! write any file, and still says why for one that the plan of the run does not name. A step of a
//! plan writes what the plan names for it, so the two lists are one.
//!
//! A test that was there before the run counts as named only by its exact path. A plan that
//! names `tests/**` says nothing about the test that a step is about to change.
//!
//! A plan names places, and a request names files and folders ([`names_that_open`]). `docs` is a
//! folder in a plan as often as a file. In a request it is a file, there or not.

use std::collections::BTreeSet;
use std::sync::{Arc, OnceLock};

use super::leeway::OpenPlaces;
use super::names_that_open;
use crate::document::SpecDocument;
use crate::id::TaskId;
use crate::path_pattern::{is_within, path_matches_pattern_list, Places};
use crate::plan::{PlanDocument, PlanStep};
use crate::protected::{is_closed_to_all, OpenedSettings};

/// What one step was given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepScope {
    given: Given,
    /// The files and folders it was let into since, by somebody or by a rule.
    let_in: BTreeSet<String>,
    /// Where it writes at all, whoever says yes, while the project lets agents write only tests.
    only_in: Option<Vec<String>>,
    /// The tests that were there before the run.
    tests: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Given {
    /// A step of a plan. It writes what the plan names.
    Plan(Listed),
    /// A step that handed in a plan of its own. Nobody said yes to it, so it does not open a
    /// setting of a person's tools by naming it.
    OwnPlan(Listed),
    /// A step of the workflow writes its scope. `plan` is what the plan of the run names, where it
    /// has one.
    Workflow { scope: Listed, plan: Option<Listed> },
}

/// Files and places as somebody listed them. They are read when a file is first asked about, and
/// once for all the files that follow.
#[derive(Debug, Clone)]
struct Listed {
    written: Vec<String>,
    read: OnceLock<Arc<Read>>,
}

/// What somebody listed, as files are looked up in it.
#[derive(Debug)]
struct Read {
    places: OpenPlaces,
    /// Each one as it is written: only its own path names a test from before the run.
    names: BTreeSet<String>,
}

impl PartialEq for Listed {
    fn eq(&self, other: &Self) -> bool {
        self.written == other.written
    }
}

impl Eq for Listed {}

impl Listed {
    const fn new(written: Vec<String>) -> Self {
        Self {
            written,
            read: OnceLock::new(),
        }
    }

    fn read(&self) -> &Read {
        self.read.get_or_init(|| {
            let names = self.written.iter().map(|named| named.trim());
            let names = names.map(|named| named.trim_start_matches("./").to_string());
            Arc::new(Read {
                places: OpenPlaces::read(&self.written),
                names: names.collect(),
            })
        })
    }

    /// Whether they hold `file`. A setting of a person's tools they hold only by its name.
    fn hold(&self, file: &str) -> bool {
        self.read().places.hold(file)
    }

    /// Whether they list `file` itself, and not only a place it is in.
    fn list(&self, file: &str) -> bool {
        self.read().names.contains(file)
    }
}

/// The pattern of a place of a scope, where `tree`, `*` and `.` are the whole tree.
fn pattern_of(place: &str) -> &str {
    match place.trim() {
        "tree" | "*" | "." => "**",
        place => place,
    }
}

fn places(scope: &[String]) -> Vec<String> {
    let places = scope.iter().map(|place| pattern_of(place).to_string());
    places.collect()
}

/// The files and places that `step` of a plan names: its scope, its changes and its proofs, the
/// ones another step of the workflow wrote ahead among them.
#[must_use]
pub fn named_by_a_step(step: &PlanStep, proofs: Option<&SpecDocument>) -> Vec<String> {
    let ahead = proofs.and_then(|proofs| proofs.tasks.get(&step.id));
    let ahead = ahead.into_iter().flat_map(|spec| &spec.files);
    let mut named = places(&step.scope);
    named.extend(step.files());
    named.extend(step.proof_files().map(ToString::to_string));
    named.extend(ahead.map(|file| file.path.clone()));
    named
}

/// Whether a place of a scope is `file` or holds it.
#[must_use]
pub fn place_holds(place: &str, file: &str) -> bool {
    path_matches_pattern_list(file, &[pattern_of(place)])
}

/// What a place of a scope holds, read once to be asked about many files.
#[must_use]
pub fn held_by(place: &str) -> Places {
    Places::read(&[pattern_of(place)])
}

/// Whether the scope of `step` lets it write `file`.
#[must_use]
pub fn is_in_the_scope_of(step: &PlanStep, file: &str) -> bool {
    step.scope.iter().any(|place| place_holds(place, file))
}

/// The places of the scope of `step` that hold none of the changes its plan tells. A plan tells
/// the changes worth reading, not each one.
pub fn untold_by_a_step(step: &PlanStep) -> impl Iterator<Item = &str> {
    let told = |place: &str| step.changes.iter().any(|it| place_holds(place, &it.at));
    let places = step.scope.iter().map(String::as_str);
    places.filter(move |place| !told(place))
}

/// The files and places that a whole plan names, `without` the steps nobody does any more: what
/// those were to change is no longer approved.
#[must_use]
pub fn named_by_a_plan(
    plan: &PlanDocument,
    proofs: Option<&SpecDocument>,
    without: &BTreeSet<TaskId>,
) -> Vec<String> {
    let steps = plan.steps.iter();
    let steps = steps.filter(|step| !without.contains(&step.id));
    steps
        .flat_map(|step| named_by_a_step(step, proofs))
        .collect()
}

impl StepScope {
    /// For a step that writes what a plan names: `named`.
    #[must_use]
    pub const fn of_a_plan(named: Vec<String>) -> Self {
        Self::given(Given::Plan(Listed::new(named)))
    }

    /// For a step of the workflow with a scope of its own. `plan` is what the plan of the run
    /// names, `None` for a run without one.
    #[must_use]
    pub fn of_the_workflow(scope: &[String], plan: Option<Vec<String>>) -> Self {
        Self::given(Given::Workflow {
            scope: Listed::new(places(scope)),
            plan: plan.map(Listed::new),
        })
    }

    const fn given(given: Given) -> Self {
        Self {
            given,
            let_in: BTreeSet::new(),
            only_in: None,
            tests: BTreeSet::new(),
        }
    }

    /// The same step, which writes nothing outside `places` whoever says yes.
    #[must_use]
    pub fn only_in(mut self, places: Option<Vec<String>>) -> Self {
        self.only_in = places;
        self
    }

    /// The same step in a run that found `tests` in the tree when it started.
    #[must_use]
    pub fn with_tests(mut self, tests: BTreeSet<String>) -> Self {
        self.tests = tests;
        self
    }

    /// The same step once it was let into the files and folders with these `names` too.
    #[must_use]
    pub fn let_into(&self, names: Vec<String>) -> Self {
        Self {
            let_in: names.into_iter().collect(),
            ..self.clone()
        }
    }

    /// The same step once it handed in a plan that names `named`.
    #[must_use]
    pub fn planning(&self, named: Vec<String>) -> Self {
        Self {
            given: Given::OwnPlan(Listed::new(named)),
            ..self.clone()
        }
    }

    /// What the plan names, of the step or of the run. `None` where no plan does.
    #[must_use]
    pub fn plan(&self) -> Option<&[String]> {
        match &self.given {
            Given::Plan(named) | Given::OwnPlan(named) => Some(&named.written),
            Given::Workflow { plan, .. } => plan.as_ref().map(|plan| plan.written.as_slice()),
        }
    }

    /// Whether nobody can let the step out of the places it writes.
    #[must_use]
    pub const fn is_kept_in(&self) -> bool {
        self.only_in.is_some()
    }

    /// Whether the tree held a test when the run started.
    #[must_use]
    pub fn has_tests(&self) -> bool {
        !self.tests.is_empty()
    }

    /// The places it writes, without what it was let into since.
    #[must_use]
    pub fn writes(&self) -> Vec<String> {
        let own = match &self.given {
            Given::Plan(named) | Given::OwnPlan(named) => named,
            Given::Workflow { scope, .. } => scope,
        };
        let only_in = self.only_in.as_ref();
        let stays = |place: &&String| only_in.is_none_or(|only_in| is_within(place, only_in));
        own.written.iter().filter(stays).cloned().collect()
    }

    /// The names of the files and folders it was let into since.
    #[must_use]
    pub fn let_in(&self) -> Vec<String> {
        let names = self.let_in.iter().filter(|name| !self.is_shut_out(name));
        names.cloned().collect()
    }

    /// Whether `file` is outside the only places where this step writes at all.
    #[must_use]
    pub fn is_shut_out(&self, file: &str) -> bool {
        let only_in = self.only_in.as_ref();
        only_in.is_some_and(|places| !Places::read(places).hold_named(file))
    }

    /// Whether `file` is a test that was there before the run.
    #[must_use]
    pub fn is_existing_test(&self, file: &str) -> bool {
        self.tests.contains(file)
    }

    /// Whether the step has to say why it changes `file`: the plan does not name it.
    #[must_use]
    pub fn owes_a_reason_for(&self, file: &str) -> bool {
        match &self.given {
            Given::Plan(named)
            | Given::Workflow {
                plan: Some(named), ..
            } => !self.is_named(file, named),
            Given::OwnPlan(named) => !self.is_named_by_itself(file, named),
            Given::Workflow { plan: None, .. } => false,
        }
    }

    /// Whether the step may not write `file` until somebody or a rule lets it.
    #[must_use]
    pub fn needs_leave_for(&self, file: &str) -> bool {
        if self.is_shut_out(file) {
            return true;
        }
        if self.is_let_into(file, |name| self.let_in.contains(name)) {
            return false;
        }
        match &self.given {
            Given::Plan(named) => !self.is_named(file, named),
            Given::OwnPlan(named) => !self.is_named_by_itself(file, named),
            Given::Workflow { scope, .. } => !scope.hold(file),
        }
    }

    /// Whether a yes about the file or folder with this `name` lets the step into `file`.
    #[must_use]
    pub fn is_opened_by(&self, name: &str, file: &str) -> bool {
        !self.is_shut_out(file) && self.is_let_into(file, |let_in| let_in == name)
    }

    /// Whether one of the names that open `file` `is_let_in`.
    fn is_let_into(&self, file: &str, is_let_in: impl Fn(&str) -> bool) -> bool {
        if self.is_existing_test(file) {
            is_let_in(file)
        } else {
            !is_closed_to_all(file) && names_that_open(file).any(is_let_in)
        }
    }

    fn is_named_by_itself(&self, file: &str, named: &Listed) -> bool {
        !OpenedSettings::default().are_widened_by(file) && self.is_named(file, named)
    }

    fn is_named(&self, file: &str, named: &Listed) -> bool {
        if self.is_existing_test(file) {
            named.list(file)
        } else {
            !is_closed_to_all(file) && named.hold(file)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(places: &[&str]) -> Vec<String> {
        places.iter().map(ToString::to_string).collect()
    }

    fn there(tests: &[&str]) -> BTreeSet<String> {
        owned(tests).into_iter().collect()
    }

    #[test]
    fn a_step_of_a_plan_owes_a_reason_for_what_the_plan_does_not_name() {
        let step = StepScope::of_a_plan(owned(&["src/**", "tests/**", "tests/kept.rs"]))
            .with_tests(there(&["tests/old.rs", "tests/kept.rs"]));
        for (file, is_owed) in [
            ("src/limit.rs", false),
            ("docs/limits.md", true),
            // A directory names the tests that the step adds, and not the ones it finds there.
            ("tests/new.rs", false),
            ("tests/old.rs", true),
            ("tests/kept.rs", false),
            // A wide scope names no setting of a person's tools.
            ("src/.vscode/tasks.json", true),
        ] {
            assert_eq!(step.owes_a_reason_for(file), is_owed, "{file}");
            assert_eq!(step.needs_leave_for(file), is_owed, "{file}");
        }
    }

    #[test]
    fn every_name_of_the_whole_tree_holds_its_files() {
        for place in ["tree", "*", ".", "**", " . "] {
            assert!(place_holds(place, "src/limit.rs"), "{place}");
            assert!(held_by(place).hold("src/limit.rs"), "{place}");
        }
    }

    #[test]
    fn what_a_step_was_let_into_needs_no_second_yes() {
        let step = StepScope::of_a_plan(owned(&["src/**"])).with_tests(there(&["tests/old.rs"]));
        for (let_in, file, needs) in [
            ("docs/", "docs/limits.md", false),
            ("docs/limits.md", "docs/other.md", true),
            ("tests/", "tests/old.rs", true),
            ("tests/old.rs", "tests/old.rs", false),
            (".envrc", ".envrc", false),
            ("web/", "web/.envrc", true),
            ("web/.vscode/", "web/.vscode/tasks.json", false),
            ("web/.vscode/", "web/.vscode/.envrc", true),
            // A name with no `/` at its end is a file, there or not.
            ("new", "new", false),
            ("new", "new/a.rs", true),
            // And it is no pattern.
            ("app/[id]/page.tsx", "app/[id]/page.tsx", false),
            ("app/[id]/page.tsx", "app/i/page.tsx", true),
            ("app/[id]/", "app/[id]/page.tsx", false),
            ("app/[id]/", "app/i/page.tsx", true),
            ("docs/", "docs/AGENTS.md", true),
            ("docs/AGENTS.md", "docs/AGENTS.md", true),
        ] {
            let now = step.let_into(owned(&[let_in]));
            assert_eq!(now.needs_leave_for(file), needs, "{file} with {let_in}");
            assert_eq!(
                step.is_opened_by(let_in, file),
                !needs,
                "{file} by {let_in}"
            );
        }
    }

    /// A CLI reads the instructions of a folder too. A person who writes the scope of a step can
    /// give them to it. A plan cannot, and no yes does.
    #[test]
    fn only_a_scope_of_the_workflow_opens_the_instructions_of_a_folder() {
        let wide = owned(&["docs/**", "docs/AGENTS.md"]);
        let begins = StepScope::of_the_workflow(&owned(&["src/**"]), None);
        for (step, needs) in [
            (StepScope::of_a_plan(wide.clone()), true),
            (begins.planning(wide.clone()), true),
            (StepScope::of_the_workflow(&wide, None), false),
        ] {
            for file in ["docs/AGENTS.md", "docs/deep/Claude.md"] {
                assert_eq!(step.needs_leave_for(file), needs, "{file}: {step:?}");
            }
            assert!(!step.needs_leave_for("docs/limits.md"), "{step:?}");
        }
    }

    #[test]
    fn a_plan_names_a_folder_whose_name_reads_as_a_pattern() {
        for place in ["app/[id]/", "app/[id]/**", "app/**/*.tsx"] {
            let step = StepScope::of_a_plan(owned(&[place]));
            assert!(!step.needs_leave_for("app/[id]/page.tsx"), "{place}");
        }
        let kept = StepScope::of_a_plan(owned(&["app/**"]));
        let kept = kept.only_in(Some(owned(&["**/*.test.tsx"])));
        assert!(!kept.is_shut_out("app/[id]/page.test.tsx"));
    }

    #[test]
    fn a_wide_scope_opens_the_files_and_still_owes_the_reason_when_the_run_has_a_plan() {
        let tree = owned(&["tree"]);
        let tests = there(&["tests/old.rs"]);
        let named = Some(owned(&["src/**"]));
        let planned = StepScope::of_the_workflow(&tree, named).with_tests(tests.clone());
        let alone = StepScope::of_the_workflow(&tree, None).with_tests(tests);
        for file in ["docs/limits.md", "tests/old.rs"] {
            assert!(!planned.needs_leave_for(file), "{file}");
            assert!(planned.owes_a_reason_for(file), "{file}");
            assert!(!alone.needs_leave_for(file), "{file}");
            assert!(!alone.owes_a_reason_for(file), "{file}");
        }
        assert!(!planned.owes_a_reason_for("src/limit.rs"));
        assert!(alone.needs_leave_for(".vscode/tasks.json"));
    }

    #[test]
    fn a_step_kept_to_the_tests_is_let_nowhere_else() {
        let kept = StepScope::of_a_plan(owned(&["tests/sub", "tests/repro.rs", "src/**"]))
            .only_in(Some(owned(&["tests/*"])));
        assert!(!kept.is_shut_out("tests/repro.rs"));
        assert!(!kept.needs_leave_for("tests/repro.rs"));
        for file in ["tests/sub/deep.rs", "src/limit.rs"] {
            assert!(kept.is_shut_out(file), "{file}");
            assert!(
                kept.let_into(owned(&[file])).needs_leave_for(file),
                "{file}"
            );
        }
        let let_out = kept.let_into(owned(&["docs/a.md", "tests/new.rs"]));
        assert_eq!(let_out.writes(), ["tests/sub", "tests/repro.rs"]);
        assert_eq!(let_out.let_in(), ["tests/new.rs"]);
    }

    #[test]
    fn a_plan_of_its_own_replaces_the_tree_it_began_with() {
        let begins = StepScope::of_the_workflow(&owned(&["**"]), None);
        let planned = begins.planning(owned(&["src/limit.rs", ".envrc"]));
        assert!(!begins.owes_a_reason_for("docs/limits.md"));
        assert!(planned.owes_a_reason_for("docs/limits.md"));
        assert!(planned.needs_leave_for("docs/limits.md"));
        assert!(!planned.needs_leave_for("src/limit.rs"));
        assert!(planned.needs_leave_for(".envrc"), "nobody said yes");
        assert!(!planned
            .let_into(owned(&[".envrc"]))
            .needs_leave_for(".envrc"));
    }
}
