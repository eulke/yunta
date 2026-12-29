//! State models for secondary TUI cockpit screens (`Health`, `Knowledge`,
//! `Migrations`, `Command Palette`, and `$EDITOR` diagnostics / CAS conflict recovery).

use std::collections::BTreeMap;

use yunta_domain::breakdown::counted;
use yunta_domain::event::RunStatus;
use yunta_domain::knowledge::KnowledgeSourceSpec;
use yunta_domain::learning::LearningProposal;
use yunta_domain::metrics::{EconomicsMetrics, FlakyTestRecord, MetricsSummaryView};
use yunta_domain::spend::{tokens_reading, TokenTotals, Usd, Used};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::KnowledgeSearchHit;
use yunta_protocol::views::{
    MigrationApplyResult, MigrationPlanView, PendingMigrationView, RunView,
};

use crate::editor::{EditorSpanDiagnostic, EditorTarget};
use crate::geometry::hard_wrap_tokens;
use crate::intent::TextEditBuffer;

/// Fixed number of numeric buckets per Health metric (`24` buckets = `12` Braille cells at 2 samples/cell).
pub const HEALTH_BUCKET_COUNT: usize = 24;

/// Basis-points denominator converting bps (`0..=10_000`) to percentage (`0..=100.0`).
const BPS_PER_PERCENT: f64 = 100.0;

/// Milliseconds per second for formatting median duration telemetry.
const MS_PER_SECOND: f64 = 1_000.0;

/// The unit of [`Usd`] in a dollar, to draw amounts as lengths.
const MICROS_PER_DOLLAR: f64 = 1_000_000.0;

/// One row in the four-quadrant Health telemetry table backed by ONE numeric bucket array.
#[derive(Debug, Clone)]
pub struct HealthMetricRow {
    pub quadrant: &'static str,
    pub name: String,
    pub unit: &'static str,
    pub now_label: String,
    pub p95_label: String,
    /// What the count is made of, for whoever opens the row.
    pub parts: Option<String>,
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
            window_label: "all-time summary".to_string(),
        }
    }
}

impl HealthState {
    /// Builds the metric rows of the four quadrants from the live daemon summary and runs,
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
            cost: cost_buckets,
            cache: cache_buckets,
            unpriced: unpriced_buckets,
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
        let repeats = quality.map_or(0, |q| u64::from(q.repeat_visits.total()));
        let open_findings = quality.map_or(0, |q| q.open_findings);

        let confined = harness.map_or(0, |h| h.confined_runs);
        let refusals = harness.map_or(0, |h| h.policy_refusals);
        let faults = harness.map_or(0, |h| h.engine_faults);

        let cost_per_run = econ.map_or(Usd::ZERO, |e| e.avg_cost_per_run);
        let cache_pct = econ.map_or(0.0, |e| percent(e.cache_read_tokens, e.input_tokens));
        let max_cost = cost_buckets
            .iter()
            .copied()
            .flatten()
            .fold(dollars(cost_per_run), f64::max)
            .max(1.0);
        let unpriced = econ.map_or(0, |e| e.unpriced_tokens);
        let max_unpriced = unpriced_buckets
            .iter()
            .copied()
            .flatten()
            .fold(unpriced as f64, f64::max)
            .max(10_000.0);
        let or_denied = |label: String| {
            if econ_denied {
                "denied".to_string()
            } else {
                label
            }
        };
        let of_the_total =
            |total: fn(&EconomicsMetrics) -> String| econ.map_or_else(|| "-".to_string(), total);
        let econ_buckets = |buckets: Vec<Option<f64>>| {
            if econ_denied {
                vec![None; HEALTH_BUCKET_COUNT]
            } else {
                buckets
            }
        };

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

        let mut rows = vec![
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
                parts: None,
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
                name: "waiting for an answer".to_string(),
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
                parts: None,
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
                parts: None,
                scale_label: "0-100%".to_string(),
                min_val: 0.0,
                max_val: 100.0,
                buckets: quality_buckets,
                policy_denied: quality_denied,
            },
            HealthMetricRow {
                quadrant: "Quality",
                name: "repeats & findings".to_string(),
                unit: "count",
                now_label: if quality_denied {
                    "denied".to_string()
                } else {
                    format!("{repeats}/{open_findings}")
                },
                p95_label: if quality_denied {
                    "-".to_string()
                } else {
                    format!("{} open", open_findings)
                },
                parts: quality
                    .filter(|q| q.repeat_visits.total() > 0)
                    .map(|q| format!("repeat visits  {}", q.repeat_visits.said())),
                scale_label: format!("0-{}", (repeats + open_findings).max(5)),
                min_val: 0.0,
                max_val: ((repeats + open_findings).max(5)) as f64,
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
                parts: None,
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
                    counted(faults as usize, "fault", "faults")
                },
                parts: None,
                scale_label: format!("0-{max_faults:.0}"),
                min_val: 0.0,
                max_val: max_faults,
                buckets: fault_buckets,
                policy_denied: harness_denied,
            },
            HealthMetricRow {
                quadrant: "Usage",
                name: "cost per run".to_string(),
                unit: "$",
                now_label: or_denied(cost_per_run.reading()),
                p95_label: of_the_total(|e| e.cost.reading()),
                parts: None,
                scale_label: format!("0-${max_cost:.2}"),
                min_val: 0.0,
                max_val: max_cost,
                buckets: econ_buckets(cost_buckets),
                policy_denied: econ_denied,
            },
            HealthMetricRow {
                quadrant: "Usage",
                name: "cache reads".to_string(),
                unit: "% of what models were sent",
                now_label: or_denied(format!("{cache_pct:.1}%")),
                p95_label: of_the_total(|e| tokens_reading(e.input_tokens)),
                parts: None,
                scale_label: "0-100%".to_string(),
                min_val: 0.0,
                max_val: 100.0,
                buckets: econ_buckets(cache_buckets),
                policy_denied: econ_denied,
            },
        ];
        // The cost leaves these out, so they are said whenever there are some.
        if unpriced > 0 {
            rows.push(HealthMetricRow {
                quadrant: "Usage",
                name: "no price".to_string(),
                unit: "tokens",
                now_label: tokens_reading(unpriced),
                p95_label: of_the_total(|e| tokens_reading(e.tokens)),
                parts: None,
                scale_label: format!("0-{}", tokens_reading(max_unpriced as u64)),
                min_val: 0.0,
                max_val: max_unpriced,
                buckets: unpriced_buckets,
                policy_denied: false,
            });
        }
        rows
    }
}

struct RunBuckets {
    active: Vec<Option<f64>>,
    waiting: Vec<Option<f64>>,
    quality_clean: Vec<Option<f64>>,
    rework_findings: Vec<Option<f64>>,
    harness_confined: Vec<Option<f64>>,
    harness_faults: Vec<Option<f64>>,
    /// In dollars, of the runs of the bucket on average.
    cost: Vec<Option<f64>>,
    cache: Vec<Option<f64>>,
    unpriced: Vec<Option<f64>>,
}

fn derive_run_buckets(runs: &[RunView]) -> RunBuckets {
    let mut active = vec![None; HEALTH_BUCKET_COUNT];
    let mut waiting = vec![None; HEALTH_BUCKET_COUNT];
    let mut quality_sum = vec![0.0_f64; HEALTH_BUCKET_COUNT];
    let mut quality_cnt = vec![0_u64; HEALTH_BUCKET_COUNT];
    let mut rework_findings = vec![None; HEALTH_BUCKET_COUNT];
    let mut harness_confined = vec![None; HEALTH_BUCKET_COUNT];
    let mut harness_faults = vec![None; HEALTH_BUCKET_COUNT];
    let mut cost_sum = vec![0.0_f64; HEALTH_BUCKET_COUNT];
    let mut cost_cnt = vec![0_u64; HEALTH_BUCKET_COUNT];
    let mut unpriced = vec![None; HEALTH_BUCKET_COUNT];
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
            cost: vec![None; HEALTH_BUCKET_COUNT],
            cache: vec![None; HEALTH_BUCKET_COUNT],
            unpriced,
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
        let repeats = f64::from(run.repeat_visits.total());
        if let Some(slot) = rework_findings.get_mut(bucket) {
            *slot = Some(slot.unwrap_or(0.0) + open_findings + repeats);
        }
        if !run.sessions.is_empty() {
            // A run is confined while every session it opened launched inside the OS sandbox,
            // as its launch recorded it and the "Confined runs" headline counts it.
            let run_confined = if run
                .sessions
                .iter()
                .all(|s| s.backend != yunta_domain::launch::SandboxBackend::External)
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
        let meter = run.usage.meter.as_ref();
        let used = meter.map_or_else(Used::default, |meter| meter.spent.plus(meter.in_progress));
        if let (Some(sum), Some(cnt)) = (cost_sum.get_mut(bucket), cost_cnt.get_mut(bucket)) {
            *sum += dollars(used.cost);
            *cnt += 1;
        }
        if let Some(slot) = unpriced.get_mut(bucket) {
            *slot = Some(slot.unwrap_or(0.0) + used.unpriced_tokens as f64);
        }
        let of_models = run.usage.models.iter().map(|model| model.tokens);
        let tokens = of_models.fold(TokenTotals::default(), TokenTotals::plus);
        if tokens.input() > 0 {
            let pct = percent(tokens.cache_read, tokens.input());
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
    let cost: Vec<Option<f64>> = cost_sum
        .into_iter()
        .zip(cost_cnt)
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
        cost,
        cache,
        unpriced,
    }
}

fn dollars(amount: Usd) -> f64 {
    amount.micros() as f64 / MICROS_PER_DOLLAR
}

/// `part` of `whole` in hundredths: nothing of nothing is none of it.
fn percent(part: u64, whole: u64) -> f64 {
    (part as f64 / whole.max(1) as f64 * 100.0).clamp(0.0, 100.0)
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

/// Maximum consequence viewport rows inside the pinned Migration `CONFIRM` footer.
const MIGRATION_CONFIRM_MAX_ROWS: usize = 4;

/// Compact consequence viewport row cap for 24-row terminals so the footer leaves room for the preview pane.
const MIGRATION_CONFIRM_COMPACT_ROWS: usize = 3;

/// Minimum inner width assumed when wrapping Migration `CONFIRM` consequence disclosures.
const MIGRATION_CONFIRM_MIN_WIDTH: usize = 20;

/// Horizontal diff pan step in display cells for `h`/`l` panning in Migrations preview.
const MIGRATION_PAN_STEP: usize = 8;

/// Action executed when selecting a command palette entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteAction {
    OpenRuns,
    OpenQueue,
    OpenInitiatives,
    OpenInbox,
    OpenHealth,
    OpenKnowledge,
    OpenPacks,
    OpenProviders,
    OpenDaemon,
    OpenMigrations,
    OpenSettings,
    OpenNewRun,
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
/// exits non-zero, or encounters a revision conflict CAS error.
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

    /// Estimates the maximum scroll offset for `viewport` `(cols, rows)` so keyboard scroll
    /// stays bounded while still reaching wrapped error messages and long diagnostic lists.
    #[must_use]
    pub fn estimated_max_scroll(&self, viewport: (u16, u16)) -> usize {
        // Reserve 2 box border columns and 5 chrome rows (2 header + 1 status + 2 borders).
        let inner_w = usize::from(viewport.0.saturating_sub(2)).max(1);
        let visible_h = usize::from(viewport.1.saturating_sub(5)).max(1);
        let mut total = 0usize;
        if let Some(conflict) = &self.conflict_notice {
            total += hard_wrap_tokens(conflict, inner_w).len()
                + 1
                + hard_wrap_tokens(
                    "Your edited buffer is preserved. Press e to reopen, r to reload latest revision, or q to discard.",
                    inner_w,
                )
                .len();
        } else if let Some(err_msg) = &self.editor_error {
            total += hard_wrap_tokens(err_msg, inner_w).len()
                + 1
                + hard_wrap_tokens(
                    "Your edited buffer is preserved. Press w to retry save, e to reopen in $EDITOR, or q to discard.",
                    inner_w,
                )
                .len();
        } else if self.ready_to_save && self.diagnostics.is_empty() {
            total += hard_wrap_tokens(
                "Latest revision loaded and your unsaved edits are preserved.",
                inner_w,
            )
            .len()
                + 1
                + hard_wrap_tokens(
                    "Press w to save your preserved buffer now, e to review in $EDITOR, or q to discard.",
                    inner_w,
                )
                .len();
        }
        if !self.diagnostics.is_empty() {
            total += 2;
            for diag in &self.diagnostics {
                for raw_line in
                    crate::editor::format_diagnostic_snippet(&self.label, &self.source, diag)
                {
                    if raw_line.starts_with("error[") || raw_line.starts_with("help:") {
                        total += hard_wrap_tokens(&raw_line, inner_w).len();
                    } else {
                        total += 1;
                    }
                }
                total += 1;
            }
        }
        if self.first_error_line().is_some() {
            total += 2;
        }
        if self.confirm_discard {
            total += 1 + hard_wrap_tokens(
                "Discard unsaved edits? Press Enter to confirm discard or Esc to keep editing.",
                inner_w,
            )
            .len();
        }
        total.saturating_sub(visible_h)
    }
}

/// Reflow-safe 2-step confirmation state pinned at the bottom of `ScreenId::Migrations`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationConfirmState {
    pub ids: Vec<String>,
    pub include_advisory: bool,
    pub expected_revisions: BTreeMap<String, String>,
    pub consequences: Vec<String>,
    pub wrapped_lines: Vec<String>,
    pub footer_scroll: usize,
    pub visible_rows: usize,
    pub read_all: bool,
    pub last_viewport: (u16, u16),
}

impl MigrationConfirmState {
    /// Creates an armed migration confirmation and computes initial wrapped disclosures.
    #[must_use]
    pub fn new(
        ids: Vec<String>,
        include_advisory: bool,
        expected_revisions: BTreeMap<String, String>,
        consequences: Vec<String>,
        viewport: (u16, u16),
    ) -> Self {
        let mut state = Self {
            ids,
            include_advisory,
            expected_revisions,
            consequences,
            wrapped_lines: Vec::new(),
            footer_scroll: 0,
            visible_rows: MIGRATION_CONFIRM_MAX_ROWS,
            read_all: false,
            last_viewport: (0, 0),
        };
        state.reflow(viewport.0, viewport.1);
        state
    }

    /// Recomputes wrapped consequence lines for `(cols, rows)` and resets scroll
    /// to top with `read_all = false` on resize whenever disclosures overflow so
    /// widening or shrinking never skips unread lines.
    pub fn reflow(&mut self, cols: u16, rows: u16) {
        let inner_w = usize::from(cols.saturating_sub(4)).max(MIGRATION_CONFIRM_MIN_WIDTH);
        let mut wrapped = Vec::new();
        for line in &self.consequences {
            wrapped.extend(hard_wrap_tokens(line, inner_w));
        }
        if wrapped.is_empty() {
            wrapped.push(String::new());
        }
        let visible_rows = if rows <= 24 {
            MIGRATION_CONFIRM_MAX_ROWS.min(MIGRATION_CONFIRM_COMPACT_ROWS)
        } else {
            MIGRATION_CONFIRM_MAX_ROWS
        };
        let resized = self.last_viewport != (cols, rows);
        let max_scroll = wrapped.len().saturating_sub(visible_rows);
        if resized {
            self.footer_scroll = 0;
        } else if self.footer_scroll > max_scroll {
            self.footer_scroll = max_scroll;
        }
        self.wrapped_lines = wrapped;
        self.visible_rows = visible_rows;
        self.last_viewport = (cols, rows);
        if max_scroll == 0 {
            self.read_all = true;
        } else if resized {
            self.read_all = false;
        } else if self.footer_scroll + self.visible_rows >= self.wrapped_lines.len() {
            self.read_all = true;
        }
    }

    /// Scrolls the pinned consequence footer down by one row and marks `read_all`
    /// once the final consequence line enters the viewport.
    pub fn scroll_down(&mut self) {
        let max_scroll = self.wrapped_lines.len().saturating_sub(self.visible_rows);
        if self.footer_scroll < max_scroll {
            self.footer_scroll += 1;
        }
        if self.footer_scroll + self.visible_rows >= self.wrapped_lines.len() {
            self.read_all = true;
        }
    }

    /// Scrolls the pinned consequence footer up by one row.
    pub fn scroll_up(&mut self) {
        self.footer_scroll = self.footer_scroll.saturating_sub(1);
    }

    /// Number of wrapped consequence lines remaining below the current footer viewport.
    #[must_use]
    pub fn remaining_lines(&self) -> usize {
        self.wrapped_lines
            .len()
            .saturating_sub(self.footer_scroll + self.visible_rows)
    }
}

/// State of the Storage and Configuration Migrations screen (`ScreenId::Migrations`).
#[derive(Debug, Clone, Default)]
pub struct MigrationsState {
    pub plan: Option<MigrationPlanView>,
    pub selected: usize,
    pub preview_scroll: usize,
    pub horizontal_pan: usize,
    pub focus_preview: bool,
    pub loading: bool,
    pub applying: bool,
    pub last_result: Option<MigrationApplyResult>,
    pub error: Option<ProtocolError>,
    pub confirm: Option<MigrationConfirmState>,
}

impl MigrationsState {
    /// Returns the currently highlighted pending migration item, if any.
    #[must_use]
    pub fn selected_item(&self) -> Option<&PendingMigrationView> {
        let plan = self.plan.as_ref()?;
        if plan.items.is_empty() {
            return None;
        }
        let idx = self.selected.min(plan.items.len() - 1);
        plan.items.get(idx)
    }

    /// Selects the item matching `id` and resets preview scroll/pan when found.
    pub fn select_by_id(&mut self, id: &str) {
        if let Some(plan) = &self.plan {
            if let Some(idx) = plan.items.iter().position(|item| item.id == id) {
                self.selected = idx;
                self.preview_scroll = 0;
                self.horizontal_pan = 0;
            }
        }
    }

    /// Pans the diff/SQL preview pane right by one display step.
    pub fn pan_right(&mut self) {
        self.horizontal_pan = self.horizontal_pan.saturating_add(MIGRATION_PAN_STEP);
    }

    /// Pans the diff/SQL preview pane left by one display step.
    pub fn pan_left(&mut self) {
        self.horizontal_pan = self.horizontal_pan.saturating_sub(MIGRATION_PAN_STEP);
    }

    /// Resets horizontal pan offset to column zero.
    pub fn reset_pan(&mut self) {
        self.horizontal_pan = 0;
    }

    /// Reflows any armed migration confirmation footer on terminal resize.
    pub fn on_resize(&mut self, cols: u16, rows: u16) {
        if let Some(confirm) = &mut self.confirm {
            confirm.reflow(cols, rows);
        }
    }

    /// Disarms any active migration confirmation.
    pub fn disarm_confirm(&mut self) {
        self.confirm = None;
    }
}
