//! Four-phase criterion and guard judge (`base`, `proof`, `work`, `delivery`).
//!
//! Runs criteria and guards strictly inside OS confinement, supporting tiered
//! closing judgment (fast compile check before heavier test suites) and
//! reporting separate tree-clone vs. command durations for delivery judgment.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use yunta_sandbox::confinement::Confinement;
use yunta_sandbox::env::SecretRedactor;

use crate::command::{run_confined_command, ExecError};

/// Phase of evidence judgment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JudgmentPhase {
    /// Criterion evaluated on the unmodified base SHA (new criteria must be red; guards must be green).
    Base,
    /// Proof files applied alone over base SHA (must be red when proof files exist; skipped when none).
    Proof,
    /// Closing judgment on the working tree (all criteria and guards must be green).
    Work,
    /// Independent judgment on the delivered commit in a clean judgment tree.
    Delivery,
}

/// Maximum automatic infrastructure retries for repeatable checks returning `NoResult`.
pub const MAX_INFRA_FLAKE_RETRIES: u32 = 2;

/// One declared check (criterion, guard, or invariant) evaluated by the judge.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckSpec {
    pub id: String,
    pub proves: String,
    pub command: String,
    pub is_guard: bool,
    pub is_compile_fast_fail: bool,
    pub has_proof_files: bool,
    #[serde(default)]
    pub report_junit: bool,
    #[serde(default)]
    pub flake_sensitive: bool,
    #[serde(default)]
    pub repeatable: bool,
    #[serde(default)]
    pub environment: Option<String>,
}

/// Verdict for a single criterion or guard in one judgment phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Green,
    Red,
    NoResult,
    Skipped,
}

/// Detailed result of evaluating one [`CheckSpec`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckVerdict {
    pub id: String,
    pub proves: String,
    pub is_guard: bool,
    pub status: CheckStatus,
    pub exit_code: Option<i32>,
    pub cause: Option<String>,
    pub duration_ms: u64,
    pub distilled_output: String,
    pub full_output: String,
    #[serde(default)]
    pub report_xml: Option<String>,
    #[serde(default)]
    pub infra_retries: u32,
}

/// Complete report emitted by [`judge_phase`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JudgmentReport {
    pub phase: JudgmentPhase,
    pub passed: bool,
    pub verdicts: Vec<CheckVerdict>,
    pub total_command_ms: u64,
    pub clone_ms: u64,
}

/// Runtime options for [`judge_phase`].
pub struct JudgeOptions<'a> {
    pub session_mark: &'a str,
    pub timeout: Duration,
    pub inline_limit: usize,
    pub redactor: &'a SecretRedactor,
    pub clone_ms: u64,
}

/// Evaluates `specs` for `phase` inside `confinement`.
///
/// In `Work` and `Delivery` phases, any `is_compile_fast_fail` check runs first;
/// if it fails, remaining heavier checks are short-circuited and marked `Skipped`
/// so agents get fast feedback without wasting minutes running broken test binaries.
pub async fn judge_phase(
    phase: JudgmentPhase,
    specs: &[CheckSpec],
    confinement: &Confinement,
    opts: &JudgeOptions<'_>,
) -> Result<JudgmentReport, ExecError> {
    let mut ordered: Vec<&CheckSpec> = specs.iter().collect();
    if matches!(phase, JudgmentPhase::Work | JudgmentPhase::Delivery) {
        ordered.sort_by_key(|s| !s.is_compile_fast_fail);
    }

    let mut verdicts = Vec::with_capacity(ordered.len());
    let mut total_command_ms = 0u64;
    let mut all_ok = true;
    let mut fast_failed = false;

    for (check_idx, spec) in ordered.into_iter().enumerate() {
        if phase == JudgmentPhase::Proof && !spec.has_proof_files {
            verdicts.push(CheckVerdict {
                id: spec.id.clone(),
                proves: spec.proves.clone(),
                is_guard: spec.is_guard,
                status: CheckStatus::Skipped,
                exit_code: None,
                cause: Some("no proof files declared".to_string()),
                duration_ms: 0,
                distilled_output: "skipped: no proof files declared".to_string(),
                full_output: String::new(),
                report_xml: None,
                infra_retries: 0,
            });
            continue;
        }

        if fast_failed {
            verdicts.push(CheckVerdict {
                id: spec.id.clone(),
                proves: spec.proves.clone(),
                is_guard: spec.is_guard,
                status: CheckStatus::Skipped,
                exit_code: None,
                cause: Some("earlier compile check failed".to_string()),
                duration_ms: 0,
                distilled_output: "skipped: earlier compile check failed".to_string(),
                full_output: String::new(),
                report_xml: None,
                infra_retries: 0,
            });
            continue;
        }

        let max_attempts = if spec.repeatable {
            1u32.saturating_add(MAX_INFRA_FLAKE_RETRIES)
        } else {
            1
        };
        let mut attempt = 0u32;
        let mut infra_retries = 0u32;
        let (status, exit_code, cause, duration_ms, distilled_output, full_output, report_xml) = loop {
            attempt = attempt.saturating_add(1);
            let mut check_conf = confinement.clone();
            let report_path = if spec.report_junit {
                let base_dir = check_conf
                    .writable
                    .first()
                    .cloned()
                    .unwrap_or_else(|| check_conf.tree.clone());
                let p = base_dir.join(format!("yunta-report-{check_idx}-{attempt}.xml"));
                // best-effort: clear any prior report file before running the check.
                let _ = tokio::fs::remove_file(&p).await;
                check_conf
                    .env
                    .insert("YUNTA_REPORT".to_string(), p.to_string_lossy().to_string());
                Some(p)
            } else {
                None
            };

            let exec_res = run_confined_command(
                &check_conf,
                &spec.command,
                opts.session_mark,
                opts.timeout,
                opts.inline_limit,
                opts.redactor,
            )
            .await;

            let report_xml = match report_path.as_ref() {
                Some(p) => tokio::fs::read_to_string(p).await.ok(),
                None => None,
            };
            if let Some(ref p) = report_path {
                // best-effort: clean up temporary JUnit XML report file.
                let _ = tokio::fs::remove_file(p).await;
            }

            let outcome_tuple = match exec_res {
                Ok(outcome) => {
                    total_command_ms = total_command_ms.saturating_add(outcome.duration_ms);
                    let full = if outcome.stderr.is_empty() {
                        outcome.stdout
                    } else if outcome.stdout.is_empty() {
                        outcome.stderr
                    } else {
                        format!("{}\n{}", outcome.stdout, outcome.stderr)
                    };
                    match outcome.exit_code {
                        Some(0) => (
                            CheckStatus::Green,
                            Some(0),
                            None,
                            outcome.duration_ms,
                            outcome.distilled,
                            full,
                            report_xml,
                        ),
                        Some(code) => (
                            CheckStatus::Red,
                            Some(code),
                            None,
                            outcome.duration_ms,
                            outcome.distilled,
                            full,
                            report_xml,
                        ),
                        None => (
                            CheckStatus::NoResult,
                            None,
                            Some("command terminated by signal without an exit code".to_string()),
                            outcome.duration_ms,
                            outcome.distilled,
                            full,
                            report_xml,
                        ),
                    }
                }
                Err(ExecError::TimedOut { secs }) => {
                    let msg = format!("command timed out after {secs}s");
                    (
                        CheckStatus::NoResult,
                        None,
                        Some(msg.clone()),
                        secs.saturating_mul(1000),
                        msg.clone(),
                        msg,
                        report_xml,
                    )
                }
                Err(ExecError::Sandbox(err)) => {
                    let msg = format!("sandbox refused command: {err}");
                    (
                        CheckStatus::NoResult,
                        None,
                        Some(msg.clone()),
                        0,
                        msg.clone(),
                        msg,
                        report_xml,
                    )
                }
                Err(other) => return Err(other),
            };

            if outcome_tuple.0 == CheckStatus::NoResult && attempt < max_attempts {
                infra_retries = infra_retries.saturating_add(1);
                continue;
            }
            break outcome_tuple;
        };

        let check_ok = match phase {
            JudgmentPhase::Base => {
                if spec.is_guard {
                    status == CheckStatus::Green
                } else {
                    status == CheckStatus::Red
                }
            }
            JudgmentPhase::Proof => status == CheckStatus::Red,
            JudgmentPhase::Work | JudgmentPhase::Delivery => status == CheckStatus::Green,
        };

        if !check_ok {
            all_ok = false;
            if spec.is_compile_fast_fail
                && matches!(phase, JudgmentPhase::Work | JudgmentPhase::Delivery)
            {
                fast_failed = true;
            }
        }

        verdicts.push(CheckVerdict {
            id: spec.id.clone(),
            proves: spec.proves.clone(),
            is_guard: spec.is_guard,
            status,
            exit_code,
            cause,
            duration_ms,
            distilled_output,
            full_output,
            report_xml,
            infra_retries,
        });
    }

    Ok(JudgmentReport {
        phase,
        passed: all_ok,
        verdicts,
        total_command_ms,
        clone_ms: opts.clone_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use tempfile::TempDir;
    use yunta_sandbox::confinement::{Network, ResourceLimits};
    use yunta_sandbox::env::{build_session_env, write_session_git_config, SessionEnvSpec};

    #[cfg(unix)]
    #[tokio::test]
    async fn work_phase_fast_fails_after_compile_red() {
        let dir = TempDir::new().unwrap();
        let tree = dir.path().join("tree");
        let sess = dir.path().join("sess");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::create_dir_all(&sess).unwrap();
        let gitconfig = write_session_git_config(&sess).unwrap();
        let env = build_session_env(&SessionEnvSpec {
            home: &sess,
            tmpdir: &sess,
            git_config_global: &gitconfig,
            path_var: "/usr/bin:/bin",
            user: "yunta",
            shell: "/bin/sh",
            session_mark: "judge-test",
            step_id: Some("judge"),
            pass_vars: &BTreeMap::new(),
            provider_env: &BTreeMap::new(),
            secrets: &BTreeMap::new(),
            proxy: None,
        });
        let conf = Confinement {
            tree: tree.clone(),
            writable: vec![tree, sess],
            protected: Vec::new(),
            unreadable: Vec::new(),
            readable: Vec::new(),
            network: Network::None,
            sockets: Vec::new(),
            env_endpoints: Vec::new(),
            env,
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            external: false,
            helper_binary: None,
        };

        let specs = vec![
            CheckSpec {
                id: "slow-test".into(),
                proves: "full suite".into(),
                command: "echo should-not-run && exit 0".into(),
                is_guard: false,
                is_compile_fast_fail: false,
                has_proof_files: false,
                ..CheckSpec::default()
            },
            CheckSpec {
                id: "compile".into(),
                proves: "compiles".into(),
                command: "echo compile error >&2 && exit 1".into(),
                is_guard: true,
                is_compile_fast_fail: true,
                has_proof_files: false,
                ..CheckSpec::default()
            },
        ];

        let redactor = SecretRedactor::default();
        let report = judge_phase(
            JudgmentPhase::Work,
            &specs,
            &conf,
            &JudgeOptions {
                session_mark: "judge-test",
                timeout: Duration::from_secs(10),
                inline_limit: 4096,
                redactor: &redactor,
                clone_ms: 0,
            },
        )
        .await
        .unwrap();

        assert!(!report.passed);
        assert_eq!(report.verdicts[0].id, "compile");
        assert_eq!(report.verdicts[0].status, CheckStatus::Red);
        assert_eq!(report.verdicts[1].id, "slow-test");
        assert_eq!(report.verdicts[1].status, CheckStatus::Skipped);
    }
}
