//! Continuous learning loop: automatic Phase A (`RunCompleted`) and Phase B
//! (`PrMergedClean` / `PrMergeRepaired` / `PrHumanRework` / `PrReverted`) signal capture,
//! bounded `learning-proposer` synthesis, real Git branch commits via `HermeticGit`, and
//! Draft-PR-only proposals via `ForgePort`.

use sha2::{Digest as Sha2Digest, Sha256};
use yunta_domain::breakdown::counted;
use yunta_domain::event::{PublicEvent, RunOutcome};
use yunta_domain::fold::RunState;
use yunta_domain::id::RunId;
use yunta_domain::learning::{
    cluster_learning_signals, LearningProposal, LearningProposalStatus, LearningSignal,
    LearningSignalKind, ProposedFileChange, DEFAULT_LEARNING_MAX_RUNS_PER_DAY,
    DEFAULT_LEARNING_MAX_SIGNALS_PER_BATCH, DEFAULT_LEARNING_MIN_CLUSTER_RUNS,
    DEFAULT_LEARNING_MIN_INCIDENCE_PCT,
};
use yunta_domain::metrics::ActorAttributionCeiling;
use yunta_domain::policy::OrgPolicy;
use yunta_forge::port::PullRequestSpec;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{LearningTriggerParams, LearningTriggerResult};
use yunta_store::traits::EventStore;

use crate::engine::Engine;

/// Cursor stream key storing the last processed `learning_events.signal_seq`.
const LEARNING_CURSOR_STREAM: &str = "learning_events";

/// Reader identifier for the learning proposer cursor in `cursors`.
const LEARNING_CURSOR_READER: &str = "learning-proposer";

/// Milliseconds in one 24-hour window for `learning.limits.max_runs_per_day`.
const ONE_DAY_MS: i64 = 24 * 60 * 60 * 1_000;

/// Maximum character length for generated learning rule filenames and branches.
const MAX_LEARNING_SLUG_LEN: usize = 80;

/// Phase A automatic signal capture invoked when a run finishes or closes.
///
/// Honors `policy.learning_allowed` and `policy.actor_attribution_ceiling` (storing zero
/// person identifiers when ceiling is `None`).
pub fn capture_run_completed_signal(
    engine: &Engine,
    run_id: &RunId,
    state: &RunState,
    outcome: Option<RunOutcome>,
) {
    let policy = engine.active_policy();
    if policy.as_ref().is_some_and(|p| !p.learning_allowed) {
        return;
    }
    let project_id = state
        .project
        .as_ref()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| "default".to_string());
    let workflow = state
        .workflow
        .as_ref()
        .map(|w| w.as_str().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let failure_kind = if outcome == Some(RunOutcome::Delivered) {
        None
    } else if state.stop_reason.is_some() {
        Some("run_stopped".to_string())
    } else if outcome == Some(RunOutcome::NoChanges) {
        Some("no_changes".to_string())
    } else {
        Some("run_closed".to_string())
    };
    let signal = LearningSignal {
        signal_seq: 0,
        at_ms: engine.now().as_millis(),
        kind: LearningSignalKind::RunCompleted,
        project_id,
        run_id: run_id.as_str().to_string(),
        area: "eng".to_string(),
        stack: Some(workflow),
        failure_kind,
        file_pattern: None,
        actor_id: None,
    };
    // best-effort: record Phase A/B learning signal without blocking run or merge transitions.
    let _ = engine.record_learning_signal(signal, policy.as_ref());
}

/// Phase B automatic post-delivery signal capture recording `PrMergedClean`,
/// `PrMergeRepaired`, or `PrHumanRework` after comparing PR commits against Yunta-authored SHAs.
pub fn capture_merge_outcome_signal(
    engine: &Engine,
    project_id: &str,
    run_id: &str,
    _pr_number: u64,
    had_repair: bool,
    had_external_commits: bool,
) {
    let policy = engine.active_policy();
    if policy.as_ref().is_some_and(|p| !p.learning_allowed) {
        return;
    }
    let (kind, failure_kind) = if had_external_commits {
        (
            LearningSignalKind::PrHumanRework,
            Some("human_rework".to_string()),
        )
    } else if had_repair {
        (
            LearningSignalKind::PrMergeRepaired,
            Some("merge_repair".to_string()),
        )
    } else {
        (LearningSignalKind::PrMergedClean, None)
    };
    let signal = LearningSignal {
        signal_seq: 0,
        at_ms: engine.now().as_millis(),
        kind,
        project_id: project_id.to_string(),
        run_id: run_id.to_string(),
        area: "eng".to_string(),
        stack: Some("merge-queue".to_string()),
        failure_kind,
        file_pattern: None,
        actor_id: None,
    };
    // best-effort: record Phase A/B learning signal without blocking run or merge transitions.
    let _ = engine.record_learning_signal(signal, policy.as_ref());
}

/// Phase B post-merge revert detection hook: records `PrReverted`, publishes
/// `PublicEvent::PrPostMergeReverted`, and immediately demotes Level 3 adoption to Level 2.
pub fn capture_post_merge_revert_signal(
    engine: &Engine,
    project_id: &str,
    run_id: &str,
    pr_number: u64,
    merge_sha: &str,
) -> Result<(), ProtocolError> {
    let now_ms = engine.now().as_millis();
    let policy = engine.active_policy();
    if !policy.as_ref().is_some_and(|p| !p.learning_allowed) {
        let signal = LearningSignal {
            signal_seq: 0,
            at_ms: now_ms,
            kind: LearningSignalKind::PrReverted,
            project_id: project_id.to_string(),
            run_id: run_id.to_string(),
            area: "eng".to_string(),
            stack: Some("post-merge".to_string()),
            failure_kind: Some("pr_reverted".to_string()),
            file_pattern: None,
            actor_id: None,
        };
        // best-effort: record PrReverted signal when learning is enabled.
        let _ = engine.record_learning_signal(signal, policy.as_ref());
    }
    // best-effort: publish PrPostMergeReverted public event to subscribers and webhooks.
    let _ = engine.store_arc().publish_public_event(
        now_ms,
        run_id,
        &PublicEvent::PrPostMergeReverted {
            project_id: project_id.to_string(),
            pr_number,
            merge_sha: merge_sha.to_string(),
        },
    );
    // best-effort: demote any Level 3 adoption state on this project back to Level 2 immediately.
    let _ = engine.demote_project_adoption_to_level_2(project_id, now_ms);
    Ok(())
}

/// Bounded `learning-proposer` trigger: validates every change via the strict AST
/// anti-weakening guard, checks `max_runs_per_day`, `max_signals_per_batch`, `cursors`,
/// `reject_cooldown`, writes real branch commits via `HermeticGit`, and opens Draft PRs
/// via `ForgePort`.
pub fn trigger_learning_proposals(
    engine: &Engine,
    params: &LearningTriggerParams,
    policy: Option<&OrgPolicy>,
) -> Result<LearningTriggerResult, ProtocolError> {
    if policy.is_some_and(|p| !p.learning_allowed) {
        return Err(ProtocolError::refused(
            "feature_disabled",
            "learning loop is disabled by organization policy",
        ));
    }

    // 1. Reject path traversal / forbidden `.git/**` / `spec/**` and enforce strict AST anti-weakening guard
    //    against the authoritative `base_branch` content (never trusting caller-supplied `before`).
    let cfg = engine.load_config();
    let base_branch = engine.resolve_default_base_branch(None);
    let judge_patterns = cfg.run.judges;
    let target_source = params
        .target_source_id
        .clone()
        .unwrap_or_else(|| "project-knowledge".to_string());
    let target_source_is_required = engine.knowledge().sources().ok().is_some_and(|srcs| {
        srcs.iter()
            .any(|s| s.source_id == target_source && s.required)
    });
    let mut verified_changes = Vec::with_capacity(params.changes.len());
    let mut caller_changes = Vec::with_capacity(params.changes.len());
    let mut has_untracked_caller_before = false;
    for change in &params.changes {
        validate_safe_proposal_path(&change.path)?;
        let authoritative_before = read_authoritative_before(engine, &base_branch, &change.path);
        if authoritative_before.is_none() && !change.before.is_empty() {
            has_untracked_caller_before = true;
        }
        let required_doc = change.is_required_source_doc || target_source_is_required;
        verified_changes.push(ProposedFileChange {
            path: change.path.clone(),
            before: authoritative_before.unwrap_or_default(),
            after: change.after.clone(),
            is_required_source_doc: required_doc,
        });
        caller_changes.push(ProposedFileChange {
            path: change.path.clone(),
            before: change.before.clone(),
            after: change.after.clone(),
            is_required_source_doc: required_doc,
        });
    }
    let mut verdict = yunta_domain::learning::check_learning_proposal_guard_with_judges(
        &verified_changes,
        &judge_patterns,
    )
    .map_err(|e| {
        ProtocolError::new(
            ErrorCode::Forbidden,
            Some("learning_guard_violation"),
            e.to_string(),
        )
    })?;
    if has_untracked_caller_before {
        let caller_verdict = yunta_domain::learning::check_learning_proposal_guard_with_judges(
            &caller_changes,
            &judge_patterns,
        )
        .map_err(|e| {
            ProtocolError::new(
                ErrorCode::Forbidden,
                Some("learning_guard_violation"),
                e.to_string(),
            )
        })?;
        verdict.requires_human_judge_review |= caller_verdict.requires_human_judge_review;
    }

    let now_ms = engine.now().as_millis();
    let store = engine.store_arc();
    let existing_proposals = store.list_learning_proposals().map_err(store_err)?;

    // 2. Enforce `learning.limits.max_runs_per_day` (default 3).
    let recent_runs_24h = existing_proposals
        .iter()
        .filter(|p| now_ms.saturating_sub(p.created_at_ms) < ONE_DAY_MS)
        .count();
    let max_per_day = usize::try_from(DEFAULT_LEARNING_MAX_RUNS_PER_DAY).unwrap_or(3);
    if recent_runs_24h >= max_per_day {
        return Err(ProtocolError::refused(
            "learning_daily_limit_reached",
            format!(
                "learning proposer reached daily cap of {}",
                counted(max_per_day, "proposal", "proposals")
            ),
        ));
    }

    // 3. Respect `learning_signal_cursor` in `cursors`, `policy.learning_retention_max_days`,
    //    and `max_signals_per_batch` (default 100).
    let retention_cutoff_ms = policy
        .map(|p| p.learning_retention_max_days)
        .filter(|&days| days > 0)
        .map(|days| now_ms.saturating_sub(i64::from(days).saturating_mul(ONE_DAY_MS)));
    if let Some(cutoff) = retention_cutoff_ms {
        // best-effort: prune expired learning signals beyond organization retention window.
        let _ = store.prune_learning_before(cutoff);
    }
    let cursor_seq = store
        .get_cursor(LEARNING_CURSOR_STREAM, LEARNING_CURSOR_READER)
        .map_err(store_err)?
        .unwrap_or(0);
    let batch_limit = DEFAULT_LEARNING_MAX_SIGNALS_PER_BATCH;
    let mut signals = store
        .list_learning_signals(cursor_seq, batch_limit)
        .map_err(store_err)?;
    if signals.is_empty() && cursor_seq > 0 {
        // Explicit trigger with no brand-new signals since cursor falls back to inspecting
        // the latest bounded window so manual `learning.trigger` remains deterministic.
        signals = store
            .list_learning_signals(0, batch_limit)
            .map_err(store_err)?;
    }
    if let Some(cutoff) = retention_cutoff_ms {
        signals.retain(|s| s.at_ms >= cutoff);
    }
    signals = signals
        .into_iter()
        .map(|s| apply_learning_policy(s, policy))
        .collect();

    let max_seen_seq = signals
        .iter()
        .map(|s| s.signal_seq)
        .max()
        .unwrap_or(cursor_seq);

    let clusters = cluster_learning_signals(
        &signals,
        DEFAULT_LEARNING_MIN_CLUSTER_RUNS,
        DEFAULT_LEARNING_MIN_INCIDENCE_PCT,
    );

    // Verify `writable_by_learning` policy allowlist when configured by organization policy.
    if let Some(pol) = policy {
        if !pol.learning_writable_allow.is_empty()
            && !pol
                .learning_writable_allow
                .iter()
                .any(|allowed| allowed == &target_source || allowed == "*")
        {
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("learning_source_not_writable"),
                format!(
                    "knowledge source `{target_source}` is not in `policy.learning_writable_allow`"
                ),
            ));
        }
    }

    let mut opened = Vec::new();
    let mut skipped_cooldown = 0usize;

    for cluster in &clusters {
        if recent_runs_24h.saturating_add(opened.len()) >= max_per_day {
            break;
        }
        let blocked = existing_proposals.iter().any(|p| {
            p.cluster_key == cluster.cluster_key
                && (p.status == LearningProposalStatus::DraftPrOpen
                    || p.cooldown_until_ms.is_some_and(|until| now_ms < until))
        });
        if blocked {
            skipped_cooldown += 1;
            continue;
        }
        let slug = yunta_domain::expr::slugify(&cluster.cluster_key, MAX_LEARNING_SLUG_LEN);
        let target_path = format!("rules/{slug}.md");
        let head_branch = format!("learning/{slug}");
        let title = format!(
            "Learning proposal: address {} ({})",
            cluster.failure_kind, cluster.area
        );
        let body = format!(
            "Draft proposal generated from {} ({}% incidence).\n\nTarget: `{}`\nRequires human judge review: {}",
            counted(cluster.signal_count, "recurring signal", "recurring signals"),
            cluster.incidence_pct,
            target_path,
            verdict.requires_human_judge_review
        );

        let files_to_commit: Vec<(String, String)> = if !params.changes.is_empty() {
            params
                .changes
                .iter()
                .map(|c| (c.path.clone(), c.after.clone()))
                .collect()
        } else {
            let markdown = format!(
                "# Learning Rule: {}\n\n- Area: `{}`\n- Stack: `{}`\n- Recurring signals: {} ({}% incidence)\n\n## Guidance\n\nPrevent recurring `{}` failures by enforcing automated checks before delivery.\n",
                cluster.failure_kind,
                cluster.area,
                cluster.stack,
                cluster.signal_count,
                cluster.incidence_pct,
                cluster.failure_kind
            );
            vec![(target_path.clone(), markdown)]
        };

        let remote = engine.load_config().run.forge.remote;
        engine.check_forge_publication_to(&remote)?;
        let head_sha = commit_learning_branch(
            engine,
            &remote,
            &base_branch,
            &head_branch,
            &title,
            &cluster.cluster_key,
            &files_to_commit,
        )?;

        let pr = engine
            .forge_port()
            .open_pull_request(
                &PullRequestSpec {
                    head_branch,
                    base_branch: base_branch.clone(),
                    title: title.clone(),
                    body: body.clone(),
                    draft: true,
                },
                &head_sha,
            )
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("forge"), e.to_string()))?;

        let proposal = LearningProposal {
            proposal_id: format!("LP-{}", pr.number),
            cluster_key: cluster.cluster_key.clone(),
            target_source_id: target_source.clone(),
            target_path,
            title,
            summary: body,
            status: LearningProposalStatus::DraftPrOpen,
            pr_number: Some(pr.number),
            pr_url: Some(pr.url),
            cooldown_until_ms: None,
            requires_human_judge_review: verdict.requires_human_judge_review,
            created_at_ms: now_ms,
        };
        store
            .upsert_learning_proposal(&proposal)
            .map_err(store_err)?;
        opened.push(proposal);
        // At most 1 open Draft PR per trigger batch for the target source.
        break;
    }

    if max_seen_seq > cursor_seq {
        // best-effort: advance learning signal cursor after processing batch.
        let _ = store.set_cursor(LEARNING_CURSOR_STREAM, LEARNING_CURSOR_READER, max_seen_seq);
    }

    Ok(LearningTriggerResult {
        clusters_considered: clusters.len(),
        proposals_opened: opened,
        skipped_cooldown,
    })
}

fn validate_safe_proposal_path(raw: &str) -> Result<(), ProtocolError> {
    let norm = raw.trim().trim_start_matches("./");
    if norm.is_empty()
        || norm.starts_with('/')
        || norm.contains('\\')
        || norm
            .split('/')
            .any(|seg| seg == ".." || seg.eq_ignore_ascii_case(".git"))
        || norm == "spec"
        || norm.starts_with("spec/")
    {
        return Err(ProtocolError::new(
            ErrorCode::Forbidden,
            Some("learning_unsafe_path"),
            format!("learning proposal target path `{raw}` is forbidden"),
        ));
    }
    Ok(())
}

/// Creates a real Git branch commit via `HermeticGit` inside an isolated temporary worktree
/// and returns the resulting commit SHA. Falls back to a deterministic digest only when
/// `engine.project_root()` is not a Git repository (unit tests without a repo).
fn commit_learning_branch(
    engine: &Engine,
    remote: &str,
    base_branch: &str,
    head_branch: &str,
    title: &str,
    cluster_key: &str,
    files: &[(String, String)],
) -> Result<String, ProtocolError> {
    let project_root = engine.project_root();
    if !project_root.join(".git").exists() {
        let mut h = Sha256::new();
        h.update(head_branch.as_bytes());
        h.update(title.as_bytes());
        for (p, content) in files {
            h.update(p.as_bytes());
            h.update(content.as_bytes());
        }
        return Ok(const_hex::encode(h.finalize()));
    }

    let git = engine.workspace().git();
    let base_sha = git
        .rev_parse(project_root, base_branch)
        .or_else(|_| git.rev_parse(project_root, "HEAD"))
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("git"), e.to_string()))?;

    let tmp_wt = tempfile::TempDir::new().map_err(|e| {
        ProtocolError::new(
            ErrorCode::Internal,
            Some("io"),
            format!("temp worktree: {e}"),
        )
    })?;
    let wt_path = tmp_wt.path().join("proposal-tree");
    git.add_worktree(project_root, &wt_path, &base_sha)
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("git"), e.to_string()))?;

    let commit_res: Result<String, ProtocolError> = (|| {
        git.run(&wt_path, &["checkout", "-B", head_branch])
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("git"), e.to_string()))?;
        for (rel_path, content) in files {
            let dest = wt_path.join(rel_path);
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string())
                })?;
            }
            std::fs::write(&dest, content)
                .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
        }
        let msg = format!("{title}\n\nYunta-Learning-Proposal: {cluster_key}\n");
        let sha = git
            .commit_all(&wt_path, &msg)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("git"), e.to_string()))?
            .unwrap_or_else(|| base_sha.clone());
        // Push the branch if a configured remote exists.
        if git
            .run(project_root, &["remote", "get-url", "--", remote])
            .is_ok()
        {
            let remote_auth = engine.remote_git_auth();
            // best-effort: fast-forward push learning proposal branch when configured remote is reachable.
            let _ = git.push_commit_with_auth(
                project_root,
                remote,
                &sha,
                head_branch,
                None,
                &remote_auth,
            );
        }
        Ok(sha)
    })();

    // best-effort: detach temporary worktree from git worktree registry before TempDir drops.
    let _ = git.remove_worktree(project_root, &wt_path);
    commit_res
}

/// Maximum length of a structured `failure_kind` classification slug permitted when
/// `policy.learning_raw_comments_allowed` is `false`.
const MAX_STRUCTURED_FAILURE_KIND_LEN: usize = 64;

/// Returns `true` when `raw` is a structured classifier slug rather than free-form comment text.
fn is_structured_failure_slug(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= MAX_STRUCTURED_FAILURE_KIND_LEN
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':' | b'.'))
}

/// Applies both `policy.actor_attribution_ceiling` and `policy.learning_raw_comments_allowed`
/// to a [`LearningSignal`]. When raw comments are disallowed, any free-form text in
/// `failure_kind` is replaced with a coarse structured classification.
#[must_use]
pub fn apply_learning_policy(
    mut signal: LearningSignal,
    policy: Option<&OrgPolicy>,
) -> LearningSignal {
    let ceiling = policy.map_or(ActorAttributionCeiling::None, |p| {
        p.actor_attribution_ceiling
    });
    signal = apply_attribution_ceiling(signal, ceiling);
    let raw_comments_allowed = policy.is_some_and(|p| p.learning_raw_comments_allowed);
    if !raw_comments_allowed {
        if let Some(ref fk) = signal.failure_kind {
            if !is_structured_failure_slug(fk) {
                signal.failure_kind = match signal.kind {
                    LearningSignalKind::PrHumanRework => Some("human_rework".to_string()),
                    LearningSignalKind::PrMergeRepaired => Some("merge_repair".to_string()),
                    LearningSignalKind::PrReverted => Some("pr_reverted".to_string()),
                    LearningSignalKind::RunCompleted | LearningSignalKind::PrMergedClean => None,
                };
            }
        }
    }
    signal
}

/// Enforces `policy.actor_attribution_ceiling` on a learning signal:
/// - `None`: strips `actor_id` completely.
/// - `Team`: preserves only `team:`-prefixed group labels and strips individual actor identities.
/// - `Individual`: preserves `actor_id`.
#[must_use]
pub fn apply_attribution_ceiling(
    mut signal: LearningSignal,
    ceiling: ActorAttributionCeiling,
) -> LearningSignal {
    match ceiling {
        ActorAttributionCeiling::None => {
            signal.actor_id = None;
        }
        ActorAttributionCeiling::Team => {
            if !signal
                .actor_id
                .as_deref()
                .is_some_and(|id| id.starts_with("team:"))
            {
                signal.actor_id = None;
            }
        }
        ActorAttributionCeiling::Individual => {}
    }
    signal
}

fn read_authoritative_before(engine: &Engine, base_branch: &str, rel_path: &str) -> Option<String> {
    let norm = rel_path.trim().trim_start_matches("./");
    let project_root = engine.project_root();
    if project_root.join(".git").exists() {
        let git = engine.workspace().git();
        if let Ok(content) = git.show_file_at_rev(project_root, base_branch, norm) {
            return Some(content);
        }
        if let Ok(content) = git.show_file_at_rev(project_root, "HEAD", norm) {
            return Some(content);
        }
        return None;
    }
    std::fs::read_to_string(project_root.join(norm)).ok()
}

fn store_err(err: yunta_store::traits::StoreError) -> ProtocolError {
    crate::engine::store_error_to_protocol(err)
}
