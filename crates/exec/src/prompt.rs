//! Immutable-to-volatile KV-cache-ordered prompt compilation and deterministic
//! Handover Digest synthesis for cold resume and cross-provider fallback.

use serde::{Deserialize, Serialize};

/// Inputs assembled into a KV-cache-friendly prompt ordered strictly from
/// immutable prefix down to volatile per-visit suffix.
#[derive(Debug, Clone, Default)]
pub struct PromptLayers {
    /// 1. Stable tool schema and global engine rules.
    pub stable_rules: String,
    /// 2. Organization-required knowledge sources.
    pub org_knowledge: String,
    /// 3. Repository `AGENTS.md` and pinned knowledge.
    pub repo_context: String,
    /// 4. Shared plan/spec document shared across parallel tasks.
    pub shared_plan: String,
    /// 5. Volatile per-visit contract, incremental diff, notes, failure, and step id.
    pub volatile_visit: String,
}

/// Compiles [`PromptLayers`] into a single prompt string preserving immutable-first ordering.
pub fn compile_visit_prompt(layers: &PromptLayers) -> String {
    let mut parts = Vec::new();
    for section in [
        &layers.stable_rules,
        &layers.org_knowledge,
        &layers.repo_context,
        &layers.shared_plan,
        &layers.volatile_visit,
    ] {
        let trimmed = section.trim();
        if !trimmed.is_empty() {
            parts.push(trimmed);
        }
    }
    parts.join("\n\n")
}

/// Deterministic handover summary for a session that goes on with the work of another one in a
/// conversation of its own: after a restart without native resume, or in place of one whose model
/// could not go on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoverDigest {
    pub previous_agent_profile: String,
    pub reason: String,
    pub diff_stat: String,
    pub touched_files: Vec<String>,
    pub green_criteria: Vec<String>,
    pub red_criteria: Vec<String>,
    pub open_notes: Vec<String>,
    /// What the person told the sessions before this one while they worked, oldest first.
    pub person_said: Vec<String>,
    pub last_turn_summary: String,
}

impl HandoverDigest {
    /// Formats this digest as a concise deterministic Markdown block for the successor session.
    pub fn render_markdown(&self) -> String {
        let mut out = String::from("## Handover Digest\n\n");
        out.push_str(&format!(
            "Continuing work on the existing worktree after `{}` ({}). Do not restart from scratch.\n\n",
            self.previous_agent_profile, self.reason
        ));
        if !self.diff_stat.trim().is_empty() {
            out.push_str("### Current diff stat\n```\n");
            out.push_str(self.diff_stat.trim());
            out.push_str("\n```\n\n");
        }
        if !self.touched_files.is_empty() {
            out.push_str("### Touched files\n");
            for f in &self.touched_files {
                out.push_str(&format!("- `{f}`\n"));
            }
            out.push('\n');
        }
        if !self.green_criteria.is_empty() {
            out.push_str("### Criteria already green\n");
            for c in &self.green_criteria {
                out.push_str(&format!("- [x] {c}\n"));
            }
            out.push('\n');
        }
        if !self.red_criteria.is_empty() {
            out.push_str("### Criteria still red\n");
            for c in &self.red_criteria {
                out.push_str(&format!("- [ ] {c}\n"));
            }
            out.push('\n');
        }
        if !self.open_notes.is_empty() {
            out.push_str("### Open person notes still owed an answer\n");
            for n in &self.open_notes {
                out.push_str(&format!("- {n}\n"));
            }
            out.push('\n');
        }
        if !self.person_said.is_empty() {
            out.push_str("### What the person said meanwhile, oldest first\n");
            for message in &self.person_said {
                out.push_str(&format!("- {}\n", message.trim().replace('\n', "\n  ")));
            }
            out.push('\n');
        }
        if !self.last_turn_summary.trim().is_empty() {
            out.push_str("### Last turn summary\n");
            out.push_str(self.last_turn_summary.trim());
            out.push('\n');
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_layers_keep_immutable_prefix_identical_across_tasks() {
        let base = PromptLayers {
            stable_rules: "RULES".into(),
            org_knowledge: "ORG".into(),
            repo_context: "REPO".into(),
            shared_plan: "PLAN".into(),
            volatile_visit: "TASK A".into(),
        };
        let mut second = base.clone();
        second.volatile_visit = "TASK B".into();

        let p1 = compile_visit_prompt(&base);
        let p2 = compile_visit_prompt(&second);
        let prefix = "RULES\n\nORG\n\nREPO\n\nPLAN\n\n";
        assert!(p1.starts_with(prefix));
        assert!(p2.starts_with(prefix));
        assert!(p1.ends_with("TASK A"));
        assert!(p2.ends_with("TASK B"));
    }
}
