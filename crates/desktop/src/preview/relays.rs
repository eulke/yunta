//! Sample runs whose model changes: a CLI that goes on with another one by itself, one that gives
//! the first one back, somebody who takes over, and one that has said nothing yet. The words of
//! each agent are here too, because an answer says which model wrote it.

use yunta_domain::config::KnownCli;
use yunta_domain::event::RunStatus;
use yunta_domain::id::{NodePath, RunId, SessionId};
use yunta_domain::outline::{RouteStopKind as Kind, RouteStopMark as Mark};
use yunta_domain::session_model::{RelayCause, StandInView, TookOverView};
use yunta_protocol::views::{Distinct, NodeRouteView, RouteView, RunView, SessionView};

use super::{models, sample_run, stop};
use crate::workspace::VoiceEntry;

/// The CLI of the builder answers a flagged request with a model of its own, and that one is at
/// work.
const FLAGGED: &str = "01ARZ3NDEKTSV4RRFFQ69G5FS1";
/// Its model was overloaded for one request and answers again.
const BACK: &str = "01ARZ3NDEKTSV4RRFFQ69G5FS2";
/// The list of a role gave the work to a model of another CLI, which has said nothing.
const QUIET: &str = "01ARZ3NDEKTSV4RRFFQ69G5FS3";
/// Two reviewers that must run different models, one of them through a gateway.
const REVIEW: &str = "01ARZ3NDEKTSV4RRFFQ69G5FS4";

const GATEWAY_OPUS: &str = "corp/anthropic-claude-opus-5-6-eu-west";

/// Each run with what its agents said.
pub(crate) fn runs() -> Vec<(RunView, Vec<VoiceEntry>)> {
    vec![flagged(), back(), quiet(), review()]
}

/// A session of `step` on a model of `cli`, at work.
pub(crate) fn session(
    id: &str,
    step: &str,
    runner: &str,
    cli: KnownCli,
    name: &str,
) -> SessionView {
    SessionView {
        accounting: None,
        id: SessionId::parse(id).unwrap_or_else(|_| SessionId::example()),
        node: NodePath::parse(step).unwrap_or_else(|_| NodePath::example()),
        visit: 1,
        runner: runner.to_owned(),
        provider: cli.profile().id.to_owned(),
        cli: Some(cli),
        model: name.to_lowercase().replace(' ', "-"),
        model_name: name.to_owned(),
        effort: Some("high".to_owned()),
        distinct: None,
        goes_on_from: None,
        took_over: None,
        stand_in: None,
        earlier_stand_ins: Vec::new(),
        active: true,
        parked: false,
        backend: yunta_domain::launch::SandboxBackend::Seatbelt,
    }
}

/// `next` goes on with the work of `before`, which ended on `because`.
pub(crate) fn takes_over(
    before: &mut SessionView,
    because: RelayCause,
    next: SessionView,
) -> SessionView {
    before.active = false;
    let from = before.stand_in.as_ref().map(|it| &it.model_name);
    SessionView {
        goes_on_from: Some(before.id.clone()),
        took_over: Some(TookOverView {
            from: from.unwrap_or(&before.model_name).clone(),
            because,
        }),
        ..next
    }
}

/// `name`, which the CLI of `session` puts in the place of its model.
pub(crate) fn stand_in(session: &SessionView, name: &str, because: RelayCause) -> StandInView {
    StandInView {
        model_name: name.to_owned(),
        effort: session.effort.clone(),
        from: session.model_name.clone(),
        because: Some(because),
    }
}

/// `entries` as the agent of `session` said them, with `by` for the ones another model wrote.
pub(crate) fn said(
    session: &SessionView,
    by: Option<&StandInView>,
    entries: Vec<VoiceEntry>,
) -> Vec<VoiceEntry> {
    let said = entries.into_iter().map(|entry| VoiceEntry {
        source: Some(session.id.clone()),
        stand_in: by.cloned().map(Box::new),
        ..entry
    });
    said.collect()
}

fn flagged() -> (RunView, Vec<VoiceEntry>) {
    let mut agent = session(
        "01ARZ3NDEKTSV4RRFFQ69G5FT1",
        "implement",
        "builder",
        KnownCli::Claude,
        "Opus 5.6",
    );
    let other = stand_in(&agent, "Opus 4.8", RelayCause::Flagged);
    agent.stand_in = Some(other.clone());
    let own = vec![
        VoiceEntry::agent(1, "The export builds the whole file in memory before it sends a byte. I am moving it to a stream, one page of rows at a time."),
        VoiceEntry::tool(2, "Read", "src/export/csv.rs", "finished", "pub fn export(rows: Vec<Row>) -> Vec<u8> {"),
        VoiceEntry::tool(3, "Edit", "src/export/csv.rs +41 -17", "finished", "The writer takes a page of rows and flushes it."),
    ];
    let others = vec![
        VoiceEntry::agent(4, "The stream is in place. The token of the download goes in a header now and not in the address, so it stays out of the logs of the proxy."),
        VoiceEntry::tool(5, "Edit", "src/export/token.rs +12 -3", "finished", "Reads the token from the Authorization header."),
        VoiceEntry::agent(6, "Running the tests of the export before I touch the button."),
        VoiceEntry::tool(7, "Bash", "cargo test -p export", "running", ""),
    ];
    let said = [said(&agent, None, own), said(&agent, Some(&other), others)];
    let request = "Stream the CSV export and keep its download token out of the logs.";
    (run(FLAGGED, request, vec![agent]), said.concat())
}

fn back() -> (RunView, Vec<VoiceEntry>) {
    let mut agent = session(
        "01ARZ3NDEKTSV4RRFFQ69G5FT2",
        "implement",
        "fixer",
        KnownCli::Claude,
        "Opus 5.5",
    );
    let other = stand_in(&agent, "Sonnet 5.6", RelayCause::Overloaded);
    agent.earlier_stand_ins = vec![other.clone()];
    let said = [
        said(
            &agent,
            None,
            vec![VoiceEntry::agent(
                1,
                "The total rounds each line and then the sum. I am changing it to round once, at the end.",
            )],
        ),
        said(
            &agent,
            Some(&other),
            vec![
                VoiceEntry::agent(2, "Rounding happens once now. The test of an invoice with three lines at 0.335 covers it."),
                VoiceEntry::tool(3, "Bash", "cargo test -p invoice", "finished", "test result: ok. 31 passed; 0 failed"),
            ],
        ),
        said(
            &agent,
            None,
            vec![VoiceEntry::agent(
                4,
                "The credit note reads the same total, so it needs no change of its own.",
            )],
        ),
    ];
    let request = "The total of an invoice is off by a cent when it has many lines.";
    (run(BACK, request, vec![agent]), said.concat())
}

fn quiet() -> (RunView, Vec<VoiceEntry>) {
    let mut first = session(
        "01ARZ3NDEKTSV4RRFFQ69G5FT3",
        "implement",
        "builder",
        KnownCli::Claude,
        "Opus 5.6",
    );
    let next = session(
        "01ARZ3NDEKTSV4RRFFQ69G5FT4",
        "implement",
        "builder",
        KnownCli::Antigravity,
        "Gemini 4 Neon",
    );
    let next = takes_over(&mut first, RelayCause::OutOfQuota, next);
    let said = said(
        &first,
        None,
        vec![
            VoiceEntry::agent(1, "The reminder goes out from two places. I am leaving the scheduled one and deleting the other."),
            VoiceEntry::tool(2, "Bash", "rg send_reminder src", "finished", "src/jobs/reminder.rs:18\nsrc/checkout/done.rs:77"),
        ],
    );
    let request = "Customers get the renewal reminder twice.";
    (run(QUIET, request, vec![first, next]), said)
}

fn review() -> (RunView, Vec<VoiceEntry>) {
    let mut gateway = SessionView {
        model: GATEWAY_OPUS.to_owned(),
        distinct: Some(Distinct::Model),
        ..session(
            "01ARZ3NDEKTSV4RRFFQ69G5FT5",
            "review",
            "reviewer-alt",
            KnownCli::Claude,
            GATEWAY_OPUS,
        )
    };
    let other = stand_in(
        &gateway,
        "corp/anthropic-claude-opus-4-8-eu-west",
        RelayCause::Flagged,
    );
    gateway.stand_in = Some(other.clone());
    let mut astra = SessionView {
        distinct: Some(Distinct::Model),
        active: false,
        ..session(
            "01ARZ3NDEKTSV4RRFFQ69G5FT6",
            "review",
            "reviewer",
            KnownCli::Codex,
            "GPT 6.3 Astra",
        )
    };
    let sol = stand_in(&astra, "GPT 6.2 Sol", RelayCause::Flagged);
    astra.stand_in = Some(sol.clone());
    let one = |seq, text| vec![VoiceEntry::agent(seq, text)];
    let said = [
        said(&gateway, None, one(1, "Reading the change to the session cookie first.")),
        said(&astra, None, one(1, "The middleware reads the cookie before it checks the origin.")),
        said(&gateway, Some(&other), one(2, "The cookie is `Lax` and the sign-in answers a POST from another site, so it does not reach it.")),
        said(&astra, Some(&sol), one(2, "The order is fine: a request from another origin is refused before the handler. I have no findings.")),
        said(&gateway, Some(&other), one(3, "I am checking the two places that write it.")),
    ];
    let request = "Move the sign-in cookie to `SameSite=Lax`.";
    (run(REVIEW, request, vec![gateway, astra]), said.concat())
}

/// A run at work on the step of `sessions`.
fn run(id: &str, request: &str, sessions: Vec<SessionView>) -> RunView {
    let step = sessions.first().map(|it| it.node.clone());
    let step = step.unwrap_or_else(NodePath::example);
    let seats = sessions.iter().filter(|it| it.goes_on_from.is_none());
    let seats = seats.map(|it| models::seat(&it.runner)).collect();
    let id = RunId::parse(id).unwrap_or_else(|_| RunId::example());
    RunView {
        status: RunStatus::Running,
        route: RouteView {
            stops: vec![
                stop(Kind::Agent, step.as_str(), Mark::Running),
                stop(Kind::Command, "verify", Mark::Ahead),
                stop(Kind::PullRequest, "pr", Mark::Ahead),
            ],
            nodes: vec![NodeRouteView {
                review_roles: std::collections::BTreeMap::new(),
                seats,
                path: step,
                kind: "agent".to_owned(),
                in_walk: true,
                excluded_reason: None,
                status: "running".to_owned(),
                visits: 1,
                parked_by: None,
            }],
        },
        sessions,
        ..sample_run(id, request)
    }
}
