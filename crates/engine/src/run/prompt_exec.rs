//! `kind: prompt` — one agent node: its context, its prompt, a live
//! `AgentSession` with an in-engine between-turn formatter and judgement
//! loop, and the close that verifies what it declared.

use std::path::PathBuf;

use tokio_util::sync::CancellationToken;
use yunta_core::events::{
    EngineError, EngineStep, EventPayload, Failure, NodeOutcome, OrphanedSession, SessionEvent,
};
use yunta_core::port::ProviderRuntime;
use yunta_core::{Node, PromptSource};

use crate::run_dir::Opening as StagingOpening;
use crate::task_cycle::{DispatchOutcome, Dispatched, SessionSetup};

use super::node_close::{close_node, fail_with_staged, fail_with_tokens_staged, Close};
use super::node_exec::{cancelled_end, open_staging, render_or_fail, session_profile, NodeEnd};
use super::prompt_stretch::{dispatch_node_session, session_failure};
use super::runner_resolve::{report_declarative_network, resolve_node_runner};
use super::session_plan::{OpenSessionError, OpenedSession};
use super::step::Step;
use super::{RunCtx, RunError};

/// The node's prompt text: frozen file content from the manifest when the
/// workflow declared `{file: ...}`, the inline string otherwise — never a
/// re-read from disk.
pub(super) fn prompt_text<'a>(
    ctx: &'a RunCtx<'_>,
    node: &'a Node,
    prompt: &'a PromptSource,
) -> &'a str {
    match prompt {
        PromptSource::Inline(text) => text,
        PromptSource::File(_) => ctx
            .manifest
            .prompts
            .get(&node.id)
            .map(String::as_str)
            // A file prompt missing from the manifest cannot happen for a
            // manifest built by `build_manifest` (it reads every file
            // prompt or errors); an empty prompt for a hand-edited
            // manifest fails the session visibly downstream.
            .unwrap_or(""),
    }
}

/// The whole text one session receives: the node's context ahead of the
/// author's prompt.
async fn assemble_prompt(
    ctx: &RunCtx<'_>,
    node: &Node,
    prompt: &PromptSource,
    naming: yunta_core::ToolNaming,
    cancel: &CancellationToken,
) -> Result<Step<String>, RunError> {
    let rendered = match render_or_fail(ctx, node, prompt_text(ctx, node, prompt)).await? {
        Step::Value(rendered) => rendered,
        Step::Ended(end) => return Ok(Step::Ended(end)),
    };
    let context_block =
        match super::context_resolve::resolve_and_assemble(ctx, node, naming, cancel).await? {
            Step::Value(block) => block,
            Step::Ended(end) => return Ok(Step::Ended(end)),
        };
    Ok(Step::Value(match context_block {
        Some(block) => format!("{block}\n{rendered}"),
        None => rendered,
    }))
}

/// The session an orphaned node picks back up under
/// `on_interrupt: resume_session`, if any.
async fn resume_target(
    ctx: &RunCtx<'_>,
    node: &Node,
    adapter: &dyn ProviderRuntime,
) -> Result<Option<yunta_core::SessionId>, RunError> {
    let policy = node
        .on_interrupt
        .unwrap_or(ctx.manifest.config.resolved_on_interrupt());
    if policy != yunta_core::OnInterrupt::ResumeSession {
        return Ok(None);
    }
    let state = ctx.run_view().await?.state;
    let left_behind = !crate::audits(node) && state.run.moved_on_waking();
    let orphaned = state
        .nodes
        .get(&node.id)
        .and_then(|record| record.orphaned_session.clone());
    match orphaned {
        Some(OrphanedSession::Open(session_id)) if !left_behind => {
            match crate::run::capability::require(
                ctx,
                adapter,
                yunta_core::Capability::ResumeSession,
                node,
            )
            .await?
            {
                crate::run::capability::Decision::Granted => return Ok(Some(session_id)),
                crate::run::capability::Decision::Degraded => {}
                crate::run::capability::Decision::Refused(error) => return Err(error),
            }
        }
        Some(_) => starts_over(ctx, node, adapter).await?,
        None => {}
    }
    Ok(None)
}

/// Says an interrupted node starts a fresh session instead of the one it
/// left.
async fn starts_over(
    ctx: &RunCtx<'_>,
    node: &Node,
    adapter: &dyn ProviderRuntime,
) -> Result<(), RunError> {
    ctx.emit(
        Some(&node.id),
        EventPayload::Session(SessionEvent::CapabilityDegraded(
            yunta_core::events::CapabilityDegradedPayload::new(
                yunta_core::Capability::ResumeSession,
                adapter.id().clone(),
                yunta_core::port::Policy::FreshSession,
            ),
        )),
    )
    .await?;
    Ok(())
}

/// One `kind: prompt` node: its context, its prompt, its multi-turn session,
/// and the close that verifies what it declared.
pub(super) async fn execute_prompt(
    ctx: &RunCtx<'_>,
    node: &Node,
    prompt: &PromptSource,
    cancel: &CancellationToken,
) -> Result<NodeEnd, RunError> {
    let chosen = match resolve_node_runner(ctx, node).await? {
        Step::Value(chosen) => chosen,
        Step::Ended(end) => return Ok(end),
    };
    let adapter = &ctx.adapters[&chosen.provider];
    let naming = adapter.capabilities().tool_naming;
    let rendered = match assemble_prompt(ctx, node, prompt, naming, cancel).await? {
        Step::Value(rendered) => rendered,
        Step::Ended(end) => return Ok(end),
    };

    report_declarative_network(ctx, node, adapter.as_ref()).await?;
    let setup = match super::session_plan::resolve_setup(ctx, node, &chosen).await? {
        Ok(setup) => setup,
        Err(end) => return Ok(end),
    };
    run_prompt_session(ctx, node, &setup, adapter.as_ref(), rendered, cancel).await
}

async fn run_prompt_session(
    ctx: &RunCtx<'_>,
    node: &Node,
    setup: &SessionSetup,
    adapter: &dyn ProviderRuntime,
    rendered: String,
    cancel: &CancellationToken,
) -> Result<NodeEnd, RunError> {
    let session_budget = ctx.session_budget(&node.id).await?;
    let stretch_budget = match session_budget.remaining {
        Ok(budget) => budget,
        Err(exhausted) => {
            return super::node_close::fail_with_tokens(
                ctx,
                node,
                exhausted.into_failure(),
                yunta_core::events::TokenUsage::default(),
            )
            .await;
        }
    };
    let opened =
        match open_node_session(ctx, node, setup, adapter, rendered, stretch_budget).await? {
            Ok(opened) => opened,
            Err(end) => return Ok(end),
        };
    let (dispatched, staged) = match Box::pin(dispatch_node_session(
        ctx,
        node,
        adapter,
        setup,
        opened,
        session_budget.initial,
        session_budget.prior_tokens,
        cancel,
    ))
    .await?
    {
        Step::Value(session) => session,
        Step::Ended(end) => return Ok(end),
    };
    close_on_outcome(ctx, node, adapter, dispatched, &staged).await
}

/// The node's session parameters and run-tools listener, opened on its runtime.
async fn open_node_session(
    ctx: &RunCtx<'_>,
    node: &Node,
    setup: &SessionSetup,
    adapter: &dyn ProviderRuntime,
    rendered: String,
    budget: yunta_core::port::Budget,
) -> Result<Result<OpenedSession, NodeEnd>, RunError> {
    let opened = super::session_plan::open_session(
        setup,
        super::session_plan::SessionPlan {
            node,
            task: None,
            prompt: rendered,
            cwd: ctx.worktree.to_path_buf(),
            profile: session_profile(node),
            budget,
        },
        adapter,
        Some((ctx as &dyn crate::task_cycle::SessionObserver, &node.id)),
    )
    .await;
    match opened {
        Ok(opened) => Ok(Ok(opened)),
        Err(OpenSessionError::RunTools(error)) => {
            let failure = error.failure();
            Ok(Err(super::node_close::fail(ctx, node, failure).await?))
        }
        Err(OpenSessionError::Confinement(confinement)) => {
            let failure = Failure::Confinement { confinement };
            Ok(Err(super::node_close::fail(ctx, node, failure).await?))
        }
        Err(OpenSessionError::AlreadyStaged) => {
            let failure = Failure::EngineFailed {
                engine_error: EngineError::Step {
                    step: EngineStep::StagedTwice,
                    report: None,
                },
            };
            Ok(Err(super::node_close::fail(ctx, node, failure).await?))
        }
        Err(OpenSessionError::Audit(source)) => Err(RunError::Storage(source)),
    }
}

/// The session an attempt picks back up, if it picks one up, and the staging
/// it writes into.
pub(super) async fn resume_and_stage(
    ctx: &RunCtx<'_>,
    node: &Node,
    adapter: &dyn ProviderRuntime,
    continuing: Option<&crate::task_cycle::Continuing>,
) -> Result<Option<yunta_core::SessionId>, RunError> {
    let resume_session = match continuing {
        Some(continuing) => Some(continuing.session.clone()),
        None => resume_target(ctx, node, adapter).await?,
    };
    open_staging(
        ctx,
        node,
        match resume_session {
            Some(_) => StagingOpening::ContinuedSession,
            None => StagingOpening::Fresh,
        },
    )
    .await?;
    Ok(resume_session)
}

/// The initial prompt one attempt hands over, and the brief it falls back to
/// if a resumed session cannot be picked up.
pub(super) async fn attempt_prompts(
    ctx: &RunCtx<'_>,
    node: &Node,
    rendered_prompt: String,
    run_tools: Option<&crate::run_tools::RunToolsSession>,
    continuing: Option<&crate::task_cycle::Continuing>,
) -> Result<(String, String), RunError> {
    let sent_back = super::continuation::sent_back(ctx, &node.id).await?;
    let brief = match &sent_back {
        Some(notice) => format!("{rendered_prompt}{notice}"),
        None => rendered_prompt,
    };
    let initial = match continuing {
        Some(continuing) => crate::run_tools::continuation_notice(
            run_tools,
            &continuing.answer,
            crate::run_tools::Asker::Node,
        ),
        None => brief.clone(),
    };
    Ok((initial, brief))
}

/// How an attempt's session ended, closed into the node.
async fn close_on_outcome(
    ctx: &RunCtx<'_>,
    node: &Node,
    adapter: &dyn ProviderRuntime,
    dispatched: Dispatched,
    staged: &[PathBuf],
) -> Result<NodeEnd, RunError> {
    let Dispatched {
        outcome, tokens, ..
    } = dispatched;
    match outcome {
        DispatchOutcome::Completed { summary } => {
            let node_outcome = NodeOutcome::Summary(summary);
            close_node(ctx, node, Close::new(node_outcome, tokens).staged(staged)).await
        }
        DispatchOutcome::Failed { error, cause } => {
            let failure = session_failure(adapter.id(), error, cause);
            fail_with_staged(ctx, node, failure, tokens, staged).await
        }
        DispatchOutcome::Crashed { exit } => {
            let death = Failure::session_died(adapter.id().clone(), exit);
            fail_with_staged(ctx, node, death, tokens, staged).await
        }
        DispatchOutcome::BudgetExceeded { cause } => {
            fail_with_tokens_staged(ctx, node, cause, tokens, staged).await
        }
        DispatchOutcome::Cancelled => cancelled_end(ctx, node).await,
    }
}
