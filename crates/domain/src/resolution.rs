//! What the answer to a decision applied to its run, read back from the run's log.
//!
//! What an answer applies is not always what its decision showed: `rebind` applies the agent profile
//! definitions the configuration gives when the answer is recorded, and `grant` applies the amount
//! the person typed, as the engine read it. The engine records the answer and what it applies in
//! one batch, in this order: `decision_resolved`, then the `grant_recorded` of a cap decision
//! answered `grant`, then, for a failure decision, one `agent_profile_rebound` per agent profile when it is
//! answered `rebind` and one `model_picked` per agent profile a picked model covers when it is answered
//! `retry`.
//! [`applied`] reads that run of events after the answer and stops at the first event of another
//! kind, so every caller of `decision.resolve`, a replayed answer included, reads the same.
//!
//! Rejected alternatives: the engine answering with the values it held while it wrote them, which
//! an answer sent again no longer holds, and each client folding the log itself, which puts this
//! reading in every client.

use crate::config::AgentProfile;
use crate::event::{DecisionKind, Event, EventBody};
use crate::fold::{fold, RunState};
use crate::grant::GrantScope;
use crate::id::{AgentName, DecisionId};
use crate::model::{ModelPick, PickedModel};

/// What the answer to one decision applied to its run, as the log records it. Empty when the
/// decision is not answered or its answer applies nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Applied {
    /// The grant a cap decision's `grant` recorded.
    pub grant: Option<Grant>,
    /// The agent profile definitions a failure decision's `rebind` recorded, in the order recorded.
    pub rebound: Vec<Rebound>,
    /// The models a failure decision's `retry` goes on with, when the person picked one.
    pub picked: Vec<PickedModel>,
    /// What the person asked for when they picked it, as the answer wrote it.
    pub asked: Option<ModelPick>,
    /// What the person was told of what the answer applied, each once.
    pub warnings: Vec<String>,
}

impl Applied {
    fn told(&mut self, warnings: &[String]) {
        for warning in warnings {
            if !self.warnings.contains(warning) {
                self.warnings.push(warning.clone());
            }
        }
    }
}

/// A recorded grant: the cap it raises, at the node it names, and by how much in the cap's base
/// unit. Not a proposal: the amount is what the engine read from the person's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    pub scope: GrantScope,
    pub amount: u64,
}

/// One agent profile definition `rebind` applied, beside the definition the run had before the answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rebound {
    pub agent_profile: AgentName,
    /// Absent when the run had no definition of the agent profile.
    pub from: Option<AgentProfile>,
    pub to: AgentProfile,
}

/// What the answer to `decision` applied, read from `events`, a run's log in order: the
/// `grant_recorded`, `agent_profile_rebound` and `model_picked` events right after its
/// `decision_resolved`, up to the first event of another kind, each agent profile beside the definition
/// the run had before the answer. A grant counts only after a cap decision's `grant`, and after a
/// failure decision an agent profile counts only for its `rebind` and a model only for its `retry`: the
/// engine's conditions for writing them, so a grant `run.grant` appends right after another
/// answer is not read as that answer's.
#[must_use]
pub fn applied(events: &[Event], decision: &DecisionId) -> Applied {
    let mut kind = None;
    let mut answer = None;
    for (at, event) in events.iter().enumerate() {
        match &event.body {
            EventBody::DecisionOpened {
                decision: id,
                decision_kind,
                ..
            } if id == decision => kind = Some(*decision_kind),
            EventBody::DecisionResolved {
                decision: id,
                option,
                ..
            } if id == decision => {
                answer = Some((at, option.as_str()));
                break;
            }
            _ => {}
        }
    }
    let Some((at, option)) = answer else {
        return Applied::default();
    };
    let records_grant = kind == Some(DecisionKind::Cap) && option == "grant";
    let records_agent_profiles = kind == Some(DecisionKind::Failure) && option == "rebind";
    let records_models = kind == Some(DecisionKind::Failure) && option == "retry";
    let (before, after) = events.split_at(at);
    let mut had: Option<RunState> = None;
    let mut applied = Applied::default();
    for event in after.iter().skip(1) {
        match &event.body {
            EventBody::GrantRecorded { cap, amount, node }
                if records_grant && applied.grant.is_none() =>
            {
                applied.grant = Some(Grant {
                    scope: GrantScope::of(*cap, node.as_ref()),
                    amount: *amount,
                });
            }
            EventBody::AgentProfileRebound {
                agent_profile,
                config,
                warnings,
                ..
            } if records_agent_profiles => {
                applied.told(warnings);
                let had = had.get_or_insert_with(|| before.iter().fold(RunState::default(), fold));
                applied.rebound.push(Rebound {
                    agent_profile: agent_profile.clone(),
                    from: had.config.agent_profiles.get(agent_profile).cloned(),
                    to: config.clone(),
                });
            }
            EventBody::ModelPicked {
                pick,
                asked,
                warnings,
            } if records_models => {
                applied.told(warnings);
                applied.picked.push(pick.clone());
                applied.asked = Some(asked.clone());
            }
            _ => break,
        }
    }
    applied
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::config::RunConfig;
    use crate::event::{Actor, CapKind, DecisionResolutionHow};
    use crate::id::{
        Digest, NodePath, OptionId, ProjectId, ProviderId, RunId, Seq, Timestamp, WorkflowName,
    };

    fn agent_profile(provider: &str, model: &str) -> AgentProfile {
        AgentProfile {
            model: Some(model.into()),
            ..AgentProfile::new(ProviderId::parse(provider).unwrap())
        }
    }

    fn name(raw: &str) -> AgentName {
        AgentName::parse(raw).unwrap()
    }

    fn decision(raw: &str) -> DecisionId {
        DecisionId::parse(raw).unwrap()
    }

    /// A log built in order, one event per body, the way the engine appends it.
    struct Log(Vec<Event>);

    impl Log {
        /// A run whose `builder` agent profile is `claude / opus`.
        fn started() -> Self {
            let mut config = RunConfig::default();
            config
                .agent_profiles
                .insert(name("builder"), agent_profile("claude", "opus"));
            let mut log = Self(Vec::new());
            log.push(EventBody::RunCreated {
                project: ProjectId::example(),
                target: None,
                workflow: WorkflowName::parse("build").unwrap(),
                workflow_digest: Digest::of_bytes(b"build"),
                config: Box::new(config),
                base_sha: "a".repeat(40),
                inputs: BTreeMap::new(),
                given_gates: BTreeMap::new(),
                work_item_fingerprint: None,
                effective_level: None,
                spend_project: None,
                ask_always: false,
                agent_profile_overrides: BTreeMap::new(),
                models: Default::default(),
                merge_repair_item_id: None,
                workflow_pack: None,
                workflow_pack_digest: None,
                project_config_blob: None,
                remote_caller: false,
            });
            log
        }

        fn push(&mut self, body: EventBody) -> &mut Self {
            let seq = u64::try_from(self.0.len() + 1).unwrap();
            self.0.push(Event {
                run: RunId::example(),
                seq: Seq::new(seq).unwrap(),
                at: Timestamp::from_millis(1),
                actor: Actor::engine(),
                body,
            });
            self
        }

        fn opened(&mut self, id: &DecisionId, kind: DecisionKind) -> &mut Self {
            self.push(EventBody::DecisionOpened {
                decision: id.clone(),
                decision_kind: kind,
                node: NodePath::parse("draft").unwrap(),
                menu: Vec::new(),
                commit: None,
                expires_at: None,
                parked_session: None,
                discarded_auto: None,
                allowed_approvers: None,
                about: None,
            })
        }

        fn answered(&mut self, id: &DecisionId, option: &str) -> &mut Self {
            self.push(EventBody::DecisionResolved {
                decision: id.clone(),
                option: OptionId::parse(option).unwrap(),
                text: None,
                how: DecisionResolutionHow::Person,
                checked_revision: None,
                outside_plan: None,
            })
        }

        fn rebound(&mut self, agent_profile_name: &str, config: AgentProfile) -> &mut Self {
            self.push(EventBody::AgentProfileRebound {
                agent_profile: name(agent_profile_name),
                config,
                versions: BTreeMap::new(),
                warnings: vec![
                    "nobody lists it".to_owned(),
                    format!("{agent_profile_name} is new"),
                ],
            })
        }

        fn granted(&mut self, cap: CapKind, amount: u64) -> &mut Self {
            self.push(EventBody::GrantRecorded {
                cap,
                amount,
                node: Some(NodePath::parse("draft").unwrap()),
            })
        }

        /// What follows an answer in the engine's log: the node runs again.
        fn ran_again(&mut self) -> &mut Self {
            self.push(EventBody::NodeStarted {
                node: NodePath::parse("draft").unwrap(),
                visit: 2,
                base_commit: "a".repeat(40),
                reads: Vec::new(),
                run_changed_digest: None,
            })
        }
    }

    /// A `rebind` that applied two agent profiles reads both, each beside the definition the run had
    /// before the answer, which an earlier `rebind` set; an agent profile new to the run had none. What
    /// the person was told of both reads once. What follows the batch, another agent profile's later
    /// `rebind` included, is not read.
    #[test]
    fn a_rebind_reads_each_agent_profile_it_applied_beside_the_one_the_run_had() {
        let (first, second, third) = (
            decision("01ARZ3NDEKTSV4RRFFQ69G5FD1"),
            decision("01ARZ3NDEKTSV4RRFFQ69G5FD2"),
            decision("01ARZ3NDEKTSV4RRFFQ69G5FD3"),
        );
        let mut log = Log::started();
        log.opened(&first, DecisionKind::Failure)
            .answered(&first, "rebind")
            .rebound("builder", agent_profile("codex", "gpt-5.3-codex"))
            .ran_again()
            .opened(&second, DecisionKind::Failure)
            .answered(&second, "rebind")
            .rebound("builder", agent_profile("antigravity", "gemini-4-neon"))
            .rebound("spare", agent_profile("claude", "sonnet"))
            .ran_again()
            .opened(&third, DecisionKind::Failure)
            .answered(&third, "rebind")
            .rebound("builder", agent_profile("claude", "opus"));

        assert_eq!(
            applied(&log.0, &second),
            Applied {
                rebound: vec![
                    Rebound {
                        agent_profile: name("builder"),
                        from: Some(agent_profile("codex", "gpt-5.3-codex")),
                        to: agent_profile("antigravity", "gemini-4-neon"),
                    },
                    Rebound {
                        agent_profile: name("spare"),
                        from: None,
                        to: agent_profile("claude", "sonnet"),
                    },
                ],
                warnings: vec![
                    "nobody lists it".to_owned(),
                    "builder is new".to_owned(),
                    "spare is new".to_owned(),
                ],
                ..Applied::default()
            }
        );
        assert_eq!(
            applied(&log.0, &first).rebound,
            [Rebound {
                agent_profile: name("builder"),
                from: Some(agent_profile("claude", "opus")),
                to: agent_profile("codex", "gpt-5.3-codex"),
            }]
        );
    }

    /// A cap decision answered `grant` reads the amount it recorded and the node it raised, or the
    /// run for a limit that only the run has, whatever node an older log names. A later grant
    /// appended right after it, as `run.grant` does, is not that answer's.
    #[test]
    fn a_grant_reads_the_amount_and_scope_it_recorded() {
        let answered = decision("01ARZ3NDEKTSV4RRFFQ69G5FD1");
        let draft = NodePath::parse("draft").unwrap();
        for (cap, node) in [(CapKind::WallTime, Some(draft)), (CapKind::Visits, None)] {
            let mut log = Log::started();
            log.opened(&answered, DecisionKind::Cap)
                .answered(&answered, "grant")
                .granted(cap, 450_000)
                .granted(cap, 60_000)
                .ran_again();
            assert_eq!(
                applied(&log.0, &answered),
                Applied {
                    grant: Some(Grant {
                        scope: GrantScope { cap, node },
                        amount: 450_000,
                    }),
                    ..Applied::default()
                }
            );
        }
    }

    /// An answer that applies nothing reads nothing, even when a grant or an agent profile event follows
    /// it in the log: only a cap decision's `grant` records a grant and only a failure decision's
    /// `rebind` records an agent profile. A decision not answered yet reads nothing either.
    #[test]
    fn an_answer_that_applies_nothing_and_an_open_decision_read_nothing() {
        let (retried, asked, gate, open) = (
            decision("01ARZ3NDEKTSV4RRFFQ69G5FD1"),
            decision("01ARZ3NDEKTSV4RRFFQ69G5FD2"),
            decision("01ARZ3NDEKTSV4RRFFQ69G5FD3"),
            decision("01ARZ3NDEKTSV4RRFFQ69G5FD4"),
        );
        let mut log = Log::started();
        log.opened(&retried, DecisionKind::Failure)
            .answered(&retried, "retry")
            .ran_again()
            .opened(&asked, DecisionKind::Questions)
            .answered(&asked, "answer")
            .granted(CapKind::WallTime, 450_000)
            .opened(&gate, DecisionKind::Gate)
            .answered(&gate, "rebind")
            .rebound("builder", agent_profile("codex", "gpt-5.3-codex"))
            .opened(&open, DecisionKind::Failure);
        for id in [&retried, &asked, &gate, &open] {
            assert_eq!(applied(&log.0, id), Applied::default(), "{id}");
        }
    }
}
