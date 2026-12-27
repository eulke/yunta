//! Four-phase criterion and guard judge (`base`, `proof`, `work`, `delivery`).
//!
//! Runs criteria and guards strictly inside OS confinement, supporting tiered
//! closing judgment (fast compile check before heavier test suites) and
//! reporting separate tree-clone vs. command durations for delivery judgment.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use yunta_sandbox::confinement::Confinement;
use yunta_sandbox::env::SecretRedactor;
use yunta_sandbox::process::ProcessMark;
use yunta_sandbox::proxy::EgressProxy;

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

/// Maximum automatic infrastructure retries for repeatable checks with transient `NoResult`.
pub const MAX_INFRA_FLAKE_RETRIES: u32 = 2;

/// 2 MiB upper bound on JUnit XML `$YUNTA_REPORT` files prevents oversized reports from exhausting daemon memory.
pub const MAX_JUNIT_REPORT_BYTES: u64 = 2 * 1024 * 1024;

/// One declared check (criterion, guard, or invariant) evaluated by the judge.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckSpec {
    pub id: String,
    pub proves: String,
    pub command: String,
    pub is_guard: bool,
    pub is_compile_fast_fail: bool,
    /// The proof phase requires a failing check on the base. Specification
    /// tests can use files already present there. Keep the serialized key stable.
    #[serde(rename = "has_proof_files")]
    pub requires_base_proof: bool,
    #[serde(default)]
    pub report_junit: bool,
    #[serde(default)]
    pub flake_sensitive: bool,
    #[serde(default)]
    pub repeatable: bool,
    #[serde(default)]
    pub environment: Option<String>,
    /// Declared `commands.<name>` key when this check references a configured command spec,
    /// used to apply that command's declared `network` and `secrets` under OS confinement.
    #[serde(default)]
    pub command_name: Option<String>,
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
    pub process_mark: &'a ProcessMark,
    pub timeout: Duration,
    pub inline_limit: usize,
    pub redactor: &'a SecretRedactor,
    /// The proxy of the box, for the hosts it did not open.
    pub proxy: Option<&'a EgressProxy>,
    pub clone_ms: u64,
}

/// Evaluates `specs` for `phase` inside `confinement`.
///
/// An inconclusive result stops the phase because it requires an infrastructure retry.
/// In `Work` and `Delivery` phases, any `is_compile_fast_fail` check runs first;
/// a definitive failure skips heavier checks. A red delivery guard with a JUnit
/// report remains provisional until the base comparison finishes.
pub async fn judge_phase(
    phase: JudgmentPhase,
    specs: &[CheckSpec],
    confinement: &Confinement,
    opts: &JudgeOptions<'_>,
) -> Result<JudgmentReport, ExecError> {
    judge_phase_with(phase, specs, opts.clone_ms, |idx, spec| {
        judge_check(idx, spec, confinement, opts)
    })
    .await
}

/// Applies the same check ordering, skips and verdict rules to shared and per-command confinement.
pub async fn judge_phase_with<'a, E, F, Fut>(
    phase: JudgmentPhase,
    specs: &'a [CheckSpec],
    clone_ms: u64,
    mut execute: F,
) -> Result<JudgmentReport, E>
where
    F: FnMut(usize, &'a CheckSpec) -> Fut,
    Fut: std::future::Future<Output = Result<(CheckVerdict, u64), E>>,
{
    let mut ordered: Vec<&CheckSpec> = specs.iter().collect();
    if matches!(phase, JudgmentPhase::Work | JudgmentPhase::Delivery) {
        ordered.sort_by_key(|s| !s.is_compile_fast_fail);
    }

    let mut verdicts = Vec::with_capacity(ordered.len());
    let mut total_command_ms = 0u64;
    let mut all_ok = true;
    let mut skip_reason: Option<&str> = None;

    for (check_idx, spec) in ordered.into_iter().enumerate() {
        if phase == JudgmentPhase::Proof && !spec.requires_base_proof {
            verdicts.push(CheckVerdict {
                id: spec.id.clone(),
                proves: spec.proves.clone(),
                is_guard: spec.is_guard,
                status: CheckStatus::Skipped,
                exit_code: None,
                cause: Some("base proof not required".to_string()),
                duration_ms: 0,
                distilled_output: "skipped: base proof not required".to_string(),
                full_output: String::new(),
                report_xml: None,
                infra_retries: 0,
            });
            continue;
        }

        if let Some(reason) = skip_reason {
            verdicts.push(CheckVerdict {
                id: spec.id.clone(),
                proves: spec.proves.clone(),
                is_guard: spec.is_guard,
                status: CheckStatus::Skipped,
                exit_code: None,
                cause: Some(reason.to_string()),
                duration_ms: 0,
                distilled_output: format!("skipped: {reason}"),
                full_output: String::new(),
                report_xml: None,
                infra_retries: 0,
            });
            continue;
        }

        let (verdict, elapsed) = execute(check_idx, spec).await?;
        total_command_ms = total_command_ms.saturating_add(elapsed);
        let status = verdict.status;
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
            // A JUnit guard may be cleared by base evidence. Never skip
            // mandatory delivery checks on the strength of a provisional red.
            let provisional = phase == JudgmentPhase::Delivery
                && spec.is_guard
                && spec.report_junit
                && status == CheckStatus::Red;
            if status == CheckStatus::NoResult {
                skip_reason = Some("earlier check could not complete");
            } else if spec.is_compile_fast_fail
                && !provisional
                && matches!(phase, JudgmentPhase::Work | JudgmentPhase::Delivery)
            {
                skip_reason = Some("earlier compile check failed");
            }
        }

        verdicts.push(verdict);
    }
    Ok(JudgmentReport {
        phase,
        passed: all_ok,
        verdicts,
        total_command_ms,
        clone_ms,
    })
}

/// A shell that cannot start the command supplies no evidence about the code.
pub fn unavailable_command(code: Option<i32>) -> Option<String> {
    match code {
        Some(code @ (126 | 127)) => Some(format!("check command unavailable (shell exit {code})")),
        _ => None,
    }
}

/// Executes one check and returns its verdict and elapsed command time including retries.
pub async fn judge_check(
    check_idx: usize,
    spec: &CheckSpec,
    confinement: &Confinement,
    opts: &JudgeOptions<'_>,
) -> Result<(CheckVerdict, u64), ExecError> {
    let mut total_command_ms = 0u64;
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
            opts.process_mark,
            opts.timeout,
            opts.inline_limit,
            opts.redactor,
            opts.proxy,
        )
        .await;

        // A command can emit a complete-looking report before a timeout or
        // signal. Only a normal exit can supply evidence for flake diagnosis.
        let report_xml = match (&exec_res, report_path.as_ref()) {
            (Ok(outcome), Some(p)) if outcome.exit_code.is_some() => {
                read_bounded_redacted_report(p, opts.redactor).await
            }
            _ => None,
        };
        if let Some(ref p) = report_path {
            // best-effort: clean up temporary JUnit XML report file.
            let _ = tokio::fs::remove_file(p).await;
        }

        let outcome_tuple = match exec_res {
            Ok(outcome) => {
                total_command_ms = total_command_ms.saturating_add(outcome.duration_ms);
                let full = outcome.full_output();
                let unavailable = unavailable_command(outcome.exit_code).or_else(|| {
                    if !spec.report_junit {
                        return None;
                    }
                    let report = report_xml
                        .as_deref()
                        .and_then(|xml| yunta_domain::flakiness::parse_junit_xml(xml).ok());
                    match (outcome.exit_code, report) {
                        (Some(0), Some(r)) if r.total_tests > 0 && r.failing_ids.is_empty() => None,
                        (Some(code), Some(r)) if code != 0 && !r.failing_ids.is_empty() => None,
                        _ => Some(
                            "JUnit evidence is absent, empty or inconsistent with the exit status"
                                .into(),
                        ),
                    }
                });
                match outcome.exit_code {
                    Some(0) if unavailable.is_none() => (
                        CheckStatus::Green,
                        Some(0),
                        None,
                        outcome.duration_ms,
                        outcome.distilled,
                        full,
                        report_xml,
                    ),
                    // A missing command or missing declared evidence cannot supply a verdict.
                    Some(code) if unavailable.is_some() => (
                        CheckStatus::NoResult,
                        Some(code),
                        unavailable,
                        outcome.duration_ms,
                        outcome.distilled,
                        full,
                        None,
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
                // Repeating a command with the same exhausted budget only delays the
                // decision. Other transient failures retain the repeatable retry policy.
                let elapsed = secs.saturating_mul(1000);
                total_command_ms = total_command_ms.saturating_add(elapsed);
                let msg = timeout_message(secs);
                break (
                    CheckStatus::NoResult,
                    None,
                    Some(msg.clone()),
                    elapsed,
                    msg.clone(),
                    msg,
                    report_xml,
                );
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

        if outcome_tuple.0 == CheckStatus::NoResult
            && outcome_tuple.1.is_none()
            && attempt < max_attempts
        {
            infra_retries = infra_retries.saturating_add(1);
            continue;
        }
        break outcome_tuple;
    };

    Ok((
        CheckVerdict {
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
        },
        total_command_ms,
    ))
}

/// Explains the command deadline consistently for interactive and automatic checks.
pub fn timeout_message(secs: u64) -> String {
    format!("command timed out after {secs}s (limits.judgment_timeout)")
}

async fn read_bounded_redacted_report(
    path: &std::path::Path,
    redactor: &SecretRedactor,
) -> Option<String> {
    use tokio::io::AsyncReadExt as _;

    let path_owned = path.to_path_buf();
    let std_file = tokio::task::spawn_blocking(move || {
        yunta_sandbox::confinement::open_nofollow_regular_file(&path_owned)
    })
    .await
    .ok()?
    .ok()?;
    let file = tokio::fs::File::from_std(std_file);
    let meta = file.metadata().await.ok()?;
    if !meta.file_type().is_file() || meta.len() > MAX_JUNIT_REPORT_BYTES {
        return None;
    }
    let mut buf = Vec::new();
    let cap = MAX_JUNIT_REPORT_BYTES.saturating_add(1);
    file.take(cap).read_to_end(&mut buf).await.ok()?;
    if u64::try_from(buf.len()).unwrap_or(u64::MAX) > MAX_JUNIT_REPORT_BYTES {
        return None;
    }
    let raw = String::from_utf8_lossy(&buf);
    Some(redactor.redact(&raw))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use tempfile::TempDir;
    use yunta_sandbox::confinement::{Network, ResourceLimits};
    use yunta_sandbox::env::{build_session_env, write_session_git_config, SessionEnvSpec};

    #[cfg(unix)]
    pub(crate) fn test_confinement(launch: &str) -> (TempDir, Confinement, ProcessMark) {
        let dir = TempDir::new().unwrap();
        let tree = dir.path().join("tree");
        let sess = dir.path().join("sess");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::create_dir_all(&sess).unwrap();
        let gitconfig = write_session_git_config(&sess).unwrap();
        let mark = ProcessMark::new(dir.path(), launch);
        let env = build_session_env(&SessionEnvSpec {
            home: &sess,
            tmpdir: &sess,
            git_config_global: &gitconfig,
            path_var: "/usr/bin:/bin",
            user: "yunta",
            shell: "/bin/sh",
            process_mark: &mark,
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
            system: Vec::new(),
            env_endpoints: Vec::new(),
            env,
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            pinned_loopback: Vec::new(),
            readonly_file_overlays: Vec::new(),
            replaceable: Vec::new(),
            session_dir: None,
            cache_templates: None,
            tools_home: None,
            marker_dir: None,
            external: false,
            helper_binary: None,
        };

        (dir, conf, mark)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unavailable_command_cannot_supply_red_proof() {
        let (_dir, conf, mark) = test_confinement("judge-missing-command");
        let spec = CheckSpec {
            id: "proof".into(),
            command: "yunta-absent-executable".into(),
            requires_base_proof: true,
            repeatable: true,
            ..CheckSpec::default()
        };
        let report = judge_phase(
            JudgmentPhase::Proof,
            &[
                spec,
                CheckSpec {
                    id: "later".into(),
                    command: "exit 1".into(),
                    requires_base_proof: true,
                    ..CheckSpec::default()
                },
            ],
            &conf,
            &JudgeOptions {
                process_mark: &mark,
                timeout: Duration::from_secs(10),
                inline_limit: 4096,
                redactor: &SecretRedactor::default(),
                proxy: None,
                clone_ms: 0,
            },
        )
        .await
        .unwrap();
        assert!(!report.passed);
        assert_eq!(report.verdicts[0].status, CheckStatus::NoResult);
        assert_eq!(report.verdicts[0].infra_retries, 0);
        assert_eq!(report.verdicts[1].status, CheckStatus::Skipped);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn proof_deadline_discards_partial_reports_without_red_or_retries() {
        let (_dir, conf, mark) = test_confinement("judge-proof-deadline");
        let spec = CheckSpec {
            id: "proof".into(),
            // Keep the foreground command alive inside the PID namespace.
            command: r#"echo '<testsuite/>' > "$YUNTA_REPORT" && mkfifo pipe && exec cat pipe"#
                .into(),
            report_junit: true,
            requires_base_proof: true,
            repeatable: true,
            ..CheckSpec::default()
        };
        let report = tokio::time::timeout(
            Duration::from_secs(10),
            judge_phase(
                JudgmentPhase::Proof,
                &[spec],
                &conf,
                &JudgeOptions {
                    process_mark: &mark,
                    timeout: Duration::from_secs(1),
                    inline_limit: 4096,
                    redactor: &SecretRedactor::default(),
                    proxy: None,
                    clone_ms: 0,
                },
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!report.passed);
        let verdict = report.verdicts.first().unwrap();
        assert_eq!(verdict.status, CheckStatus::NoResult);
        assert_eq!(verdict.infra_retries, 0);
        assert!(verdict.report_xml.is_none());
        assert_eq!(verdict.cause.as_deref(), Some(timeout_message(1).as_str()));
        assert_eq!(report.total_command_ms, 1000);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn command_deadline_includes_pipes_held_after_shell_exit() {
        let (_dir, mut conf, mark) = test_confinement("judge-inherited-pipe");
        // Bubblewrap tears down the PID namespace when its foreground shell
        // exits. Exercise the shared command runner with an inherited pipe
        // outside that namespace, retaining Seatbelt on macOS.
        conf.external = cfg!(target_os = "linux");
        let outcome = tokio::time::timeout(
            Duration::from_secs(10),
            run_confined_command(
                &conf,
                "mkfifo pipe && { trap '' TERM; cat pipe & echo $! > holder.pid; exit 0; }",
                &mark,
                Duration::from_secs(1),
                4096,
                &SecretRedactor::default(),
                None,
            ),
        )
        .await
        .expect("an inherited pipe must not hang the command runner");
        assert!(matches!(outcome, Err(ExecError::TimedOut { secs: 1 })));
        assert!(conf.tree.join("holder.pid").is_file());
        #[cfg(target_os = "macos")]
        assert_holder_exited(&conf).await;
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn successful_check_reaps_unmarked_background_group_members() {
        let (_dir, conf, mark) = test_confinement("judge-detached-stdio");
        let outcome = run_confined_command(
            &conf,
            r#"mkfifo pipe || exit 1
               /usr/bin/env -i /bin/sh -c 'echo ready > ready; exec /bin/cat pipe' </dev/null >/dev/null 2>&1 &
               echo $! > holder.pid
               while [ ! -s ready ]; do :; done
               exit 0"#,
            &mark,
            Duration::from_secs(5),
            4096,
            &SecretRedactor::default(),
            None,
        )
        .await
        .unwrap();
        assert!(outcome.passed);
        assert_holder_exited(&conf).await;
    }

    // Seatbelt shares the host PID namespace. Check the actual pipe
    // holder independently of the session marker scan.
    #[cfg(target_os = "macos")]
    async fn assert_holder_exited(conf: &Confinement) {
        let holder = std::fs::read_to_string(conf.tree.join("holder.pid"))
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while tokio::process::Command::new("/bin/kill")
                .args(["-0", &holder.to_string()])
                .output()
                .await
                .unwrap()
                .status
                .success()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the descendant must exit with the command group");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_empty_junit_report_proves_neither_success_nor_failure() {
        let (_dir, conf, mark) = test_confinement("empty-report");
        let redactor = SecretRedactor::default();
        for code in [0, 1] {
            let spec = CheckSpec {
                id: "proof".into(),
                report_junit: true,
                requires_base_proof: true,
                command: format!(r#"echo '<testsuite/>' > "$YUNTA_REPORT"; exit {code}"#),
                ..CheckSpec::default()
            };
            let report = judge_phase(
                JudgmentPhase::Proof,
                &[spec],
                &conf,
                &JudgeOptions {
                    process_mark: &mark,
                    timeout: Duration::from_secs(10),
                    inline_limit: 4096,
                    redactor: &redactor,
                    proxy: None,
                    clone_ms: 0,
                },
            )
            .await
            .unwrap();
            assert_eq!(report.verdicts[0].status, CheckStatus::NoResult);
            assert!(!report.passed);
        }
    }

    #[tokio::test]
    async fn work_phase_fast_fails_after_compile_red() {
        let (_dir, conf, mark) = test_confinement("judge-test");
        let specs = vec![
            CheckSpec {
                id: "slow-test".into(),
                proves: "full suite".into(),
                command: "echo should-not-run && exit 0".into(),
                is_guard: false,
                is_compile_fast_fail: false,
                requires_base_proof: false,
                ..CheckSpec::default()
            },
            CheckSpec {
                id: "compile".into(),
                proves: "compiles".into(),
                command: "echo compile error >&2 && exit 1".into(),
                is_guard: true,
                is_compile_fast_fail: true,
                requires_base_proof: false,
                ..CheckSpec::default()
            },
        ];

        let redactor = SecretRedactor::default();
        let report = judge_phase(
            JudgmentPhase::Work,
            &specs,
            &conf,
            &JudgeOptions {
                process_mark: &mark,
                timeout: Duration::from_secs(10),
                inline_limit: 4096,
                redactor: &redactor,
                proxy: None,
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

        let mut delivery = specs;
        delivery[1].report_junit = true;
        delivery[1].command = r#"echo '<testsuite name="compile"><testcase name="build"><failure/></testcase></testsuite>' > "$YUNTA_REPORT"; exit 1"#.into();
        delivery[0].command = "exit 7".into();
        let report = judge_phase(
            JudgmentPhase::Delivery,
            &delivery,
            &conf,
            &JudgeOptions {
                process_mark: &mark,
                timeout: Duration::from_secs(10),
                inline_limit: 4096,
                redactor: &redactor,
                proxy: None,
                clone_ms: 0,
            },
        )
        .await
        .unwrap();
        assert_eq!(report.verdicts[1].exit_code, Some(7));
    }

    #[tokio::test]
    async fn junit_report_reader_redacts_secrets_and_rejects_oversized_or_symlinked_files() {
        let tmp = tempfile::tempdir().unwrap();
        let ok_xml = tmp.path().join("ok.xml");
        std::fs::write(
            &ok_xml,
            "<testsuite><testcase name=\"t\"><failure>tok=SECRET_JUNIT_VAL</failure></testcase></testsuite>",
        )
        .unwrap();
        let redactor = SecretRedactor::new(["SECRET_JUNIT_VAL".to_string()]);
        let clean = read_bounded_redacted_report(&ok_xml, &redactor)
            .await
            .expect("valid report must load");
        assert!(clean.contains("[REDACTED]"));
        assert!(!clean.contains("SECRET_JUNIT_VAL"));

        let oversized = tmp.path().join("huge.xml");
        let huge_bytes = vec![b'x'; usize::try_from(MAX_JUNIT_REPORT_BYTES).unwrap() + 16];
        std::fs::write(&oversized, huge_bytes).unwrap();
        assert!(
            read_bounded_redacted_report(&oversized, &redactor)
                .await
                .is_none(),
            "oversized JUnit report exceeding MAX_JUNIT_REPORT_BYTES must be rejected"
        );

        #[cfg(unix)]
        {
            let link_xml = tmp.path().join("link.xml");
            std::os::unix::fs::symlink(&ok_xml, &link_xml).unwrap();
            assert!(
                read_bounded_redacted_report(&link_xml, &redactor)
                    .await
                    .is_none(),
                "symlinked JUnit report must be rejected"
            );
        }
    }
}
