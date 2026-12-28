//! Sessions of the sample runs whose model changes: a CLI that goes on with another one by itself,
//! and somebody who takes over.

use yunta_domain::config::KnownCli;
use yunta_domain::id::{NodePath, SessionId};
use yunta_domain::outline::SessionStanding;
use yunta_domain::session_model::{RelayCause, StandInView, TookOverView};
use yunta_protocol::thread::{ThreadEntry, ThreadEntryBody, ThreadTask};
use yunta_protocol::views::{SessionView, ToolCallView, VoiceMessage};

use super::run_window::RecordedRun;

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
        standing: SessionStanding::Running,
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
    before.standing = SessionStanding::Closed;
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

/// `run`, with the three ways another model answers in it: one that answered for a while, one that
/// is at work since a request was flagged, and a runner that took over from an account out of
/// quota.
pub(super) fn answered_by_others(mut run: RecordedRun) -> RecordedRun {
    run.state = "another_model".to_owned();
    came_and_went(&mut run);
    goes_on_after_a_flag(&mut run);
    hands_over(&mut run);
    run
}

/// The step at rest that answered the notes of a person.
fn came_and_went(run: &mut RecordedRun) {
    let at = "step:plan:2";
    let Some((session, said)) = says(run, at, "builder · Opus 5.6 + Opus 4.8") else {
        return;
    };
    let other = stand_in(session, "Opus 4.8", RelayCause::Flagged);
    session.earlier_stand_ins = vec![other.clone()];
    let Some(first) = said.first().cloned() else {
        return;
    };
    *said = vec![
        after(&first, 0, "I read your two notes.", None),
        after(
            &first,
            1,
            "One of them asks for a proof that short waits stay the same. I add it.",
            Some(&other),
        ),
        after(
            &first,
            2,
            "The first task now proves that the short waits stay as they are.",
            None,
        ),
    ];
}

fn goes_on_after_a_flag(run: &mut RecordedRun) {
    let at = "step:implement:1:overflow";
    let Some((session, said)) = says(run, at, "builder · Opus 5.6 → Opus 4.8") else {
        return;
    };
    let other = stand_in(session, "Opus 4.8", RelayCause::Flagged);
    session.stand_in = Some(other.clone());
    let Some(first) = said.first().cloned() else {
        return;
    };
    *said = vec![
        first.clone(),
        after(
            &first,
            1,
            "The product saturates now, and the cap comes after it.",
            Some(&other),
        ),
        runs(
            &first,
            2,
            "sh tests/attempt_64_stays_bounded.sh",
            Some(1_400),
            &other,
        ),
        after(
            &first,
            3,
            "Attempt 64 waits 30 seconds, like every one before it from the ninth on. I run every \
             test once more, because the short waits share that function.",
            Some(&other),
        ),
        runs(&first, 4, "cargo test retry", None, &other),
    ];
}

fn hands_over(run: &mut RecordedRun) {
    let at = "step:implement:1:docs";
    let Some((session, said)) = says(run, at, "builder · Opus 5.6 → GPT 6.3 Astra") else {
        return;
    };
    let next = self::session(
        "01KZDTMM80TAKES0VERTHED0CS",
        session.node.as_str(),
        &session.runner,
        KnownCli::Codex,
        "GPT 6.3 Astra",
    );
    let next = SessionView {
        accounting: session.accounting.clone(),
        ..takes_over(session, RelayCause::OutOfQuota, next)
    };
    let of_next = |message: VoiceMessage| VoiceMessage {
        session_id: next.id.clone(),
        ..message
    };
    let tool = said.pop();
    let words = "The guide says 30 seconds now, with the attempt where the wait stops growing.";
    let first = said.first().map(|first| after(first, 0, words, None));
    let goes_on = first.into_iter().chain(tool).map(of_next).collect();
    run.voice.insert(next.id.clone(), goes_on);
    if let Some(ThreadEntryBody::Step { sessions, .. }) = body_of(run, at) {
        sessions.push(next.id.clone());
    }
    let before = next.goes_on_from.as_ref();
    for task in tasks(run).filter(|task| task.sessions.last() == before) {
        task.sessions.push(next.id.clone());
    }
    run.run.sessions.push(next);
}

/// The tasks of each plan of `run`.
fn tasks(run: &mut RecordedRun) -> impl Iterator<Item = &mut ThreadTask> {
    let entries = run.thread.entries.iter_mut();
    let plans = entries.filter_map(|entry| match &mut entry.body {
        ThreadEntryBody::Plan { tasks, .. } => Some(tasks),
        _ => None,
    });
    plans.flatten()
}

fn body_of<'a>(run: &'a mut RecordedRun, at: &str) -> Option<&'a mut ThreadEntryBody> {
    let mut entries = run.thread.entries.iter_mut();
    let is_it = |entry: &&mut ThreadEntry| entry.id == at;
    entries.find(is_it).map(|entry| &mut entry.body)
}

/// The session of the step `at`, with what it said. `by` is who works in that step and in its task.
fn says<'a>(
    run: &'a mut RecordedRun,
    at: &str,
    by: &str,
) -> Option<(&'a mut SessionView, &'a mut Vec<VoiceMessage>)> {
    let ThreadEntryBody::Step {
        by: works,
        model_changed,
        sessions,
        ..
    } = body_of(run, at)?
    else {
        return None;
    };
    *works = Some(by.to_owned());
    *model_changed = true;
    let id = sessions.first()?.clone();
    for task in tasks(run).filter(|task| task.sessions.contains(&id)) {
        task.by = Some(by.to_owned());
    }
    let mut held = run.run.sessions.iter_mut();
    let session = held.find(|session| session.id == id)?;
    Some((session, run.voice.get_mut(&id)?))
}

/// What the agent of `message` says `later` than that, by another model when `by` says one.
fn after(message: &VoiceMessage, later: u64, text: &str, by: Option<&StandInView>) -> VoiceMessage {
    let seq = message.seq + later;
    VoiceMessage {
        seq,
        first_seq: seq,
        text: text.to_owned(),
        stand_in: by.cloned().map(Box::new),
        ..message.clone()
    }
}

/// The command that `by` runs in the session of `message`, `later` than that, which ends in `took`
/// milliseconds or goes on.
fn runs(
    message: &VoiceMessage,
    later: u64,
    command: &str,
    took: Option<u64>,
    by: &StandInView,
) -> VoiceMessage {
    let kind = if took.is_some() {
        "tool_finished"
    } else {
        "tool_started"
    };
    VoiceMessage {
        kind: kind.to_owned(),
        tool_call: Some(Box::new(ToolCallView {
            id: message.seq + later,
            name: "Bash".to_owned(),
            command: Some(command.to_owned()),
            arguments: None,
            result: None,
            exit_code: took.map(|_| 0),
            duration_ms: took,
        })),
        ..after(message, later, "", Some(by))
    }
}
