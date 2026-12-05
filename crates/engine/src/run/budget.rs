//! Run-level token budget: `limits.max_tokens_per_run`
//! against the spend the log derives, never an agent's own report,
//! checked before every token-spending scheduler step. Exhaustion is never
//! a silent pause — it's an escalation (`continue`/`abort`) first, and only
//! degrades to a `run_paused` with `budget_exhausted` when no surface can
//! answer. That pause rebuilds the same menu, so any process can answer it.
//!
//! **One answer pays for one engine.** The lift lives in memory, in the
//! engine that took the answer, because every new invocation spends new
//! money. An answer from another process counts only while it stands after
//! the cap's pause with no `run_resumed` after it, so one engine takes it,
//! and with none waiting a resume asks again. Whoever answers, the decision
//! is audited in the log as a run-level gate pair (`node_id: None`).

use yunta_core::events::{BudgetCap, Claim, Escalation, GateOption, LoopCap, Menu, PauseReason};
use yunta_core::{NonEmpty, RunId};

use super::{RunCtx, RunError};
use yunta_core::reserved::ReservedOption;

/// What the invocation does after the human (or their absence) weighs in.
pub enum BudgetDecision {
    /// The cap is lifted for the rest of *this invocation* only.
    Continue,
    /// Pause with this reason — chosen `abort`, or no surface to ask.
    Pause { reason: PauseReason },
}

/// The one escalation flow every exhausted limit shares: it puts the
/// caller's escalation object to the run's human-interaction surface and
/// records a `gate_waiting`/`gate_resolved` pair only once actually resolved
/// (no resolution records nothing, so a resume re-asks, the convention every
/// node gate follows). `Continue` lifts the cap for this invocation only;
/// `abort`, or no surface to ask, pauses with the caller's reason. `node_id` scopes the audited pair: the
/// run budget is run-level (`None`), a loop overrun is the loop node's.
pub async fn escalate(
    ctx: &RunCtx<'_>,
    node_id: Option<&yunta_core::NodeId>,
    escalation: Escalation,
    pause_reason: PauseReason,
) -> Result<BudgetDecision, RunError> {
    match ctx.ask_human(node_id, None, &escalation).await? {
        Some(choice) => {
            let continues = ReservedOption::of(&choice.option) == Some(ReservedOption::Continue);
            ctx.emit_decided(node_id, escalation, choice).await?;
            if continues {
                Ok(BudgetDecision::Continue)
            } else {
                Ok(BudgetDecision::Pause {
                    reason: pause_reason,
                })
            }
        }
        None => Ok(BudgetDecision::Pause {
            reason: pause_reason,
        }),
    }
}

/// Takes the answer about the token cap this engine woke to, from `state`, the log as
/// it stood before the engine said it resumed, which is what spends the run's answer.
/// `continue`, on the run or on a node a session was cut on, lifts the cap for this
/// invocation. `abort` on the run stops it where it stood, and its report is what the
/// invocation ends on. With no answer waiting, nothing changes, and the cap asks when a
/// step would spend.
pub(super) async fn take_cap_answer(
    ctx: &RunCtx<'_>,
    state: &yunta_replay::RunState,
) -> Result<Option<super::RunReport>, RunError> {
    if state.past_the_cap_chosen() {
        lift_the_cap(ctx);
    }
    let (Some(choice), Some((reason, _))) = (state.cap_answer(), state.run.paused()) else {
        return Ok(None);
    };
    if ReservedOption::of(&choice.option) == Some(ReservedOption::Continue) {
        lift_the_cap(ctx);
        return Ok(None);
    }
    Ok(Some(super::pause(ctx, reason.clone()).await?))
}

/// Lifts the token cap for the rest of this invocation.
pub(super) fn lift_the_cap(ctx: &RunCtx<'_>) {
    ctx.budget_lifted
        .store(true, std::sync::atomic::Ordering::Relaxed);
}

/// The escalation object and pause reason for an exhausted run token budget:
/// the claim names the run, and the menu holds the cap and the spend it is
/// about. Its options are the engine's own, worded where the decision is shown.
pub fn over_budget_escalation(run: &RunId, spent: u64, cap: u64) -> (Escalation, PauseReason) {
    let escalation = Escalation::new(
        Claim::TokensSpent { run: run.clone() },
        Menu::Budget(BudgetCap { cap, spent }),
        NonEmpty::from((
            GateOption::reserved(ReservedOption::Continue),
            vec![GateOption::reserved(ReservedOption::Abort)],
        )),
    );
    let reason = PauseReason::BudgetExhausted { spent, cap };
    (escalation, reason)
}

/// The escalation object and pause reason for a loop that hit
/// `limits.max_loop_iterations` — the same continue/abort mechanism as the
/// token cap, and the only net under a tasks document whose state oscillates
/// forever. Node-scoped, unlike the run budget: [`escalate`] records its
/// pair on the loop node.
pub fn loop_overrun_escalation(
    node_id: &yunta_core::NodeId,
    iteration: u32,
    cap: u32,
) -> (Escalation, PauseReason) {
    // The claim is that the loop wants another iteration and the cap
    // stops it; the menu holds the cap and the iterations this invocation ran.
    let escalation = Escalation::new(
        Claim::LoopCapSpent {
            node: node_id.clone(),
        },
        Menu::LoopCap(LoopCap {
            cap,
            ran: iteration - 1,
        }),
        NonEmpty::from((
            GateOption::reserved(ReservedOption::Continue),
            vec![GateOption::reserved(ReservedOption::Abort)],
        )),
    );
    let reason = PauseReason::LoopOverrun {
        node: node_id.clone(),
        cap,
    };
    (escalation, reason)
}

/// Pure session-budget policy: one agent session may
/// spend at most an equal share of the run cap, bounded by what actually
/// remains — `min(remaining, cap / non_terminal_nodes)`. Deliberately
/// simple: it never predicts which nodes are cheap, it only guarantees
/// no single session can spend the whole run's remaining budget when
/// other nodes still have work coming.
pub fn session_token_budget(cap: u64, spent: u64, non_terminal_nodes: usize) -> u64 {
    let remaining = cap.saturating_sub(spent);
    remaining.min(cap / non_terminal_nodes.max(1) as u64)
}

/// Cumulative budget seed for a node's session or task cycle: the node's
/// allocated cap across attempts, what the node already spent before this
/// invocation, and the remaining budget for the next session.
pub(crate) struct SessionBudget {
    pub(crate) initial: yunta_core::port::Budget,
    pub(crate) prior_tokens: yunta_core::events::TokenUsage,
    pub(crate) remaining: Result<yunta_core::port::Budget, crate::task_cycle::BudgetExhausted>,
}

impl RunCtx<'_> {
    /// The [`SessionBudget`] for one node's next session or task cycle: an
    /// equal share of the remaining run cap ([`session_token_budget`]'s policy)
    /// carried cumulatively over prior spend on `node`. Unlimited — exactly
    /// the pre-limits behavior — when no cap is declared, or when a human
    /// already answered `continue` this invocation (their lift must not
    /// resurface as a zero-token session budget). `timeout` is
    /// `defaults.timeout_minutes` on every path, cap or no cap.
    pub(crate) async fn session_budget(
        &self,
        node: &yunta_core::NodeId,
    ) -> Result<SessionBudget, RunError> {
        // `defaults.timeout_minutes` applies on every path — time the
        // host is awake is orthogonal to the token cap and to a human's
        // `continue`.
        let timeout = self.manifest.config.resolved_session_timeout();
        if self
            .budget_lifted
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Ok(unlimited_session_budget(timeout));
        }
        let Some(cap) = self
            .manifest
            .config
            .limits
            .as_ref()
            .and_then(|limits| limits.max_tokens_per_run)
        else {
            return Ok(unlimited_session_budget(timeout));
        };
        self.capped_session_budget(node, cap, timeout).await
    }

    async fn capped_session_budget(
        &self,
        node: &yunta_core::NodeId,
        cap: u64,
        timeout: Option<std::time::Duration>,
    ) -> Result<SessionBudget, RunError> {
        let state = self.run_view().await?.state;
        // A run whose adapter reports no usage cannot count what it
        // spends, so it does not hand sessions a cap it has no way to
        // enforce. The `capability_degraded` on the log already said so.
        if state
            .degradations
            .already_stated(yunta_core::Capability::UsageReporting)
        {
            return Ok(unlimited_session_budget(timeout));
        }
        let run_spent = state.spend().so_far();
        let node_spent = state
            .nodes
            .get(node)
            .map(|record| record.spend.so_far())
            .unwrap_or_default();
        let remaining_share =
            session_token_budget(cap, run_spent.total(), self.nodes_still_owed(&state));
        let other_spent = run_spent.total().saturating_sub(node_spent.total());
        let node_ceiling = cap.saturating_sub(other_spent);
        let initial_max = node_spent
            .total()
            .saturating_add(remaining_share)
            .min(node_ceiling);
        let initial = yunta_core::port::Budget {
            max_tokens: Some(initial_max),
            timeout,
        };
        let remaining =
            crate::task_cycle::remaining_budget(&initial, &node_spent, std::time::Duration::ZERO);
        Ok(SessionBudget {
            initial,
            prior_tokens: node_spent,
            remaining,
        })
    }

    /// How many token-spending nodes this run reaches are short of a terminal —
    /// what the remaining cap is shared among. Non-agent nodes (`gate`, `bash`,
    /// `check`, `executor`, `pull_request`) open no sessions and claim no share.
    fn nodes_still_owed(&self, state: &yunta_replay::RunState) -> usize {
        count_nodes_still_owed(&self.manifest.workflow, state)
    }
}

fn unlimited_session_budget(timeout: Option<std::time::Duration>) -> SessionBudget {
    let initial = yunta_core::port::Budget {
        timeout,
        ..Default::default()
    };
    let prior_tokens = yunta_core::events::TokenUsage::default();
    let remaining =
        crate::task_cycle::remaining_budget(&initial, &prior_tokens, std::time::Duration::ZERO);
    SessionBudget {
        initial,
        prior_tokens,
        remaining,
    }
}

fn count_nodes_still_owed(
    workflow: &yunta_core::Workflow,
    state: &yunta_replay::RunState,
) -> usize {
    yunta_replay::modes::reached(workflow, state.run.mode(), state.run.left_out())
        .into_iter()
        .filter(|node| spends_tokens(&node.kind))
        .filter(|node| {
            !matches!(
                state.nodes.state(&node.id),
                Some(yunta_core::events::NodeState::Finished { .. })
            )
        })
        .count()
        .max(1)
}

fn spends_tokens(kind: &yunta_core::NodeKind) -> bool {
    match kind {
        yunta_core::NodeKind::Prompt { .. }
        | yunta_core::NodeKind::Loop { .. }
        | yunta_core::NodeKind::Workflow { .. }
        | yunta_core::NodeKind::Parallel { .. } => true,
        yunta_core::NodeKind::Bash { .. }
        | yunta_core::NodeKind::Check(_)
        | yunta_core::NodeKind::Executor { .. }
        | yunta_core::NodeKind::Gate { .. }
        | yunta_core::NodeKind::PullRequest { .. } => false,
    }
}

#[cfg(test)]
mod tests {
    use yunta_core::{CheckBuiltin, LoopUntil, NodeKind, PromptSource, Workflow};

    fn workflow_with_non_agent_nodes() -> Workflow {
        yunta_core::yaml::parse(
            r#"
name: mixed
nodes:
  - { id: a, kind: prompt, runner: executor, prompt: "first" }
  - { id: g, kind: gate, assignee: lead, depends_on: [a] }
  - { id: sh, kind: bash, run: "true", depends_on: [g] }
  - { id: chk, kind: check, builtin: baseline_compare, depends_on: [sh] }
  - { id: ex, kind: executor, executor: probe, depends_on: [chk] }
  - { id: b, kind: prompt, runner: executor, prompt: "second", depends_on: [ex] }
  - { id: pr, kind: pull_request, title: "Ship", depends_on: [b] }
"#,
        )
        .unwrap()
    }

    #[test]
    fn non_agent_nodes_are_excluded_from_owed_token_shares() {
        let workflow = workflow_with_non_agent_nodes();
        let state = yunta_replay::RunState::default();
        assert_eq!(super::count_nodes_still_owed(&workflow, &state), 2);

        let no_agent_workflow: Workflow = yunta_core::yaml::parse(
            r#"
name: gates-only
nodes:
  - { id: g, kind: gate, assignee: lead }
  - { id: sh, kind: bash, run: "true", depends_on: [g] }
"#,
        )
        .unwrap();
        assert_eq!(super::count_nodes_still_owed(&no_agent_workflow, &state), 1);
    }

    #[test]
    fn spends_tokens_classifies_every_node_kind() {
        assert!(super::spends_tokens(&NodeKind::Prompt {
            prompt: PromptSource::Inline(String::new()),
        }));
        assert!(super::spends_tokens(&NodeKind::Loop {
            until: LoopUntil::AllTasksComplete,
            prompt: PromptSource::Inline(String::new()),
            concurrency: None,
            scope_expansion: None,
        }));
        assert!(super::spends_tokens(&NodeKind::Workflow {
            r#use: "child".into(),
            inputs: Default::default(),
            isolation: Default::default(),
            mounts: Vec::new(),
        }));
        assert!(super::spends_tokens(&NodeKind::Parallel {
            join: Default::default(),
            coordination: Default::default(),
            nodes: Vec::new(),
        }));
        assert!(!super::spends_tokens(&NodeKind::Bash {
            run: yunta_core::RunCommand::from("true"),
        }));
        assert!(!super::spends_tokens(&NodeKind::Check(
            CheckBuiltin::BaselineCompare,
        )));
        assert!(!super::spends_tokens(&NodeKind::Executor {
            executor: "probe".into(),
            with: Default::default(),
            timeout_seconds: None,
        }));
        assert!(!super::spends_tokens(&NodeKind::Gate {
            assignee: "lead".into(),
            message: None,
            options: Vec::new(),
            on: Default::default(),
            shows: Vec::new(),
            external: None,
        }));
        assert!(!super::spends_tokens(&NodeKind::PullRequest {
            title: "Ship".into(),
            body: None,
            receipt: None,
        }));
    }
}
