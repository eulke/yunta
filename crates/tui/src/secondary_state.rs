//! State models for secondary TUI cockpit screens (`Health`, `Knowledge`,
//! `Command Palette`, and `$EDITOR` diagnostics / CAS conflict recovery).

use yunta_domain::event::RunStatus;
use yunta_domain::knowledge::KnowledgeSourceSpec;
use yunta_domain::learning::LearningProposal;
use yunta_domain::metrics::{FlakyTestRecord, MetricsSummaryView};
use yunta_protocol::methods::KnowledgeSearchHit;
use yunta_protocol::views::RunView;

use crate::editor::{EditorSpanDiagnostic, EditorTarget};
use crate::intent::TextEditBuffer;

/// Fixed number of numeric buckets per Health metric (`24` buckets = `12` Braille cells at 2 samples/cell).
pub const HEALTH_BUCKET_COUNT: usize = 24;

/// Basis-points denominator converting bps (`0..=10_000`) to percentage (`0..=100.0`).
const BPS_PER_PERCENT: f64 = 100.0;

/// Milliseconds per second for formatting median duration telemetry.
const MS_PER_SECOND: f64 = 1_000.0;

/// One row in the four-quadrant Health telemetry table backed by ONE numeric bucket array.
#[derive(Debug, Clone)]
pub struct HealthMetricRow {
    pub quadrant: &'static str,
    pub name: String,
    pub unit: &'static str,
    pub now_label: String,
    pub p95_label: String,
    pub scale_label: String,
    pub min_val: f64,
    pub max_val: f64,
    pub buckets: Vec<Option<f64>>,
    pub policy_denied: bool,
}

/// State of the Health four-quadrant metrics cockpit screen.
#[derive(Debug, Clone)]
pub struct HealthState {
    pub summary: Option<MetricsSummaryView>,
    pub policy_disabled: Option<String>,
    pub flaky: Vec<FlakyTestRecord>,
    pub selected_metric: usize,
    pub inspecting: bool,
    pub use_block_fallback: bool,
    pub window_label: String,
}

impl Default for HealthState {
    fn default() -> Self {
        Self {
            summary: None,
            policy_disabled: None,
            flaky: Vec::new(),
            selected_metric: 0,
            inspecting: false,
            use_block_fallback: false,
            window_label: "last 60m".to_string(),
        }
    }
}

impl HealthState {
    /// Builds the eight four-quadrant metric rows from the live daemon summary and runs,
    /// keeping missing buckets as `None` (never fabricating values when `n = 0` or policy-denied).
    #[must_use]
    pub fn build_rows(&self, runs: &[RunView]) -> Vec<HealthMetricRow> {
        let summary = self.summary.as_ref();
        let total_runs = runs.len();

        // Derive bucketed run activity strictly from real per-run measurements (never cloning aggregate totals).
        let RunBuckets {
            active: active_buckets,
            waiting: wait_buckets,
            quality_clean: quality_buckets,
            rework_findings: rework_buckets,
            harness_confined: harness_buckets,
            harness_faults: fault_buckets,
            tokens: token_buckets,
            cache: cache_buckets,
        } = derive_run_buckets(runs);

        let flow = summary.and_then(|s| s.flow.as_ref());
        let quality = summary.and_then(|s| s.quality_rework.as_ref());
        let harness = summary.and_then(|s| s.harness_health.as_ref());
        let econ = summary.and_then(|s| s.economics.as_ref());

        let loaded = summary.is_some();

        let flow_denied = loaded && flow.is_none();
        let quality_denied = loaded && quality.is_none();
        let harness_denied = loaded && harness.is_none();
        let econ_denied = loaded && econ.is_none();

        let waiting_now = flow.map_or_else(
            || {
                runs.iter()
                    .filter(|r| r.status == RunStatus::Waiting)
                    .count() as u64
            },
            |f| f.waiting_runs,
        );
        let running_now = flow.map_or_else(
            || {
                runs.iter()
                    .filter(|r| r.status == RunStatus::Running)
                    .count() as u64
            },
            |f| f.running_runs,
        );
        let med_sec = flow.map_or(0.0, |f| (f.median_duration_ms as f64) / MS_PER_SECOND);
        let max_active = active_buckets
            .iter()
            .copied()
            .flatten()
            .fold(running_now as f64, f64::max)
            .max(4.0);
        let max_wait = wait_buckets
            .iter()
            .copied()
            .flatten()
            .fold(waiting_now as f64, f64::max)
            .max(4.0);

        let clean_pct = quality.map_or(0.0, |q| {
            f64::from(q.clean_delivery_rate_bps) / BPS_PER_PERCENT
        });
        let reroutes = quality.map_or(0, |q| q.total_reroutes);
        let open_findings = quality.map_or(0, |q| q.open_findings);

        let confined = harness.map_or(0, |h| h.confined_runs);
        let refusals = harness.map_or(0, |h| h.policy_refusals);
        let faults = harness.map_or(0, |h| h.engine_faults);

        let avg_tokens = econ.map_or(0, |e| e.avg_weighted_tokens_per_run);
        let total_tokens = econ.map_or(0, |e| e.total_weighted_tokens);
        let cache_pct = econ.map_or(0.0, |e| {
            if e.total_weighted_tokens == 0 {
                0.0
            } else {
                ((e.total_cache_read_tokens as f64) / (e.total_weighted_tokens as f64) * 100.0)
                    .clamp(0.0, 100.0)
            }
        });
        let max_tok = token_buckets
            .iter()
            .copied()
            .flatten()
            .fold(avg_tokens as f64, f64::max)
            .max(10_000.0);

        let quality_buckets = if quality_denied {
            vec![None; HEALTH_BUCKET_COUNT]
        } else {
            quality_buckets
        };
        let rework_buckets = if quality_denied {
            vec![None; HEALTH_BUCKET_COUNT]
        } else {
            rework_buckets
        };
        let harness_buckets = if harness_denied {
            vec![None; HEALTH_BUCKET_COUNT]
        } else {
            harness_buckets
        };
        // Server-wide policy refusals live in the audit log rather than per-run `RunView`s;
        // omit per-run fault buckets when policy refusals are non-zero so the sparkline never
        // contradicts the headline `{refusals}/{faults}` audit count with all-zero buckets.
        let fault_buckets = if harness_denied || refusals > 0 {
            vec![None; HEALTH_BUCKET_COUNT]
        } else {
            fault_buckets
        };
        let max_faults = fault_buckets
            .iter()
            .copied()
            .flatten()
            .fold((refusals + faults) as f64, f64::max)
            .max(4.0);

        vec![
            HealthMetricRow {
                quadrant: "Flow",
                name: "active runs".to_string(),
                unit: "runs",
                now_label: if flow_denied {
                    "denied".to_string()
                } else {
                    running_now.to_string()
                },
                p95_label: if flow_denied {
                    "-".to_string()
                } else {
                    format!("{:.1}s", med_sec)
                },
                scale_label: format!("0-{max_active:.0}"),
                min_val: 0.0,
                max_val: max_active,
                buckets: if flow_denied {
                    vec![None; HEALTH_BUCKET_COUNT]
                } else {
                    active_buckets
                },
                policy_denied: flow_denied,
            },
            HealthMetricRow {
                quadrant: "Flow",
                name: "waiting gates".to_string(),
                unit: "runs",
                now_label: if flow_denied {
                    "denied".to_string()
                } else {
                    waiting_now.to_string()
                },
                p95_label: if flow_denied {
                    "-".to_string()
                } else {
                    flow.map_or_else(|| "0".to_string(), |f| f.delivered_runs.to_string())
                },
                scale_label: format!("0-{max_wait:.0}"),
                min_val: 0.0,
                max_val: max_wait,
                buckets: if flow_denied {
                    vec![None; HEALTH_BUCKET_COUNT]
                } else {
                    wait_buckets
                },
                policy_denied: flow_denied,
            },
            HealthMetricRow {
                quadrant: "Quality",
                name: "clean delivery".to_string(),
                unit: "%",
                now_label: if quality_denied {
                    "denied".to_string()
                } else if total_runs == 0 && quality.is_none() {
                    "n=0".to_string()
                } else {
                    format!("{clean_pct:.1}%")
                },
                p95_label: if quality_denied {
                    "-".to_string()
                } else {
                    format!(
                        "{} flaky",
                        self.flaky.iter().filter(|f| f.quarantined).count()
                    )
                },
                scale_label: "0-100%".to_string(),
                min_val: 0.0,
                max_val: 100.0,
                buckets: quality_buckets,
                policy_denied: quality_denied,
            },
            HealthMetricRow {
                quadrant: "Quality",
                name: "rework & findings".to_string(),
                unit: "count",
                now_label: if quality_denied {
                    "denied".to_string()
                } else {
                    format!("{reroutes}/{open_findings}")
                },
                p95_label: if quality_denied {
                    "-".to_string()
                } else {
                    format!("{} open", open_findings)
                },
                scale_label: format!("0-{}", (reroutes + open_findings).max(5)),
                min_val: 0.0,
                max_val: ((reroutes + open_findings).max(5)) as f64,
                buckets: rework_buckets,
                policy_denied: quality_denied,
            },
            HealthMetricRow {
                quadrant: "Harness",
                name: "confined runs".to_string(),
                unit: "runs",
                now_label: if harness_denied {
                    "denied".to_string()
                } else {
                    confined.to_string()
                },
                p95_label: if harness_denied {
                    "-".to_string()
                } else {
                    harness.map_or_else(
                        || "0 gated".to_string(),
                        |h| format!("{} gated", h.untrusted_gated_runs),
                    )
                },
                scale_label: format!("0-{}", confined.max(4)),
                min_val: 0.0,
                max_val: (confined.max(4)) as f64,
                buckets: harness_buckets,
                policy_denied: harness_denied,
            },
            HealthMetricRow {
                quadrant: "Harness",
                name: "refusals & faults".to_string(),
                unit: "count",
                now_label: if harness_denied {
                    "denied".to_string()
                } else {
                    format!("{refusals}/{faults}")
                },
                p95_label: if harness_denied {
                    "-".to_string()
                } else {
                    format!("{faults} faults")
                },
                scale_label: format!("0-{max_faults:.0}"),
                min_val: 0.0,
                max_val: max_faults,
                buckets: fault_buckets,
                policy_denied: harness_denied,
            },
            HealthMetricRow {
                quadrant: "Usage",
                name: "avg tokens/run".to_string(),
                unit: "tok",
                now_label: if econ_denied {
                    "denied".to_string()
                } else {
                    format_compact_count(avg_tokens)
                },
                p95_label: if econ_denied {
                    "-".to_string()
                } else {
                    format_compact_count(total_tokens)
                },
                scale_label: format!("0-{}", format_compact_count(max_tok as u64)),
                min_val: 0.0,
                max_val: max_tok,
                buckets: if econ_denied {
                    vec![None; HEALTH_BUCKET_COUNT]
                } else {
                    token_buckets
                },
                policy_denied: econ_denied,
            },
            HealthMetricRow {
                quadrant: "Usage",
                name: "cache hit rate".to_string(),
                unit: "%",
                now_label: if econ_denied {
                    "denied".to_string()
                } else {
                    format!("{cache_pct:.1}%")
                },
                p95_label: if econ_denied {
                    "-".to_string()
                } else {
                    econ.map_or_else(
                        || "-".to_string(),
                        |e| format!("${:.2}", (e.estimated_cost_cents as f64) / 100.0),
                    )
                },
                scale_label: "0-100%".to_string(),
                min_val: 0.0,
                max_val: 100.0,
                buckets: if econ_denied {
                    vec![None; HEALTH_BUCKET_COUNT]
                } else {
                    cache_buckets
                },
                policy_denied: econ_denied,
            },
        ]
    }
}

struct RunBuckets {
    active: Vec<Option<f64>>,
    waiting: Vec<Option<f64>>,
    quality_clean: Vec<Option<f64>>,
    rework_findings: Vec<Option<f64>>,
    harness_confined: Vec<Option<f64>>,
    harness_faults: Vec<Option<f64>>,
    tokens: Vec<Option<f64>>,
    cache: Vec<Option<f64>>,
}

fn derive_run_buckets(runs: &[RunView]) -> RunBuckets {
    let mut active = vec![None; HEALTH_BUCKET_COUNT];
    let mut waiting = vec![None; HEALTH_BUCKET_COUNT];
    let mut quality_sum = vec![0.0_f64; HEALTH_BUCKET_COUNT];
    let mut quality_cnt = vec![0_u64; HEALTH_BUCKET_COUNT];
    let mut rework_findings = vec![None; HEALTH_BUCKET_COUNT];
    let mut harness_confined = vec![None; HEALTH_BUCKET_COUNT];
    let mut harness_faults = vec![None; HEALTH_BUCKET_COUNT];
    let mut token_sum = vec![0.0_f64; HEALTH_BUCKET_COUNT];
    let mut token_cnt = vec![0_u64; HEALTH_BUCKET_COUNT];
    let mut cache_sum = vec![0.0_f64; HEALTH_BUCKET_COUNT];
    let mut cache_cnt = vec![0_u64; HEALTH_BUCKET_COUNT];

    if runs.is_empty() {
        return RunBuckets {
            active,
            waiting,
            quality_clean: vec![None; HEALTH_BUCKET_COUNT],
            rework_findings,
            harness_confined,
            harness_faults,
            tokens: vec![None; HEALTH_BUCKET_COUNT],
            cache: vec![None; HEALTH_BUCKET_COUNT],
        };
    }

    // Spread real observed runs deterministically across trailing buckets by ULID timestamp order
    // while leaving unpopulated earlier slots and unavailable per-run series as explicit None gaps.
    let mut sorted: Vec<&RunView> = runs.iter().collect();
    sorted.sort_by(|a, b| a.id.as_str().cmp(b.id.as_str()));
    let n = sorted.len();
    for (idx, run) in sorted.into_iter().enumerate() {
        let bucket = if n >= HEALTH_BUCKET_COUNT {
            (idx * HEALTH_BUCKET_COUNT) / n
        } else {
            HEALTH_BUCKET_COUNT.saturating_sub(n) + idx
        }
        .min(HEALTH_BUCKET_COUNT - 1);

        if let Some(slot) = active.get_mut(bucket) {
            let add = if matches!(run.status, RunStatus::Running | RunStatus::Waiting) {
                1.0
            } else {
                0.0
            };
            *slot = Some(slot.unwrap_or(0.0) + add);
        }
        if let Some(slot) = waiting.get_mut(bucket) {
            let add = if run.status == RunStatus::Waiting {
                1.0
            } else {
                0.0
            };
            *slot = Some(slot.unwrap_or(0.0) + add);
        }
        if run.outcome.is_some() || !run.delivery.is_empty() {
            let clean = run.outcome == Some(yunta_domain::event::RunOutcome::Delivered)
                || (!run.delivery.is_empty() && run.delivery.iter().all(|d| d.passed));
            let pct = if clean { 100.0 } else { 0.0 };
            if let (Some(sum), Some(cnt)) =
                (quality_sum.get_mut(bucket), quality_cnt.get_mut(bucket))
            {
                *sum += pct;
                *cnt += 1;
            }
        }
        let open_findings = run.findings.iter().filter(|f| !f.settled).count() as f64;
        let reroutes = run
            .route
            .nodes
            .iter()
            .map(|node| f64::from(node.visits.saturating_sub(1)))
            .sum::<f64>();
        if let Some(slot) = rework_findings.get_mut(bucket) {
            *slot = Some(slot.unwrap_or(0.0) + open_findings + reroutes);
        }
        if !run.sessions.is_empty() {
            // Count distinct confined runs (not raw sessions) so bucket matches "Confined runs".
            let run_confined = if run
                .sessions
                .iter()
                .any(|s| !s.backend.eq_ignore_ascii_case("host"))
            {
                1.0
            } else {
                0.0
            };
            if let Some(slot) = harness_confined.get_mut(bucket) {
                *slot = Some(slot.unwrap_or(0.0) + run_confined);
            }
        }
        if let Some(slot) = harness_faults.get_mut(bucket) {
            // Count strictly `StopReason::EngineFault` to match headline `engine_faults`
            // (excluding operator stops and non-fault provider limits/caps).
            let is_fault = matches!(
                run.stop_reason.as_ref(),
                Some(yunta_domain::event::StopReason::EngineFault { .. })
            );
            *slot = Some(slot.unwrap_or(0.0) + if is_fault { 1.0 } else { 0.0 });
        }
        if let (Some(sum), Some(cnt)) = (token_sum.get_mut(bucket), token_cnt.get_mut(bucket)) {
            *sum += run.usage.weighted_tokens as f64;
            *cnt += 1;
        }
        if run.usage.weighted_tokens > 0 || run.usage.cache_hit_rate > 0.0 {
            let pct = (run.usage.cache_hit_rate * 100.0).clamp(0.0, 100.0);
            if let (Some(sum), Some(cnt)) = (cache_sum.get_mut(bucket), cache_cnt.get_mut(bucket)) {
                *sum += pct;
                *cnt += 1;
            }
        }
    }

    let quality_clean: Vec<Option<f64>> = quality_sum
        .into_iter()
        .zip(quality_cnt)
        .map(|(sum, cnt)| (cnt > 0).then_some(sum / (cnt as f64)))
        .collect();
    let tokens: Vec<Option<f64>> = token_sum
        .into_iter()
        .zip(token_cnt)
        .map(|(sum, cnt)| (cnt > 0).then_some(sum / (cnt as f64)))
        .collect();
    let cache: Vec<Option<f64>> = cache_sum
        .into_iter()
        .zip(cache_cnt)
        .map(|(sum, cnt)| (cnt > 0).then_some(sum / (cnt as f64)))
        .collect();

    RunBuckets {
        active,
        waiting,
        quality_clean,
        rework_findings,
        harness_confined,
        harness_faults,
        tokens,
        cache,
    }
}

fn format_compact_count(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", (n as f64) / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", (n as f64) / 1_000.0)
    } else {
        n.to_string()
    }
}

/// Active sub-tab inside `ScreenId::Knowledge`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KnowledgeTab {
    Sources,
    Search,
    Proposals,
}

impl KnowledgeTab {
    /// Cycles through `Sources -> Search -> Proposals -> Sources`.
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Sources => Self::Search,
            Self::Search => Self::Proposals,
            Self::Proposals => Self::Sources,
        }
    }
}

/// State for the Knowledge sources, RBAC search, and Learning proposals screen.
#[derive(Debug, Clone)]
pub struct KnowledgeState {
    pub tab: KnowledgeTab,
    pub sources: Vec<KnowledgeSourceSpec>,
    pub selected_source: usize,
    pub query: TextEditBuffer,
    pub searching: bool,
    pub hits: Vec<KnowledgeSearchHit>,
    pub selected_hit: usize,
    pub proposals: Vec<LearningProposal>,
    pub selected_proposal: usize,
}

impl Default for KnowledgeState {
    fn default() -> Self {
        Self {
            tab: KnowledgeTab::Sources,
            sources: Vec::new(),
            selected_source: 0,
            query: TextEditBuffer::new(),
            searching: false,
            hits: Vec::new(),
            selected_hit: 0,
            proposals: Vec::new(),
            selected_proposal: 0,
        }
    }
}

/// Action executed when selecting a command palette entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteAction {
    OpenRuns,
    OpenQueue,
    OpenInitiatives,
    OpenToday,
    OpenHealth,
    OpenKnowledge,
    OpenPacks,
    OpenProviders,
    OpenDaemon,
    OpenSettings,
    OpenStartForm,
    OpenRun(yunta_domain::id::RunId),
    OpenWaitingDecision(yunta_domain::id::RunId),
    ToggleAllRuns,
    PreviewPrune,
    SyncKnowledge,
    EditActiveWorkflow,
    EditActiveConfig,
    RefreshAll,
}

/// One ranked candidate inside the `:` / `Ctrl+K` fuzzy command palette.
#[derive(Debug, Clone)]
pub struct PaletteItem {
    pub category: &'static str,
    pub label: String,
    pub hint: String,
    pub action: PaletteAction,
}

/// State of the `:` / `Ctrl+K` `nucleo-matcher` command palette overlay.
#[derive(Debug, Clone, Default)]
pub struct PaletteState {
    pub open: bool,
    pub query: TextEditBuffer,
    pub selected: usize,
}

/// Preserved recovery buffer after an external `$EDITOR` edit fails validation,
/// exits non-zero, or encounters a `409 Conflict` CAS error.
#[derive(Debug, Clone)]
pub struct EditorRecoveryState {
    pub target: EditorTarget,
    pub label: String,
    pub source: String,
    pub expected_revision: Option<String>,
    pub diagnostics: Vec<EditorSpanDiagnostic>,
    pub editor_error: Option<String>,
    pub conflict_notice: Option<String>,
    /// `true` after `r` refreshed `expected_revision` or after a transient save error,
    /// enabling direct `w` retry-save and `e` save-even-if-unchanged.
    pub ready_to_save: bool,
    pub confirm_discard: bool,
    pub scroll: usize,
}

impl EditorRecoveryState {
    /// Returns the 1-based line number of the first diagnostic (if any) for `e` reopen.
    #[must_use]
    pub fn first_error_line(&self) -> Option<usize> {
        self.diagnostics.first().map(|d| d.line).filter(|&l| l > 0)
    }
}
