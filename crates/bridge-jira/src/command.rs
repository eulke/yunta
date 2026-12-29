//! The `/yunta` command of a comment, and what its writer is answered on the same issue.
//!
//! A command gets one comment at most: what it applied, why it did nothing, or a question when
//! several runs or places fit it. Jira is answered first, because a limit of its own can hold a
//! comment for a minute. By then the command is settled, so a comment that Jira does not take is
//! only logged.
//!
//! Everybody who sees an issue reads the answer, and not everybody reads the comment it is for: Jira
//! shows one to a group alone, and a service desk to its own people. The answer to such a comment
//! holds nothing of what it says.

use std::sync::Arc;

use serde_json::{json, Value};
use yunta_bridge::command::BridgeCommand;
use yunta_bridge::domain::ingestion::AskedWork;
use yunta_bridge::protocol::error::{rule, ErrorCode, ProtocolError};
use yunta_bridge::protocol::methods::IngestionSubmitResult;
use yunta_bridge::refusal::{refusal_in_words, runs_of_teams, status_is_private, Commander};
use yunta_bridge::render::plan::{lines_after_command, Applied};
use yunta_bridge::written_command::{
    asks_for_a_run, code_items, RunChoice, RunQuestion, WrittenCommand,
};

use crate::adf::markdown_to_adf;
use crate::api::{CommentCause, JiraApiClient};
use crate::event::JiraWebhookEvent;
use crate::issue::Issue;
use crate::Jira;

/// What stands for a command in its refusal when more people read the issue than the command.
const RESTRICTED_COMMAND: &str = "a command that not everybody here can read";

/// A command that somebody wrote in a comment.
pub(crate) struct CommentCommand<'a> {
    pub(crate) issue: &'a Issue,
    /// What brings the comment.
    pub(crate) event: &'a JiraWebhookEvent,
    /// The line of the comment that gives it.
    pub(crate) written: &'a str,
    pub(crate) by: Commander,
}

/// What a command that is not refused came to.
enum Relayed {
    /// `/yunta run` asked for runs.
    Submitted(IngestionSubmitResult),
    /// It does not say which of several runs it is for, so it went to none.
    Asked(RunQuestion),
    Ran {
        verb: &'static str,
        applied: Applied,
    },
}

impl CommentCommand<'_> {
    /// What became of `command`, this one or a part of it, as a comment tells it: each line as code.
    /// Empty when there is nothing to tell. What a command changed and why it is refused can repeat
    /// words of it, so a restricted one keeps them out too.
    fn outcome_text(&self, command: &str, outcome: Result<&Applied, &ProtocolError>) -> String {
        let is_restricted = self.event.comment_is_restricted;
        let lines = match outcome {
            Err(refused) if is_restricted => {
                let refused = ProtocolError::new(
                    refused.code,
                    refused.rule.as_deref(),
                    "This command could not be run.",
                )
                .with_fix("Open it in Yunta to read why, because the reason can repeat it.");
                lines_after_command(RESTRICTED_COMMAND, Err(&refused))
            }
            Ok(applied) if is_restricted && *applied != Applied::default() => vec![
                format!("Applied {RESTRICTED_COMMAND}"),
                "Open the run in Yunta to read what it changed".into(),
            ],
            outcome => lines_after_command(command, outcome),
        };
        code_items(&lines).trim_end().to_owned()
    }

    fn refusal(&self, command: &str, why: &ProtocolError) -> String {
        self.outcome_text(command, Err(why))
    }
}

impl Jira {
    /// Does what `command` asks for, and has it answered. Gives what Jira is answered.
    pub(crate) async fn obey(
        self: &Arc<Self>,
        command: &CommentCommand<'_>,
    ) -> Result<Value, ProtocolError> {
        match self.relay(command).await {
            Ok(Relayed::Submitted(ingested)) => Ok(json!({ "ok": true, "ingested": ingested })),
            Ok(Relayed::Asked(question)) => {
                self.answer_later(command, question.text);
                Ok(json!({ "ok": true, "relayed": false, "reason": question.reason }))
            }
            Ok(Relayed::Ran { verb, applied }) => {
                let told = command.outcome_text(command.written, Ok(&applied));
                self.answer_later(command, told);
                Ok(json!({ "ok": true, "relayed": verb }))
            }
            Err(refused) => {
                let refused = command.by.refusal_to_tell(refused).await?;
                let refusal = |part: &str, why: &ProtocolError| command.refusal(part, why);
                let told = refusal_in_words(command.written, &refused, refusal);
                self.answer_later(command, told);
                Ok(json!({ "ok": true, "refused": refused }))
            }
        }
    }

    async fn relay(&self, command: &CommentCommand<'_>) -> Result<Relayed, ProtocolError> {
        let CommentCommand {
            issue, event, by, ..
        } = command;
        let mut written = WrittenCommand::read(command.written)?;
        if let BridgeCommand::Run(asked) = written.command {
            return Ok(Relayed::Submitted(self.submit(command, asked).await?));
        }
        if written.command == BridgeCommand::Status {
            return Err(status_is_private());
        }
        if self.bridge.has_workspaces().await? {
            return Err(runs_of_teams());
        }
        // A relay that signs its own payload can name the decision and the run beside the comment,
        // also a run that no issue started. What the person wrote goes before it.
        if let BridgeCommand::Decide { decision, .. } | BridgeCommand::Note { decision, .. } =
            &mut written.command
        {
            if decision.is_none() {
                decision.clone_from(&event.decision_id);
            }
        }
        if event.comment_is_restricted {
            written = written.in_private();
        }
        let named = event.run_id.clone().filter(|_| written.run.is_none());
        let choice = match named {
            Some(named) => RunChoice::Run(named),
            None => {
                let known_by = [self.bridge.reference(issue)];
                let choice = by.person.choose_run(&written, known_by).await?;
                choice.ok_or_else(|| {
                    ProtocolError::new(
                        ErrorCode::NotFound,
                        Some(rule::RUN_NOT_FOUND),
                        format!("No Yunta run belongs to Jira issue `{}`.", issue.key()),
                    )
                    .with_fix("Start a run with `/yunta run` or name a run with `--run <id>`.")
                })?
            }
        };
        match choice {
            RunChoice::Ask(question) => Ok(Relayed::Asked(question)),
            RunChoice::Run(run_id) => {
                let verb = bridge_command_verb(&written.command);
                let applied = by.person.apply(&run_id, written.command).await?;
                Ok(Relayed::Ran { verb, applied })
            }
        }
    }

    /// Submits the work that `command` asks for, and answers it with the part that has no new run.
    async fn submit(
        &self,
        command: &CommentCommand<'_>,
        asked: AskedWork,
    ) -> Result<IngestionSubmitResult, ProtocolError> {
        let envelope = self.work_item(command.issue, command.event, Some(asked), None);
        let _waits = self.requests.begin(command.issue.key());
        let Some(api) = &self.api else {
            // Nobody is told, so what cannot start now has to come again by itself.
            return self.bridge.submit_event(envelope).await;
        };
        let refusal = |part: &str, why: &ProtocolError| command.refusal(part, why);
        let answer = |text: String| async move {
            let CommentCommand { issue, event, .. } = command;
            let delivery = &event.webhook_event_id;
            self.answer(api, issue.key(), delivery, true, &text).await
        };
        command.by.submit(envelope, refusal, answer).await
    }

    /// Comments `text` on `issue` as the answer to the command of `delivery`, unless it has one. One
    /// that `can_come_again` is also looked for on the issue: somebody Yunta does not know can ask
    /// for a run, and nothing spends their delivery. When Jira cannot say, `text` goes there: two
    /// answers are better than none.
    async fn answer(
        &self,
        api: &JiraApiClient,
        issue: &str,
        delivery: &str,
        can_come_again: bool,
        text: &str,
    ) -> Result<(), ProtocolError> {
        let cause = CommentCause::Command { delivery };
        let answered = async {
            if can_come_again {
                let is_there = api.has_delivery_comment(issue, cause).await;
                if is_there.unwrap_or(false) {
                    return Ok(());
                }
            }
            api.post_comment(issue, &markdown_to_adf(text), cause).await
        };
        let name = format!("comment/answer/{delivery}");
        self.deliveries.once(&name, answered).await
    }

    /// Answers `command` with `text`, when it says something, after Jira has its own answer.
    fn answer_later(self: &Arc<Self>, command: &CommentCommand<'_>, text: String) {
        let Some(api) = self.api.clone().filter(|_| !text.is_empty()) else {
            return;
        };
        let jira = Arc::clone(self);
        let issue = command.issue.key().to_owned();
        let delivery = command.event.webhook_event_id.clone();
        let can_come_again = asks_for_a_run(command.written);
        tokio::spawn(async move {
            let answered = jira.answer(&api, &issue, &delivery, can_come_again, &text);
            if let Err(error) = answered.await {
                tracing::warn!(%issue, %delivery, %error, "a command in Jira has no answer there");
            }
        });
    }
}

const fn bridge_command_verb(command: &BridgeCommand) -> &'static str {
    match command {
        BridgeCommand::Run(_) => "run",
        BridgeCommand::Status => "status",
        BridgeCommand::Say { .. } => "say",
        BridgeCommand::Decide { .. } => "decide",
        BridgeCommand::Note { .. } => "note",
        BridgeCommand::Stop => "stop",
        BridgeCommand::Resume { .. } => "resume",
        BridgeCommand::Close => "close",
        BridgeCommand::Grant { .. } => "grant",
    }
}
