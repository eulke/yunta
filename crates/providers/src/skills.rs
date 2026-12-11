//! Skill materialization and symlink-safe write-target verification.
//!
//! Workflow skills marked `loads: run` are materialized into a clean
//! session-local directory using each provider's native delivery mechanism so
//! user-level ambient skills never leak into a run.

use std::path::{Path, PathBuf};

use globset::GlobSet;
use serde::{Deserialize, Serialize};
use yunta_sandbox::confinement::canonicalize_best_effort;

use crate::declaration::SkillDelivery;
use crate::port::ProviderError;

/// Controls whether a declared skill is injected into provider sessions (`Run`)
/// or reserved for human documentation (`Person`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillLoadMode {
    Run,
    Person,
}

/// One skill document attached to a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillSpec {
    pub name: String,
    pub content: String,
    pub loads: SkillLoadMode,
}

/// Result of materializing `loads: run` skills for a session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MaterializedSkills {
    /// Directory passed to `--plugin-dir`, `skills/extraRoots/set`, or `--add-dir`.
    pub root_dir: Option<PathBuf>,
    /// Prompt text appended when `SkillDelivery::PromptFallback` is used.
    pub prompt_appendix: Option<String>,
    /// Names of skills materialized for this session.
    pub materialized_names: Vec<String>,
}

/// Materializes every `SkillLoadMode::Run` skill into `session_dir` for `delivery`.
pub fn materialize_skills(
    session_dir: &Path,
    delivery: SkillDelivery,
    skills: &[SkillSpec],
) -> Result<MaterializedSkills, ProviderError> {
    let run_skills: Vec<&SkillSpec> = skills
        .iter()
        .filter(|s| s.loads == SkillLoadMode::Run)
        .collect();
    if run_skills.is_empty() {
        return Ok(MaterializedSkills::default());
    }

    let names: Vec<String> = run_skills.iter().map(|s| s.name.clone()).collect();

    match delivery {
        SkillDelivery::PluginDir => {
            let root = session_dir.join("claude-plugin");
            let meta_dir = root.join(".claude-plugin");
            std::fs::create_dir_all(&meta_dir)?;
            let manifest = serde_json::json!({
                "name": "yunta-session-skills",
                "version": "0.1.0",
                "description": "Session-scoped workflow skills materialized by Yunta."
            });
            std::fs::write(
                meta_dir.join("plugin.json"),
                serde_json::to_string_pretty(&manifest)
                    .map_err(|e| ProviderError::Protocol(e.to_string()))?,
            )?;
            for skill in &run_skills {
                let skill_dir = root.join("skills").join(sanitize_skill_name(&skill.name));
                std::fs::create_dir_all(&skill_dir)?;
                std::fs::write(skill_dir.join("SKILL.md"), &skill.content)?;
            }
            Ok(MaterializedSkills {
                root_dir: Some(root),
                prompt_appendix: None,
                materialized_names: names,
            })
        }
        SkillDelivery::AppServerRoots => {
            let root = session_dir.join("codex-skills");
            std::fs::create_dir_all(&root)?;
            for skill in &run_skills {
                let skill_dir = root.join(sanitize_skill_name(&skill.name));
                std::fs::create_dir_all(&skill_dir)?;
                std::fs::write(skill_dir.join("SKILL.md"), &skill.content)?;
            }
            Ok(MaterializedSkills {
                root_dir: Some(root),
                prompt_appendix: None,
                materialized_names: names,
            })
        }
        SkillDelivery::AcpAddDir => {
            let root = session_dir.join("acp-skills");
            let skills_base = root.join(".agents").join("skills");
            std::fs::create_dir_all(&skills_base)?;
            for skill in &run_skills {
                let skill_dir = skills_base.join(sanitize_skill_name(&skill.name));
                std::fs::create_dir_all(&skill_dir)?;
                std::fs::write(skill_dir.join("SKILL.md"), &skill.content)?;
            }
            Ok(MaterializedSkills {
                root_dir: Some(root),
                prompt_appendix: None,
                materialized_names: names,
            })
        }
        SkillDelivery::PromptFallback => {
            let mut appendix = String::from("\n\n## Active Skills\n");
            for skill in &run_skills {
                appendix.push_str("\n### ");
                appendix.push_str(&skill.name);
                appendix.push('\n');
                appendix.push_str(&skill.content);
                appendix.push('\n');
            }
            Ok(MaterializedSkills {
                root_dir: None,
                prompt_appendix: Some(appendix),
                materialized_names: names,
            })
        }
    }
}

fn sanitize_skill_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "skill".to_string()
    } else {
        cleaned
    }
}

/// Resolves `candidate` against `tree`, refuses symlink escapes outside `tree`,
/// refuses protected paths, and requires a match against `writable_globs`.
pub fn verify_write_target(
    tree: &Path,
    candidate: &Path,
    writable_globs: &GlobSet,
    protected_paths: &[PathBuf],
) -> Result<PathBuf, String> {
    verify_write_target_with_globs(tree, candidate, writable_globs, protected_paths, None)
}

/// Resolves `candidate` against `tree`, refusing symlink escapes outside `tree`,
/// literal protected paths, and `protected_globs` before checking `writable_globs`.
pub fn verify_write_target_with_globs(
    tree: &Path,
    candidate: &Path,
    writable_globs: &GlobSet,
    protected_paths: &[PathBuf],
    protected_globs: Option<&GlobSet>,
) -> Result<PathBuf, String> {
    verify_write_target_full(
        tree,
        candidate,
        writable_globs,
        protected_paths,
        protected_globs,
        None,
        None,
    )
}

/// Resolves `candidate` against `tree`, refusing symlink escapes outside `tree`,
/// literal protected paths, unconditional `protected_globs`, and `judge_globs`
/// (unless explicitly matched by `approved_judge_globs`) before checking `writable_globs`.
pub fn verify_write_target_full(
    tree: &Path,
    candidate: &Path,
    writable_globs: &GlobSet,
    protected_paths: &[PathBuf],
    protected_globs: Option<&GlobSet>,
    judge_globs: Option<&GlobSet>,
    approved_judge_globs: Option<&GlobSet>,
) -> Result<PathBuf, String> {
    let canon_tree = canonicalize_best_effort(tree);
    let raw = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        canon_tree.join(candidate)
    };
    let canon_target = canonicalize_best_effort(&raw);

    let Ok(rel) = canon_target.strip_prefix(&canon_tree) else {
        return Err(format!(
            "write target `{}` resolves outside session tree `{}`",
            candidate.display(),
            canon_tree.display()
        ));
    };

    for prot in protected_paths {
        let canon_prot = canonicalize_best_effort(prot);
        if canon_target == canon_prot || canon_target.starts_with(&canon_prot) {
            return Err(format!(
                "write target `{}` is inside protected path `{}`",
                rel.display(),
                prot.display()
            ));
        }
    }

    if let Some(pglobs) = protected_globs {
        if pglobs.is_match(rel) {
            return Err(format!(
                "write target `{}` matches a protected path pattern",
                rel.display()
            ));
        }
    }

    if let Some(jglobs) = judge_globs {
        let approved = approved_judge_globs.is_some_and(|ag| ag.is_match(rel));
        if jglobs.is_match(rel) && !approved {
            return Err(format!(
                "write target `{}` matches a protected judge pattern",
                rel.display()
            ));
        }
    }

    if !writable_globs.is_match(rel) {
        return Err(format!(
            "write target `{}` does not match any allowed writable glob",
            rel.display()
        ));
    }

    Ok(canon_target)
}

/// Builds a protected [`GlobSet`] matching literal entries, directory subtrees (`entry/**`),
/// and glob expressions using `literal_separator(true)`.
pub fn compile_protected_globs(patterns: &[String]) -> Result<Option<GlobSet>, ProviderError> {
    let mut builder = globset::GlobSetBuilder::new();
    let mut added = false;
    for raw in patterns {
        let trimmed = raw.trim().trim_start_matches("./");
        if trimmed.is_empty() {
            continue;
        }
        let glob = globset::GlobBuilder::new(trimmed)
            .literal_separator(true)
            .build()
            .map_err(|e| {
                ProviderError::Protocol(format!("invalid protected glob `{trimmed}`: {e}"))
            })?;
        builder.add(glob);
        added = true;
        if !trimmed.ends_with("/**") {
            let sub = format!("{}/**", trimmed.trim_end_matches('/'));
            if let Ok(g) = globset::GlobBuilder::new(&sub)
                .literal_separator(true)
                .build()
            {
                builder.add(g);
            }
        }
    }
    if !added {
        return Ok(None);
    }
    builder
        .build()
        .map(Some)
        .map_err(|e| ProviderError::Protocol(format!("failed building protected globs: {e}")))
}

/// Builds a [`GlobSet`] using `literal_separator(true)` so `*` never crosses `/`.
pub fn compile_writable_globs(patterns: &[String]) -> Result<GlobSet, ProviderError> {
    let mut builder = globset::GlobSetBuilder::new();
    for pat in patterns {
        let glob = globset::GlobBuilder::new(pat)
            .literal_separator(true)
            .build()
            .map_err(|e| ProviderError::Protocol(format!("invalid writable glob `{pat}`: {e}")))?;
        builder.add(glob);
    }
    builder
        .build()
        .map_err(|e| ProviderError::Protocol(format!("cannot compile writable globs: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn materializes_only_run_skills_and_skips_person_skills() {
        let dir = TempDir::new().unwrap();
        let skills = vec![
            SkillSpec {
                name: "rust-testing".to_string(),
                content: "Always run nextest.".to_string(),
                loads: SkillLoadMode::Run,
            },
            SkillSpec {
                name: "human-onboarding".to_string(),
                content: "Person only.".to_string(),
                loads: SkillLoadMode::Person,
            },
        ];

        let claude = materialize_skills(dir.path(), SkillDelivery::PluginDir, &skills).unwrap();
        let root = claude.root_dir.unwrap();
        assert!(root.join(".claude-plugin/plugin.json").is_file());
        assert!(root.join("skills/rust-testing/SKILL.md").is_file());
        assert!(!root.join("skills/human-onboarding/SKILL.md").exists());

        let acp = materialize_skills(dir.path(), SkillDelivery::AcpAddDir, &skills).unwrap();
        assert!(acp
            .root_dir
            .unwrap()
            .join(".agents/skills/rust-testing/SKILL.md")
            .is_file());
    }

    #[cfg(unix)]
    #[test]
    fn verify_write_target_blocks_symlink_escape_and_protected_paths() {
        let dir = TempDir::new().unwrap();
        let tree = dir.path().join("tree");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(tree.join("src")).unwrap();
        std::fs::create_dir_all(tree.join(".yunta")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let escape_link = tree.join("src/escape");
        std::os::unix::fs::symlink(&outside, &escape_link).unwrap();

        let globs = compile_writable_globs(&["src/**".to_string()]).unwrap();
        let protected = vec![tree.join(".yunta")];

        assert!(verify_write_target(&tree, Path::new("src/lib.rs"), &globs, &protected).is_ok());
        assert!(
            verify_write_target(&tree, Path::new("src/escape/pwn.txt"), &globs, &protected)
                .is_err()
        );
        assert!(verify_write_target(&tree, Path::new("README.md"), &globs, &protected).is_err());
        assert!(
            verify_write_target(&tree, Path::new(".yunta/config.yaml"), &globs, &protected)
                .is_err()
        );
    }
}
