//! Zero-phone-home organization metrics types, four-quadrant summaries
//! (`flow`, `quality_rework`, `harness_health`, `economics`), what tokens cost
//! ([`cents_of`]), and shared flaky test quarantine rules (`wasm32`-ready).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Minimum observed failures within the window before a flaky test qualifies for quarantine.
pub const FLAKY_QUARANTINE_MIN_FAILURES: u32 = 3;

/// Minimum failure rate in basis points (`500` = `5.0%`) before quarantine triggers.
pub const FLAKY_QUARANTINE_MIN_RATE_BPS: u32 = 500;

/// Denominator converting failure ratios into whole basis points (`10_000` equals one hundred percent).
const BASIS_POINTS_SCALE: u64 = 10_000;

/// Metric quadrant identifiers governed by `policy.metrics.groups.deny`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum MetricsGroup {
    Flow,
    QualityRework,
    HarnessHealth,
    Economics,
}

impl MetricsGroup {
    /// Canonical policy group key name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Flow => "flow",
            Self::QualityRework => "quality_rework",
            Self::HarnessHealth => "harness_health",
            Self::Economics => "economics",
        }
    }
}

/// Privacy ceiling governing actor attribution in metrics and learning signals.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ActorAttributionCeiling {
    #[default]
    None,
    Team,
    Individual,
}

/// Flow quadrant summary metrics.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FlowMetrics {
    pub total_runs: u64,
    pub running_runs: u64,
    pub waiting_runs: u64,
    pub finished_runs: u64,
    pub delivered_runs: u64,
    pub median_duration_ms: u64,
}

/// Quality and rework quadrant summary metrics.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct QualityReworkMetrics {
    pub total_reroutes: u64,
    pub open_findings: u64,
    pub quarantined_flaky_tests: u64,
    pub clean_delivery_rate_bps: u32,
}

/// Harness health and safety quadrant summary metrics.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HarnessHealthMetrics {
    pub confined_runs: u64,
    pub untrusted_gated_runs: u64,
    pub policy_refusals: u64,
    pub engine_faults: u64,
}

/// Source of the aggregate cost estimate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CostBasis {
    Recorded,
    WeightedTokens,
}

/// Effective period after the organization applies retention.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MetricsWindow {
    pub since_ms: Option<i64>,
    pub until_ms: Option<i64>,
}

/// Economics and token usage quadrant summary metrics.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EconomicsMetrics {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_basis: Option<CostBasis>,
    pub total_weighted_tokens: u64,
    pub total_cache_read_tokens: u64,
    pub avg_weighted_tokens_per_run: u64,
    pub estimated_cost_cents: u64,
}

/// Four-quadrant organization metrics snapshot honoring `policy.metrics.groups.deny`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MetricsSummaryView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<MetricsWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flow: Option<FlowMetrics>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality_rework: Option<QualityReworkMetrics>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_health: Option<HarnessHealthMetrics>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub economics: Option<EconomicsMetrics>,
}

/// What a million weighted tokens cost, in cents: one round estimate for every model, because no
/// provider's price list is kept here.
pub const CENTS_PER_MILLION_TOKENS: u64 = 300;

/// The tokens [`CENTS_PER_MILLION_TOKENS`] is the price of: providers write theirs by the million.
const A_MILLION_TOKENS: u64 = 1_000_000;

/// What `weighted_tokens` cost, in whole cents, where no provider said a price of its own. Every
/// price Yunta says comes from here, so two screens never disagree about one run.
#[must_use]
pub const fn cents_of(weighted_tokens: u64) -> u64 {
    weighted_tokens.saturating_mul(CENTS_PER_MILLION_TOKENS) / A_MILLION_TOKENS
}

/// Whether a policy that denies `denied_groups` lets a price show.
#[must_use]
pub fn shows_prices(denied_groups: &[String]) -> bool {
    let priced = MetricsSummaryView {
        economics: Some(EconomicsMetrics::default()),
        ..MetricsSummaryView::default()
    };
    priced.apply_group_denies(denied_groups).economics.is_some()
}

impl MetricsSummaryView {
    /// Strips any quadrants listed in `denied_groups` so restricted metrics never reach clients.
    #[must_use]
    pub fn apply_group_denies(mut self, denied_groups: &[String]) -> Self {
        for g in denied_groups {
            match g.as_str() {
                "flow" => self.flow = None,
                "quality_rework" => self.quality_rework = None,
                "harness_health" => self.harness_health = None,
                "economics" => self.economics = None,
                _ => {}
            }
        }
        self
    }
}

/// One flaky test history record shared by the Flake Registry and learning loop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FlakyTestRecord {
    pub project_id: String,
    pub test_id: String,
    pub failures: u32,
    pub total_runs: u32,
    pub failure_rate_bps: u32,
    pub quarantined: bool,
    pub last_seen_ms: i64,
}

/// Evaluates the single shared quarantine rule (`failures >= 3` and `rate >= 5%`).
#[must_use]
pub fn qualifies_for_quarantine(failures: u32, total_runs: u32) -> (bool, u32) {
    if total_runs == 0 {
        return (false, 0);
    }
    let rate_bps = u64::from(failures)
        .saturating_mul(BASIS_POINTS_SCALE)
        .checked_div(u64::from(total_runs))
        .unwrap_or(0);
    let rate_u32 = u32::try_from(rate_bps).unwrap_or(10_000);
    let quarantine =
        failures >= FLAKY_QUARANTINE_MIN_FAILURES && rate_u32 >= FLAKY_QUARANTINE_MIN_RATE_BPS;
    (quarantine, rate_u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_quarantine_rule_enforces_count_and_rate_thresholds() {
        assert_eq!(qualifies_for_quarantine(2, 10), (false, 2000));
        assert_eq!(qualifies_for_quarantine(3, 100), (false, 300));
        assert_eq!(qualifies_for_quarantine(3, 50), (true, 600));
    }

    #[test]
    fn a_price_shows_unless_the_policy_denies_what_things_cost() {
        assert!(shows_prices(&[]));
        assert!(shows_prices(&["flow".to_string()]));
        assert!(!shows_prices(&[
            "flow".to_string(),
            "economics".to_string()
        ]));
    }
}
