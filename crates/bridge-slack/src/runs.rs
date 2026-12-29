//! The run that something written in Slack is for.
//!
//! A thread belongs to one run, so what is written there goes to it. A channel can have the runs of
//! several projects. A command that names none goes by what those runs are doing, and when several
//! fit nothing is sent. Going to the newest run instead would hand a person's words, or their `stop`,
//! to the work of another app.
//!
//! The server is asked each time. A table kept here would be behind after a restart, and a reply
//! would go to another run.

use serde_json::json;
use yunta_bridge::domain::id::RunId;
use yunta_bridge::protocol::error::{ErrorCode, ProtocolError};
use yunta_bridge::protocol::methods::RunListParams;
use yunta_bridge::protocol::views::{Page, RunView};
use yunta_bridge::written_command::{RunChoice, WrittenCommand};
use yunta_bridge::{Bridge, Person};

use super::place::Place;
use super::SlackServerState;

/// Runs asked for at once when a command names none: more than a server without workspaces has at
/// work at a time.
const NOT_OVER: usize = 2_000;

/// The run that has `place` for its thread. `None` in a channel, and in a thread that is of no run,
/// such as one that people opened by themselves.
///
/// People can answer the message that begins a thread before the server knows whose thread it is. So
/// while one begins, a thread that the server does not know is looked for again once that one is tied
/// to its run.
pub(super) async fn of_thread(
    state: &SlackServerState,
    place: &Place,
) -> Result<Option<RunId>, ProtocolError> {
    if place.thread().is_none() {
        return Ok(None);
    }
    let one_begins = state.thread_begins.try_lock().is_err();
    let known = in_thread(&state.bridge, place).await?;
    if known.is_some() || !one_begins {
        return Ok(known);
    }
    drop(state.thread_begins.lock().await);
    in_thread(&state.bridge, place).await
}

async fn in_thread(bridge: &Bridge, place: &Place) -> Result<Option<RunId>, ProtocolError> {
    let runs = bridge.runs_of([bridge.reference(place)]).await?;
    Ok(runs.into_iter().next().map(|run| run.id))
}

/// The run of the channel of `place` that `command` of `person` goes to, or any run they may see
/// when the command names it. A name that fits no run, or several, is one for the runs of the channel
/// to tell. `None` when the channel has no run that is not over.
///
/// The runs of a channel are those that somebody asked for there. One that is only told in it is of
/// somebody else, so a command has to name it.
pub(super) async fn of_channel(
    person: &Person,
    place: &Place,
    command: &WrittenCommand,
) -> Result<Option<RunChoice>, ProtocolError> {
    if let Some(named) = command.run.as_deref().filter(|named| !named.is_empty()) {
        let named = json!({ "run_id": named });
        match person.call::<_, RunView>("run.get", &named).await {
            Ok(run) => return Ok(Some(RunChoice::Run(run.id))),
            Err(error) if matches!(error.code, ErrorCode::NotFound | ErrorCode::Invalid) => {}
            Err(error) => return Err(error),
        }
    }
    let mut runs = not_over(person).await?;
    runs.retain(|run| {
        let asked_in = Place::asked_in(person.bridge(), run);
        asked_in.is_some_and(|asked_in| asked_in.shares_channel_with(place))
    });
    person.choose_among(command, &runs).await
}

/// Every run that is not over and `person` may see, whatever started it.
async fn not_over(person: &Person) -> Result<Vec<RunView>, ProtocolError> {
    let all = RunListParams {
        limit: Some(NOT_OVER),
        ..RunListParams::default()
    };
    let page: Page<RunView> = person.call("run.list", &all).await?;
    if page.next_cursor.is_some() {
        return Err(ProtocolError::new(
            ErrorCode::Unavailable,
            Some("too_many_runs"),
            format!("More than {NOT_OVER} runs are active, so channel runs cannot be listed automatically."),
        )
        .with_fix("Name the run explicitly with `--run <id>`."));
    }
    Ok(page.items)
}
