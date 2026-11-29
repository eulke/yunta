//! See [`super`]. The acts that hand a run to a detached engine, performed after every other
//! recording, so none of those sees one, each on a run no other of them touches: deciding the
//! gate of the home's run parked on one, answering the round of its run parked on a round,
//! resuming its run parked on its plan, and, last, starting a run in its repository set up. In
//! the walk of a repository set up the hand-off is taken ([`workspace_handing_on`]), and each
//! comes to what it comes to where a hand-off works: the run handed on, its engine yet to write
//! its registry, the first instant of every hand-off that works. In the walks where nothing is
//! set up `yunta` is out of the hand-off's reach ([`workspace`]), and each fails as it fails on
//! such a machine, the failure those walks answer each with.
//!
//! Nothing is followed after an act but what the start opens: the run it starts, read on its
//! screen as it stands the instant after the hand-off. An act's own event and the started run
//! arriving in the field are no walk's (`walk`).
//!
//! What a run handed on comes to names the run it was asked for: a recording names the run it
//! was performed on, and the walk answers each run's hand-off as that run's
//! ([`Recordings::answers`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use yunta_api::RunRequest;
use yunta_core::{Answer, InputName, NodeId, OptionId, QuestionId};
use yunta_ui::{News, Operation, Outcome};

use super::{performed_in, Recordings};
use crate::home::{root_of, Home};
use crate::sandbox::{workspace, workspace_handing_on};
use crate::walk::OpenedIn;

impl Recordings {
    /// Each act that hands a run on, performed as the walk's place hands it on: deciding the
    /// home's run parked on a gate, answering its run parked on a round, resuming its run
    /// parked on its plan, and starting a run.
    pub(super) async fn handed_on(&mut self, home: &Home) {
        let decide = Operation::Decide {
            run: home.deciding.run_id.clone(),
            option: OptionId::from("go"),
            words: None,
        };
        let decided = self
            .handing_on(&home.deciding.worktree, root_of(&home.deciding), decide)
            .await;
        self.kept(decided);
        let answer = Operation::Answer {
            run: home.asking.run_id.clone(),
            node: NodeId::from("ask"),
            answers: vec![Answer {
                id: QuestionId::from("summary"),
                value: "the greeting".to_string(),
            }],
        };
        let answered = self
            .handing_on(&home.asking.worktree, root_of(&home.asking), answer)
            .await;
        self.kept(answered);
        let resume = Operation::Resume {
            run: home.reviewing.run_id.clone(),
        };
        let resumed = self
            .handing_on(&home.reviewing.worktree, root_of(&home.reviewing), resume)
            .await;
        self.kept(resumed);
        self.started(home).await;
    }

    /// A run of `greet` started in the home's repository set up, last, as it leaves a run
    /// there and takes what the repository's isolation gives one run, its tree committed first,
    /// as a start with no isolation asks: where the hand-off is taken, the run it starts read
    /// on its screen, which the start opens, as it stands the instant after the hand-off,
    /// created, handed on, its engine yet to write its registry.
    async fn started(&mut self, home: &Home) {
        let start = Operation::Start {
            request: RunRequest {
                workflow: PathBuf::from("greet"),
                inputs: HashMap::from([(InputName::from("ask"), "greet ana".to_string())]),
                mode: None,
                adapter: None,
                hermetic: false,
            },
        };
        // A start with no isolation asks for a clean tree, and the repository holds what the
        // recordings before wrote into it, its setup among them: committed, as a person commits
        // before such a start, once nothing else is recorded there.
        yunta_testkit::git(&home.set_up, &["add", "-A"]);
        yunta_testkit::git(
            &home.set_up,
            &["commit", "-q", "-m", "the work before the start"],
        );
        let started = self.handing_on(&home.set_up, home.root(), start).await;
        let run = match &started.2 {
            Outcome::Started { run } => Some(run.clone()),
            _ => None,
        };
        self.kept(started);
        if let Some(run) = run {
            let place = workspace_handing_on(&home.set_up, home.root());
            self.on_their_screens(place, &[run]).await;
        }
    }

    /// `operation`, what it found while it lasted and what it came to, performed in `dir`, its
    /// state under `root`, by a workspace whose hand-off is taken in the walk of a repository
    /// set up, and whose `yunta` it cannot reach in the walks where nothing is set up.
    async fn handing_on(
        &self,
        dir: &Path,
        root: &Path,
        operation: Operation,
    ) -> (Operation, Vec<News>, Outcome) {
        let workspace = match self.opened_in {
            OpenedIn::SetUp => workspace_handing_on(dir, root),
            OpenedIn::NeverSetUp | OpenedIn::Outside => workspace(dir, root),
        };
        performed_in(workspace, operation).await
    }

    /// What the walk answers `operation` with: what operations of its kind came to
    /// ([`Recordings::of`]), a run handed on named as `operation` names it, since the
    /// performer hands back the run it was asked to hand on, whichever run a recording was
    /// made on.
    pub fn answers(&self, operation: &Operation) -> Vec<Outcome> {
        self.of(operation)
            .iter()
            .map(|outcome| match (outcome, operation) {
                (Outcome::Decided { .. }, Operation::Decide { run, .. }) => {
                    Outcome::Decided { run: run.clone() }
                }
                (Outcome::Answered { .. }, Operation::Answer { run, .. }) => {
                    Outcome::Answered { run: run.clone() }
                }
                (Outcome::Resumed { .. }, Operation::Resume { run }) => {
                    Outcome::Resumed { run: run.clone() }
                }
                (outcome, _) => outcome.clone(),
            })
            .collect()
    }
}
