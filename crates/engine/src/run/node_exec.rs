//! Executing one node — the imperative half. Every
//! outcome, good or bad, lands in the event log; a node that cannot run
//! (undefined template variable, unresolvable runner, unsupported
//! `until`) fails *in the log* with a diagnostic, it does not abort the
//! engine — explicit degradation, never silent.

use std::future::Future;
use std::pin::Pin;
use yunta_core::commit_message::CommitMessage;

use tokio_util::sync::CancellationToken;
use yunta_core::events::{DeniedRule, Failure, HookPhase, Interruption, PauseReason};
use yunta_core::{HookFailurePolicy, Node, NodeKind};

use super::bash_exec::execute_bash;
use super::hooks_exec::{effective_hooks, run_hook, HookRun};
use super::node_close::fail;
use super::parallel_exec::execute_parallel;
use super::prompt_exec::execute_prompt;
use super::{RunCtx, RunError};

mod render;

pub(crate) use render::{artifact_dir, declared_artifacts, render_artifact_names};
pub(super) use render::{render_or_fail, session_profile, template_vars};

/// How the node's execution ended, as recorded in the log by the caller.
pub(crate) enum NodeEnd {
    Finished,
    Failed,
    /// The run's root cancellation cut this node mid-flight — no
    /// terminal event was recorded, on purpose: the node stays orphaned
    /// (`running` in the log) so a later resume re-treats it per its
    /// `on_interrupt` policy, exactly like a crash.
    Interrupted,
    /// The node stays open, so a later resume re-enters it, and the run
    /// pauses with `reason`: a child run paused on its own log, or a
    /// departure the person aborted. No terminal event is recorded here
    /// either. Unlike `Interrupted`, the run pauses on this reason rather
    /// than falling through to its loop-top cancel check.
    Paused {
        reason: PauseReason,
    },
    /// The node closed in full — hooks, scope, artifacts — and handed
    /// questions over: `questions_asked` is on the log and no terminal
    /// event is, on purpose. The next scheduler pass sees the node
    /// waiting and puts its questions to whatever surface is there; the
    /// `node_finished` this close deferred lands after the answer.
    Asked,
}

/// The shared "my token fired" epilogue — which cancellation was
/// it? A user/root cancel leaves the node orphaned; a `join: any`
/// sibling race records the loss so the group can close over it.
pub(super) async fn cancelled_end(ctx: &RunCtx<'_>, node: &Node) -> Result<NodeEnd, RunError> {
    if ctx.root_cancel.is_cancelled() {
        return Ok(NodeEnd::Interrupted);
    }
    fail(
        ctx,
        node,
        Failure::Interrupted {
            interrupted_by: Interruption::SiblingWon,
        },
    )
    .await
}

type NodeOutcomeFut<'a> = Pin<Box<dyn Future<Output = Result<NodeEnd, RunError>> + Send + 'a>>;
type OpenedUnit<'a> = Pin<
    Box<
        dyn Future<
                Output = Result<
                    (
                        crate::worktree::Unit,
                        crate::worktree::Lease,
                        Option<crate::task_cycle::Continuing>,
                    ),
                    RunError,
                >,
            > + Send
            + 'a,
    >,
>;

/// `cancel` only ever fires for a child of a `join: any` parallel group
/// once a sibling has won — every other call site passes a token
/// nothing ever cancels, so this is a no-op parameter for them.
/// Runs one attempt of `node`, in the tree that node works in.
///
/// A node that declares `scope:` is given a checkout of its own, opened
/// at what the run's tree holds this moment and landed back onto it when
/// its work passes its audit. Asking to be audited is asking for a tree:
/// it is the only way what a node answers for is its own, and the only
/// way two nodes running at once are not answerable for each other. A
/// node that declares nothing works where the run works and sees what
/// the node before it left — including what git ignores, which no
/// checkout of its own would carry; what it writes there is committed
/// on the run's branch when it closes.
pub(super) fn execute_node<'a>(
    ctx: &'a RunCtx<'_>,
    node: &'a Node,
    attempt: u32,
    cancel: &'a CancellationToken,
) -> NodeOutcomeFut<'a> {
    Box::pin(execute_node_inner(ctx, node, attempt, cancel))
}

#[tracing::instrument(
    name = "execute_node",
    skip_all,
    fields(run_id = %ctx.run_id, node_id = %node.id, attempt)
)]
async fn execute_node_inner(
    ctx: &RunCtx<'_>,
    node: &Node,
    attempt: u32,
    cancel: &CancellationToken,
) -> Result<NodeEnd, RunError> {
    super::node_scope::grant_chosen_scope(ctx, node).await?;
    // Boxed on both paths: this function opens a unit and then holds a
    // whole `RunCtx` across the await below, and node execution nests —
    // a group inside a workflow inside a group — so an inlined future
    // would carry every level's frame at once.
    if !crate::audits(node) {
        return execute_in_its_tree(ctx, node, attempt, cancel).await;
    }
    // The checkout stays held until the node's attempt has ended — its
    // work landed, or left for a session to continue — and is given back
    // then, unless a session the engine could not stop is still running in
    // it: the hold then stands for the pool's take rule.
    let (unit, lease, continuing) = match node_unit(ctx, node, attempt).await {
        Ok(opened) => opened,
        Err(RunError::Worktree(crate::worktree::WorktreeError::CheckoutDrift {
            files,
            reason,
            ..
        })) => {
            return super::node_close::fail_pre_session_drift(ctx, node, attempt, files, reason)
                .await;
        }
        Err(err) => return Err(err),
    };
    let in_unit = ctx.in_unit(&unit, continuing.as_ref());
    let ended = execute_in_its_tree(&in_unit, node, attempt, cancel).await;
    if super::cleanup::unstopped_session_runs(ctx, node, &ended, &lease).await? {
        lease.keep();
    } else {
        ctx.pool.give_back(lease, ctx.supervision(cancel)).await?;
    }
    ended
}

/// The checkout this attempt works in, held for it, and the session it
/// picks back up there. A session that asked for scope and got it
/// continues in the checkout it saw; with that checkout gone, the attempt
/// opens a unit of its own on the run's tree, fresh, and the log says the
/// session was not resumed.
fn node_unit<'a>(ctx: &'a RunCtx<'_>, node: &'a Node, attempt: u32) -> OpenedUnit<'a> {
    Box::pin(async move {
        let who = crate::worktree::UnitId::Node(node.id.clone());
        let continuing = super::continuation::continuation(ctx, node).await?;
        if continuing.is_some() {
            let reopened = ctx
                .pool
                .reopen_unit(ctx.run_id, who.clone(), None, ctx.root_supervision())
                .await?;
            match reopened {
                Some((unit, held)) => return Ok((unit, held, continuing)),
                None => super::continuation::not_resumed(ctx, node).await?,
            }
        }
        let base = crate::worktree::snapshot_commit(
            ctx.worktree,
            &CommitMessage::of_unit_start(ctx.run_id, &node.id).text(),
            ctx.root_supervision(),
        )
        .await?;
        let (unit, held) = ctx
            .pool
            .open(
                crate::worktree::UnitHome {
                    repo: ctx.worktree,
                    run_dir: ctx.run_dir,
                    run_id: ctx.run_id,
                    base: &base,
                },
                who,
                attempt,
                ctx.root_supervision(),
            )
            .await?;
        Ok((unit, held, None))
    })
}

fn execute_in_its_tree<'a>(
    ctx: &'a RunCtx<'_>,
    node: &'a Node,
    attempt: u32,
    cancel: &'a CancellationToken,
) -> NodeOutcomeFut<'a> {
    Box::pin(async move {
        // Boxed: every attempt starts here, a child run's included, and the
        // commit of what it finds would otherwise ride inline in every level
        // of a composed run's recursion.
        Box::pin(super::node_start::emit_started(ctx, node, attempt)).await?;

        // A node that continues no session opens on an empty directory of
        // its own, and `node_started` is the one point every one of its
        // attempts passes through — a command, a check, a composition alike.
        // A `kind: prompt` node may instead go on writing into the staging
        // of the session it resumes, and whether that resume happens is only
        // settled once its runner resolves, so that node opens its own
        // staging at dispatch (`prompt_exec::execute_prompt`).
        if !node.kind.opens_resumable_session() {
            open_staging(ctx, node, crate::run_dir::Opening::Fresh).await?;
        }

        // hooks.before: a failing before aborts without spending a
        // token; a failing after fails the node before verification. Either
        // phase's step can opt into `on_failure: warn` instead of the default
        // `fail`, in which case a non-zero exit is recorded but doesn't stop
        // the node.
        let hooks = effective_hooks(ctx, node);
        for step in &hooks.before {
            match run_hook(ctx, node, HookPhase::Before, step).await? {
                HookRun::Violation(denied) => {
                    let denied_rule = DeniedRule::Command(denied);
                    return fail(ctx, node, Failure::CommandDenied { denied_rule }).await;
                }
                HookRun::Unset(key) => return super::check_exec::unset(ctx, node, key).await,
                HookRun::Failed(exit) if step.on_failure == HookFailurePolicy::Fail => {
                    let failure = yunta_core::events::Failure::exited(exit);
                    return super::node_close::fail_with(ctx, node, failure, Default::default())
                        .await;
                }
                HookRun::Passed | HookRun::Failed(_) => {}
            }
        }

        execute_kind(ctx, node, cancel).await
    })
}

/// The work `node`'s kind does, built and boxed in a plain function
/// rather than in the `async fn` that awaits it: an unoptimized build
/// keeps each state machine an `async fn` builds in the stack frame that
/// polls it, and a composed run stacks this frame once per nested node —
/// a group, the workflow node inside it, each node of its child run.
/// Built here, only the box reaches that frame.
fn execute_kind<'a>(
    ctx: &'a RunCtx<'_>,
    node: &'a Node,
    cancel: &'a CancellationToken,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<NodeEnd, RunError>> + Send + 'a>> {
    match &node.kind {
        NodeKind::Bash { run } => Box::pin(execute_bash(ctx, node, run, cancel)),
        NodeKind::Prompt { prompt } => Box::pin(execute_prompt(ctx, node, prompt, cancel)),
        NodeKind::Loop {
            until: yunta_core::LoopUntil::AllTasksComplete,
            prompt,
            ..
        } => Box::pin(super::loop_exec::execute_loop(ctx, node, prompt, cancel)),
        NodeKind::Parallel {
            join,
            coordination,
            nodes,
        } => Box::pin(async move {
            let end = execute_parallel(ctx, node, *join, nodes, cancel).await?;
            // The blackboard's consolidation happens exactly once,
            // at the group's own terminal close (success or failure —
            // the posts are findings either way), as the group's
            // node-output: sorted by content, never by arrival order,
            // consumable by a node AFTER the parallel and never between
            // siblings hot. An interrupted/paused group stays open, so
            // nothing is consolidated yet.
            if *coordination == yunta_core::Coordination::Blackboard
                && matches!(end, NodeEnd::Finished | NodeEnd::Failed)
            {
                let consolidated = crate::run_tools::consolidate_blackboard(
                    &ctx.load_events().await?,
                    ctx.run_tools_host.members_of(&node.id),
                );
                super::context_resolve::write_node_output(
                    ctx.run_dir,
                    &node.id,
                    consolidated.as_bytes(),
                    &[],
                )
                .await?;
            }
            Ok(end)
        }),
        NodeKind::Check(builtin) => {
            Box::pin(super::check_exec::execute_check(ctx, node, builtin, cancel))
        }
        NodeKind::PullRequest {
            title,
            body,
            receipt,
        } => Box::pin(super::pull_request_exec::execute_pull_request(
            ctx,
            node,
            title,
            body.as_deref(),
            receipt.unwrap_or(true),
        )),
        NodeKind::Executor {
            executor,
            with,
            timeout_seconds,
        } => Box::pin(super::executor_exec::execute_executor(
            ctx,
            node,
            executor,
            with,
            *timeout_seconds,
            cancel,
        )),
        NodeKind::Workflow {
            r#use,
            inputs,
            isolation,
            mounts,
        } => Box::pin(super::workflow_exec::execute_workflow(
            ctx,
            node,
            super::workflow_exec::WorkflowCall {
                use_name: r#use,
                inputs,
                isolation: *isolation,
                mounts,
            },
            cancel,
        )),
        // A gate's resolution is a forge round-trip, not a
        // session — `schedule::decide` intercepts a ready/orphaned
        // gate before it ever becomes an `Execute` step (its own
        // `Decision::PublishGate`/`PollGate`, matched in
        // `run/exec.rs`), and `check::check_no_gate_in_parallel` refuses
        // the only other way a node reaches this function without going
        // through the top-level scheduler (`parallel`'s own children).
        NodeKind::Gate { .. } => {
            let diagnostic = format!(
                "node `{}` is a `kind: gate` but reached node execution, which only \
                 dispatches sessions and checks; a gate resolves through its own \
                 scheduler step (see this arm's own comment)",
                node.id
            );
            Box::pin(std::future::ready(Err(RunError::Broken { diagnostic })))
        }
    }
}

/// Prepares the directory `node` writes the files it declares into, for
/// the work about to run.
///
/// The one door onto [`crate::run_dir::open_staging`] from a running
/// node, so a directory that cannot be prepared reaches the run as one
/// error naming the node, wherever the opening was decided.
pub(super) async fn open_staging(
    ctx: &RunCtx<'_>,
    node: &Node,
    opening: crate::run_dir::Opening,
) -> Result<(), RunError> {
    crate::run_dir::open_staging(ctx.run_dir, &node.id, opening)
        .await
        .map(|_| ())
        .map_err(|source| RunError::Io {
            context: format!("open the staging directory of node `{}`", node.id),
            source,
        })
}
