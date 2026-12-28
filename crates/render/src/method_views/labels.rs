//! Human-readable label helpers for protocol and domain enums rendered by
//! [`super::render_method_result`]. Not for a state: its word is in the table of its marks.

use yunta_domain::config::{AskPolicy, ReadMode};
use yunta_domain::ingestion::AdoptionLevel;
use yunta_domain::knowledge::{KnowledgeMode, KnowledgeSourceKind};
use yunta_domain::learning::LearningSignalKind;
use yunta_domain::merge_queue::MergeQueueMode;
use yunta_domain::routing::DiagnosisMode;
use yunta_domain::workspaces::Access;
use yunta_protocol::methods::{Role, ScheduleCatchup, ScheduleOverlap, TokenPurpose};
use yunta_protocol::views::WorkflowPlace;

pub(crate) fn workflow_place_label(place: &WorkflowPlace) -> String {
    match place {
        WorkflowPlace::Project => "project".to_string(),
        WorkflowPlace::Person => "person".to_string(),
        WorkflowPlace::OtherProject { project } => format!("project:{project}"),
    }
}

pub(super) fn role_label(role: Role) -> &'static str {
    match role {
        Role::Viewer => "viewer",
        Role::Runner => "runner",
        Role::Approver => "approver",
        Role::Admin => "admin",
        Role::Worker => "worker",
        Role::BridgeRelay => "bridge_relay",
        Role::Deployer => "deployer",
    }
}

pub(super) fn token_purpose_label(purpose: TokenPurpose) -> &'static str {
    match purpose {
        TokenPurpose::Service => "service",
        TokenPurpose::GateLink => "gate_link",
        TokenPurpose::Web => "web",
    }
}

pub(super) fn schedule_overlap_label(overlap: ScheduleOverlap) -> &'static str {
    match overlap {
        ScheduleOverlap::Skip => "skip",
        ScheduleOverlap::Queue => "queue",
        ScheduleOverlap::Allow => "allow",
    }
}

pub(super) fn schedule_catchup_label(catchup: ScheduleCatchup) -> &'static str {
    match catchup {
        ScheduleCatchup::Skip => "skip",
        ScheduleCatchup::Once => "once",
    }
}

pub(super) fn ask_policy_label(ask: AskPolicy) -> &'static str {
    match ask {
        AskPolicy::WhenNeeded => "when_needed",
        AskPolicy::Always => "always",
    }
}

pub(super) fn read_mode_label(mode: ReadMode) -> &'static str {
    match mode {
        ReadMode::Open => "open",
        ReadMode::PrivateHome => "private-home",
        ReadMode::Allowlist => "allowlist",
    }
}

pub(super) fn knowledge_kind_label(kind: KnowledgeSourceKind) -> &'static str {
    match kind {
        KnowledgeSourceKind::Local => "local",
        KnowledgeSourceKind::Git => "git",
        KnowledgeSourceKind::Rag => "rag",
    }
}

pub(super) fn knowledge_mode_label(mode: KnowledgeMode) -> &'static str {
    match mode {
        KnowledgeMode::Inject => "inject",
        KnowledgeMode::OnDemand => "on_demand",
        KnowledgeMode::Both => "both",
    }
}

pub(super) fn adoption_level_label(level: AdoptionLevel) -> &'static str {
    match level {
        AdoptionLevel::ReproOnly => "level 0 (repro_only)",
        AdoptionLevel::GuardedUnproven => "level 1 (guarded_unproven)",
        AdoptionLevel::FullEvidence => "level 2 (full_evidence)",
        AdoptionLevel::SelectiveAutoMerge => "level 3 (selective_auto_merge)",
    }
}

pub(super) fn learning_signal_label(kind: LearningSignalKind) -> &'static str {
    match kind {
        LearningSignalKind::RunCompleted => "run_completed",
        LearningSignalKind::PrMergedClean => "pr_merged_clean",
        LearningSignalKind::PrMergeRepaired => "pr_merge_repaired",
        LearningSignalKind::PrHumanRework => "pr_human_rework",
        LearningSignalKind::PrReverted => "pr_reverted",
    }
}

pub(super) fn merge_queue_mode_label(mode: MergeQueueMode) -> &'static str {
    match mode {
        MergeQueueMode::PrApiStrict => "pr_api_strict",
        MergeQueueMode::External => "external",
        MergeQueueMode::ManualPrMerge => "manual_pr_merge",
    }
}

pub(super) fn access_label(access: Access) -> &'static str {
    match access {
        Access::Read => "read",
        Access::Run => "run",
        Access::Approve => "approve",
    }
}

pub(super) fn diagnosis_mode_label(mode: DiagnosisMode) -> &'static str {
    match mode {
        DiagnosisMode::ModelAssisted => "model_assisted",
        DiagnosisMode::Deterministic => "deterministic",
    }
}
