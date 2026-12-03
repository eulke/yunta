//! What a session writes, formatted between turns before criteria or scope
//! judgement runs.
//!
//! Each candidate path from the turn's tool writes/edits and the worktree
//! diff that the active fence allows and a `format:` rule covers is handed
//! to that rule's command, with every such file as an argument. The
//! formatters of one between-turn pass share one time bound, and a command
//! still running when it ends is stopped. The engine compares file digests
//! on either side of the run and returns [`FormatNote`]s for changed,
//! failed, or timed-out formatters so a follow-up turn sees them.

use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use yunta_core::fence::{Fence, Verdict};
use yunta_core::protected::Pathspecs;
use yunta_core::{Confinement, ContentHash, FormatNote, Redactor, TreeId};
use yunta_sandbox::{SandboxOptions, SandboxPolicy};

/// Shared wall-clock budget (ms) for one between-turn formatting pass so slow
/// formatters cannot stall turns indefinitely.
const FORMAT_MS: u64 = 5_000;

use super::host::Formatter;
use crate::process::{spawn_governed, CommandOutput, GovernedCommand, Outcome, Supervision};

/// What one run of a formatter left: exit code, timeout flag, elapsed ms,
/// and redacted output tail lines.
struct Ran {
    exit_code: i32,
    timed_out: bool,
    duration_ms: u64,
    printed: Vec<String>,
}

/// What a formatter's command left when it ended.
struct Spawned {
    exit_code: i32,
    timed_out: bool,
    lines: Vec<String>,
}

/// Inputs for a between-turn formatter pass over a checkout.
pub(crate) struct BetweenTurnsFormat<'a> {
    pub(crate) formatters: &'a [Formatter],
    pub(crate) cwd: &'a Path,
    pub(crate) fence: &'a Fence,
    pub(crate) confinement: &'a Confinement,
    pub(crate) written_targets: &'a [PathBuf],
    pub(crate) turn_start_tree: Option<&'a TreeId>,
    pub(crate) pathspecs: &'a Pathspecs,
    pub(crate) redactor: &'a Redactor,
    pub(crate) supervision: Supervision<'a>,
}

/// Formats candidate files modified during a turn before criteria and scope
/// checks run. Returns notes for formatters that changed files, failed, or
/// timed out.
pub(crate) async fn format_between_turns(req: BetweenTurnsFormat<'_>) -> Vec<FormatNote> {
    if req.formatters.is_empty() {
        return Vec::new();
    }
    let candidates = collect_candidates(&req).await;
    if candidates.is_empty() {
        return Vec::new();
    }
    let written = formattable(req.cwd, req.fence, req.confinement, &candidates).await;
    if written.is_empty() {
        return Vec::new();
    }
    let deadline = Instant::now() + Duration::from_millis(FORMAT_MS);
    let mut notes = Vec::new();
    let mut taken: Vec<PathBuf> = Vec::new();
    for formatter in req.formatters {
        let covered: Vec<PathBuf> = written
            .iter()
            .filter(|path| !taken.contains(*path) && formatter.covers(path))
            .cloned()
            .collect();
        if covered.is_empty() {
            continue;
        }
        taken.extend(covered.iter().cloned());
        if let Some(note) = formatted(
            req.cwd,
            req.confinement,
            formatter,
            covered,
            deadline,
            req.redactor,
            req.supervision,
        )
        .await
        {
            notes.push(note);
        }
    }
    notes
}

/// Union of `written_targets` from `ToolUse` events and git diff paths since
/// `turn_start_tree` (when in a git checkout), preserving order without
/// duplicates.
async fn collect_candidates(req: &BetweenTurnsFormat<'_>) -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = req.written_targets.to_vec();
    if let Some(start_tree) = req.turn_start_tree {
        if let Ok(now_tree) =
            crate::task_cycle::content_of(req.cwd, req.pathspecs, req.supervision).await
        {
            if let Ok(diff_paths) = crate::scope::changed_between(
                req.cwd,
                start_tree.as_str(),
                now_tree.as_str(),
                req.supervision,
            )
            .await
            {
                for path in diff_paths {
                    if !candidates.contains(&path) {
                        candidates.push(path);
                    }
                }
            }
        }
    }
    candidates
}

/// Normalizes `path` relative to `cwd` when it sits under `cwd`, stripping
/// leading `./` components.
fn normalize_relative(cwd: &Path, path: &Path) -> Option<PathBuf> {
    let stripped = if path.is_absolute() {
        path.strip_prefix(cwd).ok()?
    } else {
        path
    };
    let mut clean = PathBuf::new();
    for component in stripped.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => clean.push(part),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!clean.as_os_str().is_empty()).then_some(clean)
}

/// Of `paths`, existing non-symlink regular files inside `cwd` whose resolved
/// parent stays within `cwd` and whose resolved path is allowed by `fence`,
/// each once and relative to `cwd`.
async fn formattable(
    cwd: &Path,
    fence: &Fence,
    confinement: &Confinement,
    paths: &[PathBuf],
) -> Vec<PathBuf> {
    let Ok(canonical_cwd) = tokio::fs::canonicalize(cwd).await else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for path in paths {
        let Some(relative) = normalize_relative(cwd, path) else {
            continue;
        };
        if !matches!(fence.judge(cwd, &relative, confinement), Verdict::Allowed) {
            continue;
        }
        if is_confined_regular_file(cwd, &canonical_cwd, &relative, fence, confinement).await
            && !files.contains(&relative)
        {
            files.push(relative);
        }
    }
    files
}

/// Checks that `relative` under `cwd` is a real regular file (not a symlink)
/// whose canonicalized parent stays within `canonical_cwd` and whose real
/// path is also allowed by `fence`.
async fn is_confined_regular_file(
    cwd: &Path,
    canonical_cwd: &Path,
    relative: &Path,
    fence: &Fence,
    confinement: &Confinement,
) -> bool {
    let absolute = cwd.join(relative);
    let Ok(meta) = tokio::fs::symlink_metadata(&absolute).await else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return false;
    }
    let Some(parent) = absolute.parent() else {
        return false;
    };
    let Ok(canonical_parent) = tokio::fs::canonicalize(parent).await else {
        return false;
    };
    let Ok(canonical_rel_parent) = canonical_parent.strip_prefix(canonical_cwd) else {
        return false;
    };
    let Some(name) = relative.file_name() else {
        return false;
    };
    let canonical_rel = canonical_rel_parent.join(name);
    matches!(
        fence.judge(cwd, &canonical_rel, confinement),
        Verdict::Allowed
    )
}

/// Runs `formatter` on `paths` and returns what the session should be told,
/// if anything.
async fn formatted(
    cwd: &Path,
    confinement: &Confinement,
    formatter: &Formatter,
    paths: Vec<PathBuf>,
    deadline: Instant,
    redactor: &Redactor,
    supervision: Supervision<'_>,
) -> Option<FormatNote> {
    let before = digests(cwd, &paths).await;
    let run = run_formatter(
        cwd,
        confinement,
        formatter,
        &paths,
        deadline,
        redactor,
        supervision,
    )
    .await;
    let after = digests(cwd, &paths).await;
    let changed: Vec<PathBuf> = paths
        .iter()
        .zip(before.iter().zip(&after))
        .filter(|(_, (before, after))| before != after)
        .map(|(path, _)| path.clone())
        .collect();
    told(formatter, changed, &run)
}

/// `formatter`'s command over `paths`, stopped at `deadline`.
async fn run_formatter(
    cwd: &Path,
    confinement: &Confinement,
    formatter: &Formatter,
    paths: &[PathBuf],
    deadline: Instant,
    redactor: &Redactor,
    supervision: Supervision<'_>,
) -> Ran {
    let started = Instant::now();
    let spawned = spawned(
        cwd,
        confinement,
        formatter,
        paths,
        deadline.saturating_duration_since(started),
        supervision,
    )
    .await;
    let duration_ms = yunta_core::units::whole_millis(started.elapsed());
    let printed: Vec<String> = spawned
        .lines
        .iter()
        .map(|line| redactor.text(line))
        .collect();
    Ran {
        exit_code: spawned.exit_code,
        timed_out: spawned.timed_out,
        duration_ms,
        printed,
    }
}

fn confined_formatter_command(
    cwd: &Path,
    confinement: &Confinement,
    formatter: &Formatter,
    paths: &[PathBuf],
    limit: Duration,
    supervision: Supervision<'_>,
) -> Result<GovernedCommand, yunta_sandbox::SandboxError> {
    let policy = SandboxPolicy::from_confinement(
        confinement,
        SandboxOptions {
            cwd: cwd.to_path_buf(),
            extra_writable: Vec::new(),
            extra_readable: Vec::new(),
            allow_loopback: false,
        },
    )?;
    let script = format!("{} \"$@\"", formatter.command);
    let command = paths
        .iter()
        .fold(
            GovernedCommand::shell(cwd, &script).arg("yunta-format"),
            |command, path| command.arg(path.display().to_string()),
        )
        .timeout(limit);
    command.wrap_sandbox(&policy, supervision.path)
}

/// `formatter`'s command over `paths`, given `limit` to finish in.
async fn spawned(
    cwd: &Path,
    confinement: &Confinement,
    formatter: &Formatter,
    paths: &[PathBuf],
    limit: Duration,
    supervision: Supervision<'_>,
) -> Spawned {
    let command =
        match confined_formatter_command(cwd, confinement, formatter, paths, limit, supervision) {
            Ok(cmd) => cmd,
            Err(error) => {
                tracing::warn!(
                    formatter = %formatter.run,
                    error = %error,
                    "between-turn formatter failed to build sandbox"
                );
                return Spawned {
                    exit_code: -1,
                    timed_out: false,
                    lines: vec![error.to_string()],
                };
            }
        };
    match spawn_governed(command, supervision).await {
        Ok(outcome) => {
            let printed = CommandOutput::of(&outcome);
            Spawned {
                exit_code: outcome.exit_code(),
                timed_out: matches!(outcome, Outcome::TimedOut { .. }),
                lines: printed.tail(),
            }
        }
        Err(error) => {
            tracing::warn!(
                formatter = %formatter.run,
                error = %error,
                "between-turn formatter failed to spawn"
            );
            let text = error.to_string();
            Spawned {
                exit_code: -1,
                timed_out: false,
                lines: vec![text],
            }
        }
    }
}

/// What the session reads of one formatter's run: nothing when it
/// changed nothing and exited 0.
fn told(formatter: &Formatter, changed: Vec<PathBuf>, run: &Ran) -> Option<FormatNote> {
    let name = formatter.run.clone();
    match (run.timed_out, run.exit_code, changed.is_empty()) {
        (true, _, _) => Some(FormatNote::TimedOut {
            run: name,
            after_ms: run.duration_ms,
        }),
        (false, 0, true) => None,
        (false, 0, false) => Some(FormatNote::Changed {
            run: name,
            paths: changed,
        }),
        (false, exit_code, _) => Some(FormatNote::Failed {
            run: name,
            exit_code,
            printed: run.printed.clone(),
        }),
    }
}

/// Each file's content digest, `None` for one that cannot be read.
async fn digests(cwd: &Path, paths: &[PathBuf]) -> Vec<Option<ContentHash>> {
    let mut digests = Vec::with_capacity(paths.len());
    for path in paths {
        let bytes = tokio::fs::read(cwd.join(path)).await.ok();
        digests.push(bytes.map(|bytes| yunta_core::sha256_hex(&bytes)));
    }
    digests
}
