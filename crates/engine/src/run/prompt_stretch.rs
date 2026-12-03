//! Session stretch lifecycle for `kind: prompt` nodes: opening/resuming a
//! live `AgentSession`, reopening once on `ContextExhausted`, and mapping
//! dispatch failures.

use std::path::PathBuf;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use yunta_core::events::{
    AccountLimit, Failure, FailureCause, LimitSource, SessionRefusal, TokenUsage,
};
use yunta_core::fence::Fence;
use yunta_core::port::{AgentError, PolicyBroker, ProviderRuntime};
use yunta_core::{Node, ProviderId};

use crate::run_tools::{unrecorded_storage_cause, EnginePolicyBroker, RunToolsSession};
use crate::task_cycle::{
    not_stopped_failure, record_unlisted_tools, DispatchError, Dispatched, LiveSession,
    Opening as DispatchOpening, Resume, SessionSetup,
};

use super::node_exec::{cancelled_end, NodeEnd};
use super::prompt_exec::{attempt_prompts, resume_and_stage};
use super::prompt_turns::{drive_node_turns, NodeLoopError, NodeLoopState, NodeSessionEnd};
use super::session_plan::OpenedSession;
use super::step::Step;
use super::{RunCtx, RunError};

pub(super) async fn dispatch_node_session(
    ctx: &RunCtx<'_>,
    node: &Node,
    adapter: &dyn ProviderRuntime,
    setup: &SessionSetup,
    opened: OpenedSession,
    cancel: &CancellationToken,
) -> Result<Step<(Dispatched, Vec<PathBuf>)>, RunError> {
    let continuing = ctx.unit.and_then(|mine| mine.continues);
    let staged = adapter.staged_paths(&opened.request);
    let (mut state, policy, run_tools, request) =
        prepare_stretch(ctx, node, adapter, opened, continuing).await?;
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
        resume_id,
        turn1_prompt,
        brief,
    );
    Ok((state, opened.policy, opened.run_tools, opened.request))
}

fn initial_loop_state(
    ctx: &RunCtx<'_>,
    node: &Node,
    fence: Fence,
    confinement: yunta_core::Confinement,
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
        earlier_tokens: TokenUsage::default(),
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
    let fresh_prompt = is_continuing.then(|| state.brief.clone());
    let resume_id = state.resume_id.clone();
    let broker: Arc<dyn PolicyBroker> = policy.clone();
    let opening = DispatchOpening {
        task: None,
        arrivals: run_tools.map(RunToolsSession::arrivals),
        broker: Some(&broker),
        run_tools_required: setup.run_tools_required.is_some(),
        resume: resume_id.as_ref().map(|session| Resume {
            session,
            fresh_prompt: fresh_prompt.as_deref(),
        }),
    };
    let observer = Some((ctx as &dyn crate::task_cycle::SessionObserver, &node.id));
    let Some(live) = LiveSession::open(
        adapter,
        request.clone(),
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
            state.earlier_tokens += dispatched.tokens;
            state.refreshed_context = true;
            state.resume_id = None;
            state.last_refused_state = None;
            state.turn1_prompt = format!("{}\n\nYour previous session ran out of context. Continue from the current state of the workspace.", state.brief);
            Ok(None)
        }
        Ok(Some(NodeSessionEnd::ContextExhausted(mut dispatched))) => {
            dispatched.tokens += state.earlier_tokens;
            Ok(Some(Step::Value((dispatched, staged.to_vec()))))
        }
        Ok(None) => Ok(Some(Step::Ended(cancelled_end(ctx, node).await?))),
        Err(NodeLoopError::Dispatch(err)) => Ok(Some(Step::Ended(
            dispatch_failed(ctx, node, err.with_earlier_spend(state.earlier_tokens)).await?,
        ))),
        Err(NodeLoopError::Run(err)) => Err(err),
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
    error: DispatchError,
) -> Result<NodeEnd, RunError> {
    match error {
        DispatchError::NotStopped {
            detail,
            release,
            tokens,
            ..
        } => {
            let failure = not_stopped_failure(&detail, release.as_deref());
            super::node_close::fail_unstopped(ctx, node, failure, tokens).await
        }
        DispatchError::Adapter(source) | DispatchError::Release(source) => Err(RunError::Spawn {
            node: node.id.clone(),
            source,
        }),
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
