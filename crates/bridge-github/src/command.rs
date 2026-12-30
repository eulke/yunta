//! The `/yunta` command of a comment, and what its writer is answered on the same issue.
//!
//! A command gets one comment at most: what it applied, why it did nothing, or a question when
//! several runs or places fit it. GitHub is answered first, because it waits ten seconds and a limit
//! of its own can hold a comment for a minute. By then the command is settled, so a comment that
//! GitHub does not take is only logged.

use std::sync::Arc;

use serde_json::{json, Value};
use yunta_bridge::command::BridgeCommand;
use yunta_bridge::domain::id::RunId;
use yunta_bridge::domain::ingestion::{
    AskedWork, ContentTrust, WorkItemEnvelope, WorkItemTriggerActor,
};
use yunta_bridge::protocol::error::{rule, ProtocolError};
use yunta_bridge::protocol::methods::IngestionSubmitResult;
use yunta_bridge::refusal::{refusal_in_words, runs_of_teams, status_is_private, Commander};
use yunta_bridge::render::plan::{lines_after_command, Applied};
use yunta_bridge::written_command::{code_items, RunChoice, RunQuestion, WrittenCommand};

use crate::comment::comment;
use crate::ticket::Ticket;
use crate::webhook::Issue;
use crate::GitHub;

/// The answer to a note that goes on after its line, whose rest a command cannot take.
const NOTE_NOT_ADDED: &str =
    "**Note not added.** Your full comment stays here. Copy the text into \
    **Add note** in the linked review, or post a new comment with `/yunta note <anchor> <text>` on \
    one line.";

/// A command that somebody wrote in a comment on an issue or a pull request.
pub(crate) struct CommentCommand<'a> {
    pub(crate) ticket: Ticket,
    pub(crate) issue: &'a Issue,
    /// What tells the comment from any other, also when another delivery brings it.
    pub(crate) name: String,
    /// The line of the comment that gives it.
    pub(crate) written: &'a str,
    /// Whether the comment has more lines.
    pub(crate) goes_on: bool,
    pub(crate) by: Commander,
}

/// What a command that is not refused came to.
enum Relayed {
    /// `/yunta run` asked for runs.
    Submitted(IngestionSubmitResult),
    /// It does not say which of several runs it is for, so it went to none.
    Asked(RunQuestion),
    NoteOfSeveralLines,
    Applied {
        run_id: RunId,
        applied: Applied,
    },
}

/// What became of `command`, each line as code. Empty when there is nothing to tell.
fn outcome(command: &str, outcome: Result<&Applied, &ProtocolError>) -> String {
    let items = code_items(&lines_after_command(command, outcome));
    items.trim_end().to_owned()
}

fn refusal(command: &str, why: &ProtocolError) -> String {
    outcome(command, Err(why))
}

impl GitHub {
    /// Does what `command` asks for, and has it answered. Gives what GitHub is answered.
    pub(crate) async fn obey(
        self: &Arc<Self>,
        command: &CommentCommand<'_>,
    ) -> Result<Value, ProtocolError> {
        let not_relayed = |why| json!({ "ok": true, "relayed": false, "reason": why });
        match self.relay(command).await {
            Ok(Relayed::Submitted(ingested)) => Ok(json!({ "ok": true, "ingested": ingested })),
            Ok(Relayed::Asked(question)) => {
                self.answer_later(command, question.text);
                Ok(not_relayed(question.reason))
            }
            Ok(Relayed::NoteOfSeveralLines) => {
                self.answer(command, NOTE_NOT_ADDED.into()).await?;
                Ok(not_relayed("multiline_note"))
            }
            Ok(Relayed::Applied { run_id, applied }) => {
                self.answer_later(command, outcome(command.written, Ok(&applied)));
                Ok(json!({ "ok": true, "relayed": true, "run_id": run_id }))
            }
            Err(refused) => {
                let refused = command.by.refusal_to_tell(refused).await?;
                let why = refusal_in_words(command.written, &refused, refusal);
                self.answer_later(command, why);
                Ok(json!({ "ok": true, "relayed": false, "refused": refused }))
            }
        }
    }

    async fn relay(&self, command: &CommentCommand<'_>) -> Result<Relayed, ProtocolError> {
        let CommentCommand { ticket, by, .. } = command;
        let written = WrittenCommand::read(command.written)?;
        if let BridgeCommand::Run(asked) = written.command {
            return Ok(Relayed::Submitted(self.submit(command, asked).await?));
        }
        if written.command == BridgeCommand::Status {
            return Err(status_is_private());
        }
        if self.bridge.has_workspaces().await? {
            return Err(runs_of_teams());
        }
        // A pull request can be the item of a run, and also what another run opened.
        let known_by = [
            self.bridge.reference(ticket),
            command.issue.html_url.clone(),
        ];
        let known_by = known_by.into_iter().filter(|name| !name.is_empty());
        let mut runs = by.person.runs_of(known_by).await?;
        runs.retain(|run| self.handles(run));
        let choice = by.person.choose_among(&written, &runs).await?;
        let choice = choice.ok_or_else(|| {
            ProtocolError::new(
                yunta_bridge::protocol::error::ErrorCode::NotFound,
                Some(rule::RUN_NOT_FOUND),
                format!("No Yunta run belongs to `{ticket}`."),
            )
            .with_fix("Start a run with `/yunta run` or name a run with `--run <id>`.")
        })?;
        if command.goes_on && matches!(written.command, BridgeCommand::Note { .. }) {
            return Ok(Relayed::NoteOfSeveralLines);
        }
        match choice {
            RunChoice::Ask(question) => Ok(Relayed::Asked(question)),
            RunChoice::Run(run_id) => {
                let applied = by.person.apply(&run_id, written.command).await?;
                Ok(Relayed::Applied { run_id, applied })
            }
        }
    }

    /// Submits the work that `command` asks for, and answers it with the part that has no new run.
    async fn submit(
        &self,
        command: &CommentCommand<'_>,
        asked: AskedWork,
    ) -> Result<IngestionSubmitResult, ProtocolError> {
        let CommentCommand {
            ticket, issue, by, ..
        } = command;
        // Nobody on a pull request from a fork is vouched for, whoever its author is.
        let content_trust = if by.vouched {
            issue.content_trust()
        } else {
            ContentTrust::ExternalUntrusted
        };
        let item = issue.work_item(ticket.repository());
        let (event, place) = (Some(command.name.as_str()), &self.config.place);
        let envelope = WorkItemEnvelope {
            trigger_actor: WorkItemTriggerActor {
                external_account_id: by.person.account().to_owned(),
                trusted: by.vouched,
            },
            content_trust,
            asked: Some(asked),
            ..self.bridge.work_item(ticket, event, place, item)
        };
        by.submit(envelope, refusal, |text| self.answer(command, text))
            .await
    }

    /// Answers `command` with `text` where it was written, unless it has its answer.
    async fn answer(
        &self,
        command: &CommentCommand<'_>,
        text: String,
    ) -> Result<(), ProtocolError> {
        let name = format!("answer/{}", command.name);
        let number = command.ticket.number();
        self.comment_once(&name, number, comment(&text, None)).await
    }

    /// Answers `command` with `text`, when it says something, after GitHub has its own answer.
    fn answer_later(self: &Arc<Self>, command: &CommentCommand<'_>, text: String) {
        if text.is_empty() {
            return;
        }
        let github = Arc::clone(self);
        let (name, number) = (format!("answer/{}", command.name), command.ticket.number());
        tokio::spawn(async move {
            let answered = github.comment_once(&name, number, comment(&text, None));
            if let Err(error) = answered.await {
                tracing::warn!(number, %error, "a command on GitHub has no answer there");
            }
        });
    }
}
