//! Workflow discovery, revision hashing, compare-and-swap saving, static checking,
//! graph construction, and project initialization.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use sha2::{Digest as Sha2Digest, Sha256};
use yunta_domain::check::{check_workflow, CheckContext};
use yunta_domain::config::Config;
use yunta_domain::workflow::{parse_workflow, FailureRoute, NodeKind, ReadKind, Workflow};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::views::{
    ExpectedRevision, GraphEdgeView, GraphNodeView, WorkflowCheckView, WorkflowDiagnosticView,
    WorkflowGraphView, WorkflowPlace, WorkflowSourceView, WorkflowSummaryView,
};

/// Manages reading, checking, and compare-and-swap saving of workflow YAML files
/// across project and person layers.
pub struct WorkflowStore {
    project_root: PathBuf,
    person_root: PathBuf,
    write_lock: Mutex<()>,
}

impl WorkflowStore {
    /// Creates a workflow store rooted at `project_root` (`.yunta/workflows/`)
    /// and `person_root` (`~/.yunta/workflows/`).
    pub fn new(project_root: PathBuf, person_root: PathBuf) -> Self {
        Self {
            project_root,
            person_root,
            write_lock: Mutex::new(()),
        }
    }

    /// Initializes `.yunta/workflows/` and `.yunta/config.yaml` in `project_root`.
    pub fn init_project(&self, force: bool) -> Result<(), ProtocolError> {
        let yunta_dir = self.project_root.join(".yunta");
        let wf_dir = yunta_dir.join("workflows");
        std::fs::create_dir_all(&wf_dir).map_err(|e| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("io"),
                format!("cannot create `.yunta/workflows`: {e}"),
            )
        })?;
        let cfg_path = yunta_dir.join("config.yaml");
        if !cfg_path.exists() || force {
            let starter_cfg = "version: 1\nrunners:\n  builder:\n    provider: codex\n    model: gpt-5.3-codex\ncommands:\n  test:\n    cmd: cargo test\n";
            std::fs::write(&cfg_path, starter_cfg).map_err(|e| {
                ProtocolError::new(
                    ErrorCode::Internal,
                    Some("io"),
                    format!("cannot write `.yunta/config.yaml`: {e}"),
                )
            })?;
        }
        Ok(())
    }

    /// Lists all workflows discovered in the project and person layers.
    pub fn list(&self) -> Result<Vec<WorkflowSummaryView>, ProtocolError> {
        let mut out = Vec::new();
        for (dir, place) in [
            (
                self.project_root.join(".yunta/workflows"),
                WorkflowPlace::Project,
            ),
            (self.person_root.join("workflows"), WorkflowPlace::Person),
        ] {
            if !dir.is_dir() {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("yaml") {
                    continue;
                }
                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                if let Ok(source) = std::fs::read_to_string(&path) {
                    if let Ok(wf) = parse_workflow(&source) {
                        out.push(WorkflowSummaryView {
                            name: stem.to_string(),
                            place: place.clone(),
                            description: wf.description.clone().unwrap_or_default(),
                            node_count: wf.nodes.len(),
                        });
                    }
                }
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// Resolves the filesystem path for `(name, place)`.
    pub fn path_for(&self, name: &str, place: &WorkflowPlace) -> Result<PathBuf, ProtocolError> {
        validate_workflow_filename(name)?;
        match place {
            WorkflowPlace::Project => Ok(self
                .project_root
                .join(".yunta/workflows")
                .join(format!("{name}.yaml"))),
            WorkflowPlace::Person => Ok(self
                .person_root
                .join("workflows")
                .join(format!("{name}.yaml"))),
            WorkflowPlace::OtherProject { project } => Err(ProtocolError::refused(
                "other_project_unavailable",
                format!("project `{project}` is not registered in this local daemon"),
            )),
        }
    }

    /// Reads workflow `name` from `place` (or project-first, then person layer, then bundled packs).
    pub fn get(
        &self,
        name: &str,
        place: Option<WorkflowPlace>,
    ) -> Result<(WorkflowSourceView, Workflow), ProtocolError> {
        let (chosen_place, path) = if let Some(p) = place {
            let path = self.path_for(name, &p)?;
            if !path.is_file() {
                return Err(ProtocolError::not_found("workflow", name));
            }
            (p, path)
        } else {
            let proj = self.path_for(name, &WorkflowPlace::Project)?;
            if proj.is_file() {
                (WorkflowPlace::Project, proj)
            } else {
                let person = self.path_for(name, &WorkflowPlace::Person)?;
                if person.is_file() {
                    (WorkflowPlace::Person, person)
                } else if let Some(pack_path) = self.find_in_packs(name) {
                    (WorkflowPlace::Project, pack_path)
                } else {
                    return Err(ProtocolError::not_found("workflow", name));
                }
            }
        };

        let bytes = std::fs::read(&path).map_err(|_| ProtocolError::not_found("workflow", name))?;
        let revision = sha256_hex(&bytes);
        let source = String::from_utf8(bytes).map_err(|e| {
            ProtocolError::invalid("utf8", format!("workflow file must be UTF-8: {e}"))
        })?;
        let wf = parse_workflow(&source)
            .map_err(|e| ProtocolError::invalid("workflow_parse", e.to_string()))?;

        let inputs = wf.inputs.keys().map(ToString::to_string).collect();
        let mut gates = BTreeMap::new();
        for (nid, node) in &wf.nodes {
            if let NodeKind::Gate(g) = &node.kind {
                gates.insert(
                    nid.to_string(),
                    g.options.iter().map(|o| o.id.to_string()).collect(),
                );
            }
        }

        let view = WorkflowSourceView {
            name: name.to_string(),
            place: chosen_place,
            source,
            revision,
            inputs,
            gates,
        };
        Ok((view, wf))
    }

    /// Compare-and-swap save of workflow `name` at `place`.
    pub fn save(
        &self,
        name: &str,
        place: &WorkflowPlace,
        source: &str,
        expected: &ExpectedRevision,
    ) -> Result<String, ProtocolError> {
        let target = self.path_for(name, place)?;
        let _parsed = parse_workflow(source)
            .map_err(|e| ProtocolError::invalid("workflow_parse", e.to_string()))?;

        let _guard = self.write_lock.lock().map_err(|_| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("lock"),
                "workflow write lock poisoned",
            )
        })?;

        let current_rev = if target.is_file() {
            let existing = std::fs::read(&target).map_err(|e| {
                ProtocolError::new(
                    ErrorCode::Internal,
                    Some("io"),
                    format!("cannot read `{}`: {e}", target.display()),
                )
            })?;
            Some(sha256_hex(&existing))
        } else {
            None
        };

        match (expected, current_rev.as_deref()) {
            (ExpectedRevision::Absent, None) => {}
            (ExpectedRevision::Absent, Some(found)) => {
                return Err(ProtocolError::conflict(
                    "already_exists",
                    serde_json::json!({ "found": found }),
                    format!("workflow `{name}` already exists; pass its revision or `--force`"),
                ));
            }
            (ExpectedRevision::Revision { sha256 }, Some(found)) if sha256 == found => {}
            (ExpectedRevision::Revision { .. }, found) => {
                return Err(ProtocolError::conflict(
                    "stale_revision",
                    serde_json::json!({ "found": found }),
                    format!("workflow `{name}` changed on disk; reload and retry save"),
                ));
            }
        }

        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                ProtocolError::new(
                    ErrorCode::Internal,
                    Some("io"),
                    format!("cannot create workflow dir: {e}"),
                )
            })?;
        }
        let tmp = target.with_extension("yaml.tmp");
        std::fs::write(&tmp, source.as_bytes()).map_err(|e| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("io"),
                format!("cannot write temp workflow file: {e}"),
            )
        })?;
        std::fs::rename(&tmp, &target).map_err(|e| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("io"),
                format!("cannot rename workflow file into place: {e}"),
            )
        })?;

        Ok(sha256_hex(source.as_bytes()))
    }

    /// Runs the domain static checker on `source` against `config` using the standard profile.
    pub fn check_source(&self, source: &str, config: &Config) -> WorkflowCheckView {
        self.check_source_with_profile(source, config, yunta_domain::check::CheckProfile::Standard)
    }

    /// Runs the domain static checker on `source` against `config` under `profile`.
    pub fn check_source_with_profile(
        &self,
        source: &str,
        config: &Config,
        profile: yunta_domain::check::CheckProfile,
    ) -> WorkflowCheckView {
        let wf = match parse_workflow(source) {
            Ok(w) => w,
            Err(err) => {
                return WorkflowCheckView {
                    ok: false,
                    diagnostics: vec![WorkflowDiagnosticView {
                        rule: err.rule.to_string(),
                        message: err.message,
                        fix: "fix YAML syntax or schema field".to_string(),
                    }],
                };
            }
        };
        let ctx = CheckContext {
            profile,
            ..CheckContext::default()
        };
        match check_workflow(wf, config, &ctx) {
            Ok(_) => WorkflowCheckView {
                ok: true,
                diagnostics: Vec::new(),
            },
            Err(diags) => WorkflowCheckView {
                ok: false,
                diagnostics: diags
                    .into_iter()
                    .map(|d| WorkflowDiagnosticView {
                        rule: d.rule.as_str().to_string(),
                        message: d.message,
                        fix: d.fix,
                    })
                    .collect(),
            },
        }
    }

    /// Builds a [`WorkflowGraphView`] describing every node and typed edge of `wf`.
    pub fn build_graph(name: &str, wf: &Workflow) -> WorkflowGraphView {
        let mut nodes = Vec::new();
        let mut edges = Vec::new();

        for (id, node) in &wf.nodes {
            let id_str = id.to_string();
            let kind = match &node.kind {
                NodeKind::Agent(_) => "agent",
                NodeKind::Tasks(_) => "tasks",
                NodeKind::Command(_) => "command",
                NodeKind::Gate(_) => "gate",
                NodeKind::PullRequest(_) => "pull_request",
                NodeKind::Call(_) => "call",
            };
            nodes.push(GraphNodeView {
                id: id_str.clone(),
                kind: kind.to_string(),
                standby: node.common.standby,
                status: None,
            });

            let context_reads = match &node.kind {
                NodeKind::Agent(a) => a.context.as_slice(),
                NodeKind::Command(c) => c.context.as_slice(),
                NodeKind::Tasks(t) => t.context.as_slice(),
                NodeKind::Gate(g) => g.shows.as_slice(),
                NodeKind::Call(_) | NodeKind::PullRequest(_) => &[],
            };
            for read in context_reads {
                if let ReadKind::NodeOutput {
                    node: src, output, ..
                } = &read.kind
                {
                    edges.push(GraphEdgeView {
                        from: src.to_string(),
                        to: id_str.clone(),
                        kind: "read".to_string(),
                        label: output.to_string(),
                    });
                }
            }
            for (_, dep) in &node.common.after {
                edges.push(GraphEdgeView {
                    from: dep.to_string(),
                    to: id_str.clone(),
                    kind: "after".to_string(),
                    label: "after".to_string(),
                });
            }
            if let NodeKind::Gate(g) = &node.kind {
                for opt in &g.options {
                    if let Some((_, target)) = &opt.to {
                        edges.push(GraphEdgeView {
                            from: id_str.clone(),
                            to: target.to_string(),
                            kind: if opt.max.is_some() {
                                "loop_back".to_string()
                            } else {
                                "branch".to_string()
                            },
                            label: opt.id.to_string(),
                        });
                    }
                }
            }
            for (fk, (_, route)) in &node.common.on_failure {
                if let FailureRoute::To { target, .. } = route {
                    edges.push(GraphEdgeView {
                        from: id_str.clone(),
                        to: target.to_string(),
                        kind: "on_failure".to_string(),
                        label: format!("on failure ({fk})"),
                    });
                }
            }
        }

        WorkflowGraphView {
            workflow: name.to_string(),
            nodes,
            edges,
        }
    }

    fn find_in_packs(&self, name: &str) -> Option<PathBuf> {
        let mut roots = vec![
            self.project_root.join(".yunta/packs"),
            self.project_root.join("packs"),
            self.person_root.join("packs"),
        ];
        if let Some((pack, wf)) = name.split_once('/') {
            for r in roots.drain(..) {
                let candidate = r.join(pack).join("workflows").join(format!("{wf}.yaml"));
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
            return None;
        }
        for r in roots {
            if !r.is_dir() {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(&r) else {
                continue;
            };
            for entry in entries.flatten() {
                let candidate = entry.path().join("workflows").join(format!("{name}.yaml"));
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        None
    }
}

/// Computes lowercase hex SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Renders a valid starter workflow skeleton for `yunta new <name> --shape <shape>`.
pub fn workflow_skeleton(name: &str, shape: &str) -> String {
    match shape {
        "lint-fix" => format!(
            "version: 1\ndescription: Lint and fix workflow ({name})\ndefaults:\n  runner: builder\n  on_failure: {{ \"*\": ask }}\nnodes:\n  check:\n    kind: command\n    run: test\n  fix:\n    kind: agent\n    after: [check]\n    prompt: Fix reported issues.\n"
        ),
        "tasks" => format!(
            "version: 1\ndescription: Plan and execute tasks ({name})\ndefaults:\n  runner: builder\n  on_failure: {{ \"*\": ask }}\nnodes:\n  build:\n    kind: tasks\n    plan: self\n    prompt: Plan and complete the requested change.\n"
        ),
        _ => format!(
            "version: 1\ndescription: Single-node workflow ({name})\ndefaults:\n  runner: builder\n  on_failure: {{ \"*\": ask }}\nnodes:\n  work:\n    kind: agent\n    prompt: Complete the requested change.\n"
        ),
    }
}

fn validate_workflow_filename(name: &str) -> Result<(), ProtocolError> {
    if name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(ProtocolError::invalid(
            "workflow_name",
            format!("invalid workflow name `{name}`"),
        ));
    }
    Ok(())
}

/// Returns whether `dir` exists as a directory.
pub fn dir_exists(dir: &Path) -> bool {
    dir.is_dir()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn workflow_save_enforces_cas_and_isolates_project_vs_person_layers() {
        let tmp = TempDir::new().unwrap();
        let store = WorkflowStore::new(tmp.path().join("proj"), tmp.path().join("person"));
        let src1 = workflow_skeleton("demo", "one-node");
        let src2 = workflow_skeleton("demo", "tasks");

        let rev1 = store
            .save(
                "demo",
                &WorkflowPlace::Project,
                &src1,
                &ExpectedRevision::Absent,
            )
            .unwrap();

        let err = store
            .save(
                "demo",
                &WorkflowPlace::Project,
                &src2,
                &ExpectedRevision::Absent,
            )
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Conflict);

        let err = store
            .save(
                "demo",
                &WorkflowPlace::Project,
                &src2,
                &ExpectedRevision::Revision {
                    sha256: "0000".into(),
                },
            )
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Conflict);
        assert_eq!(
            store
                .get("demo", Some(WorkflowPlace::Project))
                .unwrap()
                .0
                .revision,
            rev1
        );

        let rev2 = store
            .save(
                "demo",
                &WorkflowPlace::Project,
                &src2,
                &ExpectedRevision::Revision { sha256: rev1 },
            )
            .unwrap();
        assert!(!rev2.is_empty());

        let person_rev = store
            .save(
                "demo",
                &WorkflowPlace::Person,
                &src1,
                &ExpectedRevision::Absent,
            )
            .unwrap();
        assert_ne!(person_rev, rev2);
        assert_eq!(
            store
                .get("demo", Some(WorkflowPlace::Project))
                .unwrap()
                .0
                .revision,
            rev2
        );
        assert_eq!(
            store
                .get("demo", Some(WorkflowPlace::Person))
                .unwrap()
                .0
                .revision,
            person_rev
        );
    }
}
