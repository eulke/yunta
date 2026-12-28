//! One row for what the run repeated by itself: the last visit, with what came before it inside.
//!
//! A row goes inside the next one about the same thing, unless a person had a part in between: then
//! both stay where they are, and the first one says that it is over. What ran because of the earlier
//! visit goes in with it, and only the reason of each visit tells that.
//!
//! The rejected alternative puts everything between two visits inside the last one. When a check
//! sends the run back to the step before it, that hides the failure in the row of a step that did
//! not fail, and the check reads as one that passed the first time.

use std::collections::BTreeSet;

use yunta_domain::id::{NodePath, RunnerName};
use yunta_domain::visits::{VisitReason, VisitTarget};

use super::Row;

/// What a row is to the ones around it.
pub(super) enum Tells {
    Visit(VisitTold),
    /// What a person did, or what the run asked.
    Person,
    /// What happened to the run with nobody's part in it.
    ByItself,
    /// It has a place of its own whatever ran around it: the request, a plan, the changes, the end.
    Apart,
}

/// The visit that a row tells, whole or one part of it.
#[derive(Debug, Clone)]
pub(super) struct VisitTold {
    pub(super) target: VisitTarget,
    /// Whose review it is, in a step that has several.
    pub(super) reviewer: Option<RunnerName>,
    /// What brought the run here, or to the earliest of the visits inside the row.
    pub(super) reason: Option<VisitReason>,
}

impl VisitTold {
    fn is_about_the_same(&self, other: &Self) -> bool {
        self.target == other.target && self.reviewer == other.reviewer
    }

    /// Whether it ran because one of these steps did.
    fn follows(&self, steps: &BTreeSet<NodePath>) -> bool {
        match &self.reason {
            Some(VisitReason::Routed { from: step } | VisitReason::After { step }) => {
                steps.contains(step)
            }
            _ => false,
        }
    }
}

/// `rows` are in their places.
pub(super) fn put_inside(rows: Vec<Row>) -> Vec<Row> {
    let mut kept: Vec<Row> = Vec::new();
    for mut row in rows {
        let earlier = row.visit().and_then(|visit| {
            let same = |row: &Row| row.visit().is_some_and(|it| it.is_about_the_same(visit));
            kept.iter().rposition(same)
        });
        if let Some(earlier) = earlier {
            let since = kept.split_off(earlier);
            kept.extend(row.takes_in(since));
        }
        kept.push(row);
    }
    kept
}

impl Row {
    fn visit(&self) -> Option<&VisitTold> {
        match &self.tells {
            Tells::Visit(visit) => Some(visit),
            Tells::Person | Tells::ByItself | Tells::Apart => None,
        }
    }

    /// Takes in what it repeats out of `since`, the rows from its earlier visit on, and returns the
    /// others.
    fn takes_in(&mut self, since: Vec<Row>) -> Vec<Row> {
        let has_a_person = since.iter().any(|row| matches!(row.tells, Tells::Person));
        let mut since = since.into_iter();
        let Some(earlier) = since.next() else {
            return Vec::new();
        };
        if has_a_person {
            let is_over = true;
            let earlier = Self { is_over, ..earlier };
            return std::iter::once(earlier).chain(since).collect();
        }
        let mut steps = BTreeSet::new();
        if let (Tells::Visit(now), Tells::Visit(before)) = (&mut self.tells, &earlier.tells) {
            now.reason.clone_from(&before.reason);
            steps.insert(before.target.node().clone());
        }
        self.takes(earlier);
        let mut stay = Vec::new();
        for row in since {
            let comes_along = match &row.tells {
                Tells::Visit(visit) => {
                    let follows = visit.follows(&steps);
                    if follows {
                        steps.insert(visit.target.node().clone());
                    }
                    follows
                }
                Tells::ByItself => true,
                Tells::Person | Tells::Apart => false,
            };
            match comes_along {
                true => self.takes(row),
                false => stay.push(row),
            }
        }
        stay
    }

    /// What `earlier` holds comes out, so a screen opens one list and not one inside another.
    fn takes(&mut self, mut earlier: Self) {
        let held = std::mem::take(&mut earlier.inside);
        if self.inside.is_empty() {
            self.inside = held;
        } else {
            self.inside.extend(held);
        }
        self.inside.push(earlier);
    }
}
