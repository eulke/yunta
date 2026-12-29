//! What the log holds of the files one step asked for outside its plan ([`OutsideRecord`]).
//!
//! It is read anew wherever it is needed: the tool a step asks with, the box of its next session,
//! its prompt and its closing. A list kept beside the log would be one more to lose in a restart
//! and one more that disagrees.
//!
//! What a step got holds while it works on the plan it asked under. The plan of the next round is
//! a new one, and so is the choice somebody made with the yes to it.

use std::collections::{BTreeMap, BTreeSet};

use super::{names_that_open, AnsweredBy, OutsideAnswer, OutsideFile, TestWords};
use crate::event::{Event, EventBody};
use crate::id::{DecisionId, NodePath, Seq, SessionId, TaskId};

/// The step that asks, as the log tells it from the others.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asker {
    pub node: NodePath,
    /// The step of the plan, when the node builds one of them in each session.
    pub task: Option<TaskId>,
    pub plan: AskedUnder,
}

/// The plan a step works on when it asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskedUnder {
    /// The one that came in this `DocumentAccepted`, or none.
    Accepted(Option<Seq>),
    /// The one that `step` made for itself and handed in at `plan`. What a person allowed the run
    /// while it was made holds here too.
    MadeBy { step: NodePath, plan: Seq },
    /// The one it makes for itself. It hands it in again each time it corrects it, and what it got
    /// stays: a new round is a new visit after this one is over.
    ItsOwn,
}

impl AskedUnder {
    /// The `DocumentAccepted` of that plan, once there is one.
    #[must_use]
    pub const fn plan(&self) -> Option<Seq> {
        match self {
            Self::Accepted(plan) => *plan,
            Self::MadeBy { plan, .. } => Some(*plan),
            Self::ItsOwn => None,
        }
    }
}

/// The last a step said of a file, and what it was answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Requested {
    pub why: String,
    pub test: Option<TestWords>,
    /// Absent while a person has not answered.
    pub answer: Option<(OutsideAnswer, AnsweredBy)>,
}

impl Requested {
    /// Whether the step may write the file it asked for.
    #[must_use]
    pub fn is_let_in(&self) -> bool {
        let answer = self.answer.as_ref().map(|(answer, _)| *answer);
        answer.is_some_and(|answer| answer != OutsideAnswer::Without)
    }

    fn by_rule(&self) -> bool {
        matches!(&self.answer, Some((_, AnsweredBy::Rule)))
    }
}

/// The files a step asked for outside its plan.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OutsideRecord {
    files: BTreeMap<String, Requested>,
    /// The question a person has open about each file or place.
    open: BTreeMap<String, DecisionId>,
    /// The answer that allowed all in the run, given to any step of the same plan.
    all_allowed: Option<DecisionId>,
}

impl OutsideRecord {
    /// What `events` hold for `asker`.
    #[must_use]
    pub fn of(events: &[Event], asker: &Asker) -> Self {
        struct Open<'e> {
            files: &'e [OutsideFile],
            is_its_own: bool,
            is_of_its_plan: bool,
        }

        let is_of_its_plan = asker.is_about(events);
        let mut record = Self::default();
        // A rule answers in the same append, so a request with no decision has its answer right
        // after it, among those of its session.
        let mut unanswered: BTreeMap<(&SessionId, Option<&DecisionId>), Open<'_>> = BTreeMap::new();
        for event in events {
            match &event.body {
                EventBody::OutsideAsked {
                    decision,
                    session,
                    node,
                    task,
                    plan,
                    files,
                    why,
                    ..
                } => {
                    let is_the_step = *node == asker.node && *task == asker.task;
                    let is_of_its_plan = is_of_its_plan(event.seq, node, *plan);
                    let asked = Open {
                        files,
                        is_its_own: is_the_step && is_of_its_plan,
                        is_of_its_plan,
                    };
                    if asked.is_its_own {
                        for file in files {
                            let said = Requested {
                                why: why.clone(),
                                test: file.test.clone(),
                                answer: None,
                            };
                            record.files.insert(file.path.clone(), said);
                            if let Some(decision) = decision {
                                record.open.insert(file.path.clone(), decision.clone());
                            }
                        }
                    }
                    unanswered.insert((session, decision.as_ref()), asked);
                }
                EventBody::OutsideDecided {
                    session,
                    answer,
                    by,
                } => {
                    let decision = match by {
                        AnsweredBy::Rule => None,
                        AnsweredBy::Person { decision } => Some(decision),
                    };
                    record.open.retain(|_, open| Some(&*open) != decision);
                    let asked = (unanswered.remove(&(session, None)))
                        .or_else(|| unanswered.remove(&(session, decision)));
                    let Some(asked) = asked.filter(|asked| asked.is_of_its_plan) else {
                        continue;
                    };
                    if let (OutsideAnswer::AllowRun, Some(decision)) = (answer, decision) {
                        record.all_allowed = Some(decision.clone());
                    }
                    for file in asked.files.iter().filter(|_| asked.is_its_own) {
                        if let Some(said) = record.files.get_mut(&file.path) {
                            said.answer = Some((*answer, by.clone()));
                        }
                    }
                }
                // The answer comes after this one. A question that closed with none has no other.
                EventBody::DecisionResolved { decision, .. } => {
                    record.open.retain(|_, open| open != decision);
                }
                _ => {}
            }
        }
        record
    }

    /// The files and places that wait for a person, each with its question.
    pub fn open_questions(&self) -> impl Iterator<Item = (&str, &DecisionId)> {
        let open = self.open.iter();
        open.map(|(place, question)| (place.as_str(), question))
    }

    /// The question a person has open about `file` by that very name.
    #[must_use]
    pub fn question_of(&self, file: &str) -> Option<&DecisionId> {
        self.open.get(file)
    }

    /// Every file and place it asked for, with the last it said of each.
    pub fn asked(&self) -> impl Iterator<Item = (&str, &Requested)> {
        self.files.iter().map(|(file, said)| (file.as_str(), said))
    }

    /// The last this step said of `file` by that very name.
    #[must_use]
    pub fn said_of(&self, file: &str) -> Option<&Requested> {
        self.files.get(file)
    }

    /// What let the step into `file`: the request that names it, or the one for a directory it is
    /// in.
    #[must_use]
    pub fn let_into(&self, file: &str) -> Option<&Requested> {
        let mut said = names_that_open(file).filter_map(|name| self.files.get(name));
        said.find(|said| said.is_let_in())
    }

    /// The places the step was let into.
    #[must_use]
    pub fn let_in(&self) -> Vec<String> {
        let files = self.files.iter().filter(|(_, said)| said.is_let_in());
        files.map(|(path, _)| path.clone()).collect()
    }

    /// The files among them it took with nobody asked.
    #[must_use]
    pub fn taken(&self) -> BTreeSet<String> {
        let files = self.files.iter();
        let taken = files.filter(|(_, said)| said.is_let_in() && said.by_rule());
        taken.map(|(path, _)| path.clone()).collect()
    }

    /// The answer in which a person told the step to do without `file`.
    #[must_use]
    pub fn refused_by(&self, file: &str) -> Option<&DecisionId> {
        match self.files.get(file)?.answer.as_ref()? {
            (OutsideAnswer::Without, AnsweredBy::Person { decision }) => Some(decision),
            _ => None,
        }
    }

    /// Whether the last answer about `file` was to do without it, from a person or a rule.
    #[must_use]
    pub fn is_refused(&self, file: &str) -> bool {
        let answer = self.files.get(file).and_then(|said| said.answer.as_ref());
        answer.is_some_and(|(answer, _)| *answer == OutsideAnswer::Without)
    }

    /// The answer that lets every step of the plan take what it needs.
    #[must_use]
    pub const fn all_allowed(&self) -> Option<&DecisionId> {
        self.all_allowed.as_ref()
    }
}

impl Asker {
    /// Whether a request is about the plan this step works on, by where it is in the log, who made
    /// it and under which plan.
    fn is_about(&self, events: &[Event]) -> impl Fn(Seq, &NodePath, Option<Seq>) -> bool + '_ {
        // A plan somebody makes for itself has no place in the log while it is made: it is the one
        // of that visit.
        let (maker, plan) = match &self.plan {
            AskedUnder::Accepted(plan) => (None, *plan),
            AskedUnder::MadeBy { step, plan } => (Some(step), Some(*plan)),
            AskedUnder::ItsOwn => (Some(&self.node), None),
        };
        let over = events.iter().filter(|event| {
            matches!(&event.body, EventBody::NodeFinished { node, .. } if Some(node) == maker)
        });
        let over: Vec<Seq> = over.map(|event| event.seq).collect();
        let visit = move |at: Seq| over.iter().filter(|over| **over < at).count();
        let of_the_plan = plan.or(events.last().map(|now| now.seq.next()));
        let of_the_plan = of_the_plan.map(&visit);
        let is_handed_in = self.plan != AskedUnder::ItsOwn;
        move |at, node, under| {
            let while_made = Some(node) == maker && Some(visit(at)) == of_the_plan;
            while_made || (is_handed_in && under == plan)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{Actor, DecisionResolutionHow, PLAN_REPLACED};
    use crate::id::{OptionId, RunId, Timestamp};

    /// A log to write in, where the session of a step has the name of the step.
    #[derive(Default)]
    struct Log(Vec<Event>);

    impl Log {
        fn says(&mut self, body: EventBody) -> Seq {
            let seq = Seq::new(self.0.len() as u64 + 1).unwrap();
            self.0.push(Event {
                run: RunId::example(),
                seq,
                at: Timestamp::from_millis(0),
                actor: Actor::engine(),
                body,
            });
            seq
        }

        fn asks(&mut self, step: &str, plan: Option<Seq>, files: &[&str], decision: Option<&str>) {
            let (node, task) = step_of(step);
            self.says(EventBody::OutsideAsked {
                decision: decision.map(question),
                session: session(step),
                node,
                task,
                plan,
                files: files.iter().map(|file| OutsideFile::at(*file)).collect(),
                why: format!("Asked at {}.", self.0.len() + 1),
                for_a_setting: false,
            });
        }

        fn takes(&mut self, step: &str, plan: Option<Seq>, files: &[&str]) {
            self.asks(step, plan, files, None);
            self.decides(step, OutsideAnswer::Allow, AnsweredBy::Rule);
        }

        fn decides(&mut self, step: &str, answer: OutsideAnswer, by: AnsweredBy) {
            let session = session(step);
            self.says(EventBody::OutsideDecided {
                session,
                answer,
                by,
            });
        }

        fn is_told(&mut self, step: &str, decision: &str, answer: OutsideAnswer) {
            let decision = question(decision);
            self.decides(step, answer, AnsweredBy::Person { decision });
        }

        fn ends(&mut self, node: &str) {
            self.says(EventBody::NodeFinished {
                node: NodePath::parse(node).unwrap(),
                visit: 1,
                outputs: BTreeMap::new(),
            });
        }

        fn of(&self, step: &str, plan: AskedUnder) -> OutsideRecord {
            let (node, task) = step_of(step);
            OutsideRecord::of(&self.0, &Asker { node, task, plan })
        }
    }

    /// `build/a` is the step `a` of the plan that `build` builds.
    fn step_of(step: &str) -> (NodePath, Option<TaskId>) {
        let (node, task) = step.split_once('/').unzip();
        let node = NodePath::parse(node.unwrap_or(step)).unwrap();
        (node, task.map(|task| TaskId::parse(task).unwrap()))
    }

    fn session(step: &str) -> SessionId {
        let name: String = step.bytes().map(|byte| format!("{byte:02X}")).collect();
        SessionId::parse(format!("{name:0>26}")).unwrap()
    }

    fn question(nth: &str) -> DecisionId {
        DecisionId::parse(format!("01J0000000000000000000000{nth}")).unwrap()
    }

    fn seq(at: u64) -> Option<Seq> {
        Some(Seq::new(at).unwrap())
    }

    fn under(plan: u64) -> AskedUnder {
        AskedUnder::Accepted(seq(plan))
    }

    #[test]
    fn a_step_has_what_it_took_in_any_of_its_visits_under_the_plan_it_works_on() {
        let mut log = Log::default();
        log.takes("build/a", seq(1), &["docs/a.md"]);
        log.takes("build/b", seq(1), &["docs/b.md"]);
        log.takes("build/a", seq(1), &["docs/c.md", "docs/d.md"]);
        log.takes("build/a", seq(2), &["docs/e.md"]);

        let first = log.of("build/a", under(1));
        assert_eq!(first.let_in(), ["docs/a.md", "docs/c.md", "docs/d.md"]);
        assert_eq!(first.taken().len(), 3);
        assert_eq!(log.of("build/b", under(1)).let_in(), ["docs/b.md"]);
        assert_eq!(log.of("build/a", under(2)).let_in(), ["docs/e.md"]);
        assert_eq!(log.of("build/a", under(3)), OutsideRecord::default());
    }

    #[test]
    fn the_last_reason_for_a_file_is_the_one_that_counts() {
        let mut log = Log::default();
        log.takes("build/a", seq(1), &["docs/a.md"]);
        log.takes("build/a", seq(1), &["docs/a.md"]);
        let record = log.of("build/a", under(1));
        assert_eq!(record.said_of("docs/a.md").unwrap().why, "Asked at 3.");
        assert_eq!(record.taken().len(), 1);
    }

    #[test]
    fn a_file_a_person_answered_for_is_in_no_count_and_a_no_stays() {
        let mut log = Log::default();
        log.asks("build/a", seq(1), &["docs/a.md"], Some("1"));
        assert_eq!(log.of("build/a", under(1)).let_in(), Vec::<String>::new());
        log.is_told("build/a", "1", OutsideAnswer::Allow);
        log.asks("build/a", seq(1), &["docs/b.md"], Some("2"));
        log.is_told("build/a", "2", OutsideAnswer::Without);

        let record = log.of("build/a", under(1));
        assert_eq!(record.let_in(), ["docs/a.md"]);
        assert!(record.taken().is_empty());
        assert_eq!(record.refused_by("docs/b.md"), Some(&question("2")));
        assert!(record.is_refused("docs/b.md") && !record.is_refused("docs/a.md"));
        assert_eq!(record.all_allowed(), None);
    }

    #[test]
    fn a_yes_to_all_reaches_every_step_of_its_plan_and_none_of_the_next() {
        let mut log = Log::default();
        log.asks("build/a", seq(1), &["docs/a.md"], Some("1"));
        log.is_told("build/a", "1", OutsideAnswer::AllowRun);
        for step in ["build/a", "build/b", "review"] {
            let record = log.of(step, under(1));
            assert_eq!(record.all_allowed(), Some(&question("1")), "{step}");
        }
        assert_eq!(log.of("build/b", under(1)).let_in(), Vec::<String>::new());
        assert_eq!(log.of("build/b", under(2)).all_allowed(), None);
    }

    /// One turn can ask twice and two steps can wait at once, and the answers come in any order.
    #[test]
    fn an_answer_is_for_the_question_it_names() {
        let mut log = Log::default();
        log.asks("build/a", seq(1), &["docs/a.md"], Some("1"));
        log.asks("build/b", seq(1), &["docs/b.md"], Some("2"));
        log.asks("build/a", seq(1), &["docs/c.md"], Some("3"));
        log.is_told("build/a", "3", OutsideAnswer::Without);
        log.is_told("build/b", "2", OutsideAnswer::Without);
        log.is_told("build/a", "1", OutsideAnswer::Allow);
        let first = log.of("build/a", under(1));
        assert_eq!(first.let_in(), ["docs/a.md"]);
        assert!(first.is_refused("docs/c.md"));
        assert!(log.of("build/b", under(1)).is_refused("docs/b.md"));
    }

    /// One that closed with no answer is over too: the step can ask for its files again.
    #[test]
    fn a_question_is_open_until_somebody_answers_it_or_it_closes() {
        let mut log = Log::default();
        log.asks("build/a", seq(1), &["docs/a.md", "web/**"], Some("1"));
        log.asks("build/a", seq(1), &["docs/b.md"], Some("2"));
        log.asks("build/b", seq(1), &["docs/c.md"], Some("3"));
        log.takes("build/a", seq(1), &["docs/d.md"]);
        let open = |log: &Log| {
            let record = log.of("build/a", under(1));
            let open = record.open_questions();
            let open = open.map(|(place, of)| (place.to_owned(), of.clone()));
            open.collect::<Vec<_>>()
        };
        let waits = |place: &str, nth| (place.to_owned(), question(nth));
        let all = [
            waits("docs/a.md", "1"),
            waits("docs/b.md", "2"),
            waits("web/**", "1"),
        ];
        assert_eq!(open(&log), all);

        log.is_told("build/a", "1", OutsideAnswer::Allow);
        assert_eq!(open(&log), [waits("docs/b.md", "2")]);
        log.says(EventBody::DecisionResolved {
            decision: question("2"),
            option: OptionId::parse(PLAN_REPLACED).unwrap(),
            text: None,
            checked_revision: None,
            how: DecisionResolutionHow::Rule,
            outside_plan: None,
        });
        assert_eq!(open(&log), []);
        assert_eq!(
            log.of("build/a", under(1))
                .said_of("docs/b.md")
                .unwrap()
                .answer,
            None
        );
    }

    /// A directory the step was let into holds what is in it.
    #[test]
    fn a_file_is_let_in_by_its_own_name_or_by_the_directory_it_is_in() {
        let mut log = Log::default();
        log.takes("build/a", seq(1), &["docs/", "app/[id]/", "new"]);
        let record = log.of("build/a", under(1));
        for (file, is_let_in) in [
            ("docs/deep/a.md", true),
            ("app/[id]/page.tsx", true),
            ("app/i/page.tsx", false),
            ("new", true),
            ("new/a.rs", false),
            ("src/a.rs", false),
        ] {
            assert_eq!(record.let_into(file).is_some(), is_let_in, "{file}");
        }
        assert_eq!(record.said_of("docs/deep/a.md"), None);
    }

    /// A step that plans for itself hands its plan in more than once, so what it got holds for the
    /// visit it is in. The steps after it work beside the last plan of that visit.
    #[test]
    fn a_plan_a_step_makes_for_itself_is_the_one_of_its_visit() {
        let mut log = Log::default();
        log.asks("fix", None, &["docs/a.md"], Some("1"));
        log.is_told("fix", "1", OutsideAnswer::AllowRun);
        let first = log.of("fix", AskedUnder::ItsOwn);
        assert_eq!(first.let_in(), ["docs/a.md"]);
        log.ends("fix");
        assert_eq!(log.of("fix", AskedUnder::ItsOwn), OutsideRecord::default());

        let of_the_visit = |plan| AskedUnder::MadeBy {
            step: NodePath::parse("fix").unwrap(),
            plan: Seq::new(plan).unwrap(),
        };
        // It was handed in at 1, before the request, and at 9 in the visit after it.
        assert!(log.of("review", of_the_visit(1)).all_allowed().is_some());
        assert!(log.of("review", of_the_visit(9)).all_allowed().is_none());
        log.takes("review", seq(1), &["docs/b.md"]);
        assert_eq!(log.of("review", of_the_visit(1)).let_in(), ["docs/b.md"]);
    }
}
