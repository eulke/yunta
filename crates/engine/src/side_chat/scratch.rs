//! The place an answer is written from, and the box that keeps it there.
//!
//! The CLI works in a directory of files the engine wrote for it and reads the run's own tree.
//! It writes in one directory of its own, which goes with the exchange. Whoever asks may be far
//! from this machine, so the box hides the rest of it: the project, the other runs, the daemon's
//! data, the home and every other place that is not the system's. It is what holds, whatever a
//! flag of the CLI does. What the CLI itself has to read, its program and its login, the box
//! cannot hide, and the policy of the session refuses it to every tool.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use yunta_domain::config::Config;
use yunta_providers::binary::ResolvedProviderBinary;
use yunta_sandbox::confinement::{canonicalize_best_effort, Confinement, ProxyEndpoint};
use yunta_sandbox::process::ProcessMark;

use super::brief::DeskFile;
use crate::engine::Engine;
use crate::exec_loop::confinement::{build_session_box, resolve_helper_binary, SessionBoxInput};

/// The step id the processes of an answer carry.
pub(super) const STEP: &str = "side-chat";

/// How a scratch directory starts its name, under the daemon's directory of short-lived ones.
const PREFIX: &str = "q";

/// No file that judges a run can be written from here, approved or not.
static NOTHING_APPROVED: BTreeSet<String> = BTreeSet::new();

pub(super) struct Scratch {
    root: tempfile::TempDir,
}

pub(super) struct BoxNeeds<'a> {
    pub(super) config: &'a Config,
    pub(super) provider_env: &'a BTreeMap<String, String>,
    pub(super) secrets: &'a BTreeMap<String, String>,
    pub(super) process_mark: &'a ProcessMark,
    pub(super) proxy: Option<&'a ProxyEndpoint>,
    pub(super) program: &'a ResolvedProviderBinary,
    /// The run's own tree, while it exists.
    pub(super) run_tree: Option<&'a Path>,
}

impl Scratch {
    /// Makes the directory, readable by its owner alone, with `files` on its desk.
    pub(super) fn with(data_dir: &Path, files: &[DeskFile]) -> std::io::Result<Self> {
        let parent = short_lived(data_dir);
        std::fs::create_dir_all(&parent)?;
        let root = tempfile::Builder::new()
            .prefix(PREFIX)
            .tempdir_in(&parent)?;
        let scratch = Self { root };
        for dir in [scratch.session(), scratch.knowledge(), scratch.desk()] {
            std::fs::create_dir_all(dir)?;
        }
        #[cfg(unix)]
        crate::engine::restrict_probe_dirs_owner_only(&[scratch.root().to_path_buf()]);
        for file in files {
            let path = scratch.desk().join(&file.name);
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(path, &file.content)?;
        }
        Ok(scratch)
    }

    pub(super) fn root(&self) -> &Path {
        self.root.path()
    }

    /// The one place the CLI writes in.
    pub(super) fn session(&self) -> PathBuf {
        self.root().join("s")
    }

    /// Where it works, which it cannot write to.
    pub(super) fn desk(&self) -> PathBuf {
        self.root().join("desk")
    }

    fn knowledge(&self) -> PathBuf {
        self.root().join("k")
    }

    /// A path the configuration lets every agent read is open here only when the CLI's program is
    /// in it, for an installation Yunta does not find by itself. An answer needs nothing else of
    /// this machine.
    pub(super) fn confine(
        &self,
        engine: &Engine,
        needs: &BoxNeeds<'_>,
    ) -> std::io::Result<Confinement> {
        let project = engine.project_root();
        let mut config = needs.config.clone();
        config.host.read.allow.retain(|allowed| {
            let allowed = canonicalize_best_effort(&engine.host_paths().expand_tilde(allowed));
            let program = [&needs.program.launch_path, &needs.program.canonical_path];
            program.iter().any(|path| path.starts_with(&allowed))
        });
        config.host.system.allow.clear();
        let desk = self.desk();
        let session = self.session();
        let knowledge = self.knowledge();
        let mut confinement = build_session_box(&SessionBoxInput {
            tree: &desk,
            project_root: project,
            data_dir: engine.data_dir(),
            session_dir: &session,
            knowledge_ro_dir: &knowledge,
            process_mark: needs.process_mark,
            step_id: Some(STEP),
            writable_tree: false,
            scope: &[],
            approved_judge_paths: &NOTHING_APPROVED,
            spec_protected_files: &[],
            config: &config,
            provider_env: needs.provider_env,
            secrets: needs.secrets,
            proxy: needs.proxy,
            mcp_socket: None,
            external_sandbox: false,
            helper_binary: resolve_helper_binary(),
            host_paths: engine.host_paths(),
        })?;
        // A step of the run reads the repository's history. A question has it in its files.
        confinement
            .readable
            .retain(|path| !path.starts_with(project));
        if !confinement.unreadable.iter().any(|path| path == project) {
            confinement.unreadable.push(project.to_path_buf());
        }
        confinement
            .readable
            .extend(needs.run_tree.map(Path::to_path_buf));
        Ok(confinement)
    }
}

/// Removes what answers left behind in a daemon that died. Only a daemon that is answering
/// nothing calls it: it owns every directory there.
pub(super) fn remove_left_behind(data_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(short_lived(data_dir)) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with(PREFIX) {
            // best-effort: one that stays is tried again by the next daemon.
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Names here are short, because a Unix socket's path has room for less than a hundred bytes.
fn short_lived(data_dir: &Path) -> PathBuf {
    data_dir.join("b")
}
