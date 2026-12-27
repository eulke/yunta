//! The run a command typed in a Slack channel goes to.
//!
//! A channel can have the runs of several projects. A command that names none goes by what those
//! runs are doing, and when several fit nothing is sent. Going to the newest run instead would hand a
//! person's words, or their `stop`, to the work of another app.
//!
//! The server is asked each time, so the choice is right after a restart too. A reply in the thread
//! of a run does not come here: the thread says which run.

use serde_json::json;
use yunta_bridge::protocol::error::{ErrorCode, ProtocolError};
use yunta_bridge::protocol::methods::RunListParams;
use yunta_bridge::protocol::views::{Page, RunView};
use yunta_bridge::written_command::{RunChoice, WrittenCommand};
use yunta_bridge::Person;

use super::place::Place;
use super::MAX_SLACK_NONTERMINAL_SNAPSHOT;

/// The run of the channel of `place` that `command` of `person` goes to, or any run they may see
/// when the command names it. A name that fits no run, or several, is one for the runs of the channel
/// to tell. `None` when the channel has no run that is not over.
pub(super) async fn choose_run(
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
    let mut runs = all_of(person.call("run.list", &not_over()).await?)?;
    runs.retain(|run| {
        let asked_in = Place::of_run(person.bridge(), run);
        asked_in.is_some_and(|asked_in| asked_in.shares_channel_with(place))
    });
    Ok(command.choose_run(&runs))
}

/// Asks for every run that is not over, whatever started it, in one page that [`all_of`] checks.
pub(super) fn not_over() -> RunListParams {
    RunListParams {
        limit: Some(MAX_SLACK_NONTERMINAL_SNAPSHOT),
        ..RunListParams::default()
    }
}

/// The runs of `page`, when no other page follows it.
pub(super) fn all_of(page: Page<RunView>) -> Result<Vec<RunView>, ProtocolError> {
    if page.next_cursor.is_some() {
        return Err(ProtocolError::new(
            ErrorCode::Unavailable,
            Some("slack_recovery_truncated"),
            format!("more than {MAX_SLACK_NONTERMINAL_SNAPSHOT} runs are not over, so the runs of a channel or a thread cannot be told"),
        ));
    }
    Ok(page.items)
}
