//! Session stretch lifecycle for `kind: prompt` nodes: opening/resuming a
//! live `AgentSession`, reopening once on `ContextExhausted`, and mapping
//! dispatch failures.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;
use yunta_core::events::{
    AccountLimit, Failure, FailureCause, LimitSource, RefusalCause, SessionRefusal, TokenUsage,
};
use yunta_core::fence::Fence;
use yunta_core::port::{AgentError, Budget, PolicyBroker, ProviderRuntime};
use yunta_core::{AdapterError, Node, ProviderId};

use crate::run_tools::{unrecorded_storage_cause, EnginePolicyBroker, RunToolsSession};
use crate::task_cycle::{
    not_stopped_failure, over_cap, record_unlisted_tools, remaining_budget, BudgetCarry,
    DispatchError, Dispatched, LiveSession, Opening as DispatchOpening, Resume, SessionSetup,
};

use super::node_exec::{cancelled_end, NodeEnd};
use super::prompt_exec::{attempt_prompts, resume_and_stage};
use super::prompt_turns::{drive_node_turns, NodeLoopError, NodeLoopState, NodeSessionEnd};
use super::session_plan::OpenedSession;
use super::step::Step;
use super::{RunCtx, RunError};

#[allow(clippy::too_many_arguments)]
pub(super) async fn dispatch_node_session(
    ctx: &RunCtx<'_>,
    node: &Node,
    adapter: &dyn ProviderRuntime,
    setup: &SessionSetup,
    opened: OpenedSession,
    initial_budget: Budget,
    prior_tokens: TokenUsage,
    cancel: &CancellationToken,
) -> Result<Step<(Dispatched, Vec<PathBuf>)>, RunError> {
    let owned_continuing = match ctx.unit {
        Some(mine) => mine.continues.cloned(),
        None => super::continuation::continuation(ctx, node).await?,
    };
    let continuing = owned_continuing.as_ref();
    let staged = adapter.staged_paths(&opened.request);
    let (mut state, policy, run_tools, request) = prepare_stretch(
        ctx,
        node,
        adapter,
        opened,
        initial_budget,
        prior_tokens,
        continuing,
    )
    .await?;
    loop {
        let ended = Box::pin(run_session_stretch(
            ctx,
            node,
            adapter,
            setup,
            &request,
            &policy,
            run_tools.as_ref(),
            &staged,
            cancel,
            &mut state,
            continuing.is_some(),
        ))
        .await;
        if let Some(step) = handle_stretch_end(
            ctx,
            node,
            adapter,
            &policy,
            run_tools.as_ref(),
            &staged,
            ended,
            &mut state,
        )
        .await?
        {
            return Ok(step);
        }
    }
}

async fn prepare_stretch(
    ctx: &RunCtx<'_>,
    node: &Node,
    adapter: &dyn ProviderRuntime,
    opened: OpenedSession,
    initial_budget: Budget,
    prior_tokens: TokenUsage,
    continuing: Option<&crate::task_cycle::Continuing>,
) -> Result<
    (
        NodeLoopState,
        Arc<EnginePolicyBroker>,
        Option<RunToolsSession>,
        yunta_core::port::SessionOpenRequest,
    ),
    RunError,
> {
    let resume_id = resume_and_stage(ctx, node, adapter, continuing).await?;
    let (turn1_prompt, brief) = attempt_prompts(
        ctx,
        node,
        opened.prompt,
        opened.run_tools.as_ref(),
        continuing,
    )
    .await?;
    let state = initial_loop_state(
        ctx,
        node,
        opened.fence,
        opened.confinement,
        initial_budget,
        opened.request.budget,
        prior_tokens,
        resume_id,
        turn1_prompt,
        brief,
    );
    Ok((state, opened.policy, opened.run_tools, opened.request))
}

#[allow(clippy::too_many_arguments)]
fn initial_loop_state(
    ctx: &RunCtx<'_>,
    node: &Node,
    fence: Fence,
    confinement: yunta_core::Confinement,
    initial_budget: Budget,
    stretch_budget: Budget,
    prior_tokens: TokenUsage,
    resume_id: Option<yunta_core::SessionId>,
    turn1_prompt: String,
    brief: String,
) -> NodeLoopState {
    NodeLoopState {
        fence,
        confinement,
        declared: super::node_exec::declared_artifacts(ctx, node),
        max_artifact_bytes: ctx
            .manifest
            .config
            .limits
            .as_ref()
            .and_then(|l| l.max_artifact_bytes),
        last_refused_state: None,
        prior_tokens,
        earlier_tokens: TokenUsage::default(),
        initial_budget,
        stretch_budget,
        first_session_at: None,
        elapsed_before: Duration::ZERO,
        refreshed_context: false,
        resume_id,
        turn1_prompt,
        brief,
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_session_stretch(
    ctx: &RunCtx<'_>,
    node: &Node,
    adapter: &dyn ProviderRuntime,
    setup: &SessionSetup,
    request: &yunta_core::port::SessionOpenRequest,
    policy: &Arc<EnginePolicyBroker>,
    run_tools: Option<&RunToolsSession>,
    staged: &[PathBuf],
    cancel: &CancellationToken,
    state: &mut NodeLoopState,
    is_continuing: bool,
) -> Result<Option<NodeSessionEnd>, NodeLoopError> {
    if state.first_session_at.is_none() {
        state.first_session_at = Some(Instant::now());
    }
    let (stretch_request, fresh_prompt, resume_id) =
        stretch_open_args(request, state, is_continuing);
    let broker: Arc<dyn PolicyBroker> = policy.clone();
    let opening = stretch_opening(
        run_tools,
        state,
        &broker,
        setup.run_tools_required.is_some(),
        resume_id.as_ref(),
        fresh_prompt.as_deref(),
    );
    let observer = Some((ctx as &dyn crate::task_cycle::SessionObserver, &node.id));
    let Some(live) = LiveSession::open(
        adapter,
        stretch_request,
        state.turn1_prompt.clone(),
        cancel,
        observer,
        opening,
    )
    .await?
    else {
        return Ok(None);
    };
    Box::pin(drive_node_turns(
        ctx, node, setup, policy, run_tools, staged, cancel, state, live,
    ))
    .await
    .map(Some)
}

fn stretch_opening<'a>(
    run_tools: Option<&'a RunToolsSession>,
    state: &NodeLoopState,
    broker: &'a Arc<dyn PolicyBroker>,
    run_tools_required: bool,
    resume_id: Option<&'a yunta_core::SessionId>,
    fresh_prompt: Option<&'a str>,
) -> DispatchOpening<'a> {
    DispatchOpening {
        task: None,
        arrivals: run_tools.map(RunToolsSession::arrivals),
        broker: Some(broker),
        run_tools_required,
        resume: resume_id.map(|session| Resume {
            session,
            fresh_prompt,
        }),
        budget_carry: Some(BudgetCarry {
            initial: state.initial_budget,
            earlier_tokens: state.prior_tokens + state.earlier_tokens,
            elapsed_before: state.elapsed_before,
        }),
    }
}

fn stretch_open_args(
    request: &yunta_core::port::SessionOpenRequest,
    state: &NodeLoopState,
    is_continuing: bool,
) -> (
    yunta_core::port::SessionOpenRequest,
    Option<String>,
    Option<yunta_core::SessionId>,
) {
    let mut stretch_request = request.clone();
    stretch_request.budget = state.stretch_budget;
    let fresh_prompt = is_continuing.then(|| state.brief.clone());
    (stretch_request, fresh_prompt, state.resume_id.clone())
}

#[allow(clippy::too_many_arguments)]
async fn handle_stretch_end(
    ctx: &RunCtx<'_>,
    node: &Node,
    adapter: &dyn ProviderRuntime,
    policy: &EnginePolicyBroker,
    run_tools: Option<&RunToolsSession>,
    staged: &[PathBuf],
    ended: Result<Option<NodeSessionEnd>, NodeLoopError>,
    state: &mut NodeLoopState,
) -> Result<Option<Step<(Dispatched, Vec<PathBuf>)>>, RunError> {
    match ended {
        Ok(Some(NodeSessionEnd::Done(dispatched))) => Ok(Some(
            finish_session_stretch(
                ctx,
                node,
                adapter,
                policy,
                run_tools,
                staged.to_vec(),
                dispatched,
                state.earlier_tokens,
            )
            .await?,
        )),
        Ok(Some(NodeSessionEnd::ContextExhausted(dispatched))) if !state.refreshed_context => {
            Ok(advance_on_context_exhausted(staged, dispatched, state))
        }
        Ok(Some(NodeSessionEnd::ContextExhausted(mut dispatched))) => {
            dispatched.tokens += state.earlier_tokens;
            let cumulative_total = (state.prior_tokens + dispatched.tokens).total();
            if let Some(outcome) = over_cap(state.initial_budget.max_tokens, cumulative_total) {
                dispatched.outcome = outcome;
            }
            Ok(Some(Step::Value((dispatched, staged.to_vec()))))
        }
        Ok(None) => Ok(Some(Step::Ended(cancelled_end(ctx, node).await?))),
        Err(NodeLoopError::Dispatch(err)) => Ok(Some(Step::Ended(
            dispatch_failed(ctx, node, adapter.id(), err, state.earlier_tokens).await?,
        ))),
        Err(NodeLoopError::Run(err)) => Err(err),
    }
}

fn advance_on_context_exhausted(
    staged: &[PathBuf],
    dispatched: Dispatched,
    state: &mut NodeLoopState,
) -> Option<Step<(Dispatched, Vec<PathBuf>)>> {
    state.earlier_tokens += dispatched.tokens;
    let cumulative = state.prior_tokens + state.earlier_tokens;
    let elapsed = state
        .first_session_at
        .map_or(Duration::ZERO, |started| started.elapsed());
    match remaining_budget(&state.initial_budget, &cumulative, elapsed) {
        Ok(remaining) => {
            state.stretch_budget = remaining;
            state.elapsed_before = elapsed;
            state.refreshed_context = true;
            state.resume_id = None;
            state.last_refused_state = None;
            state.turn1_prompt = format!(
                "{}\n\nYour previous session ran out of context. Continue from the current state of the workspace.",
                state.brief
            );
            None
        }
        Err(exhausted) => Some(Step::Value((
            Dispatched {
                outcome: exhausted.into_outcome(),
                tokens: state.earlier_tokens,
                fence: dispatched.fence,
                confinement: dispatched.confinement,
                sessions: dispatched.sessions,
                capabilities: dispatched.capabilities,
            },
            staged.to_vec(),
        ))),
    }
}

#[allow(clippy::too_many_arguments)]
async fn finish_session_stretch(
    ctx: &RunCtx<'_>,
    node: &Node,
    adapter: &dyn ProviderRuntime,
    policy: &EnginePolicyBroker,
    run_tools: Option<&RunToolsSession>,
    staged: Vec<PathBuf>,
    mut dispatched: Dispatched,
    earlier_tokens: TokenUsage,
) -> Result<Step<(Dispatched, Vec<PathBuf>)>, RunError> {
    dispatched.tokens += earlier_tokens;
    record_unlisted_tools(
        Some((ctx as &dyn crate::task_cycle::SessionObserver, &node.id)),
        adapter.id(),
        run_tools,
        &dispatched,
    )
    .await
    .map_err(RunError::Storage)?;
    if let Some(source) = unrecorded_storage_cause(Some(policy), run_tools) {
        return Err(RunError::Storage(source));
    }
    Ok(Step::Value((dispatched, staged)))
}

async fn dispatch_failed(
    ctx: &RunCtx<'_>,
    node: &Node,
    adapter_id: &ProviderId,
    error: DispatchError,
    earlier_tokens: TokenUsage,
) -> Result<NodeEnd, RunError> {
    match error.with_earlier_spend(earlier_tokens) {
        DispatchError::NotStopped {
            detail,
            release,
            tokens,
            ..
        } => {
            let failure = not_stopped_failure(&detail, release.as_deref());
            super::node_close::fail_unstopped(ctx, node, failure, tokens).await
        }
        DispatchError::Adapter(source) | DispatchError::Release(source) => {
            let failure = match source {
                AdapterError::FenceUnbuildable { source, .. } => Failure::Confinement {
                    confinement: source,
                },
                other => Failure::SessionRefused {
                    session_refused: SessionRefusal {
                        adapter: adapter_id.clone(),
                        cause: RefusalCause::Final,
                        message: yunta_core::describe(&other),
                    },
                },
            };
            super::node_close::fail_with_tokens(ctx, node, failure, earlier_tokens).await
        }
        DispatchError::Audit(source) => Err(RunError::Storage(source)),
    }
}

pub(super) fn session_failure(
    adapter: &ProviderId,
    error: AgentError,
    cause: FailureCause,
) -> Failure {
    match cause {
        FailureCause::Limit { resets_at } => Failure::Limit {
            limit: AccountLimit {
                source: LimitSource::Session {
                    adapter: adapter.clone(),
                },
                resets_at,
                message: error.message,
            },
        },
        FailureCause::Refused(cause) => Failure::SessionRefused {
            session_refused: SessionRefusal {
                adapter: adapter.clone(),
                cause,
                message: error.message,
            },
        },
    }
}
