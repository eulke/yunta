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
use yunta_protocol::views::RunView;

use crate::intent::News;

/// What the daemon told of each run since a question: how it is, or `None` once it was deleted.
type ToldOfRuns = BTreeMap<RunId, Option<RunView>>;

#[derive(Debug, Clone, Default)]
pub(crate) struct Questions(Arc<Mutex<State>>);

#[derive(Debug, Default)]
struct State {
    /// How many were asked, which numbers the last one.
    asked: u64,
    unanswered: BTreeMap<u64, ToldOfRuns>,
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
        state.unanswered.insert(number, ToldOfRuns::new());
        Question {
            questions: self.clone(),
            number,
        }
    }

    /// Takes to the app what the daemon says without being asked.
    pub(crate) fn tells(&self, app: &UnboundedSender<News>, news: News) {
        let mut state = self.lock();
        let of_a_run = match &news {
            News::RunUpdated(run) => Some((&run.id, Some(run))),
            News::RunDeleted(run) => Some((run, None)),
            News::MergeQueueLoaded(_) => {
                let asked = state.asked;
                state.shown.insert(Listed::MergeQueue, asked);
                None
            }
            _ => None,
        };
        if let Some((id, run)) = of_a_run {
            for told in state.unanswered.values_mut() {
                told.insert(id.clone(), run.cloned());
            }
        }
        // best-effort: the app may be gone.
        let _ = app.send(news);
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl State {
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
    pub(crate) fn answered(self, app: &UnboundedSender<News>, answer: News) {
        let mut state = self.questions.lock();
        let told = state.unanswered.remove(&self.number).unwrap_or_default();
        let is_news = match &answer {
            News::RunsLoaded(_) => state.shows(Listed::Runs, self.number),
            News::MergeQueueLoaded(_) => state.shows(Listed::MergeQueue, self.number),
            News::InitiativesLoaded(_) => state.shows(Listed::Initiatives, self.number),
            News::RunUpdated(run) => !matches!(told.get(&run.id), Some(None)),
            _ => true,
        };
        if !is_news {
            return;
        }
        let answer = match answer {
            News::RunsLoaded(runs) => News::RunsLoaded(with_what_was_told(runs, told)),
            answer => answer,
        };
        // best-effort: the app may be gone.
        let _ = app.send(answer);
    }
}

impl Drop for Question {
    fn drop(&mut self) {
        self.questions.lock().unanswered.remove(&self.number);
    }
}

fn with_what_was_told(mut runs: Vec<RunView>, told: ToldOfRuns) -> Vec<RunView> {
    runs.retain(|run| !matches!(told.get(&run.id), Some(None)));
    for run in told.into_values().flatten() {
        match runs.iter_mut().find(|listed| listed.id == run.id) {
            Some(listed) if listed.revision <= run.revision => *listed = run,
            Some(_) => {}
            None => runs.push(run),
        }
    }
    runs
}

#[cfg(test)]
mod tests {
    use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};
    use yunta_domain::merge_queue::MergeQueueMode;
    use yunta_protocol::methods::MergeQueueStatusView;

    use super::*;

    fn runs(ids: &[u128]) -> News {
        let run = |id: &u128| {
            let mut run = crate::state::seeded_app().runs.remove(0);
            run.id = RunId::from_parts(1_800_000_000_000, *id);
            run
        };
        News::RunsLoaded(ids.iter().map(run).collect())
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

    /// A wait for the side chat is given up when another takes its place.
    #[test]
    fn a_question_given_up_leaves_nothing_behind() {
        let (questions, (to_app, _app)) = (Questions::default(), unbounded_channel());
        drop(questions.asks());
        questions.asks().answered(&to_app, runs(&[]));
        assert!(questions.lock().unanswered.is_empty());
    }
}
