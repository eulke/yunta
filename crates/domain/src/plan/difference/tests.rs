//! Each test writes the log of a run, says what git told of it, and reads what differs in one
//! line for each thing told.

use serde_json::json;

use super::*;
use crate::event::Actor;
use crate::id::{Digest, RunId, Timestamp};
use crate::launch::SessionLaunch;
use crate::outside_plan::{OutsideAnswer, OutsideFile, TestWords};
use crate::run_change::GitChange;

/// A plan with a step for each of `steps`, which says where it writes.
fn plan(steps: &[(&str, &[&str])]) -> PlanDocument {
    let mut plan = serde_json::to_value(PlanDocument::example()).unwrap();
    let steps = steps.iter().map(
        |(id, scope)| json!({ "id": id, "title": id, "does": id, "takes": "5m", "scope": scope }),
    );
    plan["steps"] = steps.collect();
    serde_json::from_value(plan).unwrap()
}

/// A run as the log and git tell it.
struct Run {
    events: Vec<Event>,
    plans: Vec<(PlanDocument, Seq, PlanStands)>,
    change: Option<(Seq, RunChange)>,
    is_to_be_reviewed: bool,
}

const BUILDER: &str = "build";

fn node(name: &str) -> NodePath {
    NodePath::parse(name).unwrap()
}

fn session(name: &str) -> SessionId {
    let name: String = name.bytes().map(|byte| format!("{byte:02X}")).collect();
    let name = name.get(..26).unwrap_or(&name);
    SessionId::parse(format!("{name:0>26}")).unwrap()
}

fn file(path: &str) -> OutsideFile {
    OutsideFile::at(path)
}

fn test(path: &str, expected: &str, expects: Option<&str>) -> OutsideFile {
    OutsideFile {
        path: path.to_owned(),
        test: Some(TestWords {
            expected: expected.to_owned(),
            expects: expects.map(str::to_owned),
        }),
    }
}

impl Run {
    fn building(steps: &[(&str, &[&str])]) -> Self {
        let mut run = Self {
            events: Vec::new(),
            plans: Vec::new(),
            change: None,
            is_to_be_reviewed: false,
        };
        run.plans(steps);
        run
    }

    fn plans(&mut self, steps: &[(&str, &[&str])]) {
        for (_, _, stands) in &mut self.plans {
            *stands = PlanStands::Replaced;
        }
        let accepted = self.says(EventBody::DocumentAccepted {
            origin_seq: None,
            node: node("plan"),
            visit: 1,
            output: crate::id::OutputName::parse("tasks").unwrap(),
            doc_kind: crate::document::DocumentKind::Tasks,
            digest: Digest::example(),
            session: None,
        });
        self.plans
            .push((plan(steps), accepted, PlanStands::Building));
    }

    fn says(&mut self, body: EventBody) -> Seq {
        let seq = Seq::new(self.events.len() as u64 + 1).unwrap();
        self.events.push(Event {
            run: RunId::example(),
            seq,
            at: Timestamp::from_millis(0),
            actor: Actor::engine(),
            body,
        });
        seq
    }

    /// `step` is a step of the plan, or a step of the workflow after a `/`.
    fn asks(&mut self, step: &str, files: &[OutsideFile], why: &str) -> &mut Self {
        let (node, task) = who(step);
        let plan = self.plans.last().map(|(_, accepted, _)| *accepted);
        self.says(EventBody::OutsideAsked {
            decision: None,
            session: session(step),
            node,
            task,
            plan,
            files: files.to_vec(),
            why: why.to_owned(),
            for_a_setting: false,
        });
        self
    }

    fn takes(&mut self, step: &str, files: &[OutsideFile], why: &str) -> &mut Self {
        self.asks(step, files, why)
            .is_told(step, OutsideAnswer::Allow, AnsweredBy::Rule)
    }

    fn is_told(&mut self, step: &str, answer: OutsideAnswer, by: AnsweredBy) -> &mut Self {
        self.says(EventBody::OutsideDecided {
            session: session(step),
            answer,
            by,
        });
        self
    }

    fn closes(&mut self, step: &str) -> &mut Self {
        let (node, task) = who(step);
        let origin = self.plans.last().map(|(_, accepted, _)| accepted.get());
        self.says(match task {
            Some(task) => EventBody::TaskClosed {
                node,
                task,
                passed: true,
                commit: None,
                plan_digest: None,
                plan_origin: origin,
                spec_digest: None,
                spec_origin: None,
                closed_by: crate::event::TaskCloser::default(),
            },
            None => EventBody::NodeFinished {
                node,
                visit: 1,
                outputs: BTreeMap::new(),
            },
        });
        self
    }

    fn leaves_out(&mut self, step: &str) -> &mut Self {
        let plan = self.plans.last().unwrap().1;
        self.says(EventBody::TaskLeftOut {
            task: crate::event::TaskRef {
                node: node(BUILDER),
                task: TaskId::parse(step).unwrap(),
                plan,
            },
            decision: DecisionId::example(),
        });
        self
    }

    /// What the engine found changed when `step` said that it was done.
    fn leaves(&mut self, step: &str, paths: &[&str]) -> &mut Self {
        let (node, task) = who(step);
        self.says(EventBody::TreeAudited {
            node,
            task,
            changed_paths: paths.iter().map(ToString::to_string).collect(),
            out_of_scope: Vec::new(),
            silencers: Vec::new(),
        });
        self
    }

    fn built(&mut self) -> &mut Self {
        let done = self.events.last().unwrap().seq;
        self.plans.last_mut().unwrap().2 = PlanStands::Built(done);
        self
    }

    /// Git tells `changes`: `+` before a new file, `-` before one that is gone, and `old > new`.
    /// A file holds what goes after `@`, or its own name.
    fn kept(&mut self, changes: &[&str]) -> &mut Self {
        let changes = changes.iter().map(|change| {
            let (name, object) = change.split_once('@').unwrap_or((change, change));
            let (fate, name) = match (name.strip_prefix('+'), name.strip_prefix('-')) {
                (Some(name), _) => (FileFate::Added, name),
                (_, Some(name)) => (FileFate::Removed, name),
                _ => (FileFate::Changed, name),
            };
            let (was, path) = match name.split_once(" > ") {
                Some((was, path)) => (Some(was.to_owned()), path),
                None => (None, name),
            };
            GitChange {
                path: path.to_owned(),
                was,
                fate,
                object: (fate != FileFate::Removed).then(|| object.to_owned()),
            }
        });
        let change = RunChange::of(changes.collect(), &[]);
        let seq = self.says(EventBody::ChangeRecorded {
            commit: "c".to_owned(),
            change: Digest::example(),
        });
        self.change = Some((seq, change));
        self
    }

    fn review(&mut self, role: &str, path: &str, content: Option<&str>, says: &str) -> &mut Self {
        self.says(EventBody::SessionOpened {
            session: session(role),
            task: None,
            node: node("review"),
            visit: 1,
            provider: crate::id::ProviderId::parse("claude").unwrap(),
            model: "auto".to_owned(),
            resume_handle: None,
            model_name: None,
            cli: None,
            effort: None,
            review_role: Some(AgentName::parse(role).unwrap()),
            agent_profile_name: None,
            goes_on_from: None,
            launch: SessionLaunch::example(),
        });
        self.says(EventBody::TestAnswered {
            node: node("review"),
            visit: 1,
            session: session(role),
            path: path.to_owned(),
            content: content.map(str::to_owned),
            agrees: !says.starts_with("no"),
            says: says.to_owned(),
            finding: None,
        });
        self
    }

    fn reads<T>(&self, read: impl FnOnce(&RunSoFar<'_>) -> T) -> T {
        let builder = node(BUILDER);
        let plans: Vec<PlanOfRun<'_>> = self.of_run(&builder);
        read(&RunSoFar {
            events: &self.events,
            plans: &plans,
            change: self.change.as_ref().map(|(seq, change)| (*seq, change)),
            was_there: &|path| !path.contains("new"),
            is_to_be_reviewed: self.is_to_be_reviewed,
        })
    }

    /// One line for each test a review answers for.
    fn tests(&self) -> Vec<String> {
        let or = |words: &Option<String>| words.as_deref().unwrap_or("?").to_owned();
        let tests = self.reads(|run| run.changed_tests());
        let tests = tests.iter().map(|test| {
            format!(
                "{} holds {}, by {} ({} > {}): {}",
                test.path,
                test.holds.name().unwrap_or("nothing"),
                test.by.join(", "),
                or(&test.expected),
                or(&test.expects),
                or(&test.why),
            )
        });
        tests.collect()
    }

    fn of_run<'a>(&'a self, builder: &'a NodePath) -> Vec<PlanOfRun<'a>> {
        let plans = self.plans.iter().zip(1..);
        plans
            .map(|((plan, accepted, stands), round)| PlanOfRun {
                plan,
                proofs: None,
                accepted: *accepted,
                round,
                builder,
                stands: *stands,
            })
            .collect()
    }

    /// One line for each thing: `cap: changed tests/old.rs (30 > 20, agrees: yes): why`.
    fn told(&self) -> Vec<String> {
        let differences = self.reads(Differences::of);
        let of_steps = differences.steps.iter().flat_map(|((_, step), all)| {
            let step = step.to_string();
            all.iter().map(move |it| (step.clone(), it))
        });
        let others = differences.others.iter();
        let all = of_steps.chain(others.map(|(name, it)| (name.clone(), it)));
        all.map(|(who, it)| format!("{who}: {}", line(it)))
            .collect()
    }
}

fn who(step: &str) -> (NodePath, Option<TaskId>) {
    match step.strip_prefix('/') {
        Some(of_the_workflow) => (node(of_the_workflow), None),
        None => (node(BUILDER), Some(TaskId::parse(step).unwrap())),
    }
}

fn line(it: &Difference) -> String {
    let file = &it.file;
    let (verb, test) = match &file.did {
        Did::Added => ("added", None),
        Did::Changed(test) => ("changed", test.as_ref()),
        Did::Removed(test) => ("removed", test.as_ref()),
        Did::Without => ("without", None),
    };
    let many = file.several.as_ref();
    let many = many.map(|it| format!("{} from {} in ", it.files, it.first));
    let was = file.was.as_ref().map(|was| format!(" (was {was})"));
    let test = test.map(|test| {
        let expected = test.expected.as_deref().unwrap_or("?");
        let expects = test.expects.as_deref().unwrap_or("?");
        let review = match &test.review {
            Review::Nobody => "nobody".to_owned(),
            Review::NotYet => "not yet".to_owned(),
            Review::Agrees(says) => format!("agrees: {says}"),
            Review::Disagrees(says) => format!("disagrees: {says}"),
            Review::Before => "before".to_owned(),
        };
        format!(" ({expected} > {expects}, {review})")
    });
    let why = file.why.as_deref().unwrap_or("?");
    let asked = it
        .answered_in
        .as_ref()
        .map_or("", |_| ", a person was asked");
    format!(
        "{verb} {}{}{}{}: {why}{asked}",
        many.unwrap_or_default(),
        file.path,
        was.unwrap_or_default(),
        test.unwrap_or_default(),
    )
}

const CAP: (&str, &[&str]) = ("cap", &["src/**", "tests/**"]);

#[test]
fn while_the_steps_work_each_file_is_told_by_what_its_step_asked_for() {
    let mut run = Run::building(&[CAP, ("guide", &["docs/**"])]);
    run.takes(
        "cap",
        &[file("docs-new.md"), file("conf/a.toml")],
        "It needs them.",
    )
    .takes(
        "cap",
        &[test("tests/old.rs", "30", Some("20"))],
        "The wait is shorter.",
    )
    .takes(
        "cap",
        &[test("tests/gone.rs", "40", None)],
        "Nothing waits.",
    )
    // The plan names it for another step, so nothing differs.
    .takes("cap", &[file("docs/limits.md")], "It says the limit.")
    .asks("cap", &[file("conf/b.toml")], "Nobody answered yet.")
    .asks("guide", &[file("README.md")], "It links there.")
    .is_told("guide", OutsideAnswer::Without, AnsweredBy::Rule);
    assert_eq!(
        run.told(),
        [
            "cap: changed conf/a.toml: It needs them.",
            "cap: added docs-new.md: It needs them.",
            "cap: removed tests/gone.rs (40 > ?, nobody): Nothing waits.",
            "cap: changed tests/old.rs (30 > 20, nobody): The wait is shorter.",
            "guide: without README.md: It links there.",
        ]
    );
}

#[test]
fn once_built_the_change_of_the_run_rules_over_what_was_asked_for() {
    let mut run = Run::building(&[CAP, ("guide", &["docs/**"])]);
    run.takes(
        "cap",
        &[file("conf/a.toml"), file("conf/put-back.toml")],
        "It needs them.",
    )
    // It said it would change one that it removed at last.
    .takes(
        "cap",
        &[test("tests/old.rs", "30", Some("20"))],
        "The wait is shorter.",
    )
    .takes("guide", &[file("README.md")], "It links there.")
    .asks("guide", &[file("conf/no.toml")], "It names the page.")
    .is_told("guide", OutsideAnswer::Without, AnsweredBy::Rule)
    .closes("cap")
    .closes("guide")
    .built()
    .kept(&[
        "conf/a.toml",
        "docs/limits.md",
        "+README.md",
        "src/limit.rs",
        "-tests/old.rs",
    ]);
    assert_eq!(
        run.told(),
        [
            "cap: changed conf/a.toml: It needs them.",
            "cap: removed tests/old.rs (30 > 20, nobody): The wait is shorter.",
            // What it did without is told on its row, whatever the change holds.
            "guide: without conf/no.toml: It names the page.",
            "guide: added README.md: It links there.",
        ]
    );
    let named = run.reads(Differences::of).named;
    let named = named.iter().map(|file| file.path.as_str());
    assert_eq!(
        named.collect::<Vec<_>>(),
        ["docs/limits.md", "src/limit.rs"]
    );
}

#[test]
fn a_wide_scope_does_not_hide_a_test_that_was_there() {
    let mut run = Run::building(&[("cap", &["tree", "tests/named.rs"])]);
    run.takes(
        "cap",
        &[test("tests/old.rs", "30", Some("20"))],
        "The wait is shorter.",
    )
    .closes("cap")
    .built()
    .kept(&[
        "+tests/added.rs",
        "tests/named.rs",
        "tests/old.rs",
        "anything.txt",
    ]);
    let told = ["cap: changed tests/old.rs (30 > 20, nobody): The wait is shorter."];
    assert_eq!(run.told(), told);
}

#[test]
fn a_file_that_several_changed_is_told_of_each_one() {
    let mut run = Run::building(&[CAP, ("guide", &["docs/**"])]);
    run.takes(
        "guide",
        &[file("README.md"), file("old.md")],
        "It links there.",
    )
    .closes("guide")
    .takes("cap", &[file("README.md"), file("old.md")], "It says 30.")
    .closes("cap")
    .built()
    .takes("/fix-findings", &[file("README.md")], "A word was wrong.")
    .closes("/fix-findings")
    .kept(&["+README.md", "-old.md"]);
    assert_eq!(
        run.told(),
        [
            // Whoever ended first added it, and whoever ended last removed it.
            "cap: changed README.md: It says 30.",
            "cap: removed old.md: It says 30.",
            "guide: added README.md: It links there.",
            "guide: changed old.md: It links there.",
            "Fix findings: changed README.md: A word was wrong.",
        ]
    );
}

#[test]
fn a_file_is_of_who_changed_it_and_not_of_who_asked_for_it() {
    let mut run = Run::building(&[CAP, ("guide", &["docs/**"])]);
    let both = [file("README.md"), file("conf/")];
    run.takes("cap", &both, "It may need them.")
        .takes("guide", &[file("README.md")], "It links there.")
        .leaves("cap", &["conf/a.toml", "src/limit.rs"])
        .closes("cap");
    assert_eq!(
        run.told(),
        [
            "cap: changed conf/: It may need them.",
            // It is still at work, and nobody knows yet what it leaves.
            "guide: changed README.md: It links there.",
        ]
    );

    run.leaves("guide", &["README.md", "docs/limits.md"])
        .closes("guide")
        .built()
        .takes("/fix-findings", &both, "The review found a word.");
    for left in ["conf/a.toml", "conf/b.toml"] {
        run.leaves("/fix-findings", &[left]).closes("/fix-findings");
    }
    run.kept(&["README.md", "conf/a.toml", "conf/b.toml", "src/limit.rs"]);
    assert_eq!(
        run.told(),
        [
            "cap: changed conf/a.toml: It may need them.",
            "guide: changed README.md: It links there.",
            "Fix findings: changed conf/a.toml: The review found a word.",
            "Fix findings: changed conf/b.toml: The review found a word.",
        ]
    );
}

#[test]
fn a_step_of_the_workflow_is_told_when_it_is_done() {
    let mut run = Run::building(&[CAP]);
    run.closes("cap").built().kept(&["src/limit.rs"]).takes(
        "/fix-findings",
        &[file("conf/a.toml")],
        "A word was wrong.",
    );
    assert!(run.told().is_empty());
    run.closes("/fix-findings")
        .kept(&["conf/a.toml", "src/limit.rs"]);
    let told = ["Fix findings: changed conf/a.toml: A word was wrong."];
    assert_eq!(run.told(), told);
}

#[test]
fn a_file_nobody_asked_for_is_of_whoever_left_it() {
    let mut run = Run::building(&[CAP]);
    run.leaves("/format", &["conf/style.toml"])
        .leaves("cap", &["src/limit.rs", "conf/merged.toml"])
        .closes("cap")
        .built()
        .kept(&[
            "conf/merged.toml",
            "conf/mine.toml",
            "conf/style.toml",
            "src/limit.rs",
        ]);
    assert_eq!(
        run.told(),
        [
            "The integration: changed conf/merged.toml: ?",
            "A person: changed conf/mine.toml: ?",
            "Format: changed conf/style.toml: ?",
        ]
    );
}

#[test]
fn a_file_that_only_a_replaced_plan_named_is_not_in_the_plan() {
    let mut run = Run::building(&[("cap", &["src/**"]), ("guide", &["docs/**"])]);
    run.takes("cap", &[file("conf/a.toml")], "It needs it.")
        .closes("cap")
        .closes("guide");
    run.plans(&[("cap", &["src/**"])]);
    run.closes("cap")
        .built()
        .kept(&["conf/a.toml", "docs/limits.md", "src/limit.rs"]);
    assert_eq!(
        run.told(),
        [
            "Step 1 of round 1: changed conf/a.toml: It needs it.",
            "Step 2 of round 1: changed docs/limits.md: The plan of round 1 named it.",
        ]
    );
}

/// The work of a step that never ended is not in the branch, though the step with its name in the
/// next round is.
#[test]
fn a_step_of_a_replaced_plan_that_never_ended_changed_nothing() {
    let mut run = Run::building(&[CAP]);
    run.takes("cap", &[file("docs/new.md")], "The first round asked.");
    run.plans(&[CAP]);
    run.takes("cap", &[file("docs/new.md")], "The second one did it.")
        .closes("cap")
        .built()
        .kept(&["+docs/new.md", "src/limit.rs"]);
    assert_eq!(
        run.told(),
        ["cap: added docs/new.md: The second one did it."]
    );
}

/// The row of a file that the plan names would else say that nobody changed it.
#[test]
fn of_a_file_that_moves_in_or_out_the_plan_sees_its_half() {
    let mut run = Run::building(&[CAP]);
    run.closes("cap").built().kept(&[
        "lib/old.rs > src/new.rs",
        "src/old.rs > lib/new.rs",
        "src/one.rs > src/two.rs",
    ]);
    let named = run.reads(Differences::of).named;
    let named = named.iter().map(|file| {
        let names = file.names().collect::<Vec<_>>().join(" < ");
        format!("{:?} {names}", file.fate)
    });
    assert_eq!(
        named.collect::<Vec<_>>(),
        [
            "Added src/new.rs",
            "Removed src/old.rs",
            "Changed src/two.rs < src/one.rs",
        ]
    );
}

/// A person said that nobody does them, so what they were to change is no longer approved.
///
/// Reached by: `crates/domain/src/plan/work.rs`, `crates/domain/src/outside_plan/step_scope.rs`
#[test]
fn a_file_that_only_a_step_left_out_named_is_not_in_the_plan() {
    let guide: &[&str] = &["docs/**", "tests/old.rs"];
    let mut run = Run::building(&[CAP, ("guide", guide), ("later", &["conf/**"])]);
    let (plan, ..) = run.plans.last_mut().unwrap();
    plan.steps[2].depends_on = vec![TaskId::parse("guide").unwrap()];
    run.takes(
        "cap",
        &[
            file("docs/limits.md"),
            test("tests/old.rs", "30", Some("20")),
        ],
        "It names the old wait.",
    )
    .takes("cap", &[file("conf/a.toml")], "It needs it.")
    .leaves_out("guide")
    .closes("cap")
    .built()
    .kept(&[
        "conf/a.toml",
        "docs/limits.md",
        "src/limit.rs",
        "tests/old.rs",
    ]);
    assert_eq!(
        run.told(),
        [
            "cap: changed conf/a.toml: It needs it.",
            "cap: changed docs/limits.md: It names the old wait.",
            "cap: changed tests/old.rs (30 > 20, nobody): It names the old wait.",
        ]
    );
    assert_eq!(
        run.tests(),
        ["tests/old.rs holds tests/old.rs, by Step 1 (30 > 20): It names the old wait."],
        "the review hears who did change it"
    );
}

#[test]
fn a_test_that_moved_is_a_changed_one_with_both_names() {
    let mut run = Run::building(&[("cap", &["src/**", "tests/named.rs", "checks/**"])]);
    let old = test("tests/old.rs", "30", Some("20"));
    run.takes("cap", &[old, file("other/old.rs")], "The wait is shorter.")
        .closes("cap")
        .built()
        .kept(&[
            "tests/named.rs > checks/named.rs",
            "tests/old.rs > other/old.rs",
        ]);
    let told = [
        "cap: changed other/old.rs (was tests/old.rs) (30 > 20, nobody): \
                 The wait is shorter.",
    ];
    assert_eq!(run.told(), told);
}

#[test]
fn a_person_is_named_only_for_the_files_they_read_the_name_of() {
    let decision = DecisionId::example();
    let mut run = Run::building(&[CAP]);
    let (node, task) = who("cap");
    let plan = run.plans.last().map(|(_, accepted, _)| *accepted);
    run.says(EventBody::OutsideAsked {
        decision: Some(decision.clone()),
        session: session("cap"),
        node,
        task,
        plan,
        files: vec![file("conf/a.toml")],
        why: "It needs it.".to_owned(),
        for_a_setting: false,
    });
    let by = AnsweredBy::Person { decision };
    run.is_told("cap", OutsideAnswer::AllowRun, by.clone())
        // A yes to all in the run covers this one, and nobody read its name.
        .asks("cap", &[file("conf/b.toml")], "It needs it too.")
        .is_told("cap", OutsideAnswer::Allow, by)
        .closes("cap")
        .built()
        .kept(&["conf/a.toml", "conf/b.toml"]);
    assert_eq!(
        run.told(),
        [
            "cap: changed conf/a.toml: It needs it., a person was asked",
            "cap: changed conf/b.toml: It needs it too.",
        ]
    );
}

#[test]
fn the_review_that_counts_is_the_one_of_what_the_test_holds_now() {
    let changed = |run: &mut Run| {
        run.takes("cap", &[test("tests/old.rs", "30", Some("20"))], "Shorter.")
            .closes("cap")
            .built()
            .kept(&["tests/old.rs@one"]);
    };
    let says = |run: &Run| run.told().remove(0);
    let line = |review: &str| format!("cap: changed tests/old.rs (30 > 20, {review}): Shorter.");

    let mut run = Run::building(&[CAP]);
    changed(&mut run);
    assert_eq!(says(&run), line("nobody"));
    run.is_to_be_reviewed = true;
    assert_eq!(says(&run), line("not yet"));
    run.review("alone", "tests/old.rs", Some("one"), "yes");
    assert_eq!(says(&run), line("agrees: yes"));
    // One that does not agree goes before the others, whoever spoke last.
    run.review("second", "tests/old.rs", Some("one"), "no, 30 was right")
        .review("third", "tests/old.rs", Some("one"), "yes too");
    assert_eq!(says(&run), line("disagrees: no, 30 was right"));
    run.review("second", "tests/old.rs", Some("one"), "yes at last");
    assert!(says(&run).contains("agrees: yes"));
    run.kept(&["tests/old.rs@two"]);
    assert_eq!(says(&run), line("before"));
    run.review("alone", "tests/old.rs", Some("two"), "yes again");
    assert_eq!(says(&run), line("agrees: yes again"));
}

#[test]
fn a_review_answers_for_every_test_that_changed_in_the_plan_or_not() {
    let mut run = Run::building(&[CAP, ("guide", &["docs/**", "tests/named.rs"])]);
    run.takes(
        "cap",
        &[test("tests/old.rs", "30", Some("20"))],
        "The wait is shorter.",
    )
    .takes(
        "cap",
        &[test("tests/gone.rs", "40", None)],
        "Nothing waits.",
    )
    .closes("cap")
    .closes("guide");
    assert!(run.tests().is_empty(), "nothing is kept yet");
    run.kept(&["tests/old.rs@one"]);
    assert!(run.tests().is_empty(), "the plan is not built");
    run.built()
        .takes(
            "/fix-findings",
            &[test("tests/old.rs", "20", Some("10"))],
            "It was slow.",
        )
        .closes("/fix-findings")
        .kept(&[
            "+tests/added.rs",
            "-tests/gone.rs",
            "tests/mine.rs@m",
            "tests/named.rs@n",
            "tests/old.rs@two",
            "src/limit.rs",
        ]);
    assert_eq!(
        run.tests(),
        [
            "tests/gone.rs holds nothing, by Step 1 (40 > ?): Nothing waits.",
            "tests/mine.rs holds m, by A person (? > ?): ?",
            "tests/named.rs holds n, by Step 2 (? > ?): ?",
            "tests/old.rs holds two, by Step 1, Fix findings (30 > 10): It was slow.",
        ]
    );
}

/// Two steps can change one test, and one step can change it in two places.
#[test]
fn a_test_in_the_plan_comes_with_all_the_plan_says_of_it() {
    let named: &[&str] = &["tests/old.rs"];
    let mut run = Run::building(&[("one", named), CAP, ("two", named)]);
    let what = |what: &str| crate::plan::PlannedChange {
        at: "tests/old.rs".to_owned(),
        what: what.to_owned(),
        code: None,
    };
    let (plan, ..) = run.plans.last_mut().unwrap();
    plan.steps[0].changes = vec![what("The tenth expects 30"), what("The last too.")];
    plan.steps[2].changes = vec![what("All of them take 3 minutes")];
    run.closes("one").closes("cap").closes("two");
    run.built().kept(&["tests/old.rs@one"]);
    assert_eq!(
        run.tests(),
        ["tests/old.rs holds one, by Step 1, Step 3 (? > ?): The tenth expects 30. The last too. \
          All of them take 3 minutes."]
    );
}

/// A card is told again after each event, so a plan of many places is read once and not for each
/// of the files: read each time, this takes longer than a test may.
///
/// Reached by: `crates/domain/src/outside_plan/step_scope.rs`, `crates/domain/src/path_pattern.rs`
#[test]
fn files_with_one_author_and_one_reason_are_told_together_past_what_somebody_reads() {
    let places: Vec<String> = (0..100).map(|n| format!("app/*/part{n}/**")).collect();
    let places: Vec<&str> = places.iter().map(String::as_str).collect();
    let mut run = Run::building(&[CAP, ("apps", &places)]);
    let paths: Vec<String> = (0..5_000).map(|n| format!("+gen/api/{n:04}.ts")).collect();
    let few: Vec<String> = (0..MOST_APART).map(|n| format!("few/{n:02}.ts")).collect();
    let mut changes: Vec<&str> = paths.iter().map(String::as_str).collect();
    changes.extend(few.iter().map(String::as_str));
    changes.extend(["gen/api/old_test.ts", "gen/api/touched.ts"]);
    run.takes(
        "cap",
        &[file("gen/"), file("few/")],
        "The client is written again.",
    )
    .takes(
        "cap",
        &[test("gen/api/old_test.ts", "a", Some("b"))],
        "It calls it.",
    )
    .takes("cap", &[file("gen/api/touched.ts")], "By hand.")
    .closes("cap")
    .built()
    .kept(&changes);
    let told = run.told();
    assert_eq!(told.len(), MOST_APART + 3);
    let of_gen: Vec<_> = told.iter().filter(|it| it.contains("gen/")).collect();
    assert_eq!(
        of_gen,
        [
            "cap: added 5000 from gen/api/0000.ts in gen/api/: The client is written again.",
            "cap: changed gen/api/old_test.ts (a > b, nobody): It calls it.",
            "cap: changed gen/api/touched.ts: By hand.",
        ]
    );
}

#[test]
fn files_told_together_name_the_directory_they_share() {
    assert_eq!(directory_of(&["a/b/c.ts", "a/b/d/e.ts"]), "a/b/");
    assert_eq!(directory_of(&["a/bc.ts", "a/b/c.ts"]), "a/");
    assert_eq!(directory_of(&["a/b.ts", "c.ts"]), "./");
}
