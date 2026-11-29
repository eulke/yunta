//! See [`super`]. Each kind of work a person waits on to act, and of act a person takes, that
//! a walk's bound and time have room for, answered refused and failed below Yunta beside what
//! it came to where it was performed.

use std::collections::HashMap;
use std::path::PathBuf;

use yunta_api::RunRequest;
use yunta_core::{NodeId, OptionId};
use yunta_render::refusal::Refused;
use yunta_ui::{Operation, Outcome};

use super::Recordings;
use crate::home::Home;
use crate::walk::OpenedIn;

/// What failed below Yunta where the walk answers a piece of work as failed, in the words a
/// failure is handed back in.
const UNANSWERED: &str = "the disk is full: no space left on device";

impl Recordings {
    /// Each kind of act a person takes, and of work a person waits on to take one, that a
    /// walk's bound and time have room for, answered as refused and as failed below Yunta:
    /// in every place, answering a run's round, resuming and closing a run, a setup's write,
    /// as `write` asked it, its detection, and a pack's install, as `install` asked it; in a
    /// repository set up, deciding a run's gate, stopping a run, reading the workflows and
    /// collecting what runs left too. A close's come inside what closing came to, as the
    /// performer hands them. The walks where nothing is set up ask those four as well, over a
    /// setup or the signpost and on the field a setup written leads to, but answered so there
    /// they take them past the time a walk is held to; doctor's checks answered so take any
    /// walk past its bound. A start fails below Yunta in a repository set up, where it is also
    /// done; elsewhere the acts that hand a run on fail as a machine whose `yunta` the hand-off
    /// cannot reach fails them, which `handed_on` records on purpose.
    pub(super) fn unanswered(&mut self, home: &Home, write: Operation, install: Operation) {
        let run = home.parked.clone();
        let in_either = [
            Operation::Answer {
                run: run.clone(),
                node: NodeId::from("ask"),
                answers: Vec::new(),
            },
            Operation::Resume { run: run.clone() },
            Operation::Close {
                runs: vec![run.clone()],
            },
            write,
            Operation::DetectProject,
            install,
        ];
        let set_up = [
            Operation::Decide {
                run: home.deciding.run_id.clone(),
                option: OptionId::from("go"),
                words: None,
            },
            Operation::Cancel { run },
            Operation::ReadCatalog,
            Operation::Collect { dry_run: false },
        ];
        let kinds: Vec<Operation> = match self.opened_in {
            OpenedIn::SetUp => set_up.into_iter().chain(in_either).collect(),
            OpenedIn::NeverSetUp | OpenedIn::Outside => in_either.into_iter().collect(),
        };
        for operation in kinds {
            let (refused, failed) = refused_and_failed(&operation);
            self.kept((operation.clone(), Vec::new(), refused));
            self.kept((operation, Vec::new(), failed));
        }
        if self.opened_in == OpenedIn::SetUp {
            self.start_failed();
        }
    }

    /// A start of `greet` failed below Yunta: in a repository set up, where it is also done
    /// and its refusal is admission's, which names the input it needs.
    fn start_failed(&mut self) {
        let start = Operation::Start {
            request: RunRequest {
                workflow: PathBuf::from("greet"),
                inputs: HashMap::new(),
                mode: None,
                adapter: None,
                hermetic: false,
            },
        };
        let failed = Outcome::Failed(UNANSWERED.to_string());
        self.kept((start, Vec::new(), failed));
    }
}

/// What `operation` comes to refused, and failed below Yunta, as the performer hands either
/// back: a close's inside what closing came to, any other work's on its own.
fn refused_and_failed(operation: &Operation) -> (Outcome, Outcome) {
    let refusal = || Refused::NoRunHere;
    let failure = || UNANSWERED.to_string();
    match operation {
        Operation::Close { .. } => (
            Outcome::Closed {
                closed: Vec::new(),
                refused: vec![refusal()],
                failed: None,
            },
            Outcome::Closed {
                closed: Vec::new(),
                refused: Vec::new(),
                failed: Some(failure()),
            },
        ),
        _ => (Outcome::Refused(refusal()), Outcome::Failed(failure())),
    }
}
