//! A command applied to its run, with the decision or the agent it goes to when its writer names
//! none.
//!
//! All of it is asked for the person, so they learn of the run only what they may see. When several
//! decisions or agents fit, nothing is sent and the refusal lists them: an answer to the wrong one
//! would look like a good one.

use std::collections::BTreeMap;

use serde::Serialize;
use yunta_domain::id::{DecisionId, RunId, SessionId};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{
    DecisionNoteParams, DecisionResolveParams, DecisionResolveResult, DecisionSubmission,
    ResumeSubmission, RunGrantParams, RunGrantResult, RunIdParams, RunResumeParams,
    RunResumeResult, SessionMessageParams,
};
use yunta_protocol::views::{RunView, SessionView};
use yunta_render::plan::Applied;

use crate::command::BridgeCommand;
use crate::connection::Person;
use crate::refusal::status_is_private;

impl Person {
    /// Applies `command` of theirs to `run`, and uses up the delivery that brought it. The answer is
    /// what there is to tell of it, as [`lines_after_command`] writes it.
    ///
    /// It does not wait for what the run does next, which comes as events: a tool gives its bridge
    /// seconds to answer, and a run takes minutes.
    ///
    /// [`lines_after_command`]: yunta_render::plan::lines_after_command
    pub async fn apply(
        &self,
        run: &RunId,
        command: BridgeCommand,
    ) -> Result<Applied, ProtocolError> {
        let run_id = run.clone();
        match command {
            BridgeCommand::Run(_) => Err(ProtocolError::invalid(
                "run_command_requires_ingestion",
                "`/yunta run` starts a new run and cannot target an existing run.",
            )
            .with_fix("Send `/yunta run` without targeting an existing run.")),
            BridgeCommand::Status => Err(status_is_private()),
            BridgeCommand::Decide {
                option,
                text,
                decision,
                model,
            } => {
                let answer = DecisionResolveParams {
                    run_id,
                    decision_id: self.open_decision(run, decision).await?,
                    option,
                    text,
                    answers: BTreeMap::new(),
                    notes: Vec::new(),
                    model,
                    expected_revision: None,
                    outside_plan: None,
                };
                self.decide(answer).await
            }
            BridgeCommand::Note {
                part,
                passage,
                text,
                decision,
            } => {
                let note = DecisionNoteParams {
                    run_id,
                    decision_id: self.open_decision(run, decision).await?,
                    part,
                    passage,
                    text,
                };
                self.send("decision.note", &note).await
            }
            BridgeCommand::Say {
                message,
                interrupt,
                session,
            } => {
                let said = SessionMessageParams {
                    run_id,
                    session_id: self.agent_at_work(run, session.as_deref()).await?,
                    message,
                    idempotency_key: None,
                };
                let method = if interrupt {
                    "session.interrupt"
                } else {
                    "session.steer"
                };
                self.send(method, &said).await
            }
            BridgeCommand::Stop => self.send("run.stop", &RunIdParams { run_id }).await,
            BridgeCommand::Close => self.send("run.close", &RunIdParams { run_id }).await,
            BridgeCommand::Resume {
                agent_profile,
                model,
            } => {
                let resume = ResumeSubmission {
                    resume: RunResumeParams {
                        run_id,
                        grant: None,
                        agent_profile_override: agent_profile,
                        model,
                    },
                    return_after_commit: true,
                };
                let RunResumeResult {
                    model, warnings, ..
                } = self.call("run.resume", &resume).await?;
                Ok(Applied {
                    model,
                    warnings,
                    ..Applied::default()
                })
            }
            BridgeCommand::Grant { amount, cap, node } => {
                let grant = RunGrantParams {
                    run_id,
                    cap,
                    amount,
                    node,
                };
                let RunGrantResult { granted, .. } = self.call("run.grant", &grant).await?;
                Ok(Applied {
                    granted: Some(granted),
                    ..Applied::default()
                })
            }
        }
    }

    /// Gives `answer` of theirs to its decision, as [`apply`](Self::apply) does with a command. For
    /// a tool that has more than a command to answer with, such as buttons.
    pub async fn decide(&self, answer: DecisionResolveParams) -> Result<Applied, ProtocolError> {
        let submission = DecisionSubmission {
            return_after_commit: true,
            ..DecisionSubmission::scoped(answer)
        };
        let DecisionResolveResult {
            rebound,
            granted,
            picked: model,
            warnings,
            ..
        } = self.call("decision.resolve", &submission).await?;
        Ok(Applied {
            rebound,
            granted,
            model,
            warnings,
        })
    }

    /// The decision of `run` that something of theirs is for: the one `named`, or the only one that
    /// is open.
    pub async fn open_decision(
        &self,
        run: &RunId,
        named: Option<DecisionId>,
    ) -> Result<DecisionId, ProtocolError> {
        if let Some(named) = named {
            return Ok(named);
        }
        let of_run = self.run(run).await?.decisions.into_iter();
        let open: Vec<_> = of_run
            .filter(|held| held.asks_person())
            .map(|held| held.id)
            .collect();
        match open.as_slice() {
            [only] => Ok(only.clone()),
            [] => Err(ProtocolError::invalid(
                "no_open_decision",
                format!("Run `{run}` has no open decision."),
            )),
            several => {
                let listed: Vec<_> = several.iter().map(DecisionId::as_str).collect();
                Err(ProtocolError::invalid(
                    "ambiguous_decision",
                    format!(
                        "Run `{run}` has several open decisions: {}.",
                        listed.join(", ")
                    ),
                )
                .with_fix("Name one decision with `--decision <id>`."))
            }
        }
    }

    /// The agent at work in `run` that a message of theirs goes to: the one `named`, by its session
    /// or its node, or the only one. `None` when none is at work and none is named, and the server
    /// says what becomes of the message.
    async fn agent_at_work(
        &self,
        run: &RunId,
        named: Option<&str>,
    ) -> Result<Option<SessionId>, ProtocolError> {
        let of_run = self.run(run).await?.sessions.into_iter();
        let at_work: Vec<_> = of_run.filter(|session| session.active).collect();
        let is_named = |session: &&SessionView| {
            named.is_none_or(|named| [session.id.as_str(), session.node.as_str()].contains(&named))
        };
        let fitting: Vec<_> = at_work.iter().filter(is_named).collect();
        let listed = |sessions: &mut dyn Iterator<Item = &SessionView>| {
            let each = sessions.map(|session| format!("{} ({})", session.node, session.id));
            each.collect::<Vec<_>>().join(", ")
        };
        match (fitting.as_slice(), named) {
            ([only], _) => Ok(Some(only.id.clone())),
            ([], None) => Ok(None),
            ([], Some(named)) => Err(ProtocolError::invalid(
                "unknown_session",
                if at_work.is_empty() {
                    format!("No agent is currently at work in run `{run}`.")
                } else {
                    format!("No agent at work in run `{run}` matches `{named}`.")
                },
            )
            .with_fix(if at_work.is_empty() {
                "Wait for a step to start or inspect the run in Yunta.".to_owned()
            } else {
                format!(
                    "Name an active session with `--session`: {}.",
                    listed(&mut at_work.iter())
                )
            })),
            (several, _) => Err(ProtocolError::invalid(
                "ambiguous_session",
                format!("Several agents are at work in run `{run}`."),
            )
            .with_fix(format!(
                "Name one with `--session`: {}.",
                listed(&mut several.iter().copied())
            ))),
        }
    }

    async fn run(&self, run: &RunId) -> Result<RunView, ProtocolError> {
        let run_id = run.clone();
        self.call("run.get", &RunIdParams { run_id }).await
    }

    /// Calls a `method` whose answer has nothing to tell.
    async fn send(
        &self,
        method: &str,
        params: &(impl Serialize + Sync),
    ) -> Result<Applied, ProtocolError> {
        let _: serde_json::Value = self.call(method, params).await?;
        Ok(Applied::default())
    }
}
