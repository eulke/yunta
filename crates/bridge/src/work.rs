//! Work a bridge brings to Yunta, and what the person who asked for it is told of the part that has
//! no new run.
//!
//! A run that starts speaks for itself: its bridge writes to where it was asked for. Work that did
//! not start says nothing, so the person who sent the command waits for something that does not
//! come. It has two reasons: a run already has that work, or its place refused it while another
//! place took its own. A command that every place refused is an error, like the refusal of any other
//! command: [`Commander::refusal_to_tell`] says whether it is told, and [`refusal_in_words`] says it.
//!
//! Only somebody who can act on a run is told, or somebody the bridge vouches for, because an item
//! can be public and its runs belong to projects a stranger does not know.
//!
//! [`refusal_in_words`]: crate::refusal::refusal_in_words

use std::fmt;
use std::future::Future;

use yunta_domain::ingestion::{
    ContentTrust, WorkItemEnvelope, WorkItemPayload, WorkItemTarget, WorkItemTriggerActor,
};
use yunta_domain::mark::Answerer;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{IngestionSubmitParams, IngestionSubmitResult};
use yunta_protocol::views::RunView;

use crate::connection::Bridge;
use crate::refusal::{in_each_place, or_unavailable, Commander};
use crate::written_command::{code, run_name};

/// What runs on a server without workspaces when nobody says a workflow. It finds a failure before
/// it mends anything, so it does the least harm when it is not what somebody meant.
const DEFAULT_WORKFLOW: &str = "yunta/bugfix-repro";

/// Where the work of a bridge goes when neither a person nor a rule of the server says.
///
/// It takes nothing from the rules and narrows nothing. A bridge that may reach one project alone
/// has a token that is bound to it.
#[derive(Debug, Clone, Default, PartialEq, Eq, clap::Args)]
pub struct DefaultPlace {
    /// Project of the work that no rule of the server sends anywhere.
    #[arg(long, value_name = "PROJECT")]
    pub project: Option<String>,
    /// Workflow that runs when neither a person nor a rule names one.
    #[arg(long, value_name = "WORKFLOW")]
    pub workflow: Option<String>,
}

impl Bridge {
    /// `thing`, an item as this bridge names it, as work for the server: `payload` is the item as
    /// it is now, and `event` names what brings it, so the same event brings it once. An event
    /// without a name is another one each time.
    ///
    /// Nobody brings it and nobody vouches for its words until the bridge says so in the envelope,
    /// beside what a command asked for and how the item was before an edit.
    #[must_use]
    pub fn work_item(
        &self,
        thing: impl fmt::Display,
        event: Option<&str>,
        place: &DefaultPlace,
        payload: WorkItemPayload,
    ) -> WorkItemEnvelope {
        let fingerprint = self.reference(&thing);
        WorkItemEnvelope {
            source: self.source(),
            external_id: thing.to_string(),
            idempotency_key: event
                .map(|event| format!("{fingerprint}:{event}"))
                .unwrap_or_default(),
            fingerprint,
            target: WorkItemTarget {
                project_id: place.project.clone().unwrap_or_default(),
                workflow: place.workflow.clone().unwrap_or_default(),
                ..WorkItemTarget::default()
            },
            trigger_actor: WorkItemTriggerActor::default(),
            content_trust: ContentTrust::ExternalUntrusted,
            payload,
            asked: None,
            before: None,
        }
    }

    /// Asks the server for the runs of `envelope`. The error is that no place has one.
    pub async fn submit(
        &self,
        mut envelope: WorkItemEnvelope,
    ) -> Result<IngestionSubmitResult, ProtocolError> {
        let workflow = &mut envelope.target.workflow;
        if workflow.trim().is_empty() && !self.has_workspaces().await? {
            workflow.replace_range(.., DEFAULT_WORKFLOW);
        }
        let submission = IngestionSubmitParams {
            envelope,
            cooldown_ms: None,
        };
        self.call("ingestion.submit", &submission).await
    }

    /// Submits what an event of an item brings when nobody waits for an answer, as when a label is
    /// added.
    ///
    /// The error is the one the tool is answered with. A place that refused its work for a reason
    /// that passes makes it `unavailable`, also when another place started: the tool sends the event
    /// again, and the server knows what it started for it.
    pub async fn submit_event(
        &self,
        envelope: WorkItemEnvelope,
    ) -> Result<IngestionSubmitResult, ProtocolError> {
        let answer = self.submit(envelope).await.map_err(or_unavailable)?;
        match to_send_again(&answer, false) {
            Some(error) => Err(error),
            None => Ok(answer),
        }
    }
}

impl Commander {
    /// Submits the `/yunta run` that they wrote on an item. `post` puts on the item what they are
    /// told of the work that has no new run, with a place that refused it in the words of `refused`,
    /// which writes a command and why it is refused.
    ///
    /// The error is the one of [`Bridge::submit_event`], or the refusal of all of the work, which is
    /// still to be told.
    pub async fn submit<Posted>(
        &self,
        envelope: WorkItemEnvelope,
        refused: impl Fn(&str, &ProtocolError) -> String,
        post: impl FnOnce(String) -> Posted,
    ) -> Result<IngestionSubmitResult, ProtocolError>
    where
        Posted: Future<Output = Result<(), ProtocolError>>,
    {
        let item = envelope.fingerprint.clone();
        let asked = envelope.asked.as_ref();
        let words = asked.and_then(|asked| asked.words.clone());
        let answer = self.person.bridge().submit(envelope).await?;
        let rest = self.rest_of(&item, words.as_deref(), &answer, refused);
        let rest = rest.await;
        let is_told = matches!(rest, Ok(Some(_)));
        let posted = match rest {
            Ok(Some(rest)) => post(rest).await,
            Ok(None) => Ok(()),
            Err(error) => Err(error),
        };
        if let Some(error) = to_send_again(&answer, is_told) {
            return Err(error);
        }
        // Whatever kept the words from the item, it is no refusal of the command.
        posted
            .map(|()| answer)
            .map_err(|error| error.with_code(ErrorCode::Unavailable))
    }

    /// What they are told of the work of `item`, a reference, that `answer` leaves without a new
    /// run, in Markdown and in the words of `refused` for each place that refused it. `asked` is
    /// what they wrote for the run to work from. `None` when all of it started, when they are not
    /// somebody to tell, or when the server has workspaces, whose runs belong to teams.
    pub async fn rest_of(
        &self,
        item: &str,
        asked: Option<&str>,
        answer: &IngestionSubmitResult,
        refused: impl Fn(&str, &ProtocolError) -> String,
    ) -> Result<Option<String>, ProtocolError> {
        let bridge = self.person.bridge();
        let all_started = answer.refused.is_empty() && answer.runs.iter().all(|run| run.started);
        if all_started || bridge.has_workspaces().await? {
            return Ok(None);
        }
        let item = || [item.to_owned()];
        let (runs, can_act) = match self.person.runs_of(item()).await {
            Ok(runs) => (runs, true),
            Err(unknown) if unknown.code == ErrorCode::Forbidden => {
                if !self.vouched {
                    return Ok(None);
                }
                (bridge.runs_of(item()).await?, false)
            }
            Err(error) => return Err(error),
        };
        let rest = without_a_new_run(answer, &runs, can_act, asked, refused);
        Ok(Some(rest).filter(|rest| !rest.is_empty()))
    }
}

/// A paragraph for each of the `runs` that had the work already, and then the places that refused it.
fn without_a_new_run(
    answer: &IngestionSubmitResult,
    runs: &[RunView],
    can_act: bool,
    asked: Option<&str>,
    refused: impl Fn(&str, &ProtocolError) -> String,
) -> String {
    let had_it = |run: &&RunView| {
        let mut joined = answer.runs.iter().filter(|joined| !joined.started);
        joined.any(|joined| joined.run_id == run.id)
    };
    let joined = runs.iter().filter(had_it);
    let joined = joined.map(|run| already_there(run, can_act));
    let refused = in_each_place(&answer.refused, asked, refused);
    let refused = Some(refused).filter(|refused| !refused.is_empty());
    let paragraphs: Vec<_> = joined.chain(refused).collect();
    paragraphs.join("\n\n")
}

/// The error that has an event sent again, when a place that `answer` leaves without a run could not
/// take its work now. Too many runs at work is also one, unless the person who asked was `told`:
/// then they send it again when they want.
fn to_send_again(answer: &IngestionSubmitResult, told: bool) -> Option<ProtocolError> {
    let refused = answer.refused.iter().map(|place| place.error.clone());
    let refused = refused.map(|error| if told { error } else { or_unavailable(error) });
    let mut again =
        refused.filter(|error| matches!(error.code, ErrorCode::Unavailable | ErrorCode::Internal));
    again.next().map(|error| {
        let rule = error.rule.as_deref();
        ProtocolError::new(
            ErrorCode::Unavailable,
            rule,
            "Some of the work did not start.",
        )
        .with_fix("Send this delivery again.")
    })
}

/// What `run`, which already had the work, keeps from starting, and how to start again when the
/// person who asked `can_act` on it.
fn already_there(run: &RunView, can_act: bool) -> String {
    let name = run_name(run);
    let state = Answerer::Unknown.word_of(&run.status);
    if run.status.is_final() {
        // It ended after the server gave it the command.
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
    use crate::refusal::refusal_in_words;
    use crate::written_command::tests::runs;
    use serde_json::json;
    use yunta_domain::event::RunStatus;

    fn answer(
        runs: &[(&RunView, bool)],
        refused: &[(&str, ProtocolError)],
    ) -> IngestionSubmitResult {
        let runs = runs.iter().map(|(run, started)| {
            json!({
                "run_id": run.id, "project": run.project, "workflow": run.workflow,
                "started": started, "occurrence_count": 1, "gated_untrusted": false,
                "effective_level": "full_evidence",
            })
        });
        let refused = refused.iter().map(
            |(project, error)| json!({"project": project, "workflow": "yunta/fix", "error": error}),
        );
        let (runs, refused): (Vec<_>, Vec<_>) = (runs.collect(), refused.collect());
        serde_json::from_value(json!({"runs": runs, "refused": refused})).unwrap()
    }

    /// Each place that has no new run is told apart: a run that had its work with what to do about
    /// it, and a place that refused it with the command for that place alone, which asks for the same
    /// work. What a server says of itself stays with it. A refusal of all the places says the same of
    /// each, and one that hides them says it once.
    /// Reached by: `crates/server/src/dispatch/ingestion.rs`
    #[test]
    fn every_place_without_a_new_run_is_told_with_its_reason() {
        let of_item = runs(&[
            ("shop", RunStatus::Running, &[]),
            ("api", RunStatus::Running, &[]),
            ("web", RunStatus::Running, &[]),
        ]);
        let [shop, api, _] = of_item.as_slice() else {
            panic!("three runs");
        };
        let unavailable = ProtocolError::new(
            ErrorCode::Unavailable,
            Some("draining"),
            "at /Users/alice/shop",
        );
        let answer = answer(
            &[(shop, true), (api, false)],
            &[
                ("mobile", ProtocolError::not_found("workflow", "yunta/fix")),
                ("My site", unavailable),
            ],
        );
        let refused = |command: &str, error: &ProtocolError| {
            format!(
                "{command}: {} {}",
                error.rule.as_deref().unwrap(),
                yunta_render::views::present_error(error).inline_text()
            )
        };
        let places = "/yunta run yunta/fix --project mobile 'It'\\''s #42': not_found workflow `yunta/fix` was not found\n\
             /yunta run yunta/fix --project 'My site' 'It'\\''s #42': draining Yunta cannot take it \
             now. If nothing starts in a few minutes, send this command.";
        assert_eq!(
            without_a_new_run(&answer, &of_item, true, Some("It's #42"), refused),
            format!(
                "Run `QA0001` (`api`, `yunta/fix`) already has this work and is running, so nothing \
                 new started. To start again, close that run with `/yunta --run QA0001 close` and \
                 send your command again.\n\n{places}"
            )
        );

        let everywhere = ProtocolError::not_found("workflow", "yunta/fix")
            .with_data(json!({"refused": answer.refused}));
        let command = r"/yunta run yunta/fix It\'s #42";
        assert_eq!(refusal_in_words(command, &everywhere, refused), places);
        let hidden = |_: &str, _: &ProtocolError| "a command: refused".to_owned();
        let told = refusal_in_words(command, &everywhere, hidden);
        assert_eq!(told, "a command: refused");
        let nowhere = ProtocolError::not_found("run", "QA0001");
        let told = refusal_in_words("/yunta stop", &nowhere, refused);
        assert_eq!(told, "/yunta stop: not_found run `QA0001` was not found");
    }

    /// A place that could not take its work now has the event sent again, whoever is told. One that
    /// finds too many runs at work does when nobody is told, and is settled when somebody is.
    #[test]
    fn an_event_comes_again_for_the_places_that_could_not_take_it() {
        for (code, rule, untold, told) in [
            (ErrorCode::Unavailable, "draining", true, true),
            (ErrorCode::Internal, "io", true, true),
            (ErrorCode::Refused, "parallel_runs", true, false),
            (ErrorCode::Refused, "rate_limited", true, false),
            (ErrorCode::Refused, "policy_denied", false, false),
            (ErrorCode::NotFound, "not_found", false, false),
        ] {
            let error = ProtocolError::new(code, Some(rule), "at /Users/alice/shop");
            let answer = answer(&[], &[("shop", error)]);
            for (is_told, comes_again) in [(false, untold), (true, told)] {
                let again = to_send_again(&answer, is_told);
                let expected = comes_again.then_some((ErrorCode::Unavailable, Some(rule)));
                let again = again.as_ref();
                assert_eq!(
                    again.map(|error| (error.code, error.rule.as_deref())),
                    expected,
                    "{rule}, told: {is_told}"
                );
            }
        }
        assert_eq!(to_send_again(&answer(&[], &[]), false), None);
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
