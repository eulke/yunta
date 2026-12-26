//! Which session goes on with the work of which.
//!
//! Several sessions can do one piece of work, one after another: a fallback takes over from the
//! one that could not go on, and an answer, a restart of the daemon or a native resume that
//! failed opens another one for what the one before left half done. Each one says so when it
//! opens, and [`SessionLinks`] is the one reading of it.
//!
//! A worker writes the events of its own sessions, so a log can hold a link that makes no sense.
//! One to a session that did not open before it, or that did other [`Work`], is no link: a reader
//! that followed it would join two seats or go round in circles.
//!
//! The rejected alternative, comparing who ran each session of a visit, cannot tell a fallback
//! from a second start of the same role.

use std::collections::BTreeMap;

use yunta_domain::event::{Event, EventBody};
use yunta_domain::id::{NodePath, RunnerName, SessionId, TaskId};

/// What a session works on: a step, one of its tasks, or one of its reviews.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Work<'e> {
    pub(crate) step: &'e NodePath,
    pub(crate) task: Option<&'e TaskId>,
    /// The reviewer that owes it, in a step with several.
    pub(crate) role: Option<&'e RunnerName>,
}

impl<'e> Work<'e> {
    /// What the session that `body` opens works on. `None` for any other event.
    pub(crate) fn opened(body: &'e EventBody) -> Option<(&'e SessionId, Self)> {
        let EventBody::SessionOpened {
            session,
            node: step,
            task,
            review_role,
            ..
        } = body
        else {
            return None;
        };
        let (task, role) = (task.as_ref(), review_role.as_ref());
        Some((session, Self { step, task, role }))
    }
}

/// The sessions of a log that go on with the work of another one.
#[derive(Debug, Default)]
pub(crate) struct SessionLinks<'e> {
    works: BTreeMap<&'e SessionId, Work<'e>>,
    before: BTreeMap<&'e SessionId, &'e SessionId>,
}

impl<'e> SessionLinks<'e> {
    pub(crate) fn of(events: &'e [Event]) -> Self {
        let mut links = Self::default();
        for event in events {
            let Some((session, work)) = Work::opened(&event.body) else {
                continue;
            };
            if links.works.contains_key(session) {
                continue;
            }
            if let EventBody::SessionOpened {
                goes_on_from: Some(before),
                ..
            } = &event.body
            {
                if links.works.get(before) == Some(&work) {
                    links.before.insert(session, before);
                }
            }
            links.works.insert(session, work);
        }
        links
    }

    /// Each session that goes on with the work of another one, and that one.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&'e SessionId, &'e SessionId)> + '_ {
        self.before
            .iter()
            .map(|(session, before)| (*session, *before))
    }

    /// The session whose work `session` goes on with.
    pub(crate) fn before(&self, session: &SessionId) -> Option<&'e SessionId> {
        self.before.get(session).copied()
    }

    /// `last` and the sessions it goes on from, the first one of them first.
    pub(crate) fn up_to(&self, last: &'e SessionId) -> Vec<&'e SessionId> {
        let mut line: Vec<_> =
            std::iter::successors(Some(last), |session| self.before(session)).collect();
        line.reverse();
        line
    }
}
