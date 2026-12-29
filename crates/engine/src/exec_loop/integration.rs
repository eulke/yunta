//! Puts the finished work of a step on the branch of the run: picks its commit onto the head, runs
//! the checks of every step closed before it on the result, has the session that did the work
//! repair what does not fit, and takes the commit back when nothing mends it.
//!
//! The branch holds a step from its `task_closed` on, and that event is the last thing written
//! here: whatever ends an integration before it leaves the tree of the run at the head it had.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::Ordering;

use yunta_domain::document::SpecDocument;
use yunta_domain::event::{
    Actor, EventBody, Failure, SessionFailureCause, StopReason as RunStopReason,
};
use yunta_domain::fold::RunState;
use yunta_domain::id::{NodePath, RunId};
use yunta_domain::plan::PlanStep;
use yunta_exec::judge::{CheckSpec, CheckStatus, JudgmentPhase};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_sandbox::process::ProcessMark;

use crate::engine::Engine;
use crate::exec_loop::closing::judge_specs_with_command_specs;
use crate::exec_loop::judge::evaluate_gone_criterion;
use crate::exec_loop::session::{OpenTaskSession, ProcessEnd, SessionInvocation, VisitOutcome};
use crate::exec_loop::steps::{workspace_error, FinishedStep, PlanVisit, Shared, StepTree};
use crate::exec_loop::tasks::{materialize_proofs, ClosedTasks, ProofCheckout};
use crate::exec_loop::witness::LoginChange;
use crate::exec_loop::{criterion_evidence, next_temp_nonce, short_run_id};
use crate::gap::Gap;
use crate::refusal::LaunchFailure;

/// Maximum in-session repair turns allowed when integrating a parallel task commit onto `run_tree`.
const MAX_INTEGRATION_REPAIRS: u32 = 2;

/// The way of one step to the branch, from the head it lands on. There is one at a time, so the
/// head stays where it is until this one ends.
pub(super) struct Integration<'a> {
    pub visit: &'a PlanVisit<'a>,
    /// As the workflow of the node sees it.
    pub state: RunState,
    pub head: String,
    /// What the head holds already, and has to go on holding.
    pub closed: ClosedTasks,
    pub shared: &'a Shared,
}

/// How an integration ended.
pub(super) struct Integrated {
    /// The tree of the step, which is of no more use once the step is on the branch.
    pub tree: StepTree,
    /// `Ok` once the log has the step closed.
    pub placed: Result<(), Unplaced>,
    /// The login account a session of the step replaced.
    pub login_changed: Option<LoginChange>,
}

/// What kept a step from the branch.
pub(super) enum Unplaced {
    /// It does not fit, and its session could not mend it.
    Failed(Failure),
    /// A repair turn asked something.
    Parked,
    Stopped(RunStopReason),
    /// The visit does not go on, or the daemon is stopping.
    TakenAway,
    Fault(ProtocolError),
}

/// What the checks found on the head with the commit of a step picked onto it.
#[derive(Default)]
struct Misfit {
    conflict: Option<String>,
    /// Each obligation the commit broke.
    regressed: Vec<String>,
    /// What kept the checks from a verdict.
    blocked: Option<Failure>,
}

impl Misfit {
    fn is_none(&self) -> bool {
        self.conflict.is_none() && self.regressed.is_empty() && self.blocked.is_none()
    }

    /// What asks the session that wrote the commit, whose edits are `prior_diff`, to mend it.
    fn repair_prompt(&self, prior_diff: &str) -> String {
        let mut prompt = String::new();
        if let Some(conflict) = &self.conflict {
            prompt.push_str(&format!(
                "Integration failed with a merge conflict against earlier closed tasks: {conflict}\n"
            ));
        }
        if !self.regressed.is_empty() {
            prompt.push_str(&format!(
                "Integration failed because combined criteria regressed on the integrated run tree:\n- {}\n",
                self.regressed.join("\n- ")
            ));
        }
        if self.conflict.is_none() {
            prompt.push_str(
                "Your task worktree has been rebased onto the latest run head with your changes applied uncommitted. Repair the regression so all task and earlier criteria pass.\n",
            );
        } else {
            prompt.push_str(
                "Your task worktree contains your edits on the latest run head. Resolve any conflict markers and adapt your changes so all task and earlier criteria pass.\n",
            );
            if !prior_diff.trim().is_empty() {
                prompt.push_str("\n### Prior Task Diff\n```diff\n");
                prompt.push_str(prior_diff);
                prompt.push_str("\n```\n");
            }
        }
        prompt
    }

    fn into_failure(self) -> Failure {
        self.blocked.unwrap_or_else(|| Failure::Merge {
            conflicts: self.conflict.into_iter().collect(),
            broken_criteria: self.regressed,
        })
    }
}

impl Integration<'_> {
    /// Puts `step` on the branch after the head.
    pub(super) async fn integrate(self, step: FinishedStep<'_>) -> Integrated {
        let FinishedStep {
            step,
            tree,
            commit,
            session: mut live,
        } = step;
        let mut login_changed = None;
        let placed = self
            .place(step, &tree, commit, &mut live, &mut login_changed)
            .await;
        Integrated {
            tree,
            placed,
            login_changed,
        }
    }

    async fn place(
        &self,
        step: &PlanStep,
        tree: &StepTree,
        commit: Option<String>,
        live: &mut Option<Box<OpenTaskSession>>,
        login_changed: &mut Option<LoginChange>,
    ) -> Result<(), Unplaced> {
        let PlanVisit {
            engine,
            run_id,
            run_tree,
            spec,
            ..
        } = *self.visit;
        let head = self.head.as_str();
        let mut commit = commit.unwrap_or_else(|| head.to_owned());
        let mut tasks_to_verify = self.closed.clone();
        tasks_to_verify.siblings.push(step.clone());

        let mut repair_round = 0;
        let integrated = loop {
            if let Some(why) = self.interrupted() {
                tear_down_live(engine, live, login_changed).await;
                return Err(why);
            }
            let mut misfit = Misfit::default();
            let integrated = if commit == head {
                head.to_owned()
            } else {
                match engine.workspace().integrate_task_commit(run_tree, &commit) {
                    Ok(sha) => sha,
                    Err(err) => {
                        misfit.conflict = Some(err.to_string());
                        head.to_owned()
                    }
                }
            };
            if misfit.conflict.is_none() {
                match self.judge(&tasks_to_verify).await {
                    Ok(IntegrationJudgment::Checked(regressed)) => misfit.regressed = regressed,
                    Ok(IntegrationJudgment::Blocked(failure)) => misfit.blocked = Some(failure),
                    Err(err) => {
                        if integrated != head {
                            // best-effort: roll back run tree on judge error.
                            let _ = engine.workspace().reset_tree_hard(run_tree, head);
                        }
                        // best-effort: close task session on error.
                        close_live(engine, live, login_changed).await;
                        return Err(Unplaced::Fault(err));
                    }
                }
            }

            if let Some(why) = self.interrupted() {
                tear_down_live(engine, live, login_changed).await;
                return Err(self.taken_back(&integrated, why));
            }
            if misfit.is_none() {
                self.release(live.take(), &integrated, login_changed)
                    .await?;
                break integrated;
            }

            // Roll back regressed commit so it never enters the run branch.
            if integrated != head {
                if let Err(err) = engine.workspace().reset_tree_hard(run_tree, head) {
                    // best-effort: close task session on rollback error.
                    close_live(engine, live, login_changed).await;
                    tracing::warn!(%err, "failed to roll back regressed integration commit");
                    return Err(Unplaced::Fault(
                        ProtocolError::new(
                            ErrorCode::Internal,
                            Some("workspace"),
                            "Could not roll back the regressed integration commit.",
                        )
                        .with_fix("Inspect the repository state or daemon logs and retry."),
                    ));
                }
            }

            // Attempt warm in-session repair before failing with `Failure::Merge`.
            if misfit.blocked.is_none() && repair_round < MAX_INTEGRATION_REPAIRS {
                if let Some(session) = live.as_mut() {
                    let prior_diff = engine
                        .workspace()
                        .git()
                        .diff_unified(&tree.path, &session.inv.base_commit, Some(&commit))
                        .unwrap_or_default();
                    // A repair can itself pause for approval. Record the new base and worktree
                    // binding before the next turn can open a decision.
                    let ready =
                        restart_for_repair(engine, &session.inv, step, &commit, head, tree.binding)
                            .and_then(|()| {
                                materialize_proofs(&tree.path, step, spec, ProofCheckout::Fresh)
                            });
                    if let Err(err) = ready {
                        // best-effort: release the task after a failed checkout or a rejected proof.
                        close_live(engine, live, login_changed).await;
                        return Err(Unplaced::Fault(err));
                    }
                    session.update_for_repair(head.to_owned(), self.closed.clone());
                    self.shared.repairing.store(true, Ordering::Release);
                    let repaired = session
                        .repair_integration(engine, misfit.repair_prompt(&prior_diff))
                        .await;
                    self.shared.repairing.store(false, Ordering::Release);
                    // The checks that follow can take long, and the place is free.
                    engine.run_wakes().wake(run_id);
                    match repaired {
                        Ok(VisitOutcome::Finished { commit_sha, .. }) => {
                            commit = commit_sha.unwrap_or_else(|| head.to_owned());
                            repair_round += 1;
                            continue;
                        }
                        // A failed correctness check leaves the integration broken. Other
                        // failures must follow their own route.
                        Ok(VisitOutcome::Failed(
                            Failure::Criteria { .. } | Failure::Guards { .. },
                        )) => {}
                        Ok(VisitOutcome::Failed(failure)) => {
                            if let Failure::Session { cause } = &failure {
                                lose_live(engine, live, login_changed, cause).await;
                            }
                            misfit.blocked = Some(failure);
                        }
                        Err(error) => {
                            tear_down_live(engine, live, login_changed).await;
                            return Err(Unplaced::Fault(error));
                        }
                        Ok(VisitOutcome::Parked) => {
                            if let Some(open) = live.take() {
                                // best-effort: close parked repair session.
                                note_login_change(
                                    login_changed,
                                    open.close_with_reason(engine, "parked")
                                        .await
                                        .ok()
                                        .and_then(ProcessEnd::into_login_change),
                                );
                            }
                            return Err(Unplaced::Parked);
                        }
                        Ok(VisitOutcome::Stopped(reason)) => {
                            // best-effort: close stopped repair session.
                            close_live(engine, live, login_changed).await;
                            return Err(Unplaced::Stopped(reason));
                        }
                    }
                }
            }

            // best-effort: close task session after exhausting integration repairs.
            close_live(engine, live, login_changed).await;
            return Err(Unplaced::Failed(misfit.into_failure()));
        };

        if let Some(why) = self.interrupted() {
            return Err(self.taken_back(&integrated, why));
        }
        engine.pass(Gap::BeforeClosed);
        let closed = self.visit.closes(step, integrated.clone());
        engine
            .append_next_event(run_id, Actor::engine(), closed)
            .map_err(|err| self.taken_back(&integrated, Unplaced::Fault(err)))
    }

    /// What keeps the step from the branch whatever its checks say. The account of a session
    /// beside this one can have changed, or the visit can be over.
    fn interrupted(&self) -> Option<Unplaced> {
        if *self.shared.calls_off.borrow() {
            return Some(Unplaced::TakenAway);
        }
        let PlanVisit {
            engine,
            run_id,
            node,
            visit,
            ..
        } = *self.visit;
        interrupted(engine, run_id, node, visit)
    }

    async fn judge(&self, tasks: &ClosedTasks) -> Result<IntegrationJudgment, ProtocolError> {
        let visit = self.visit;
        let fresh_events = visit
            .engine
            .events_for_run(visit.run_id)
            .unwrap_or_default();
        let accepted_contested =
            criterion_evidence(&fresh_events, visit.checked, visit.node).waived;
        verify_integrated_tasks_hold(
            visit.engine,
            visit.run_id,
            &self.state,
            visit.run_tree,
            tasks,
            visit.spec,
            &accepted_contested,
        )
        .await
    }

    /// Closes the session whose work fits. Work of a session that replaced the login's account
    /// never enters the run branch.
    async fn release(
        &self,
        live: Option<Box<OpenTaskSession>>,
        integrated: &str,
        login_changed: &mut Option<LoginChange>,
    ) -> Result<(), Unplaced> {
        let Some(open) = live else { return Ok(()) };
        let ended = open.close(self.visit.engine).await;
        let ended = ended.map_err(|err| self.taken_back(integrated, Unplaced::Fault(err)))?;
        let Some(change) = ended.into_login_change() else {
            return Ok(());
        };
        let failure = change.clone().into_failure();
        note_login_change(login_changed, Some(change));
        Err(self.taken_back(integrated, Unplaced::Failed(failure)))
    }

    /// `why` once the tree of the run is back at the head, or what kept it from going back.
    fn taken_back(&self, integrated: &str, why: Unplaced) -> Unplaced {
        let PlanVisit {
            engine, run_tree, ..
        } = *self.visit;
        match put_back(engine, run_tree, &self.head, integrated) {
            Ok(()) => why,
            Err(err) => Unplaced::Fault(err),
        }
    }
}

/// What checking the integrated tasks on the run tree found.
pub(super) enum IntegrationJudgment {
    /// Every check ran; each entry names an obligation the integration broke.
    Checked(Vec<String>),
    /// The judgment could not reach a verdict: a check was inconclusive, or a check's launch
    /// was refused. The node's visit fails with it.
    Blocked(Failure),
}

/// What took the visit away from the integration, if anything did.
pub(super) fn interrupted(
    engine: &Engine,
    run: &RunId,
    node: &NodePath,
    visit: u32,
) -> Option<Unplaced> {
    if engine.is_shutting_down() {
        return Some(Unplaced::TakenAway);
    }
    match engine.fold_run_state(run) {
        Ok(state) if state.works_at(node, visit) => None,
        Ok(_) => Some(Unplaced::TakenAway),
        Err(err) => Some(Unplaced::Fault(err)),
    }
}

fn put_back(
    engine: &Engine,
    tree: &Path,
    base: &str,
    integrated: &str,
) -> Result<(), ProtocolError> {
    let ws = engine.workspace();
    if integrated != base
        && ws
            .git()
            .rev_parse(tree, "HEAD")
            .is_ok_and(|head| head == integrated)
    {
        ws.git()
            .run(tree, &["reset", "--keep", base])
            .map_err(workspace_error)?;
    }
    Ok(())
}

fn restart_for_repair(
    engine: &Engine,
    session: &SessionInvocation,
    task: &PlanStep,
    commit: &str,
    base: &str,
    binding: u64,
) -> Result<(), ProtocolError> {
    if base != session.base_commit {
        engine.append_next_event(
            &session.run_id,
            Actor::engine(),
            EventBody::TaskStarted {
                isolated: true,
                binding_seq: Some(binding),
                repair: Some(yunta_domain::event::TaskRepair {
                    previous_base: session.base_commit.clone(),
                    task_commit: commit.to_owned(),
                }),
                node: session.node.clone(),
                task: task.id.clone(),
                visit: session.visit,
                base_commit: base.to_owned(),
            },
        )?;
        engine
            .workspace()
            .switch_task_base(&session.tree, commit, base)
            .map_err(workspace_error)?;
    }
    Ok(())
}

pub(super) async fn verify_integrated_tasks_hold(
    engine: &Engine,
    run_id: &RunId,
    state: &RunState,
    run_tree: &Path,
    tasks_to_verify: &ClosedTasks,
    accepted_spec: Option<&SpecDocument>,
    accepted_contested: &BTreeSet<String>,
) -> Result<IntegrationJudgment, ProtocolError> {
    if let Some(path) = tasks_to_verify.changed_proof(run_tree, accepted_spec) {
        return Ok(IntegrationJudgment::Checked(vec![format!(
            "Proof file differs from the accepted specification: {}",
            path.escape_debug()
        )]));
    }
    let mut specs = Vec::new();
    let mut gone_checks = Vec::new();
    tasks_to_verify.append_guards(
        &state.config,
        accepted_spec,
        accepted_contested,
        &mut specs,
        &mut gone_checks,
    );
    for g in &state.config.guards {
        let gid = format!("guard:{g}");
        if let Some(def) = state.config.commands.get(g) {
            specs.push(CheckSpec {
                id: gid,
                proves: format!("Guard `{g}` passes"),
                command: def.cmd.clone(),
                is_guard: true,
                is_compile_fast_fail: g.as_str().contains("check")
                    || g.as_str().contains("compile"),
                requires_base_proof: false,
                report_junit: def.report == yunta_domain::config::CommandReportFormat::JunitXml,
                flake_sensitive: def.flake_sensitive,
                repeatable: def.repeatable,
                environment: def.environment.as_ref().map(|e| e.as_str().to_string()),
                command_name: Some(g.as_str().to_string()),
            });
        }
    }
    if specs.is_empty() && gone_checks.is_empty() {
        return Ok(IntegrationJudgment::Checked(Vec::new()));
    }

    let mut regressed = Vec::new();
    if !specs.is_empty() {
        let nonce = next_temp_nonce();
        let sess_dir = engine
            .data_dir()
            .join("r")
            .join(short_run_id(run_id))
            .join(format!("integrate-judge-{nonce}"));
        let env_bindings = engine.active_run_env_bindings(run_id);
        let judged = match engine.run_launch_config(state) {
            Ok(launch_config) => {
                judge_specs_with_command_specs(
                    engine,
                    JudgmentPhase::Work,
                    &specs,
                    run_tree,
                    &sess_dir,
                    &ProcessMark::new(engine.data_dir(), &format!("int-{run_id}-{nonce}")),
                    Some("integrate"),
                    &launch_config,
                    Some(&env_bindings),
                    state.config.limits.judgment_timeout(),
                    0,
                )
                .await
            }
            Err(err) => Err(err.into()),
        };
        let report = match judged {
            Ok(report) => report,
            Err(LaunchFailure::Refused(issue)) => {
                return Ok(IntegrationJudgment::Blocked(Failure::LaunchRefused {
                    issues: vec![issue],
                }))
            }
            Err(LaunchFailure::Engine(err)) => return Err(err),
        };

        for v in report.verdicts {
            if let Some(failure) = super::closing::inconclusive_check(&v) {
                return Ok(IntegrationJudgment::Blocked(failure));
            }
            if v.status == CheckStatus::Red {
                regressed.push(format!(
                    "integrated commit broke earlier criterion `{}`: {}",
                    v.id, v.distilled_output
                ));
            }
        }
    }

    for (id, needle, glob_pat, _) in gone_checks {
        if evaluate_gone_criterion(run_tree, &needle, &glob_pat) {
            regressed.push(format!(
                "integrated commit reintroduced `{needle}` forbidden by `{id}` in `{glob_pat}`"
            ));
        }
    }

    Ok(IntegrationJudgment::Checked(regressed))
}

/// Keeps the first login account change a session reported.
fn note_login_change(seen: &mut Option<LoginChange>, change: Option<LoginChange>) {
    if seen.is_none() {
        *seen = change;
    }
}

/// Tears the live session of the step down, if one is open, keeping the first login change.
async fn tear_down_live(
    engine: &Engine,
    live: &mut Option<Box<OpenTaskSession>>,
    login_changed: &mut Option<LoginChange>,
) {
    if let Some(open) = live.take() {
        note_login_change(
            login_changed,
            open.teardown_without_event(engine)
                .await
                .into_login_change(),
        );
    }
}

/// Closes the live session of the step, if one is open, keeping the first login change.
async fn close_live(
    engine: &Engine,
    live: &mut Option<Box<OpenTaskSession>>,
    login_changed: &mut Option<LoginChange>,
) {
    if let Some(open) = live.take() {
        // best-effort: a session that fails to close has no login change to report.
        note_login_change(
            login_changed,
            open.close(engine)
                .await
                .ok()
                .and_then(ProcessEnd::into_login_change),
        );
    }
}

/// Closes the live session of the step as lost to `cause`, so the question of the failed step says
/// which model could not go on. Not [`close_live`], which says that its work is done.
async fn lose_live(
    engine: &Engine,
    live: &mut Option<Box<OpenTaskSession>>,
    login_changed: &mut Option<LoginChange>,
    cause: &SessionFailureCause,
) {
    if let Some(open) = live.take() {
        let lost = open.close_lost(engine, cause.message(false), Some(cause.clone()));
        // best-effort: a session that fails to close has no login change to report.
        let end = lost.await.ok();
        note_login_change(login_changed, end.and_then(ProcessEnd::into_login_change));
    }
}
