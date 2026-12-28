//! Zero-phone-home organization metrics types, four-quadrant summaries
//! (`flow`, `quality_rework`, `harness_health`, `economics`), and shared flaky
//! test quarantine rules (`wasm32`-ready).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::spend::Usd;
use crate::visits::RepeatVisits;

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
    pub repeat_visits: RepeatVisits,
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

/// Effective period after the organization applies retention.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MetricsWindow {
    pub since_ms: Option<i64>,
    pub until_ms: Option<i64>,
}

/// Economics quadrant summary metrics: what the runs of the period used.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EconomicsMetrics {
    /// Of the tokens that have a price.
    pub cost: Usd,
    /// Every token, with a price or not.
    pub tokens: u64,
    /// The part of `tokens` nobody publishes a price for, which `cost` leaves out.
    pub unpriced_tokens: u64,
    /// Every token the models were sent, those read from the cache included.
    pub input_tokens: u64,
    /// The part of `input_tokens` that was read from the cache.
    pub cache_read_tokens: u64,
    pub avg_cost_per_run: Usd,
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
}
