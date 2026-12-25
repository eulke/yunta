//! What the run spent, against its limit and by session.

use yunta_protocol::views::{RunView, SessionAccounting, SessionView};

use super::grouped;
use crate::views::run_window::evidence::Desk;
use crate::views::run_window::piece::{Does, NamedValue, Telling, Voice, SECTION};

/// What a million weighted tokens is said to cost, in cents: the price the workspace's metrics
/// count with.
const CENTS_PER_MILLION: u64 = 300;

/// The tokens that price is for.
const A_MILLION: u64 = 1_000_000;

pub(super) fn usage(tell: &mut Telling, desk: &mut Desk, run: &RunView) {
    let (live, reserved) = run.pending_tokens();
    let spent = run.usage.weighted_tokens;
    let limit = match run.available_tokens() {
        Some(left) => format!("{}, {} left", grouped(run.usage.cap), grouped(left)),
        None => "None".to_string(),
    };
    let mut values = vec![
        NamedValue::new("Weighted tokens", grouped(spent)),
        NamedValue::new("Limit", limit),
    ];
    let mut when = |there: bool, name: &'static str, value: String| {
        if there {
            values.push(NamedValue::new(name, value));
        }
    };
    when(live > 0, "In progress", grouped(live));
    when(reserved > 0, "Reserved", grouped(reserved));
    when(true, "Cost", cost_says(desk, spent));
    let passed = run.tasks.iter().filter(|task| task.status == "passed");
    let tasks = format!("{} of {} passed", passed.count(), run.tasks.len());
    when(!run.tasks.is_empty(), "Tasks", tasks);
    let (done, reports) = run.review_progress();
    let reports_say = format!("{done} of {reports} on this candidate");
    when(reports > 0, "Review reports", reports_say);
    tell.values("facts", 12., values);

    let counts = |session: &SessionView| session.accounting.clone();
    let measured: Vec<(&SessionView, SessionAccounting)> = (run.sessions.iter())
        .filter_map(|session| Some((session, counts(session)?)))
        .collect();
    if measured.iter().any(|(_, counts)| counts.uncertain) {
        let says = "A provider did not say what one of its turns spent, so the count can be \
                    higher.";
        tell.say("uncertain", 8., Voice::Caution, says);
    }
    let compare = ("Compare in Health".into(), Does::CompareInHealth);
    tell.buttons("health", 10., vec![compare]);
    if measured.is_empty() {
        return;
    }
    tell.heading("sessions", SECTION, "By session");
    let says = "The output of a finished turn counts its reasoning too.";
    tell.say("sessions/say", 4., Voice::Soft, says);
    for (session, counts) in &measured {
        one_session(tell, run, session, counts);
    }
}

/// The price of `tokens`, where the policy of this machine lets it show.
fn cost_says(desk: &Desk, tokens: u64) -> String {
    let shows = match (&desk.store.metrics_summary, &desk.store.health_policy_off) {
        (_, Some(_)) => false,
        (Some(summary), None) => summary.economics.is_some(),
        (None, None) => return "Reading…".to_string(),
    };
    if !shows {
        return "Not shown on this machine".to_string();
    }
    if tokens == 0 {
        return "Nothing spent yet".to_string();
    }
    let cents = tokens.saturating_mul(CENTS_PER_MILLION) / A_MILLION;
    let dollars = grouped(cents / 100);
    format!(
        "About ${dollars}.{:02}, at $3 per million weighted tokens",
        cents % 100
    )
}

/// The counts of one session, under its name. They are lines and not a table: the pane is narrow,
/// and a table of fourteen columns would scroll sideways.
fn one_session(
    tell: &mut Telling,
    run: &RunView,
    session: &SessionView,
    counts: &SessionAccounting,
) {
    let name = format!("session:{}", session.id);
    let about = (counts.task.clone())
        .or_else(|| counts.review_role.clone())
        .unwrap_or_else(|| session.node.to_string());
    let reviewed = counts.reviewed_commit.as_ref() == Some(&run.head_commit);
    let effort = counts.requested_effort.as_ref();
    let title = [
        Some(about),
        Some(session.model.clone()),
        effort.cloned(),
        Some(format!("visit {}", session.visit)),
        reviewed.then(|| "reviewed".to_string()),
        counts.uncertain.then(|| "uncertain".to_string()),
    ];
    let title: Vec<String> = title.into_iter().flatten().collect();
    tell.say(&name, 12., Voice::Strong, title.join(" · "));
    let tokens = &counts.tokens;
    let told = |count: Option<u64>| count.map_or_else(|| "not reported".to_string(), grouped);
    let lines = [
        vec![
            ("Weighted", grouped(tokens.weighted_tokens)),
            ("in progress", grouped(counts.in_flight_weighted)),
            ("reserved", grouped(counts.reserved_weighted)),
        ],
        vec![
            ("New input", grouped(tokens.uncached_input)),
            ("cache read", grouped(tokens.cache_read)),
            ("cache write", grouped(tokens.cache_write)),
            ("output", grouped(tokens.output)),
            ("reasoning", told(counts.reasoning)),
        ],
        vec![
            ("Turns", grouped(counts.turns)),
            ("repairs", grouped(counts.repair_turns)),
            ("tools", grouped(counts.tool_calls)),
            ("tool errors", grouped(counts.tool_errors)),
        ],
    ];
    for (at, line) in lines.into_iter().enumerate() {
        let says: Vec<String> = (line.into_iter())
            .map(|(name, count)| format!("{name} {count}"))
            .collect();
        let says = says.join(" · ");
        tell.say(&format!("{name}/{at}"), 2., Voice::Soft, says);
    }
    let parts: Vec<String> = (counts.prompt_parts.iter())
        .map(|(part, bytes)| format!("{part} {}", grouped(*bytes)))
        .collect();
    let parts = if parts.is_empty() {
        String::new()
    } else {
        format!(": {}", parts.join(", "))
    };
    let says = format!("Prompt {} bytes{parts}", grouped(counts.prompt_bytes));
    tell.say(&format!("{name}/prompt"), 2., Voice::Soft, says);
}
