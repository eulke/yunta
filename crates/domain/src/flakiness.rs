//! JUnit XML (`$YUNTA_REPORT`) parsing and deterministic flakiness classification.
//!
//! Enforces strict vacuous-subset rejection: a missing, malformed, or zero-test
//! JUnit report (such as a compile or test-harness crash where `$F_{head} = \emptyset$`)
//! never qualifies as a `preexisting_base_flake` and always blocks red.

use std::collections::BTreeSet;

use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;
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

/// Parses a JUnit XML document (`<testsuites>` / `<testsuite>` / `<testcase>`) using
/// `quick-xml`, respecting element nesting (so `<error>` / `<failure>` inside `<system-out>`
/// never trigger false failures) and decoding CDATA and XML entities.
pub fn parse_junit_xml(xml: &str) -> Result<JunitReport, JunitParseError> {
    let trimmed = xml.trim();
    if trimmed.is_empty() {
        return Err(JunitParseError::Empty);
    }

    let mut reader = Reader::from_str(trimmed);
    reader.config_mut().check_end_names = true;

    let mut cases = Vec::new();
    let mut failing_ids = BTreeSet::new();
    let mut suite_stack: Vec<String> = Vec::new();
    let mut saw_junit_root = false;
    let mut depth: usize = 0;

    struct ActiveTestCase {
        case: JunitTestCase,
        depth: usize,
    }
    let mut active_case: Option<ActiveTestCase> = None;
    let mut capturing_failure_text = false;
    let mut failure_text_buf = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                depth += 1;
                let tag_name = e.name();
                let tag = tag_name.as_ref();
                if tag == "testsuites" && active_case.is_none() {
                    saw_junit_root = true;
                } else if tag == "testsuite" && active_case.is_none() {
                    saw_junit_root = true;
                    let suite_name = attr_value(&e, "name")?
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| {
                            suite_stack
                                .last()
                                .cloned()
                                .unwrap_or_else(|| "default".to_string())
                        });
                    suite_stack.push(suite_name);
                } else if tag == "testcase" && active_case.is_none() {
                    saw_junit_root = true;
                    let current_suite = suite_stack
                        .last()
                        .cloned()
                        .unwrap_or_else(|| "default".to_string());
                    let classname =
                        attr_value(&e, "classname")?.unwrap_or_else(|| current_suite.clone());
                    let test_name = attr_value(&e, "name")?.ok_or_else(|| {
                        JunitParseError::MalformedXml(
                            "`<testcase>` missing `name` attribute".to_string(),
                        )
                    })?;
                    active_case = Some(ActiveTestCase {
                        case: JunitTestCase {
                            suite: current_suite,
                            classname,
                            name: test_name,
                            failed: false,
                            failure_message: None,
                        },
                        depth,
                    });
                } else if (tag == "failure" || tag == "error")
                    && active_case.as_ref().is_some_and(|ac| depth == ac.depth + 1)
                {
                    if let Some(ac) = active_case.as_mut() {
                        ac.case.failed = true;
                        if ac.case.failure_message.is_none() {
                            if let Some(msg) =
                                attr_value(&e, "message")?.filter(|s| !s.trim().is_empty())
                            {
                                ac.case.failure_message = Some(msg);
                            } else {
                                capturing_failure_text = true;
                                failure_text_buf.clear();
                            }
                        }
                    }
                }
            }
            Ok(Event::Empty(e)) => {
                let tag_name = e.name();
                let tag = tag_name.as_ref();
                if (tag == "testsuites" || tag == "testsuite") && active_case.is_none() {
                    saw_junit_root = true;
                } else if tag == "testcase" && active_case.is_none() {
                    saw_junit_root = true;
                    let current_suite = suite_stack
                        .last()
                        .cloned()
                        .unwrap_or_else(|| "default".to_string());
                    let classname =
                        attr_value(&e, "classname")?.unwrap_or_else(|| current_suite.clone());
                    let test_name = attr_value(&e, "name")?.ok_or_else(|| {
                        JunitParseError::MalformedXml(
                            "`<testcase>` missing `name` attribute".to_string(),
                        )
                    })?;
                    cases.push(JunitTestCase {
                        suite: current_suite,
                        classname,
                        name: test_name,
                        failed: false,
                        failure_message: None,
                    });
                } else if (tag == "failure" || tag == "error")
                    && active_case.as_ref().is_some_and(|ac| depth == ac.depth)
                {
                    if let Some(ac) = active_case.as_mut() {
                        ac.case.failed = true;
                        if ac.case.failure_message.is_none() {
                            let msg = attr_value(&e, "message")?
                                .filter(|s| !s.trim().is_empty())
                                .unwrap_or_else(|| "test failure".to_string());
                            ac.case.failure_message = Some(msg);
                        }
                    }
                }
            }
            Ok(Event::Text(t)) => {
                if capturing_failure_text {
                    failure_text_buf.push_str(t.as_ref());
                }
            }
            Ok(Event::GeneralRef(r)) => {
                let resolved: std::borrow::Cow<'_, str> = if let Some(ch) =
                    r.resolve_char_ref().map_err(|err| {
                        JunitParseError::MalformedXml(format!("invalid character reference: {err}"))
                    })? {
                    std::borrow::Cow::Owned(ch.to_string())
                } else if let Some(ent) = quick_xml::escape::resolve_xml_entity(r.as_ref()) {
                    std::borrow::Cow::Borrowed(ent)
                } else {
                    return Err(JunitParseError::MalformedXml(format!(
                        "unknown XML entity `&{};`",
                        r.as_ref()
                    )));
                };
                if capturing_failure_text {
                    failure_text_buf.push_str(&resolved);
                }
            }
            Ok(Event::CData(c)) => {
                if capturing_failure_text {
                    failure_text_buf.push_str(c.as_ref());
                }
            }
            Ok(Event::End(e)) => {
                let tag_name = e.name();
                let tag = tag_name.as_ref();
                if capturing_failure_text && (tag == "failure" || tag == "error") {
                    capturing_failure_text = false;
                    if let Some(ac) = active_case.as_mut() {
                        let text = failure_text_buf.trim();
                        ac.case.failure_message = Some(if text.is_empty() {
                            "test failure".to_string()
                        } else {
                            text.to_string()
                        });
                    }
                    failure_text_buf.clear();
                } else if tag == "testcase"
                    && active_case.as_ref().is_some_and(|ac| ac.depth == depth)
                {
                    if let Some(mut ac) = active_case.take() {
                        if ac.case.failed {
                            if ac.case.failure_message.is_none() {
                                ac.case.failure_message = Some("test failure".to_string());
                            }
                            failing_ids.insert(ac.case.canonical_id());
                        }
                        cases.push(ac.case);
                    }
                } else if tag == "testsuite" && active_case.is_none() {
                    suite_stack.pop();
                }
                depth = depth.saturating_sub(1);
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(err) => {
                return Err(JunitParseError::MalformedXml(err.to_string()));
            }
        }
    }

    if depth != 0 || active_case.is_some() {
        return Err(JunitParseError::MalformedXml(
            "unclosed XML element".to_string(),
        ));
    }
    if !saw_junit_root {
        return Err(JunitParseError::MalformedXml(
            "missing `<testsuite>` or `<testcase>` element".to_string(),
        ));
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

fn attr_value(e: &BytesStart<'_>, key: &str) -> Result<Option<String>, JunitParseError> {
    for attr in e.attributes() {
        let attr = attr.map_err(|err| JunitParseError::MalformedXml(err.to_string()))?;
        if attr.key.as_ref() == key {
            let val = attr
                .normalized_value(quick_xml::XmlVersion::default())
                .map_err(|err| JunitParseError::MalformedXml(err.to_string()))?;
            return Ok(Some(val.into_owned()));
        }
    }
    Ok(None)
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

    #[test]
    fn quick_xml_handles_system_out_nested_error_tags_cdata_and_entities() {
        let xml = r#"
<testsuites>
  <testsuite name="suite &amp; alpha">
    <testcase classname="net::client" name="logs_error_tag_and_passes">
      <system-out><![CDATA[harmless <error message="not a failure"/> and <failure>text</failure>]]></system-out>
    </testcase>
    <testcase classname="net::client" name="also_nested_element_in_stdout">
      <system-out><error>printed xml</error></system-out>
    </testcase>
    <testcase classname="net::client" name="real_cdata_failure">
      <failure><![CDATA[expected <ok> & got <err>]]></failure>
    </testcase>
    <testcase classname="net::client" name="entity_decoded_failure">
      <failure message="">expected &lt;ok&gt; &amp; code &#x31;</failure>
    </testcase>
  </testsuite>
</testsuites>
"#;
        let report = parse_junit_xml(xml).expect("valid junit xml");
        assert_eq!(report.total_tests, 4);
        assert_eq!(report.failing_ids.len(), 2);
        assert!(report
            .failing_ids
            .contains("suite & alpha::net::client::real_cdata_failure"));
        let failed_case = report
            .cases
            .iter()
            .find(|c| c.name == "real_cdata_failure")
            .unwrap();
        assert_eq!(
            failed_case.failure_message.as_deref(),
            Some("expected <ok> & got <err>")
        );
        let entity_case = report
            .cases
            .iter()
            .find(|c| c.name == "entity_decoded_failure")
            .unwrap();
        assert_eq!(
            entity_case.failure_message.as_deref(),
            Some("expected <ok> & code 1")
        );

        assert!(matches!(
            parse_junit_xml("<testsuite><testcase name=\"x\"></testsuite>"),
            Err(JunitParseError::MalformedXml(_))
        ));
        assert!(matches!(
            parse_junit_xml(
                "<testsuite><testcase name=\"x\"><failure>&bogus;</failure></testcase></testsuite>"
            ),
            Err(JunitParseError::MalformedXml(_))
        ));
    }
}
