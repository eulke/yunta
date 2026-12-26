//! The small words every page and screen writes the same way: counts, lists, sentences and how
//! long ago something was.

use yunta_domain::grant::grouped;
use yunta_domain::id::Timestamp;
use yunta_domain::model::effort_name;

/// Milliseconds in a minute: under one, a moment reads as now.
const MINUTE_MS: i64 = 60 * 1000;
/// Milliseconds in an hour, from which minutes say more than a person needs.
pub(crate) const HOUR_MS: i64 = 60 * MINUTE_MS;
/// Milliseconds in a day, from which hours do.
const DAY_MS: i64 = 24 * HOUR_MS;

/// How long before `now` the moment `then` was: `just now`, `2 min ago`, `2 hours ago`,
/// `yesterday`, `3 days ago`. One the clocks put after `now` is now.
#[must_use]
pub fn time_ago(then: Timestamp, now: Timestamp) -> String {
    let passed = now.as_millis().saturating_sub(then.as_millis());
    match passed {
        ..MINUTE_MS => "just now".to_owned(),
        MINUTE_MS..HOUR_MS => format!("{} min ago", passed / MINUTE_MS),
        HOUR_MS..DAY_MS => match passed / HOUR_MS {
            1 => "1 hour ago".to_owned(),
            hours => format!("{hours} hours ago"),
        },
        _ => match passed / DAY_MS {
            1 => "yesterday".to_owned(),
            days => format!("{days} days ago"),
        },
    }
}

/// `1 file`, `1,200 files`.
pub(crate) fn counted(count: usize, one: &str, many: &str) -> String {
    let noun = if count == 1 { one } else { many };
    format!("{} {noun}", grouped(count as u64))
}

/// `a`, `a and b`, `a, b and c`.
pub(crate) fn listed(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    }
}

/// `Opus 5.6 · High`: what `name` reads at `effort`, or alone without one.
pub(crate) fn at_effort(name: &str, effort: Option<&str>) -> String {
    match effort {
        Some(effort) => format!("{name} · {}", effort_name(effort)),
        None => name.to_owned(),
    }
}

/// `text` with a capital first. One that opens with a name of the code keeps its case, which is
/// part of the name.
pub(crate) fn capital(text: &str) -> String {
    let first = text.split_whitespace().next().unwrap_or_default();
    if first
        .trim_end_matches([':', '.'])
        .contains(['_', '.', '/', ':'])
    {
        return text.to_string();
    }
    let mut chars = text.chars();
    let first = chars.next();
    first
        .into_iter()
        .flat_map(char::to_uppercase)
        .chain(chars)
        .collect()
}

/// The engine's words as a sentence: a capital to open it and a period to close it.
pub(crate) fn sentence(words: &str) -> String {
    let mut sentence = capital(words.trim());
    if !sentence.is_empty() && !sentence.ends_with(['.', '!', '?']) {
        sentence.push('.');
    }
    sentence
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_moment_reads_by_the_largest_unit_that_fits_it() {
        let now = Timestamp::example();
        let ago = |passed: i64| time_ago(Timestamp(now.as_millis() - passed), now);
        assert_eq!(ago(0), "just now");
        assert_eq!(ago(MINUTE_MS - 1), "just now");
        assert_eq!(ago(MINUTE_MS), "1 min ago");
        assert_eq!(ago(2 * MINUTE_MS), "2 min ago");
        assert_eq!(ago(HOUR_MS - 1), "59 min ago");
        assert_eq!(ago(HOUR_MS), "1 hour ago");
        assert_eq!(ago(2 * HOUR_MS), "2 hours ago");
        assert_eq!(ago(DAY_MS), "yesterday");
        assert_eq!(ago(3 * DAY_MS), "3 days ago");
        assert_eq!(ago(-HOUR_MS), "just now", "a clock ahead of this one");
    }

    #[test]
    fn a_list_joins_its_last_name_with_and() {
        let names =
            |names: &[&str]| listed(&names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>());
        assert_eq!(names(&[]), "");
        assert_eq!(names(&["sort"]), "sort");
        assert_eq!(names(&["sort", "plan"]), "sort and plan");
        assert_eq!(names(&["sort", "plan", "fix"]), "sort, plan and fix");
    }
}
