//! What Antigravity says of a plan: what `agy usage --json` prints. Its sessions say nothing of it.
//!
//! It has a group for the models of each maker, by a name such as `Claude and GPT models`, and
//! each group has its windows, by what is left of them.

use serde::Deserialize;
use yunta_domain::quota::QuotaReading;

use super::{at_date, windows, Limited, NoAnswer, Period, Said};
use crate::question::{Question, UNREADABLE};

/// The words of the name of a group that name no model.
const PLAIN_WORDS: [&str; 4] = ["and", "or", "model", "models"];

pub(super) async fn ask(question: &Question<'_>) -> Result<QuotaReading, NoAnswer> {
    let printed = question.print(&["usage", "--json"]).await?;
    read(&printed).ok_or_else(|| question.failure(UNREADABLE))
}

#[derive(Deserialize)]
struct Printed {
    command: Command,
}

#[derive(Deserialize)]
struct Command {
    data: Groups,
}

#[derive(Deserialize)]
struct Groups {
    groups: Vec<Group>,
}

#[derive(Deserialize)]
struct Group {
    name: String,
    buckets: Vec<Bucket>,
}

#[derive(Deserialize)]
struct Bucket {
    id: String,
    window: String,
    remaining_fraction: f64,
    /// Absent while nothing of it is used.
    reset_time: Option<String>,
}

fn read(printed: &str) -> Option<QuotaReading> {
    let printed: Printed = serde_json::from_str(printed).ok()?;
    let groups = printed.command.data.groups.into_iter();
    let said = groups.map(|group| {
        let words: Vec<&str> = group.name.split_whitespace().collect();
        let models: Vec<String> = words
            .iter()
            .map(|word| word.to_lowercase())
            .filter(|word| !PLAIN_WORDS.contains(&word.as_str()))
            .collect();
        let name = match words.split_last() {
            Some((last, first)) if last.eq_ignore_ascii_case("models") => first.join(" "),
            _ => words.join(" "),
        };
        let of_group = group.buckets.into_iter().map(|bucket| Said {
            period: Period::read(&bucket.window).map(|(period, _)| period),
            limits: Some(Limited {
                name: name.clone(),
                models: models.clone(),
            }),
            used_percent: (1.0 - bucket.remaining_fraction) * 100.0,
            resets_at: bucket.reset_time.as_deref().and_then(at_date),
            id: bucket.id,
        });
        windows(of_group.collect())
    });
    Some(QuotaReading {
        windows: said.flatten().collect(),
        complete: true,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use yunta_domain::config::KnownCli;

    use super::*;

    /// The shape Antigravity 1.6.4 prints.
    #[test]
    fn each_group_of_models_has_its_windows() {
        let printed = json!({"response": "What a person reads.", "command": {"name": "usage", "data": {"groups": [
            {"name": "Gemini Models", "buckets": [
                {"id": "gemini-weekly", "window": "weekly", "remaining_fraction": 0.950_898_051_261_901_9,
                    "reset_time": "2026-12-28T11:55:08Z"},
                {"id": "gemini-5h", "window": "5h", "remaining_fraction": 0.99, "reset_time": "2026-12-27T16:00:00Z"},
            ]},
            {"name": "Claude and GPT models", "buckets": [
                {"id": "3p-5h", "window": "5h", "remaining_fraction": 1},
            ]},
        ]}}});
        let reading = read(&printed.to_string()).unwrap();
        assert!(reading.complete);
        let windows: Vec<_> = reading
            .windows
            .iter()
            .map(|it| {
                (
                    it.id.as_str(),
                    it.name.as_str(),
                    it.used_percent,
                    it.resets_at,
                )
            })
            .collect();
        assert_eq!(
            windows,
            [
                (
                    "gemini-5h",
                    "5 hours, Gemini",
                    1,
                    at_date("2026-12-27T16:00:00Z")
                ),
                (
                    "gemini-weekly",
                    "Week, Gemini",
                    5,
                    at_date("2026-12-28T11:55:08Z")
                ),
                ("3p-5h", "5 hours, Claude and GPT", 0, None),
            ]
        );
        let limiting = |model: &str| {
            let limits = reading.windows.iter();
            let limits = limits.filter(|it| it.limits(Some(KnownCli::Antigravity), model));
            limits.map(|it| it.id.as_str()).collect::<Vec<_>>()
        };
        assert_eq!(limiting("gemini-4-neon"), ["gemini-5h", "gemini-weekly"]);
        assert_eq!(limiting("claude-opus-5-6"), ["3p-5h"]);
        assert_eq!(limiting("gpt-6.2-sol"), ["3p-5h"]);
    }

    #[test]
    fn anything_else_it_prints_is_no_reading() {
        for printed in ["", "Not signed in", "{}", r#"{"command": {"data": null}}"#] {
            assert_eq!(read(printed), None, "{printed}");
        }
    }
}
