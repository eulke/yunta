//! The words of what the thread's entries carry as facts, and of time. The daemon words what it
//! knows (a summary, a headline, who answered); a count, a duration or a pair of facts that a
//! row puts together is worded here once.

use yunta_domain::breakdown::counted;
use yunta_domain::event::RunFollows;
use yunta_domain::id::{RunId, Timestamp};
use yunta_domain::mark::Marked;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::thread::{
    ChangedFile, CheckFailure, ChecksState, DecisionState, PlanStanding, ThreadEntryBody,
};
use yunta_protocol::views::PullRequestView;

use crate::views::whose_change;

/// A minute, an hour and a day in seconds.
const MINUTE: u64 = 60;
/// Sixty minutes in seconds.
const HOUR: u64 = 60 * MINUTE;
/// Twenty-four hours in seconds.
const DAY: u64 = 24 * HOUR;
/// Milliseconds in a second.
const SECOND_MS: u64 = 1_000;
/// Under two seconds a person reads somebody as at work, not as waiting.
const AT_WORK_SECS: u64 = 2;

/// How long something took, in its two largest units: `14 s`, `1 m 12 s`, `1 h 5 m`.
#[must_use]
pub fn span(ms: u64) -> String {
    let secs = ms / SECOND_MS;
    let two = |large: u64, small: u64, units: [&str; 2]| match small {
        0 => format!("{large} {}", units[0]),
        _ => format!("{large} {} {small} {}", units[0], units[1]),
    };
    match secs {
        0..MINUTE => format!("{secs} s"),
        MINUTE..HOUR => two(secs / MINUTE, secs % MINUTE, ["m", "s"]),
        HOUR..DAY => two(secs / HOUR, secs % HOUR / MINUTE, ["h", "m"]),
        _ => two(secs / DAY, secs % DAY / HOUR, ["d", "h"]),
    }
}

/// `span` in its largest unit alone: `40 s`, `12 m`, `3 h`.
fn about(ms: u64) -> String {
    let secs = ms / SECOND_MS;
    match secs {
        0..MINUTE => format!("{secs} s"),
        MINUTE..HOUR => format!("{} m", secs / MINUTE),
        HOUR..DAY => format!("{} h", secs / HOUR),
        _ => format!("{} d", secs / DAY),
    }
}

/// When something that is to come comes: `in 3 h`, or `any moment` once its time is past.
pub(super) fn due(at: Timestamp, now: Timestamp) -> String {
    match u64::try_from(at.as_millis().saturating_sub(now.as_millis())) {
        Ok(left) if left > 0 => format!("in {}", about(left)),
        _ => "any moment".to_string(),
    }
}

/// How long ago an agent was last heard: `active now`, `active 12 s ago`.
pub(super) fn beat(heard: Timestamp, now: Timestamp) -> String {
    let silent = now.as_millis().saturating_sub(heard.as_millis());
    let silent = u64::try_from(silent).unwrap_or_default();
    if silent < AT_WORK_SECS * SECOND_MS {
        return "active now".to_string();
    }
    format!("active {} ago", about(silent))
}

/// In place of something the daemon was asked for, until it comes.
#[must_use]
pub fn reading_says(what: &str) -> String {
    format!("Reading {what}…")
}

/// In place of something that could not be read, with what to do about it: `Could not read the
/// plan. Check the connection.`
#[must_use]
pub fn unread_says(what: &str, error: &ProtocolError) -> String {
    format!("Could not read {what}. {}", present_inline(error))
}

/// Formats `error` on a single line via [`crate::views::present_error`] without technical
/// prefixes.
pub(crate) fn present_inline(error: &ProtocolError) -> String {
    crate::views::present_error(error).inline_text()
}

/// The lines under a request that follows another run: the one that opens that run, and whose
/// change this one holds besides its own.
#[must_use]
pub fn follows_say(follows: &RunFollows) -> Vec<String> {
    let mut lines = vec![format!("Follows {}", follows.run.short_id())];
    lines.extend(whose_change(follows).map(|change| format!("Includes {change}")));
    lines
}

/// The way to the run that went on from this one.
#[must_use]
pub fn followed_says(run: &RunId) -> String {
    format!("Followed by {}", run.short_id())
}

/// Beside a file that had another path at the base.
#[must_use]
pub fn moved_says(before: &str) -> String {
    format!("moved from {before}")
}

/// Beside how the run ended, when it opened one.
#[must_use]
pub fn opened_says(opened: &PullRequestView) -> String {
    format!("pull request #{}", opened.number)
}

/// What was changed, in so many files and lines: `4 files · +36 −4`.
#[must_use]
pub fn changes_say(files: &[ChangedFile]) -> String {
    let (added, removed) = lines_changed(files);
    format!("{} · +{added} −{removed}", files_say(files))
}

#[must_use]
pub fn files_say(files: &[ChangedFile]) -> String {
    counted(files.len(), "file", "files")
}

/// The lines that came and the lines that went, in all the files.
#[must_use]
pub fn lines_changed(files: &[ChangedFile]) -> (usize, usize) {
    let added = files.iter().map(|file| file.added).sum();
    let removed = files.iter().map(|file| file.removed).sum();
    (added, removed)
}

/// The title of a plan's card and, for a plan another round took the place of, its one line.
#[must_use]
pub fn plan_says(standing: PlanStanding, round: u32) -> String {
    // by hand: the title of a card, whose subject is the plan
    match standing {
        PlanStanding::Proposed => "Plan".to_string(),
        PlanStanding::Building => "Building the plan".to_string(),
        PlanStanding::Built => "Plan built".to_string(),
        PlanStanding::Replaced => format!(
            "Plan, round {round} · replaced by round {}",
            round.saturating_add(1)
        ),
    }
}

/// The line of a run of the checks: `tests · 1 check passed`, `Checks · 1 of 3 failed`.
#[must_use]
pub fn checks_say(label: &str, state: ChecksState, passed: usize, failed: usize) -> String {
    let word = state.word();
    match state {
        ChecksState::Running => format!("{label} · {word}"),
        ChecksState::Passed => {
            format!("{label} · {} {word}", counted(passed, "check", "checks"))
        }
        ChecksState::Asking | ChecksState::Failed => match passed.saturating_add(failed) {
            // Its label is the name of the only one.
            0 | 1 => format!("{label} {word}"),
            all => format!("{label} · {failed} of {all} {word}"),
        },
    }
}

/// How one check failed, beside its name: `exit 101`.
#[must_use]
pub fn failure_says(failure: &CheckFailure) -> String {
    match failure.exit_code {
        Some(code) => format!("exit {code}"),
        None => "did not finish".to_string(),
    }
}

/// Under a person's words to an agent, once they are with it.
#[must_use]
pub fn message_says(to: &str, interrupts: bool) -> String {
    let came_of_it = if interrupts {
        "Interrupted its turn"
    } else {
        "Accepted by Yunta"
    };
    format!("To {to} · {came_of_it}")
}

/// What came of a decision: the line that stands for it, or what stands under the reader's own
/// words when they wrote some. `None` while it is open.
#[must_use]
pub fn decision_says(state: &DecisionState) -> Option<String> {
    // by hand: what was answered and by whom
    match state {
        DecisionState::Open { .. } => None,
        DecisionState::Closed => Some("Closed without a decision".to_string()),
        DecisionState::Answered {
            answer,
            by,
            text,
            notes,
        } => {
            let wrote = text.is_some() || !notes.is_empty();
            Some(if wrote && by == "you signed" {
                format!("You chose {answer}")
            } else {
                format!("{answer} · {by}")
            })
        }
    }
}

/// The rows of the card that says how the run ended, name and value. Empty for any other entry.
#[must_use]
pub fn outcome_rows(entry: &ThreadEntryBody) -> Vec<(&'static str, String)> {
    let ThreadEntryBody::Outcome {
        delivery,
        took_ms,
        cost,
        decisions_by_reader,
        branch,
        pull_request,
        ..
    } = entry
    else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    if let Some(opened) = pull_request {
        rows.push(("Pull request", format!("#{}", opened.number)));
    }
    if let Some(judged) = delivery {
        let failed = match judged.failed_checks {
            0 => String::new(),
            failed => format!(", {failed} failed"),
        };
        rows.push(("Commit", judged.commit.clone()));
        rows.push((
            "Checks",
            format!("{} passed{failed} on this commit", judged.passed_checks),
        ));
    }
    if let Some(branch) = branch.as_ref().filter(|_| pull_request.is_none()) {
        rows.push(("Branch", branch.clone()));
    }
    let decided = match decisions_by_reader {
        0 => String::new(),
        decided => {
            let decided = counted(*decided as usize, "decision", "decisions");
            format!(", {decided} by you")
        }
    };
    rows.push(("Took", format!("{}{decided}", span(*took_ms))));
    rows.extend(cost.clone().map(|cost| ("Cost", cost)));
    rows
}
