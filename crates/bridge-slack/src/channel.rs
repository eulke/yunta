//! The run a command typed in a Slack channel goes to.
//!
//! A channel can have the runs of several projects. A command that names none goes by what those
//! runs are doing, with the choice the tickets use, and when several fit nothing is sent. Going to
//! the newest run instead would hand a person's words, or their `stop`, to the work of another app.
//!
//! The daemon is asked each time, so the choice is right after a restart too. A reply in the thread
//! of a run does not come here: the thread says which run.

use serde_json::json;
use yunta_client::http::HttpClient;
use yunta_client::written_command::{RunChoice, WrittenCommand};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{DelegatedActor, RunListParams};
use yunta_protocol::views::{Page, RunView};

use super::{parse_slack_fingerprint, MAX_SLACK_NONTERMINAL_SNAPSHOT};

/// The run of `channel` that `command` of `person` goes to, or any run when the command names it. A
/// name that fits no run, or several, is one for the runs of the channel to tell. `None` when the
/// channel has no run that is not over.
pub(super) async fn choose_run(
    client: &HttpClient,
    channel: &str,
    command: &WrittenCommand,
    person: DelegatedActor,
) -> Result<Option<RunChoice>, ProtocolError> {
    if let Some(named) = command.run.as_deref().filter(|named| !named.is_empty()) {
        let named = json!({ "run_id": named });
        match client.call::<_, RunView>("run.get", &named).await {
            Ok(run) => return Ok(Some(RunChoice::Run(run.id))),
            Err(error) if matches!(error.code, ErrorCode::NotFound | ErrorCode::Invalid) => {}
            Err(error) => return Err(error),
        }
    }
    let mut runs = runs_not_over(client, Some(person)).await?;
    runs.retain(|run| {
        let started = run.work_item_fingerprint.as_deref();
        let started = started.and_then(parse_slack_fingerprint);
        started.is_some_and(|(of, _)| of == channel)
    });
    Ok(command.choose_run(&runs))
}

/// Every run that is not over, whatever started it. With a `person`, the daemon refuses it as it
/// would refuse a command of theirs.
pub(super) async fn runs_not_over(
    client: &HttpClient,
    person: Option<DelegatedActor>,
) -> Result<Vec<RunView>, ProtocolError> {
    let not_over = RunListParams {
        limit: Some(MAX_SLACK_NONTERMINAL_SNAPSHOT),
        delegated_actor: person,
        ..RunListParams::default()
    };
    let page: Page<RunView> = client.call("run.list", &not_over).await?;
    if page.next_cursor.is_some() {
        return Err(ProtocolError::new(
            ErrorCode::Unavailable,
            Some("slack_recovery_truncated"),
            format!("more than {MAX_SLACK_NONTERMINAL_SNAPSHOT} runs are not over, so the runs of a channel or a thread cannot be told"),
        ));
    }
    Ok(page.items)
}
