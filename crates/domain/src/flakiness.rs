//! JUnit XML (`$YUNTA_REPORT`) parsing and deterministic flakiness classification.
//!
//! Enforces strict vacuous-subset rejection: a missing, malformed, or zero-test
//! JUnit report (such as a compile or test-harness crash where `$F_{head} = \emptyset$`)
//! never qualifies as a `preexisting_base_flake` and always blocks red.

use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Default maximum infrastructure retries for pure or `repeatable: true` steps.
pub const DEFAULT_MAX_INFRA_RETRIES: u32 = 2;

/// Number of consecutive fresh `base_sha` passes unioned to compute `$F_{base}$`.
pub const BASE_FLAKE_UNION_PASSES: usize = 3;

/// Number of consecutive stability passes required for `flake_sensitive: true` criteria.
pub const DEFAULT_STABILITY_RUNS: usize = 3;

/// One parsed JUnit `<testcase>` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct JunitTestCase {
    pub suite: String,
    pub classname: String,
    pub name: String,
    pub failed: bool,
    #[serde(default)]
    pub failure_message: Option<String>,
}

impl JunitTestCase {
    /// Canonical test identity (`testsuite::classname::name`).
    pub fn canonical_id(&self) -> String {
        format!("{}::{}::{}", self.suite, self.classname, self.name)
    }
}

/// Parsed summary of one `$YUNTA_REPORT` JUnit XML document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct JunitReport {
    pub total_tests: usize,
    pub failing_ids: BTreeSet<String>,
    pub cases: Vec<JunitTestCase>,
}

/// Failure parsing `$YUNTA_REPORT` as a valid JUnit XML report.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum JunitParseError {
    #[error("JUnit report is empty")]
    Empty,
    #[error("JUnit report is malformed XML: {0}")]
    MalformedXml(String),
    #[error("JUnit report recorded zero test cases (possible compile or harness crash)")]
    ZeroTests,
}

/// Deterministic diagnosis produced by the flakiness classifier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FlakeDiagnosis {
    /// All tests in the head report passed.
    Clean,
    /// `$F_{head} \neq \emptyset$` and `$F_{head} \subseteq F_{base}$` across fresh base passes.
    PreexistingBaseFlake {
        failing_head: Vec<String>,
        failing_base: Vec<String>,
    },
    /// At least one failure in `$F_{head} \setminus F_{base}$` is new and blocks red.
    NewFailure { new_failures: Vec<String> },
    /// Missing/malformed JUnit XML or empty failing set on a non-zero exit (never bypasses red).
    HarnessOrCompileCrash { reason: String },
    /// Opt-in `stability_runs` failed on one of the consecutive passes.
    NewCriterionFlake {
        failed_pass: usize,
        total_passes: usize,
    },
}

/// Parses a JUnit XML document (`<testsuites>` / `<testsuite>` / `<testcase>`) without
/// external XML dependencies.
pub fn parse_junit_xml(xml: &str) -> Result<JunitReport, JunitParseError> {
    let trimmed = xml.trim();
    if trimmed.is_empty() {
        return Err(JunitParseError::Empty);
    }
    if !trimmed.contains("<testsuite") && !trimmed.contains("<testcase") {
        return Err(JunitParseError::MalformedXml(
            "missing `<testsuite>` or `<testcase>` element".to_string(),
        ));
    }

    let mut cases = Vec::new();
    let mut failing_ids = BTreeSet::new();
    let mut current_suite = "default".to_string();
    let mut cursor = trimmed;

    while let Some(open_idx) = cursor.find('<') {
        cursor = cursor.get(open_idx..).unwrap_or("");
        let Some(close_idx) = cursor.find('>') else {
            return Err(JunitParseError::MalformedXml(
                "unclosed tag `<`".to_string(),
            ));
        };
        let tag = cursor.get(1..close_idx).unwrap_or("").trim();
        cursor = cursor.get(close_idx + 1..).unwrap_or("");

        if tag.starts_with('?') || tag.starts_with('!') || tag.starts_with('/') {
            continue;
        }
        let self_closing = tag.ends_with('/');
        let clean_tag = tag.trim_end_matches('/').trim();
        let (name, attrs) = split_tag_name(clean_tag);

        if name == "testsuite" {
            if let Some(suite_name) = extract_attr(attrs, "name") {
                if !suite_name.is_empty() {
                    current_suite = suite_name;
                }
            }
        } else if name == "testcase" {
            let classname =
                extract_attr(attrs, "classname").unwrap_or_else(|| current_suite.clone());
            let test_name = extract_attr(attrs, "name").ok_or_else(|| {
                JunitParseError::MalformedXml("`<testcase>` missing `name` attribute".to_string())
            })?;
            let (failed, failure_message) = if self_closing {
                (false, None)
            } else if let Some(end_idx) = cursor.find("</testcase>") {
                let inner = cursor.get(..end_idx).unwrap_or("");
                cursor = cursor.get(end_idx + "</testcase>".len()..).unwrap_or("");
                let has_fail = inner.contains("<failure") || inner.contains("<error");
                let msg = if has_fail {
                    extract_failure_message(inner)
                } else {
                    None
                };
                (has_fail, msg)
            } else {
                return Err(JunitParseError::MalformedXml(
                    "unclosed `<testcase>` element".to_string(),
                ));
            };
            let tc = JunitTestCase {
                suite: current_suite.clone(),
                classname,
                name: test_name,
                failed,
                failure_message,
            };
            if tc.failed {
                failing_ids.insert(tc.canonical_id());
            }
            cases.push(tc);
        }
    }

    if cases.is_empty() {
        return Err(JunitParseError::ZeroTests);
    }

    Ok(JunitReport {
        total_tests: cases.len(),
        failing_ids,
        cases,
    })
}

/// Classifies a red guard run against up to 3 fresh `base_sha` JUnit reports.
///
/// Enforces vacuous-subset rejection:
/// - `head_exit_ok == false` with missing/malformed XML or `$F_{head} = \emptyset$`
///   ALWAYS returns [`FlakeDiagnosis::HarnessOrCompileCrash`] (blocks red).
/// - Only when `$F_{head} \neq \emptyset$` and `$F_{head} \subseteq F_{base}$` does it
///   return [`FlakeDiagnosis::PreexistingBaseFlake`].
pub fn diagnose_preexisting_base_flake(
    head_exit_ok: bool,
    head_report: Result<&JunitReport, &JunitParseError>,
    base_reports: &[JunitReport],
) -> FlakeDiagnosis {
    let report = match head_report {
        Ok(r) => r,
        Err(err) => {
            return FlakeDiagnosis::HarnessOrCompileCrash {
                reason: err.to_string(),
            };
        }
    };

    if head_exit_ok && report.failing_ids.is_empty() {
        return FlakeDiagnosis::Clean;
    }

    // Vacuous-subset guard: a non-zero exit with zero failing testcase entries is a
    // compile/harness crash, NEVER a preexisting base flake!
    if report.failing_ids.is_empty() {
        return FlakeDiagnosis::HarnessOrCompileCrash {
            reason: "guard exited non-zero while recording zero failing test cases".to_string(),
        };
    }

    let mut base_union = BTreeSet::new();
    for base in base_reports {
        base_union.extend(base.failing_ids.iter().cloned());
    }

    let new_failures: Vec<String> = report
        .failing_ids
        .difference(&base_union)
        .cloned()
        .collect();
    if new_failures.is_empty() {
        FlakeDiagnosis::PreexistingBaseFlake {
            failing_head: report.failing_ids.iter().cloned().collect(),
            failing_base: base_union.into_iter().collect(),
        }
    } else {
        FlakeDiagnosis::NewFailure { new_failures }
    }
}

/// Evaluates consecutive `stability_runs` passes for a `flake_sensitive: true` criterion.
/// Any single failing pass returns [`FlakeDiagnosis::NewCriterionFlake`].
pub fn diagnose_stability_runs(pass_results: &[bool]) -> FlakeDiagnosis {
    for (idx, passed) in pass_results.iter().enumerate() {
        if !*passed {
            return FlakeDiagnosis::NewCriterionFlake {
                failed_pass: idx + 1,
                total_passes: pass_results.len(),
            };
        }
    }
    FlakeDiagnosis::Clean
}

/// Returns `true` only when an infrastructure failure may be auto-retried:
/// the step must be pure or `repeatable: true`, and `attempt < max_attempts`.
pub fn should_retry_infra_flake(repeatable: bool, attempt: u32, max_attempts: u32) -> bool {
    repeatable && attempt < max_attempts
}

fn split_tag_name(tag: &str) -> (&str, &str) {
    match tag.find(char::is_whitespace) {
        Some(idx) => (
            tag.get(..idx).unwrap_or(tag),
            tag.get(idx..).unwrap_or("").trim(),
        ),
        None => (tag, ""),
    }
}

fn extract_attr(attrs: &str, key: &str) -> Option<String> {
    for quote in ['"', '\''] {
        let needle = format!("{key}={quote}");
        let mut offset = 0;
        while let Some(rel) = attrs.get(offset..)?.find(&needle) {
            let start = offset + rel;
            let boundary_ok = start == 0
                || attrs
                    .as_bytes()
                    .get(start - 1)
                    .is_some_and(u8::is_ascii_whitespace);
            if boundary_ok {
                let rest = attrs.get(start + needle.len()..)?;
                if let Some(end) = rest.find(quote) {
                    return Some(rest.get(..end)?.to_string());
                }
            }
            offset = start + 1;
        }
    }
    None
}

fn extract_failure_message(inner: &str) -> Option<String> {
    for tag in ["<failure", "<error"] {
        if let Some(idx) = inner.find(tag) {
            let rest = inner.get(idx..)?;
            let end = rest.find('>')?;
            let attrs = rest.get(tag.len()..end)?;
            if let Some(msg) = extract_attr(attrs, "message") {
                return Some(msg);
            }
            return Some("test failure".to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE_PASS_1: &str = r#"
<testsuite name="payments">
  <testcase classname="payments::retry" name="flaky_timeout">
    <failure message="timed out"/>
  </testcase>
  <testcase classname="payments::charge" name="charges_card"/>
</testsuite>
"#;

    const BASE_PASS_2: &str = r#"
<testsuite name="payments">
  <testcase classname="payments::retry" name="flaky_timeout"/>
  <testcase classname="payments::charge" name="charges_card"/>
</testsuite>
"#;

    const HEAD_NEW_FAIL: &str = r#"
<testsuite name="payments">
  <testcase classname="payments::retry" name="flaky_timeout">
    <failure message="timed out"/>
  </testcase>
  <testcase classname="payments::charge" name="charges_card">
    <failure message="assertion failed"/>
  </testcase>
</testsuite>
"#;

    #[test]
    fn vacuous_subset_and_compile_crash_never_bypass_red_guard() {
        let base1 = parse_junit_xml(BASE_PASS_1).unwrap();
        let base2 = parse_junit_xml(BASE_PASS_2).unwrap();

        // Missing/empty XML (compile crash) -> HarnessOrCompileCrash, NEVER PreexistingBaseFlake.
        let empty_err = parse_junit_xml("").unwrap_err();
        assert!(matches!(
            diagnose_preexisting_base_flake(
                false,
                Err(&empty_err),
                &[base1.clone(), base2.clone()]
            ),
            FlakeDiagnosis::HarnessOrCompileCrash { .. }
        ));

        // Non-zero exit with zero failing testcases (F_head == empty) -> HarnessOrCompileCrash!
        assert!(matches!(
            diagnose_preexisting_base_flake(false, Ok(&base2), std::slice::from_ref(&base1)),
            FlakeDiagnosis::HarnessOrCompileCrash { .. }
        ));

        // F_head != empty and F_head <= F_base -> PreexistingBaseFlake!
        assert!(matches!(
            diagnose_preexisting_base_flake(false, Ok(&base1), &[base2.clone(), base1.clone()]),
            FlakeDiagnosis::PreexistingBaseFlake { .. }
        ));

        // Single new failure in F_head \ F_base -> NewFailure (blocks red)!
        let head_new = parse_junit_xml(HEAD_NEW_FAIL).unwrap();
        let diag = diagnose_preexisting_base_flake(false, Ok(&head_new), &[base1, base2]);
        assert_eq!(
            diag,
            FlakeDiagnosis::NewFailure {
                new_failures: vec!["payments::payments::charge::charges_card".into()]
            }
        );
    }

    #[test]
    fn stability_runs_fails_on_any_single_red_pass_and_infra_retries_only_repeatable() {
        assert_eq!(
            diagnose_stability_runs(&[true, true, true]),
            FlakeDiagnosis::Clean
        );
        assert_eq!(
            diagnose_stability_runs(&[true, false, true]),
            FlakeDiagnosis::NewCriterionFlake {
                failed_pass: 2,
                total_passes: 3,
            }
        );
        assert!(should_retry_infra_flake(true, 0, DEFAULT_MAX_INFRA_RETRIES));
        assert!(should_retry_infra_flake(true, 1, DEFAULT_MAX_INFRA_RETRIES));
        assert!(!should_retry_infra_flake(
            true,
            2,
            DEFAULT_MAX_INFRA_RETRIES
        ));
        assert!(!should_retry_infra_flake(
            false,
            0,
            DEFAULT_MAX_INFRA_RETRIES
        ));
    }
}
