//! What a person is told when their `/yunta run` leaves some of its work without a new run.
//!
//! A run that starts speaks for itself: it writes to where it was asked for. Work that did not start
//! says nothing, so the person who sent the command waits for something that does not come. It has two
//! reasons: a run already has that work, or its place refused it.
//!
//! Only somebody who can act on a run is told, because a ticket can be public and its runs belong to
//! projects a stranger does not know. The message of the daemon is never repeated, because it can hold
//! a path of its machine: the code of the error has a sentence here, and its rule goes as it is, for an
//! administrator to look it up.

use std::future::Future;

use serde::Deserialize;
use serde_json::json;
use yunta_domain::id::RunId;
use yunta_domain::ingestion::{AskedWork, WorkItemEnvelope};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    DelegatedActor, IngestionSubmitParams, IngestionSubmitResult, RefusedDestination,
};
use yunta_protocol::views::RunView;

use crate::bridge::runs_of_ticket;
use crate::http::HttpClient;
use crate::written_command::{code, run_name};

/// Who wrote a command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commander {
    pub actor: DelegatedActor,
    /// Whether the connector knows them as one of the organization's own. The daemon can know
    /// somebody the connector does not.
    pub trusted: bool,
    /// Whether they wrote to fewer people than read the answer.
    pub in_private: bool,
}

/// Submits what an event of a ticket asks for. When a comment asked, `commander` wrote it, and
/// `answer` posts on the ticket what they are told of the work that has no new run.
///
/// The error is the one a webhook answers with. A place refused for a reason that passes makes it
/// `Unavailable`, also when another place started: whoever sent the event sends it again, and the
/// daemon knows what it started for it.
pub async fn submit_from_ticket<Posted>(
    client: &HttpClient,
    envelope: WorkItemEnvelope,
    commander: Option<Commander>,
    answer: impl FnOnce(String) -> Posted,
) -> Result<IngestionSubmitResult, ProtocolError>
where
    Posted: Future<Output = Result<(), ProtocolError>>,
{
    let (asked, ticket) = (envelope.asked.clone(), envelope.fingerprint.clone());
    let submission = IngestionSubmitParams {
        envelope,
        cooldown_ms: None,
    };
    let submitted = client.call("ingestion.submit", &submission).await;
    let Some(mut not_started) = NotStarted::of(asked.as_ref(), &submitted) else {
        return submitted;
    };
    let in_private = commander.as_ref().is_some_and(|person| person.in_private);
    if let Some(asked) = asked.as_ref().filter(|_| in_private) {
        not_started.leave_out(asked);
    }
    let told = match commander {
        Some(commander) => match not_started.answer_to(&commander, client, &ticket).await {
            Ok(Some(text)) => answer(text).await,
            Ok(None) => Ok(()),
            Err(error) => Err(error),
        },
        None => Ok(()),
    };
    if let Some(error) = not_started.to_send_again() {
        return Err(error);
    }
    let submitted = submitted?;
    told.map(|()| submitted)
}

/// The work an event asked for that has no new run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotStarted {
    /// The runs that already had it.
    joined: Vec<RunId>,
    refused: Vec<Refusal>,
}

/// A place that has no run, as far as its connector can name it, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Refusal {
    project: Option<String>,
    workflow: Option<String>,
    code: ErrorCode,
    rule: Option<String>,
}

impl Refusal {
    fn of(project: Option<String>, workflow: Option<String>, error: &ProtocolError) -> Self {
        Self {
            project,
            workflow,
            code: error.code,
            rule: error.rule.clone(),
        }
    }

    /// Whether the same request can start it later, with nothing changed by a person.
    fn passes(&self) -> bool {
        match self.code {
            ErrorCode::Unavailable | ErrorCode::Internal => true,
            // Too many runs are at work or started just now, and that ends by itself.
            ErrorCode::Refused => {
                matches!(self.rule.as_deref(), Some("parallel_runs" | "rate_limited"))
            }
            _ => false,
        }
    }

    fn text(&self) -> String {
        let place = match (&self.workflow, &self.project) {
            (Some(workflow), Some(project)) => format!(
                "Workflow {} did not start in project {}.",
                code(workflow),
                code(project)
            ),
            (Some(workflow), None) => format!("Workflow {} did not start.", code(workflow)),
            (None, Some(project)) => format!("Nothing started in project {}.", code(project)),
            (None, None) => "Nothing started.".to_owned(),
        };
        let later = "Yunta cannot take it now. If nothing starts in a few minutes, send your command again.";
        let reason = match self.code {
            ErrorCode::Invalid => "The command or the setup of the project is not valid.",
            ErrorCode::NotFound => "There is no such project or workflow.",
            ErrorCode::Conflict => "Something changed at the same time. Send your command again.",
            ErrorCode::Refused if self.passes() => later,
            ErrorCode::Refused => "The project or the organization does not allow it.",
            ErrorCode::Forbidden => "You or this connector cannot start work there.",
            ErrorCode::Unauthenticated => "Yunta does not know this connector.",
            ErrorCode::Incompatible => "Yunta and this connector do not understand each other.",
            ErrorCode::Unavailable | ErrorCode::Internal => later,
        };
        let rule = self.rule.as_deref();
        let rule = rule.map_or_else(String::new, |rule| format!(" Rule: {}.", code(rule)));
        format!("{place} {reason}{rule}")
    }
}

impl NotStarted {
    /// What `outcome` leaves without a new run. `None` when nothing is.
    ///
    /// An error about one place does not say which, so the place is called what the command `asked`
    /// for, and a part it left out is not named.
    #[must_use]
    pub fn of(
        asked: Option<&AskedWork>,
        outcome: &Result<IngestionSubmitResult, ProtocolError>,
    ) -> Option<Self> {
        let named = |refused: &[RefusedDestination]| {
            let refused = refused.iter();
            refused
                .map(|one| {
                    let (project, workflow) = (one.project.clone(), one.workflow.clone());
                    Refusal::of(Some(project), Some(workflow), &one.error)
                })
                .collect()
        };
        let (joined, refused) = match outcome {
            Ok(answer) => {
                let joined = answer.runs.iter().filter(|run| !run.started);
                let joined = joined.map(|run| run.run_id.clone()).collect();
                (joined, named(&answer.refused))
            }
            Err(error) => {
                let several = error.data.get("refused");
                let several = several.and_then(|all| Vec::deserialize(all).ok());
                let refused = several.map_or_else(
                    || {
                        let asked = asked.cloned().unwrap_or_default();
                        vec![Refusal::of(asked.project, asked.workflow, error)]
                    },
                    |several: Vec<RefusedDestination>| named(&several),
                );
                (Vec::new(), refused)
            }
        };
        let some = !joined.is_empty() || !refused.is_empty();
        some.then_some(Self { joined, refused })
    }

    /// Leaves out the names that somebody `asked` for in private.
    fn leave_out(&mut self, asked: &AskedWork) {
        for Refusal {
            project, workflow, ..
        } in &mut self.refused
        {
            project.take_if(|name| asked.project.as_ref() == Some(name));
            workflow.take_if(|name| asked.workflow.as_ref() == Some(name));
        }
    }

    /// The error that has an event sent again, when a place was refused for a reason that passes.
    fn to_send_again(&self) -> Option<ProtocolError> {
        let passes = self.refused.iter().find(|refused| refused.passes())?;
        Some(ProtocolError::new(
            ErrorCode::Unavailable,
            passes.rule.as_deref(),
            "Some of the work did not start. Send this delivery again.",
        ))
    }

    /// What `commander` is told about the work of `ticket`, a fingerprint. `None` when they are not
    /// somebody to tell, or when the server has workspaces, whose runs belong to teams.
    pub async fn answer_to(
        &self,
        commander: &Commander,
        client: &HttpClient,
        ticket: &str,
    ) -> Result<Option<String>, ProtocolError> {
        if client.call("workspace.enabled", &json!({})).await? {
            return Ok(None);
        }
        let person = Some(commander.actor.clone());
        let (runs, can_act) = match runs_of_ticket(client, ticket.to_owned(), person).await {
            Ok(runs) => (runs, true),
            Err(error) if error.code == ErrorCode::Forbidden => {
                if !commander.trusted {
                    return Ok(None);
                }
                let runs = runs_of_ticket(client, ticket.to_owned(), None).await?;
                (runs, false)
            }
            Err(error) => return Err(error),
        };
        let joined = runs.iter().filter(|run| self.joined.contains(&run.id));
        let joined = joined.map(|run| already_there(run, can_act));
        let answer: Vec<_> = joined
            .chain(self.refused.iter().map(Refusal::text))
            .collect();
        Ok((!answer.is_empty()).then(|| answer.join("\n\n")))
    }

    /// One paragraph for each place that did not start.
    #[must_use]
    pub fn refusals(&self) -> String {
        let refused: Vec<_> = self.refused.iter().map(Refusal::text).collect();
        refused.join("\n\n")
    }
}

/// What `run`, which already had the work, keeps from starting, and how to start again when the
/// person who asked `can_act` on it.
fn already_there(run: &RunView, can_act: bool) -> String {
    let (name, state) = (run_name(run), run.status.as_str());
    if run.status.is_final() {
        // It ended after the daemon gave it the command.
        return format!("Run {name} had this work and is {state} by now, so nothing new started. Send your command again to start a new run.");
    }
    let again = if can_act {
        let close = code(&format!("/yunta --run {} close", run.id.short_id()));
        format!("To start again, close that run with {close} and send your command again.")
    } else {
        "To start again, somebody who can act on that run closes it in Yunta first.".into()
    };
    format!("Run {name} already has this work and is {state}, so nothing new started. {again}")
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::written_command::tests::runs;
    use serde_json::Value;
    use yunta_domain::event::RunStatus;

    /// Each place that was refused is told apart with its own reason, without the message of the
    /// daemon, and one reason that passes has the event sent again.
    /// Reached by: `crates/server/src/dispatch/ingestion.rs`
    #[test]
    fn every_refused_place_is_told_with_its_reason() {
        let refused = |project: &str, code, rule: &str| {
            let error = ProtocolError::new(code, Some(rule), "at /Users/alice/shop/.yunta");
            json!({"project": project, "workspace": null, "workflow": "fix", "error": error})
        };
        let mobile = refused("mobile", ErrorCode::NotFound, "unknown_workflow");
        let shop = refused("shop", ErrorCode::Unavailable, "draining");
        let all = |refused: &[&Value]| {
            let error = ProtocolError::new(ErrorCode::NotFound, None, "at /Users/alice/shop");
            Err(error.with_data(json!({ "refused": refused })))
        };
        let of_mobile = "Workflow `fix` did not start in project `mobile`. \
             There is no such project or workflow. Rule: `unknown_workflow`.";
        let of_shop = "Workflow `fix` did not start in project `shop`. Yunta cannot take it now. \
             If nothing starts in a few minutes, send your command again. Rule: `draining`.";

        let some: IngestionSubmitResult =
            serde_json::from_value(json!({"runs": [], "refused": [mobile]})).unwrap();
        let some = NotStarted::of(None, &Ok(some)).unwrap();
        assert_eq!(some.refusals(), of_mobile);
        assert_eq!(some.to_send_again(), None);

        let both = NotStarted::of(None, &all(&[&mobile, &shop])).unwrap();
        assert_eq!(both.refusals(), format!("{of_mobile}\n\n{of_shop}"));
        let again = both.to_send_again().unwrap();
        assert_eq!(again.code, ErrorCode::Unavailable);
        assert_eq!(again.rule.as_deref(), Some("draining"));

        for (rule, comes_again) in [
            ("parallel_runs", true),
            ("rate_limited", true),
            ("policy_denied", false),
        ] {
            let one = refused("shop", ErrorCode::Refused, rule);
            let one = NotStarted::of(None, &all(&[&one])).unwrap();
            assert_eq!(one.to_send_again().is_some(), comes_again, "{rule}");
        }

        assert_eq!(
            NotStarted::of(None, &Ok(IngestionSubmitResult::default())),
            None
        );
    }

    /// A run that ended after it was given a command is not one to close: the same command starts
    /// another.
    #[test]
    fn a_run_that_is_over_by_now_is_not_one_to_close() {
        let over = runs(&[("shop", RunStatus::Finished, &[])]).remove(0);
        let name = run_name(&over);
        for can_act in [true, false] {
            assert_eq!(
                already_there(&over, can_act),
                format!("Run {name} had this work and is finished by now, so nothing new started. Send your command again to start a new run.")
            );
        }
    }
}
