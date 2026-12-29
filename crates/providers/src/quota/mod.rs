//! What a CLI says is left of a person's plan.
//!
//! Claude Code and Codex say it in their sessions, as `SessionEvent::Quota`, and each CLI answers
//! it without a turn when [`read_quota`] asks. Both are read in the module of the CLI, so one
//! window has one ID and one name wherever it is said.
//!
//! Which windows there are is the provider's to change, so nothing here lists them: a window is
//! named by how long the CLI says it lasts (`Period`) and by what it says it limits. One whose
//! length nobody can read keeps the CLI's own words.
//!
//! To add a CLI: a module here, an arm in [`read_quota`], and what its double answers in
//! `yunta-testkit`.

mod antigravity;
pub(crate) mod claude;
pub(crate) mod codex;

use std::collections::BTreeMap;
use std::time::Duration;

use yunta_domain::config::{credential_secrets, KnownCli};
use yunta_domain::id::{SecretName, Timestamp};
use yunta_domain::quota::{QuotaReading, QuotaWindow};
use yunta_domain::spend::Billing;
use yunta_sandbox::env::SecretRedactor;
use yunta_sandbox::process::ProcessMark;

use crate::launch::ProviderLaunch;
pub use crate::question::NoAnswer;
use crate::question::Question;

/// 30 s is about seven times what the slowest CLI takes, for a machine that several agents have
/// busy: Antigravity answers in 4 s, Claude Code in 2 s and Codex in 1 s.
pub const QUOTA_TIMEOUT: Duration = Duration::from_secs(30);

/// Asks `cli`, started as `launch` says, what is left of the plan it is signed in with, and waits
/// for at most `bound`. A CLI that runs on a key has no plan, and its reading names no window.
pub async fn read_quota(
    cli: KnownCli,
    launch: &ProviderLaunch,
    process_mark: &ProcessMark,
    redactor: &SecretRedactor,
    bound: Duration,
) -> Result<QuotaReading, NoAnswer> {
    let question = Question {
        launch,
        process_mark,
        redactor,
        bound,
    };
    let asked = async {
        match cli {
            KnownCli::Claude => claude::ask(&question).await,
            KnownCli::Codex => codex::ask(&question).await,
            KnownCli::Antigravity => antigravity::ask(&question).await,
        }
    };
    question.put(asked).await
}

/// What a session signs in to its provider with, as far as its launch tells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignIn {
    /// A key of its provider, or a gateway, which holds one.
    Key,
    /// The CLI's own login, or the token of a plan. A login can be to a plan or with a key, and
    /// only the CLI knows which.
    Login,
    /// The launch gives secrets to an agent that says nowhere which variable it reads a key from,
    /// so either of the two can be the one in use.
    Unknown,
}

impl SignIn {
    /// What a session of `cli` signs in with when its provider declares `secrets`.
    #[must_use]
    pub fn of(
        cli: Option<KnownCli>,
        secrets: &BTreeMap<String, SecretName>,
        is_through_a_gateway: bool,
    ) -> Self {
        if is_through_a_gateway {
            return Self::Key;
        }
        let profile = cli.map(KnownCli::profile);
        // The catalog has the variables in the order the CLI prefers them.
        if let Some((variable, _)) = credential_secrets(cli, secrets).next() {
            let is_of_a_plan = profile.is_some_and(|it| it.plan_token_env == Some(variable));
            return if is_of_a_plan { Self::Login } else { Self::Key };
        }
        let says_its_variables = profile.is_some_and(|it| !it.credential_env.is_empty());
        if says_its_variables || secrets.is_empty() {
            Self::Login
        } else {
            Self::Unknown
        }
    }

    /// Who pays for a turn of a session that signed in so. `has_named_a_window` is whether its
    /// CLI named a window of a plan, in the session or when it was asked. `None` when nobody
    /// knows.
    ///
    /// A key counts first: Codex names the windows of the person's login while a session runs on
    /// a key beside it.
    #[must_use]
    pub fn billing(self, has_named_a_window: bool) -> Option<Billing> {
        match self {
            Self::Key => Some(Billing::ApiKey),
            Self::Login => has_named_a_window.then_some(Billing::Plan),
            Self::Unknown => None,
        }
    }
}

/// One window, as a CLI says it.
struct Said {
    id: String,
    /// `None` when the CLI does not say how long it lasts.
    period: Option<Period>,
    /// `None` when it limits every model.
    limits: Option<Limited>,
    used_percent: f64,
    resets_at: Option<Timestamp>,
}

/// What a window limits.
struct Limited {
    /// What a person reads.
    name: String,
    /// As [`QuotaWindow::models`] has them. Never empty: a window whose models nobody can name
    /// limits none that is known, and not all of them.
    models: Vec<String>,
}

impl Limited {
    /// What the CLI calls `words`, which can be a family of models: `opus`, `oauth_apps`.
    fn called(words: &str) -> Self {
        Self {
            name: capitalized(&words.replace('_', " ")),
            models: vec![words.to_owned()],
        }
    }
}

/// The windows a CLI said, each once: the shortest first, and one of every model before the ones of
/// some.
fn windows(mut said: Vec<Said>) -> Vec<QuotaWindow> {
    said.sort_by_cached_key(|window| {
        let minutes = window.period.map_or(u64::MAX, |Period(minutes)| minutes);
        (minutes, window.limits.is_some(), window.id.clone())
    });
    let mut windows: Vec<QuotaWindow> = Vec::new();
    for window in said {
        if windows.iter().any(|known| known.id == window.id) {
            continue;
        }
        let period = window.period.map(Period::name);
        let (limited, models) = window
            .limits
            .map_or((None, Vec::new()), |it| (Some(it.name), it.models));
        let mut name: Vec<String> = period.into_iter().chain(limited).collect();
        if name.is_empty() {
            name.push(capitalized(&window.id.replace('_', " ")));
        }
        windows.push(QuotaWindow {
            id: window.id,
            name: name.join(", "),
            models,
            used_percent: percent(window.used_percent),
            resets_at: window.resets_at,
        });
    }
    windows
}

/// The nearest whole percentage, from 0 to 100.
fn percent(used: f64) -> u8 {
    // The clamp leaves only what a `u8` holds.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let whole = used.clamp(0.0, 100.0).round() as u8;
    whole
}

/// The moment that `seconds` since 1970 say.
fn at_second(seconds: i64) -> Timestamp {
    Timestamp::from_millis(seconds.saturating_mul(1_000))
}

/// The second a date with its offset says.
fn at_date(date: &str) -> Option<Timestamp> {
    let read: jiff::Timestamp = date.parse().ok()?;
    Some(at_second(read.as_second()))
}

/// How long a window lasts, in minutes.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Period(u64);

/// The units a window lasts, the longest first: how many minutes each has, what it is called, and
/// what a CLI calls a window that lasts one.
const UNITS: [(u64, &str, &str); 4] = [
    (10_080, "week", "weekly"),
    (1_440, "day", "daily"),
    (60, "hour", "hourly"),
    (1, "minute", "minutely"),
];

/// The numbers a CLI writes in words, from one.
const NUMBERS: [&str; 12] = [
    "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven",
    "twelve",
];

impl Period {
    /// Reads the period that `words` begin with, and gives back the words after it: `five_hour`,
    /// `weekly`, `5h`, `seven_day_opus`.
    fn read(words: &str) -> Option<(Self, &str)> {
        let (first, rest) = words.split_once('_').unwrap_or((words, ""));
        if let Some((minutes, ..)) = UNITS.iter().find(|(_, _, name)| *name == first) {
            return Some((Self(*minutes), rest));
        }
        let digits = first.trim_end_matches(|letter: char| letter.is_ascii_alphabetic());
        let written = NUMBERS.iter().position(|number| *number == first);
        let (count, unit, rest) = match written {
            Some(at) => {
                let (unit, rest) = rest.split_once('_').unwrap_or((rest, ""));
                (u64::try_from(at).ok()? + 1, unit, rest)
            }
            None => (digits.parse().ok()?, first.strip_prefix(digits)?, rest),
        };
        let unit = unit.strip_suffix('s').unwrap_or(unit);
        let (minutes, ..) = UNITS
            .iter()
            .find(|(_, name, _)| *name == unit || (unit.len() == 1 && name.starts_with(unit)))?;
        Some((Self(minutes.checked_mul(count)?), rest))
    }

    /// `5 hours`, `Week`, `30 days`: in the longest unit that measures it whole.
    fn name(self) -> String {
        let whole =
            |(minutes, ..): &&(u64, &str, &str)| self.0 > 0 && self.0.is_multiple_of(*minutes);
        match UNITS.iter().find(whole) {
            Some((minutes, unit, _)) if self.0 == *minutes => capitalized(unit),
            Some((minutes, unit, _)) => format!("{} {unit}s", self.0 / minutes),
            None => "Now".to_owned(),
        }
    }
}

fn capitalized(word: &str) -> String {
    let mut letters = word.chars();
    let first = letters.next().map(|first| first.to_ascii_uppercase());
    first.into_iter().chain(letters).collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// The variables of a launch, and who pays for its turns before and after its CLI names a
    /// window of a plan.
    #[test]
    fn a_key_never_reads_as_a_plan() {
        const PLAN: Option<Billing> = Some(Billing::Plan);
        const KEY: Option<Billing> = Some(Billing::ApiKey);
        let (claude, codex) = (Some(KnownCli::Claude), Some(KnownCli::Codex));
        let antigravity = Some(KnownCli::Antigravity);
        for (cli, secrets, gateway, unnamed, named) in [
            (claude, &[][..], false, None, PLAN),
            (claude, &["CLAUDE_CODE_OAUTH_TOKEN"], false, None, PLAN),
            (claude, &["ANTHROPIC_API_KEY"], false, KEY, KEY),
            (claude, &["ANTHROPIC_AUTH_TOKEN"], false, KEY, KEY),
            // Claude Code runs on the key when it has both.
            (
                claude,
                &["CLAUDE_CODE_OAUTH_TOKEN", "ANTHROPIC_API_KEY"],
                false,
                KEY,
                KEY,
            ),
            (claude, &["GITHUB_TOKEN"], false, None, PLAN),
            (claude, &[], true, KEY, KEY),
            (codex, &[], false, None, PLAN),
            (codex, &["OPENAI_API_KEY"], false, KEY, KEY),
            (antigravity, &[], false, None, PLAN),
            // It reads a key from a variable its documentation does not name, and names the
            // windows of the login either way.
            (antigravity, &["GEMINI_API_KEY"], false, None, None),
            (None, &["ANY_TOKEN"], false, None, None),
            (None, &["ANY_TOKEN"], true, KEY, KEY),
        ] {
            let secret = SecretName::parse("STORED").unwrap();
            let declared = secrets.iter().map(|it| ((*it).to_owned(), secret.clone()));
            let sign_in = SignIn::of(cli, &declared.collect(), gateway);
            let billed = [sign_in.billing(false), sign_in.billing(true)];
            assert_eq!(billed, [unnamed, named], "{cli:?} with {secrets:?}");
        }
    }

    #[test]
    fn a_period_is_named_by_how_long_it_lasts() {
        for (minutes, name) in [
            (300, "5 hours"),
            (10_080, "Week"),
            (20_160, "2 weeks"),
            (1_440, "Day"),
            (43_200, "30 days"),
            (60, "Hour"),
            (90, "90 minutes"),
        ] {
            assert_eq!(Period(minutes).name(), name);
        }
    }

    #[test]
    fn a_period_is_read_in_the_words_of_any_cli() {
        for (words, expected) in [
            ("five_hour", Some((300, ""))),
            ("seven_day", Some((10_080, ""))),
            ("seven_day_opus", Some((10_080, "opus"))),
            ("weekly", Some((10_080, ""))),
            ("weekly_fable", Some((10_080, "fable"))),
            ("5h", Some((300, ""))),
            ("30d", Some((43_200, ""))),
            ("90_minutes", None),
            ("overage", None),
            ("one_off", None),
            ("", None),
        ] {
            let read = Period::read(words).map(|(Period(minutes), rest)| (minutes, rest));
            assert_eq!(read, expected, "{words}");
        }
    }

    #[test]
    fn a_date_is_the_moment_it_says_in_any_offset() {
        for (date, seconds) in [
            ("1970-01-01T00:00:00Z", 0),
            // Claude Code said this moment both ways.
            ("2027-01-01T21:00:00+00:00", 1_798_837_200),
            ("2027-01-01T21:00:00.123456+00:00", 1_798_837_200),
            ("2027-01-01T18:00:00-03:00", 1_798_837_200),
            ("2028-02-29T23:59:59Z", 1_835_481_599),
            ("2028-03-01T00:00:00Z", 1_835_481_600),
        ] {
            assert_eq!(at_date(date), Some(at_second(seconds)), "{date}");
        }
        for unread in [
            "",
            "tomorrow",
            "2027-01-01",
            "2027-01-01T21:00:00",
            "21:00:00",
        ] {
            assert_eq!(at_date(unread), None, "{unread}");
        }
    }

    #[test]
    fn a_share_is_a_whole_percentage() {
        let shares = [-3.0, 0.4, 34.5, 99.6, 180.0, f64::NAN];
        assert_eq!(shares.map(percent), [0, 0, 35, 100, 100, 0]);
    }
}
