//! The questions the daemon has not answered yet, and what it told since each was asked.
//!
//! The daemon works on every question at the same time, and tells what changes as it changes. So
//! an answer can be older than what the terminal heard after asking: a list read right before a
//! run starts arrives after the news of that run, and would take it off the screen. Whatever the
//! daemon says reaches the app through here in the order it came, and an answer takes back
//! nothing the app heard since its question.
//!
//! Asking again on every change instead would never settle while a run moves.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::mpsc::UnboundedSender;
use yunta_domain::id::RunId;
use yunta_protocol::methods::MergeQueueStatusView;
use yunta_protocol::views::RunView;
use yunta_render::run_window::Call;

use crate::intent::News;
use crate::run_calls::RunCall;

/// What the daemon told since a question.
#[derive(Debug, Default)]
struct Told {
    /// How each run is, or `None` once it was deleted.
    runs: BTreeMap<RunId, Option<RunView>>,
    /// What each project has in the merge queue.
    queues: BTreeMap<String, MergeQueueStatusView>,
}

impl Told {
    /// Whether `run` is still there, as it was told since when that is no older.
    fn corrects(&self, run: &mut RunView) -> bool {
        match self.runs.get(&run.id) {
            Some(None) => return false,
            // At one revision it was told for its pull request, which went on.
            Some(Some(since)) if since.progress() >= run.progress() => *run = since.clone(),
            _ => {}
        }
        true
    }

    fn corrects_the_list(self, runs: &mut Vec<RunView>) {
        runs.retain_mut(|run| self.corrects(run));
        for run in self.runs.into_values().flatten() {
            if runs.iter().all(|listed| listed.id != run.id) {
                runs.push(run);
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Questions(Arc<Mutex<State>>);

#[derive(Debug, Default)]
struct State {
    /// How many were asked, which numbers the last one.
    asked: u64,
    unanswered: BTreeMap<u64, Told>,
    /// By list on screen, the last question whose answer brings nothing newer.
    shown: BTreeMap<Listed, u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Listed {
    Runs,
    MergeQueue,
    Initiatives,
}

/// One question on its way to the daemon. Dropping it waits for no answer.
#[derive(Debug)]
pub(crate) struct Question {
    questions: Questions,
    number: u64,
}

impl Questions {
    /// Call it before the question leaves.
    pub(crate) fn asks(&self) -> Question {
        let mut state = self.lock();
        state.asked += 1;
        let number = state.asked;
        state.unanswered.insert(number, Told::default());
        Question {
            questions: self.clone(),
            number,
        }
    }

    /// Takes to the app what the daemon says without being asked.
    pub(crate) fn tells(&self, app: &UnboundedSender<News>, news: News) {
        let mut state = self.lock();
        let asked = state.asked;
        match &news {
            News::RunUpdated(run) => state.hears_of(&run.id, Some(run)),
            News::RunDeleted(run) => state.hears_of(run, None),
            News::ProjectQueueChanged { project, queue } => {
                for told in state.unanswered.values_mut() {
                    told.queues.insert(project.clone(), queue.clone());
                }
            }
            News::MergeQueueLoaded(_) => {
                state.shown.insert(Listed::MergeQueue, asked);
            }
            // The app asks for them again when it hears so.
            News::InitiativesChanged => {
                state.shown.insert(Listed::Initiatives, asked);
            }
            _ => {}
        }
        // best-effort: the app may be gone.
        let _ = app.send(news);
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl State {
    fn hears_of(&mut self, id: &RunId, run: Option<&RunView>) {
        for told in self.unanswered.values_mut() {
            told.runs.insert(id.clone(), run.cloned());
        }
    }

    /// Whether the answer to the question `number` takes the place of the list on screen.
    fn shows(&mut self, list: Listed, number: u64) -> bool {
        let shown = self.shown.entry(list).or_default();
        let is_newer = *shown < number;
        *shown = number.max(*shown);
        is_newer
    }
}

impl Question {
    /// Takes `answer` to the app, with what the daemon told meanwhile on top of it. One that
    /// says nothing newer goes nowhere.
    pub(crate) fn answered(self, app: &UnboundedSender<News>, mut answer: News) {
        let mut state = self.questions.lock();
        let told = state.unanswered.remove(&self.number).unwrap_or_default();
        let mut gone = None;
        let is_news = match &mut answer {
            News::RunsLoaded(runs) => {
                told.corrects_the_list(runs);
                state.shows(Listed::Runs, self.number)
            }
            News::ProjectRunsLoaded { runs, .. } => {
                runs.retain_mut(|run| told.corrects(run));
                true
            }
            News::MergeQueueLoaded(queue) => {
                for (project, now) in told.queues {
                    *queue = queue.clone().with_project(&project, now);
                }
                state.shows(Listed::MergeQueue, self.number)
            }
            News::InitiativesLoaded(_) | News::InitiativeUpdated(_) => {
                state.shows(Listed::Initiatives, self.number)
            }
            News::RunUpdated(run) => told.corrects(run),
            News::RunGranted(granted) => told.corrects(&mut granted.run),
            News::RunResumed(resumed) => told.corrects(&mut resumed.run),
            // The screen that started a run hears so all the same.
            News::RunStarted { run, .. } => {
                gone = (!told.corrects(run)).then(|| run.id.clone());
                true
            }
            News::RunAnswered {
                call: RunCall::Window(call),
                answer: Ok(started),
                ..
            } if matches!(**call, Call::Start(_)) => {
                let id = started.get("id").and_then(|id| id.as_str());
                gone = (id.and_then(|id| RunId::parse(id).ok()))
                    .filter(|id| matches!(told.runs.get(id), Some(None)));
                true
            }
            _ => true,
        };
        if !is_news {
            return;
        }
        // best-effort: the app may be gone.
        let _ = app.send(answer);
        if let Some(run) = gone {
            // best-effort: the app may be gone.
            let _ = app.send(News::RunDeleted(run));
        }
    }
}

impl Drop for Question {
    fn drop(&mut self) {
        self.questions.lock().unanswered.remove(&self.number);
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};
    use yunta_domain::initiative::{InitiativeState, InitiativeView};
    use yunta_domain::merge_queue::MergeQueueMode;
    use yunta_protocol::methods::{RunGrantResult, RunResumeResult};

    use super::*;
    use crate::intent::NewRunId;

    fn run(id: u128) -> RunView {
        let mut run = crate::state::seeded_app().runs.remove(0);
        run.id = RunId::from_parts(1_800_000_000_000, id);
        run
    }

    fn runs(ids: &[u128]) -> News {
        News::RunsLoaded(ids.iter().map(|id| run(*id)).collect())
    }

    fn queue(paused: bool) -> News {
        News::MergeQueueLoaded(MergeQueueStatusView {
            mode: MergeQueueMode::default(),
            paused,
            items: Vec::new(),
        })
    }

    /// How many runs each list has, and whether each queue is paused.
    fn heard(app: &mut UnboundedReceiver<News>) -> Vec<(usize, bool)> {
        let say = |news| match news {
            News::RunsLoaded(runs) => (runs.len(), false),
            News::MergeQueueLoaded(queue) => (0, queue.paused),
            other => panic!("{other:?}"),
        };
        std::iter::from_fn(|| app.try_recv().ok())
            .map(say)
            .collect()
    }

    /// The daemon gives each answer when it has it, so the older of two can come last.
    #[test]
    fn the_answer_to_an_older_question_replaces_no_newer_list() {
        let (questions, (to_app, mut app)) = (Questions::default(), unbounded_channel());
        let (first, second, third) = (questions.asks(), questions.asks(), questions.asks());
        second.answered(&to_app, runs(&[1, 2]));
        first.answered(&to_app, runs(&[1]));
        third.answered(&to_app, runs(&[1, 2, 3]));
        assert_eq!(heard(&mut app), [(2, false), (3, false)]);
    }

    /// The daemon tells of the merge queue whole.
    #[test]
    fn a_queue_told_since_the_question_stays() {
        let (questions, (to_app, mut app)) = (Questions::default(), unbounded_channel());
        let asked = questions.asks();
        questions.tells(&to_app, queue(true));
        asked.answered(&to_app, queue(false));
        assert_eq!(heard(&mut app), [(0, true)]);
        questions.asks().answered(&to_app, queue(false));
        assert_eq!(heard(&mut app), [(0, false)]);
    }

    /// What an action on a run answers can be older than what the daemon told of the run since,
    /// or be about a run that is no longer there.
    #[test]
    fn what_was_told_of_a_run_goes_over_the_answer_to_an_action_on_it() {
        /// How an action answers with a run, and what the app hears when that run is gone.
        type Brings<'a> = (&'a dyn Fn(RunView) -> News, &'a [&'a str]);
        let grants = |run| {
            let granted = "500 more tokens".to_owned();
            News::RunGranted(RunGrantResult { run, granted })
        };
        let resumes = |run| {
            News::RunResumed(RunResumeResult {
                run,
                model: None,
                warnings: Vec::new(),
            })
        };
        let starts = |run| News::RunStarted {
            screen: NewRunId::Project(None),
            run,
            warnings: Vec::new(),
        };
        let of_a_project = |run| News::ProjectRunsLoaded {
            project: "payments-api".into(),
            runs: vec![run],
        };
        let brings: [Brings; 5] = [
            (&News::RunUpdated, &[]),
            (&grants, &[]),
            (&resumes, &[]),
            (&of_a_project, &["no run"]),
            // Its screen hears that it started, and then that it is gone.
            (&starts, &["run at 4", "deleted"]),
        ];
        let says = |news| match news {
            News::RunUpdated(run) | News::RunStarted { run, .. } => {
                format!("run at {}", run.revision)
            }
            News::RunGranted(granted) => format!("run at {}", granted.run.revision),
            News::RunResumed(resumed) => format!("run at {}", resumed.run.revision),
            News::ProjectRunsLoaded { runs, .. } => {
                let run = runs.first().map(|run| format!("run at {}", run.revision));
                run.unwrap_or_else(|| "no run".to_owned())
            }
            News::RunDeleted(_) => "deleted".to_owned(),
            other => panic!("{other:?}"),
        };
        for (answer, heard_of_one_gone) in brings {
            let (questions, (to_app, mut app)) = (Questions::default(), unbounded_channel());
            let mut heard = || -> Vec<_> {
                std::iter::from_fn(|| app.try_recv().ok())
                    .map(says)
                    .collect()
            };
            let asked = questions.asks();
            let mut moved = run(1);
            moved.revision = 9;
            questions.tells(&to_app, News::RunUpdated(moved));
            asked.answered(&to_app, answer(run(1)));
            assert_eq!(heard(), ["run at 9", "run at 9"]);

            let asked = questions.asks();
            questions.tells(&to_app, News::RunDeleted(run(2).id));
            asked.answered(&to_app, answer(run(2)));
            assert_eq!(heard()[1..], *heard_of_one_gone);
        }
    }

    /// A run that follows another starts in the window of that one. When somebody deleted it
    /// before that window hears so, the app hears that it is gone right after.
    #[test]
    fn a_run_that_was_deleted_before_its_window_knew_it_started_is_gone() {
        let (questions, (to_app, mut app)) = (Questions::default(), unbounded_channel());
        let (deleted, starts) = (run(2), Box::new(Call::Start(Box::default())));
        let asked = questions.asks();
        questions.tells(&to_app, News::RunDeleted(deleted.id.clone()));
        let started = News::RunAnswered {
            run_id: run(1).id,
            call: RunCall::Window(starts),
            answer: Ok(serde_json::to_value(&deleted).unwrap()),
        };
        asked.answered(&to_app, started.clone());
        let gone = News::RunDeleted(deleted.id);
        for hears in [&gone, &started, &gone] {
            let heard = app.try_recv().unwrap();
            assert_eq!(format!("{heard:?}"), format!("{hears:?}"));
        }
    }

    /// The app asks for the initiatives again when it hears that they changed, so neither a list
    /// read before that nor what an action answered before it takes the place of the new list.
    #[test]
    fn initiatives_read_before_they_changed_are_not_shown() {
        let paused = || {
            News::InitiativeUpdated(InitiativeView {
                id: "rollout".into(),
                description: String::new(),
                state: InitiativeState::Paused,
                stages: Vec::new(),
                updated_at_ms: 0,
            })
        };
        let listed = || News::InitiativesLoaded(Vec::new());
        let (questions, (to_app, mut app)) = (Questions::default(), unbounded_channel());
        let (read, paused_it) = (questions.asks(), questions.asks());
        questions.tells(&to_app, News::InitiativesChanged);
        assert!(matches!(app.try_recv(), Ok(News::InitiativesChanged)));
        read.answered(&to_app, listed());
        assert!(app.try_recv().is_err());
        questions.asks().answered(&to_app, listed());
        assert!(matches!(app.try_recv(), Ok(News::InitiativesLoaded(_))));
        paused_it.answered(&to_app, paused());
        assert!(app.try_recv().is_err());
        questions.asks().answered(&to_app, paused());
        assert!(matches!(app.try_recv(), Ok(News::InitiativeUpdated(_))));
    }

    /// A wait for the side chat is given up when another takes its place.
    #[test]
    fn a_question_given_up_leaves_nothing_behind() {
        let (questions, (to_app, _app)) = (Questions::default(), unbounded_channel());
        drop(questions.asks());
        questions.asks().answered(&to_app, runs(&[]));
        assert!(questions.lock().unanswered.is_empty());
    }
}
