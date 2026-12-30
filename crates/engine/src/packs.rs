//! Pack installation, lockfile tracking, auditing, removal, and scaffolding.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use yunta_domain::check::check_pack_contents;
use yunta_domain::document::{
    AcceptedCapabilities, LockedPack, PackManifest, PackOrigin, PacksLock,
};
use yunta_domain::id::Digest;
use yunta_domain::yaml::parse_yaml;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::views::PackSummary;

use crate::workflows::{ensure_no_symlink_escape_under, sha256_hex};

/// Manages installed packs and `packs.lock` for project and person layers.
pub struct PackManager {
    project_root: PathBuf,
    person_root: PathBuf,
}

impl PackManager {
    /// Creates a pack manager rooted at `project_root/.yunta` and `person_root`.
    pub fn new(project_root: PathBuf, person_root: PathBuf) -> Self {
        Self {
            project_root,
            person_root,
        }
    }

    fn resolve_safe_path(
        &self,
        global: bool,
        rel_components: &[&str],
        create_root: bool,
    ) -> Result<Option<PathBuf>, ProtocolError> {
        let (root, label) = if global {
            (&self.person_root, "person")
        } else {
            (&self.project_root, "project")
        };
        match std::fs::symlink_metadata(root) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(ProtocolError::refused(
                        "pack_symlink",
                        format!("{label} root `{}` must not be a symlink", root.display()),
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if create_root {
                    std::fs::create_dir_all(root).map_err(|err| {
                        ProtocolError::new(
                            ErrorCode::Internal,
                            Some("io"),
                            format!("{label} dir: {err}"),
                        )
                    })?;
                } else {
                    return Ok(None);
                }
            }
            Err(e) => {
                return Err(ProtocolError::new(
                    ErrorCode::Internal,
                    Some("io"),
                    format!("inspect {label} root `{}`: {e}", root.display()),
                ));
            }
        }
        if global {
            ensure_no_symlink_escape_under(&self.person_root, rel_components).map(Some)
        } else {
            let mut full = Vec::with_capacity(rel_components.len() + 1);
            full.push(".yunta");
            full.extend_from_slice(rel_components);
            ensure_no_symlink_escape_under(&self.project_root, &full).map(Some)
        }
    }

    /// Computes the canonical content digest of a pack directory on disk.
    pub fn hash_pack_dir(&self, pack_dir: &Path) -> Result<Digest, ProtocolError> {
        let hex = hash_directory(pack_dir)?;
        Digest::parse(format!("sha256:{hex}"))
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("digest"), e.to_string()))
    }

    /// Lists all installed packs in the selected scope.
    pub fn list(&self, global: bool) -> Result<Vec<PackSummary>, ProtocolError> {
        let Some(packs_dir) = self.resolve_safe_path(global, &["packs"], false)? else {
            return Ok(Vec::new());
        };
        if !packs_dir.is_dir() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        let entries = std::fs::read_dir(&packs_dir).map_err(|e| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("io"),
                format!("read packs dir: {e}"),
            )
        })?;
        for entry in entries.flatten() {
            let dir = entry.path();
            if dir
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.starts_with('.'))
            {
                continue;
            }
            if std::fs::symlink_metadata(&dir).is_ok_and(|m| m.file_type().is_symlink()) {
                continue;
            }
            let manifest_path = dir.join("pack.yaml");
            if std::fs::symlink_metadata(&manifest_path).is_ok_and(|m| m.file_type().is_symlink())
                || !manifest_path.is_file()
            {
                continue;
            }
            if let Ok(manifest) = load_manifest(&manifest_path) {
                out.push(PackSummary {
                    name: manifest.name.clone(),
                    publisher: manifest.publisher.clone(),
                    version: manifest.version.clone(),
                    source: dir.to_string_lossy().into_owned(),
                    manifest,
                });
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// Installs or updates a pack from a local directory path, validating its manifest
    /// and contents and updating `packs.lock`.
    pub fn add_from_dir(
        &self,
        source_dir: &Path,
        global: bool,
    ) -> Result<PackSummary, ProtocolError> {
        self.add_from_dir_with_policy(source_dir, global, None)
    }

    /// Returns `true` when the target directory for pack `name` already exists on disk
    /// (even if its `pack.yaml` manifest is missing or corrupt).
    pub fn has_pack_dir(&self, name: &str, global: bool) -> Result<bool, ProtocolError> {
        validate_pack_slug(name)?;
        let Some(packs_root) = self.resolve_safe_path(global, &["packs"], false)? else {
            return Ok(false);
        };
        if !packs_root.exists() {
            return Ok(false);
        }
        let Some(target) = self.resolve_safe_path(global, &["packs", name], false)? else {
            return Ok(false);
        };
        Ok(std::fs::symlink_metadata(&target).is_ok())
    }

    /// Installs or updates a pack from a local directory path, enforcing any active
    /// organization policy (`packs.publishers.allow`) before writing to disk.
    pub fn add_from_dir_with_policy(
        &self,
        source_dir: &Path,
        global: bool,
        policy: Option<&yunta_domain::policy::OrgPolicy>,
    ) -> Result<PackSummary, ProtocolError> {
        self.add_from_dir_with_policy_opts(source_dir, global, true, policy)
    }

    /// Installs or updates a pack from a local directory path, refusing to overwrite an
    /// occupied destination unless `force` is `true`, and staging/validating before swapping.
    pub fn add_from_dir_with_policy_opts(
        &self,
        source_dir: &Path,
        global: bool,
        force: bool,
        policy: Option<&yunta_domain::policy::OrgPolicy>,
    ) -> Result<PackSummary, ProtocolError> {
        if let Ok(meta) = std::fs::symlink_metadata(source_dir) {
            if meta.file_type().is_symlink() {
                return Err(ProtocolError::refused(
                    "pack_symlink",
                    format!(
                        "pack source directory `{}` must not be a symlink",
                        source_dir.display()
                    ),
                ));
            }
        }
        let manifest_path = source_dir.join("pack.yaml");
        if let Ok(meta) = std::fs::symlink_metadata(&manifest_path) {
            if meta.file_type().is_symlink() {
                return Err(ProtocolError::refused(
                    "pack_symlink",
                    format!(
                        "pack manifest `{}` must not be a symlink",
                        manifest_path.display()
                    ),
                ));
            }
        }
        let manifest = load_manifest(&manifest_path)?;
        validate_pack_slug(&manifest.name)?;
        let _manifest_ref = manifest
            .pack_ref()
            .map_err(|e| ProtocolError::invalid("pack_ref", e.to_string()))?;
        if let Some(org) = policy {
            if !org.packs_publishers_allow.is_empty()
                && !org
                    .packs_publishers_allow
                    .iter()
                    .any(|allowed| allowed == &manifest.publisher)
            {
                return Err(ProtocolError::refused(
                    "policy_pack_publisher_denied",
                    format!(
                        "pack publisher `{}` is not permitted by `packs.publishers.allow`",
                        manifest.publisher
                    ),
                ));
            }
        }
        let rel_files = collect_relative_files(source_dir)?;
        let actual: BTreeSet<String> = rel_files.into_iter().collect();
        if let Err(issues) = check_pack_contents(&manifest, &actual, &[]) {
            let msg = issues
                .iter()
                .map(|d| d.message.clone())
                .collect::<Vec<_>>()
                .join("; ");
            return Err(ProtocolError::refused("pack_contents", msg));
        }

        let dst = self.resolve_pack_target_dir(&manifest.name, global, true)?;
        let parent_dir = dst.parent().ok_or_else(|| {
            ProtocolError::new(ErrorCode::Internal, Some("io"), "pack parent dir missing")
        })?;
        let install_lock = pack_install_lock_for(parent_dir)?;
        let _install_guard = install_lock.lock().map_err(|_| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("lock"),
                "pack install lock poisoned",
            )
        })?;
        if std::fs::symlink_metadata(&dst).is_ok() && !force {
            return Err(ProtocolError::refused(
                "pack_confirmation_required",
                format!(
                    "pack `{}` destination already exists; pass `--yes` (`yes: true`) to confirm replacing it",
                    manifest.name
                ),
            ));
        }
        let stage_dir = tempfile::Builder::new()
            .prefix(&format!(".pack-stage-{}-", manifest.name))
            .tempdir_in(parent_dir)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
        copy_dir_recursive_strict(source_dir, stage_dir.path())?;
        let staged_manifest = load_manifest(&stage_dir.path().join("pack.yaml"))?;
        if staged_manifest != manifest {
            return Err(ProtocolError::refused(
                "pack_source_mutated",
                format!(
                    "pack manifest changed during staging (expected `{}/{}@{}`, staged `{}/{}@{}`)",
                    manifest.publisher,
                    manifest.name,
                    manifest.version,
                    staged_manifest.publisher,
                    staged_manifest.name,
                    staged_manifest.version
                ),
            ));
        }
        let staged_pack_ref = staged_manifest
            .pack_ref()
            .map_err(|e| ProtocolError::invalid("pack_ref", e.to_string()))?;
        let staged_files = collect_relative_files(stage_dir.path())?;
        let staged_actual: BTreeSet<String> = staged_files.into_iter().collect();
        if let Err(issues) = check_pack_contents(&staged_manifest, &staged_actual, &[]) {
            let msg = issues
                .iter()
                .map(|d| d.message.clone())
                .collect::<Vec<_>>()
                .join("; ");
            return Err(ProtocolError::refused("pack_contents", msg));
        }
        let digest_hex = hash_directory(stage_dir.path())?;
        let digest = Digest::parse(format!("sha256:{digest_hex}"))
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("digest"), e.to_string()))?;
        let swap_guard =
            swap_staged_pack_dir_guarded(stage_dir.keep(), &dst, force, &staged_manifest.name)?;

        self.write_lock_entry(
            global,
            staged_pack_ref,
            LockedPack {
                version: staged_manifest.version.clone(),
                origin: PackOrigin::Local {
                    path: source_dir.to_string_lossy().into_owned(),
                },
                content_hash: digest,
                accepted: AcceptedCapabilities::default(),
                signature: None,
            },
        )?;
        swap_guard.commit();

        Ok(PackSummary {
            name: staged_manifest.name.clone(),
            publisher: staged_manifest.publisher.clone(),
            version: staged_manifest.version.clone(),
            source: source_dir.to_string_lossy().into_owned(),
            manifest: staged_manifest,
        })
    }

    /// Removes an installed pack by name and deletes its `packs.lock` entry.
    pub fn remove(&self, name: &str, global: bool) -> Result<(), ProtocolError> {
        let dst = self.resolve_pack_target_dir(name, global, false)?;
        let parent_dir = dst.parent().ok_or_else(|| {
            ProtocolError::new(ErrorCode::Internal, Some("io"), "pack parent dir missing")
        })?;
        let install_lock = pack_install_lock_for(parent_dir)?;
        let _install_guard = install_lock.lock().map_err(|_| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("lock"),
                "pack install lock poisoned",
            )
        })?;
        if !dst.exists() {
            return Err(ProtocolError::not_found("pack", name));
        }
        let manifest = load_manifest(&dst.join("pack.yaml")).ok();
        std::fs::remove_dir_all(&dst).map_err(|e| {
            ProtocolError::new(ErrorCode::Internal, Some("io"), format!("remove pack: {e}"))
        })?;
        if let Some(m) = manifest {
            if let Ok(pref) = m.pack_ref() {
                self.remove_lock_entry(global, &pref)?;
            }
        }
        Ok(())
    }

    /// Audits installed packs against `check_pack_contents` and `packs.lock` digests.
    pub fn audit(&self, global: bool) -> Result<Vec<String>, ProtocolError> {
        self.audit_with_policy(global, None)
    }

    /// Audits installed packs for manifest coverage, content hash integrity, and
    /// (when `policy.packs_require_signature` is enabled) canonical Ed25519 signatures.
    pub fn audit_with_policy(
        &self,
        global: bool,
        policy: Option<&yunta_domain::policy::OrgPolicy>,
    ) -> Result<Vec<String>, ProtocolError> {
        let lock = self.read_lock(global)?;
        let packs = self.list(global)?;
        let mut findings = Vec::new();
        if let Some(packs_dir) = self.resolve_safe_path(global, &["packs"], false)? {
            if packs_dir.is_dir() {
                if let Ok(entries) = std::fs::read_dir(&packs_dir) {
                    let mut raw_entries: Vec<PathBuf> =
                        entries.flatten().map(|e| e.path()).collect();
                    raw_entries.sort();
                    for dir in raw_entries {
                        let Some(dir_name) = dir.file_name().and_then(|n| n.to_str()) else {
                            continue;
                        };
                        if dir_name.starts_with('.') {
                            continue;
                        }
                        if std::fs::symlink_metadata(&dir).is_ok_and(|m| m.file_type().is_symlink())
                        {
                            findings.push(format!("{dir_name}: pack entry must not be a symlink"));
                            continue;
                        }
                        if !dir.is_dir() {
                            continue;
                        }
                        let manifest_path = dir.join("pack.yaml");
                        if std::fs::symlink_metadata(&manifest_path)
                            .is_ok_and(|m| m.file_type().is_symlink())
                        {
                            findings.push(format!("{dir_name}: pack.yaml must not be a symlink"));
                            continue;
                        }
                        if !manifest_path.is_file() {
                            findings.push(format!("{dir_name}: missing pack.yaml manifest"));
                            continue;
                        }
                        if let Err(err) = load_manifest(&manifest_path) {
                            findings.push(format!(
                                "{dir_name}: invalid or unreadable pack.yaml ({})",
                                err.problem
                            ));
                        } else if let Ok(manifest) = load_manifest(&manifest_path) {
                            if manifest.name != dir_name {
                                findings.push(format!(
                                    "{dir_name}: pack directory name does not match manifest name `{}`",
                                    manifest.name
                                ));
                            }
                        }
                    }
                }
            }
        }
        for p in &packs {
            if let Some(org) = policy {
                if !org.packs_publishers_allow.is_empty()
                    && !org
                        .packs_publishers_allow
                        .iter()
                        .any(|allowed| allowed == &p.publisher)
                {
                    findings.push(format!(
                        "{}: publisher `{}` is not permitted by `packs.publishers.allow`",
                        p.name, p.publisher
                    ));
                }
            }
            let dir = PathBuf::from(&p.source);
            let files: BTreeSet<String> = collect_relative_files(&dir)?.into_iter().collect();
            if let Err(issues) = check_pack_contents(&p.manifest, &files, &[]) {
                for issue in issues {
                    findings.push(format!("{}: {}", p.name, issue.message));
                }
            }
            match p.manifest.pack_ref() {
                Ok(pref) => {
                    if let Some(locked) = lock.packs.get(&pref) {
                        let actual = format!("sha256:{}", hash_directory(&dir)?);
                        if locked.content_hash.as_str() != actual {
                            findings.push(format!(
                                "{}: digest mismatch (lock {}, disk {actual})",
                                p.name, locked.content_hash
                            ));
                        }
                        if let Some(org) = policy.filter(|pol| pol.packs_require_signature) {
                            if let Err(sig_err) =
                                yunta_domain::ingestion::verify_locked_pack_signature(
                                    &pref,
                                    locked,
                                    &org.packs_publisher_keys,
                                )
                            {
                                findings.push(format!("{}: {sig_err}", p.name));
                            }
                        }
                    } else if policy.is_some_and(|pol| pol.packs_require_signature) {
                        findings.push(format!(
                            "{}: missing packs.lock entry while signature verification is required",
                            p.name
                        ));
                    } else {
                        findings.push(format!(
                            "{}: installed pack is missing from packs.lock",
                            p.name
                        ));
                    }
                }
                Err(err) => {
                    findings.push(format!("{}: invalid pack reference ({err})", p.name));
                }
            }
        }
        Ok(findings)
    }

    /// Signs a locked pack entry in `packs.lock` using `keypair` (used by publishers and tests).
    pub fn sign_locked_entry(
        &self,
        global: bool,
        pack_ref: &yunta_domain::id::PackRef,
        keypair: &yunta_domain::policy::PolicyKeyPair,
    ) -> Result<(), ProtocolError> {
        let Some(packs_dir) = self.resolve_safe_path(global, &["packs"], true)? else {
            return Err(ProtocolError::new(
                ErrorCode::Internal,
                Some("io"),
                "packs dir unavailable",
            ));
        };
        std::fs::create_dir_all(&packs_dir)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
        let install_lock = pack_install_lock_for(&packs_dir)?;
        let _install_guard = install_lock.lock().map_err(|_| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("lock"),
                "pack install lock poisoned",
            )
        })?;
        let mut lock = self.read_lock(global)?;
        let Some(entry) = lock.packs.get_mut(pack_ref) else {
            return Err(ProtocolError::not_found("pack", pack_ref.as_str()));
        };
        entry.signature = Some(yunta_domain::ingestion::sign_locked_pack(
            pack_ref, entry, keypair,
        ));
        let Some(lock_path) = self.resolve_safe_path(global, &["packs.lock"], true)? else {
            return Err(ProtocolError::new(
                ErrorCode::Internal,
                Some("io"),
                "pack lock path unavailable",
            ));
        };
        let raw = serde_json::to_string_pretty(&lock)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("serde"), e.to_string()))?;
        write_lock_file_atomic(&lock_path, raw.as_bytes())?;
        Ok(())
    }

    /// Scaffolds a new empty pack directory with a valid `pack.yaml`.
    pub fn scaffold_new(&self, name: &str, global: bool) -> Result<PathBuf, ProtocolError> {
        let dst = self.resolve_pack_target_dir(name, global, true)?;
        let parent_dir = dst.parent().ok_or_else(|| {
            ProtocolError::new(ErrorCode::Internal, Some("io"), "pack parent dir missing")
        })?;
        let install_lock = pack_install_lock_for(parent_dir)?;
        let _install_guard = install_lock.lock().map_err(|_| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("lock"),
                "pack install lock poisoned",
            )
        })?;
        if std::fs::symlink_metadata(&dst).is_ok() {
            return Err(ProtocolError::conflict(
                "pack_exists",
                serde_json::json!({ "path": dst.display().to_string() }),
                format!("pack `{name}` already exists"),
            ));
        }
        std::fs::create_dir_all(dst.join("workflows"))
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
        #[derive(serde::Serialize)]
        struct ScaffoldContents {
            workflows: Vec<String>,
        }
        #[derive(serde::Serialize)]
        struct ScaffoldManifest<'a> {
            name: &'a str,
            publisher: &'a str,
            version: &'a str,
            description: &'a str,
            license: &'a str,
            contents: ScaffoldContents,
        }
        let manifest = serde_saphyr::to_string(&ScaffoldManifest {
            name,
            publisher: "local",
            version: "0.1.0",
            description: "Custom workflow pack",
            license: "Apache-2.0",
            contents: ScaffoldContents {
                workflows: Vec::new(),
            },
        })
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("serde"), e.to_string()))?;
        std::fs::write(dst.join("pack.yaml"), manifest)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
        Ok(dst)
    }

    /// Installs the bundled `starter` workflow pack into `.yunta/packs/starter`
    /// and locks its digest in `.yunta/packs.lock`.
    pub fn install_bundled_starter(&self, force: bool) -> Result<PackSummary, ProtocolError> {
        self.install_bundled_pack("starter", false, force, None)
    }

    /// Returns the embedded files for an official pack by slug or qualified name.
    #[must_use]
    pub fn bundled_pack_files(
        name: &str,
    ) -> Option<(&'static str, &'static [(&'static str, &'static str)])> {
        let slug = name.strip_prefix("yunta/").unwrap_or(name);
        let slug = slug.strip_prefix("bundled:").unwrap_or(slug);
        match slug {
            "starter" => Some((
                "starter",
                &[
                    (
                        "pack.yaml",
                        include_str!("../../../packs/starter/pack.yaml"),
                    ),
                    (
                        "README.md",
                        include_str!("../../../packs/starter/README.md"),
                    ),
                    (
                        "workflows/fix.yaml",
                        include_str!("../../../packs/starter/workflows/fix.yaml"),
                    ),
                    (
                        "workflows/review.yaml",
                        include_str!("../../../packs/starter/workflows/review.yaml"),
                    ),
                    (
                        "prompts/fix.md",
                        include_str!("../../../packs/starter/prompts/fix.md"),
                    ),
                    (
                        "prompts/review.md",
                        include_str!("../../../packs/starter/prompts/review.md"),
                    ),
                ],
            )),
            "workflow-builder" => Some((
                "workflow-builder",
                &[
                    (
                        "pack.yaml",
                        include_str!("../../../packs/workflow-builder/pack.yaml"),
                    ),
                    (
                        "README.md",
                        include_str!("../../../packs/workflow-builder/README.md"),
                    ),
                    (
                        "workflows/workflow-builder.yaml",
                        include_str!(
                            "../../../packs/workflow-builder/workflows/workflow-builder.yaml"
                        ),
                    ),
                    (
                        "prompts/brief.md",
                        include_str!("../../../packs/workflow-builder/prompts/brief.md"),
                    ),
                    (
                        "prompts/draft.md",
                        include_str!("../../../packs/workflow-builder/prompts/draft.md"),
                    ),
                ],
            )),
            "fragua" => Some((
                "fragua",
                &[
                    ("pack.yaml", include_str!("../../../packs/fragua/pack.yaml")),
                    ("README.md", include_str!("../../../packs/fragua/README.md")),
                    (
                        "workflows/fragua.yaml",
                        include_str!("../../../packs/fragua/workflows/fragua.yaml"),
                    ),
                    (
                        "workflows/fragua-guided.yaml",
                        include_str!("../../../packs/fragua/workflows/fragua-guided.yaml"),
                    ),
                    (
                        "prompts/change.md",
                        include_str!("../../../packs/fragua/prompts/change.md"),
                    ),
                    (
                        "prompts/fix-findings.md",
                        include_str!("../../../packs/fragua/prompts/fix-findings.md"),
                    ),
                    (
                        "prompts/implement.md",
                        include_str!("../../../packs/fragua/prompts/implement.md"),
                    ),
                    (
                        "prompts/plan.md",
                        include_str!("../../../packs/fragua/prompts/plan.md"),
                    ),
                    (
                        "prompts/review.md",
                        include_str!("../../../packs/fragua/prompts/review.md"),
                    ),
                    (
                        "prompts/sort.md",
                        include_str!("../../../packs/fragua/prompts/sort.md"),
                    ),
                    (
                        "prompts/spec.md",
                        include_str!("../../../packs/fragua/prompts/spec.md"),
                    ),
                ],
            )),
            "bugfix-repro" => Some((
                "bugfix-repro",
                &[
                    (
                        "pack.yaml",
                        include_str!("../../../packs/bugfix-repro/pack.yaml"),
                    ),
                    (
                        "workflows/bugfix-repro.yaml",
                        include_str!("../../../packs/bugfix-repro/workflows/bugfix-repro.yaml"),
                    ),
                    (
                        "prompts/triage.md",
                        include_str!("../../../packs/bugfix-repro/prompts/triage.md"),
                    ),
                    (
                        "prompts/write-repro.md",
                        include_str!("../../../packs/bugfix-repro/prompts/write-repro.md"),
                    ),
                ],
            )),
            "merge-repair" => Some((
                "merge-repair",
                &[
                    (
                        "pack.yaml",
                        include_str!("../../../packs/merge-repair/pack.yaml"),
                    ),
                    (
                        "workflows/merge-repair.yaml",
                        include_str!("../../../packs/merge-repair/workflows/merge-repair.yaml"),
                    ),
                    (
                        "prompts/diagnose.md",
                        include_str!("../../../packs/merge-repair/prompts/diagnose.md"),
                    ),
                    (
                        "prompts/repair.md",
                        include_str!("../../../packs/merge-repair/prompts/repair.md"),
                    ),
                ],
            )),
            "test-coverage" => Some((
                "test-coverage",
                &[
                    (
                        "pack.yaml",
                        include_str!("../../../packs/test-coverage/pack.yaml"),
                    ),
                    (
                        "workflows/test-coverage.yaml",
                        include_str!("../../../packs/test-coverage/workflows/test-coverage.yaml"),
                    ),
                    (
                        "prompts/analyze.md",
                        include_str!("../../../packs/test-coverage/prompts/analyze.md"),
                    ),
                    (
                        "prompts/edit-tests.md",
                        include_str!("../../../packs/test-coverage/prompts/edit-tests.md"),
                    ),
                ],
            )),
            _ => None,
        }
    }

    /// Returns the closed list of embedded official pack slugs.
    #[must_use]
    pub const fn bundled_pack_slugs() -> &'static [&'static str] {
        &[
            "starter",
            "workflow-builder",
            "fragua",
            "bugfix-repro",
            "merge-repair",
            "test-coverage",
        ]
    }

    /// Installs a bundled pack in the target scope and records its content digest in `packs.lock`.
    pub fn install_bundled_pack(
        &self,
        name: &str,
        global: bool,
        force: bool,
        policy: Option<&yunta_domain::policy::OrgPolicy>,
    ) -> Result<PackSummary, ProtocolError> {
        let Some((slug, files)) = Self::bundled_pack_files(name) else {
            return Err(ProtocolError::not_found("bundled_pack", name));
        };
        if let Some(org) = policy {
            if !org.packs_publishers_allow.is_empty()
                && !org.packs_publishers_allow.iter().any(|p| p == "yunta")
            {
                return Err(ProtocolError::refused(
                    "policy_pack_publisher_denied",
                    "pack publisher `yunta` is not permitted by `packs.publishers.allow`",
                ));
            }
        }
        let dst = self.resolve_pack_target_dir(slug, global, true)?;
        let parent_dir = dst.parent().ok_or_else(|| {
            ProtocolError::new(ErrorCode::Internal, Some("io"), "pack parent dir missing")
        })?;
        let install_lock = pack_install_lock_for(parent_dir)?;
        let _install_guard = install_lock.lock().map_err(|_| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("lock"),
                "pack install lock poisoned",
            )
        })?;
        if let Ok(dst_meta) = std::fs::symlink_metadata(&dst) {
            if dst_meta.file_type().is_symlink() {
                return Err(ProtocolError::refused(
                    "pack_symlink",
                    format!("refusing to use symlinked pack destination `{slug}`"),
                ));
            }
            if !force {
                let manifest_path = dst.join("pack.yaml");
                if std::fs::symlink_metadata(&manifest_path)
                    .is_ok_and(|m| m.file_type().is_symlink())
                {
                    return Err(ProtocolError::refused(
                        "pack_symlink",
                        format!("refusing to read symlinked pack.yaml in `{slug}`"),
                    ));
                }
                if manifest_path.is_file() {
                    if let Ok(manifest) = load_manifest(&manifest_path) {
                        return Ok(PackSummary {
                            name: manifest.name.clone(),
                            publisher: manifest.publisher.clone(),
                            version: manifest.version.clone(),
                            source: dst.to_string_lossy().into_owned(),
                            manifest,
                        });
                    }
                }
                return Err(ProtocolError::refused(
                    "pack_confirmation_required",
                    format!(
                        "pack `{slug}` destination already exists; pass `--yes` (`yes: true`) to confirm replacing it"
                    ),
                ));
            }
        }
        let stage_dir = tempfile::Builder::new()
            .prefix(&format!(".pack-stage-{slug}-"))
            .tempdir_in(parent_dir)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
        for (rel, content) in files {
            let target = stage_dir.path().join(rel);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string())
                })?;
            }
            std::fs::write(&target, content.as_bytes())
                .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
        }

        let manifest = load_manifest(&stage_dir.path().join("pack.yaml"))?;
        let rel_files = collect_relative_files(stage_dir.path())?;
        let actual: BTreeSet<String> = rel_files.into_iter().collect();
        if let Err(issues) = check_pack_contents(&manifest, &actual, &[]) {
            let msg = issues
                .iter()
                .map(|d| d.message.clone())
                .collect::<Vec<_>>()
                .join("; ");
            return Err(ProtocolError::refused("pack_contents", msg));
        }

        let digest_hex = hash_directory(stage_dir.path())?;
        let digest = Digest::parse(format!("sha256:{digest_hex}"))
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("digest"), e.to_string()))?;
        let pack_ref = manifest
            .pack_ref()
            .map_err(|e| ProtocolError::invalid("pack_ref", e.to_string()))?;
        let swap_guard = swap_staged_pack_dir_guarded(stage_dir.keep(), &dst, force, slug)?;
        self.write_lock_entry(
            global,
            pack_ref,
            LockedPack {
                version: manifest.version.clone(),
                origin: PackOrigin::Local {
                    path: format!("bundled:{slug}"),
                },
                content_hash: digest,
                accepted: AcceptedCapabilities::default(),
                signature: None,
            },
        )?;
        swap_guard.commit();

        Ok(PackSummary {
            name: manifest.name.clone(),
            publisher: manifest.publisher.clone(),
            version: manifest.version.clone(),
            source: dst.to_string_lossy().into_owned(),
            manifest,
        })
    }

    /// Verifies that an installed or historical pack `(pack_name, expected_digest)` satisfies
    /// `packs.require_signature` and `packs.publishers.allow` against `packs.lock` (when locked)
    /// and/or on-disk manifest without following symlinks.
    pub(crate) fn verify_installed_pack_policy(
        &self,
        global: bool,
        pack_name: &str,
        expected_digest: Option<&yunta_domain::id::Digest>,
        org: &yunta_domain::policy::OrgPolicy,
    ) -> Result<(), ProtocolError> {
        let scope_label = if global { "person" } else { "project" };
        let lock = self.read_lock(global)?;
        if let Some(rec_digest) = expected_digest {
            // Historical/resume provenance check: verify against the exact recorded pack digest
            // so removing or replacing an unsigned or disallowed pack on disk cannot bypass policy.
            let matched_locked = lock.packs.iter().find(|(pref, entry)| {
                pref.parts().1 == pack_name && entry.content_hash.as_str() == rec_digest.as_str()
            });
            if let Some((pref, locked)) = matched_locked {
                let (locked_pub, _) = pref.parts();
                if !org.packs_publishers_allow.is_empty()
                    && !org
                        .packs_publishers_allow
                        .iter()
                        .any(|allowed| allowed == locked_pub)
                {
                    return Err(ProtocolError::new(
                        ErrorCode::Forbidden,
                        Some("packs_publisher_denied"),
                        format!(
                            "{scope_label} pack `{pack_name}` publisher `{locked_pub}` is not permitted by `packs.publishers.allow`"
                        ),
                    ));
                }
                if org.packs_require_signature {
                    yunta_domain::ingestion::verify_locked_pack_signature(
                        pref,
                        locked,
                        &org.packs_publisher_keys,
                    )
                    .map_err(|sig_err| {
                        ProtocolError::new(
                            ErrorCode::Forbidden,
                            Some("packs_require_signature"),
                            format!("{scope_label} pack `{pack_name}`: {sig_err}"),
                        )
                    })?;
                }
                return Ok(());
            }
            if org.packs_require_signature {
                return Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some("packs_require_signature"),
                    format!(
                        "{scope_label} pack `{pack_name}` recorded digest `{}` is not backed by a signed packs.lock entry",
                        rec_digest.as_str()
                    ),
                ));
            }
            // Signature not required, only publisher allowlist active: verify on-disk pack matches
            // the recorded digest so swapping directories cannot launder publisher provenance.
            let Some(pack_dir) = self.resolve_safe_path(global, &["packs", pack_name], false)?
            else {
                return Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some("packs_publisher_denied"),
                    format!(
                        "cannot verify publisher provenance for {scope_label} pack `{pack_name}`"
                    ),
                ));
            };
            if std::fs::symlink_metadata(&pack_dir).is_ok_and(|m| m.file_type().is_symlink())
                || !pack_dir.is_dir()
            {
                return Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some("packs_publisher_denied"),
                    format!(
                        "{scope_label} pack `{pack_name}` directory is missing or symlinked and cannot verify recorded digest"
                    ),
                ));
            }
            let disk_digest = format!("sha256:{}", hash_directory(&pack_dir)?);
            if disk_digest != rec_digest.as_str() {
                return Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some("packs_publisher_denied"),
                    format!(
                        "{scope_label} pack `{pack_name}` on-disk digest `{disk_digest}` does not match recorded digest `{}`",
                        rec_digest.as_str()
                    ),
                ));
            }
        }

        // Fresh resolution or publisher verification on disk (never following symlinks).
        let Some(pack_dir) = self.resolve_safe_path(global, &["packs", pack_name], false)? else {
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("packs_publisher_denied"),
                format!("cannot resolve {scope_label} pack `{pack_name}` directory"),
            ));
        };
        if std::fs::symlink_metadata(&pack_dir).is_ok_and(|m| m.file_type().is_symlink())
            || !pack_dir.is_dir()
        {
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("packs_publisher_denied"),
                format!("{scope_label} pack `{pack_name}` must be a regular directory"),
            ));
        }
        let manifest_path = pack_dir.join("pack.yaml");
        if std::fs::symlink_metadata(&manifest_path).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("packs_publisher_denied"),
                format!("{scope_label} pack `{pack_name}` pack.yaml must not be a symlink"),
            ));
        }
        let manifest = load_manifest(&manifest_path).map_err(|err| {
            ProtocolError::new(
                ErrorCode::Forbidden,
                Some("packs_publisher_denied"),
                format!(
                    "{scope_label} pack `{pack_name}` has invalid pack.yaml: {}",
                    err.problem
                ),
            )
        })?;
        if manifest.name != pack_name {
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("packs_publisher_denied"),
                format!(
                    "{scope_label} pack directory `{pack_name}` does not match manifest name `{}`",
                    manifest.name
                ),
            ));
        }
        let pref = manifest.pack_ref().map_err(|err| {
            ProtocolError::new(
                ErrorCode::Forbidden,
                Some("packs_publisher_denied"),
                format!("{scope_label} pack `{pack_name}` has invalid pack reference: {err}"),
            )
        })?;
        if !org.packs_publishers_allow.is_empty()
            && !org
                .packs_publishers_allow
                .iter()
                .any(|allowed| allowed == &manifest.publisher)
        {
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("packs_publisher_denied"),
                format!(
                    "{scope_label} pack `{pack_name}` publisher `{}` is not permitted by `packs.publishers.allow`",
                    manifest.publisher
                ),
            ));
        }
        if org.packs_require_signature {
            let Some(locked) = lock.packs.get(&pref) else {
                return Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some("packs_require_signature"),
                    format!(
                        "{scope_label} pack `{pack_name}` is missing from packs.lock while signature verification is required"
                    ),
                ));
            };
            let actual = format!("sha256:{}", hash_directory(&pack_dir)?);
            if locked.content_hash.as_str() != actual {
                return Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some("packs_require_signature"),
                    format!(
                        "{scope_label} pack `{pack_name}` digest mismatch (lock {}, disk {actual})",
                        locked.content_hash
                    ),
                ));
            }
            yunta_domain::ingestion::verify_locked_pack_signature(
                &pref,
                locked,
                &org.packs_publisher_keys,
            )
            .map_err(|sig_err| {
                ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some("packs_require_signature"),
                    format!("{scope_label} pack `{pack_name}`: {sig_err}"),
                )
            })?;
        }
        Ok(())
    }

    pub(crate) fn read_lock(&self, global: bool) -> Result<PacksLock, ProtocolError> {
        let Some(lock_path) = self.resolve_safe_path(global, &["packs.lock"], false)? else {
            return Ok(PacksLock {
                packs: BTreeMap::new(),
            });
        };
        if !lock_path.is_file() {
            return Ok(PacksLock {
                packs: BTreeMap::new(),
            });
        }
        let raw = std::fs::read_to_string(&lock_path)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
        serde_json::from_str(&raw)
            .map_err(|e| ProtocolError::invalid("packs_lock", format!("corrupt packs.lock: {e}")))
    }

    fn write_lock_entry(
        &self,
        global: bool,
        pack_ref: yunta_domain::id::PackRef,
        entry: LockedPack,
    ) -> Result<(), ProtocolError> {
        let mut lock = self.read_lock(global)?;
        lock.packs.insert(pack_ref, entry);
        let Some(lock_path) = self.resolve_safe_path(global, &["packs.lock"], true)? else {
            return Err(ProtocolError::new(
                ErrorCode::Internal,
                Some("io"),
                "pack lock path unavailable",
            ));
        };
        if let Some(base) = lock_path.parent() {
            std::fs::create_dir_all(base)
                .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
        }
        let raw = serde_json::to_string_pretty(&lock)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("serde"), e.to_string()))?;
        write_lock_file_atomic(&lock_path, raw.as_bytes())?;
        Ok(())
    }

    fn remove_lock_entry(
        &self,
        global: bool,
        pack_ref: &yunta_domain::id::PackRef,
    ) -> Result<(), ProtocolError> {
        let mut lock = self.read_lock(global)?;
        lock.packs.remove(pack_ref);
        let Some(lock_path) = self.resolve_safe_path(global, &["packs.lock"], false)? else {
            return Ok(());
        };
        if lock_path.is_file() {
            let raw = serde_json::to_string_pretty(&lock).map_err(|e| {
                ProtocolError::new(ErrorCode::Internal, Some("serde"), e.to_string())
            })?;
            write_lock_file_atomic(&lock_path, raw.as_bytes())?;
        }
        Ok(())
    }

    fn resolve_pack_target_dir(
        &self,
        name: &str,
        global: bool,
        create_root: bool,
    ) -> Result<PathBuf, ProtocolError> {
        validate_pack_slug(name)?;
        // Check EVERY component from project_root (including `.yunta`, `.yunta/packs`, and
        // `.yunta/packs/<name>`) BEFORE any `create_dir_all` so symlinks never escape.
        let Some(packs_root) = self.resolve_safe_path(global, &["packs"], create_root)? else {
            return Err(ProtocolError::not_found("pack", name));
        };
        let Some(checked_target) = self.resolve_safe_path(global, &["packs", name], create_root)?
        else {
            return Err(ProtocolError::not_found("pack", name));
        };
        if create_root {
            std::fs::create_dir_all(&packs_root).map_err(|e| {
                ProtocolError::new(ErrorCode::Internal, Some("io"), format!("packs dir: {e}"))
            })?;
        } else if !packs_root.exists() {
            return Err(ProtocolError::not_found("pack", name));
        }
        let canon_root = std::fs::canonicalize(&packs_root).map_err(|e| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("io"),
                format!("canonicalize packs root: {e}"),
            )
        })?;
        let dst = canon_root.join(name);
        if dst != checked_target
            || dst.parent() != Some(canon_root.as_path())
            || !dst.starts_with(&canon_root)
        {
            return Err(ProtocolError::invalid(
                "invalid_pack_name",
                format!("pack name `{name}` escapes packs directory"),
            ));
        }
        if let Ok(meta) = std::fs::symlink_metadata(&dst) {
            if meta.file_type().is_symlink() {
                return Err(ProtocolError::refused(
                    "pack_symlink",
                    format!("pack directory `{}` must not be a symlink", dst.display()),
                ));
            }
            let canon_dst = std::fs::canonicalize(&dst).map_err(|e| {
                ProtocolError::new(
                    ErrorCode::Internal,
                    Some("io"),
                    format!("canonicalize pack target: {e}"),
                )
            })?;
            if !canon_dst.starts_with(&canon_root) || canon_dst == canon_root {
                return Err(ProtocolError::invalid(
                    "invalid_pack_name",
                    format!("pack target `{name}` escapes packs directory"),
                ));
            }
            return Ok(canon_dst);
        }
        Ok(dst)
    }
}

fn validate_pack_slug(name: &str) -> Result<(), ProtocolError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
        || name.contains('\0')
    {
        return Err(ProtocolError::invalid(
            "invalid_pack_name",
            format!("invalid pack name `{name}`; expected a single ASCII slug segment"),
        ));
    }
    let mut chars = name.chars();
    let first_ok = chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    let rest_ok =
        chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_'));
    if !first_ok || !rest_ok {
        return Err(ProtocolError::invalid(
            "invalid_pack_name",
            format!(
                "invalid pack name `{name}`; expected lowercase ASCII slug `[a-z0-9][a-z0-9_-]*`"
            ),
        ));
    }
    Ok(())
}

fn load_manifest(path: &Path) -> Result<PackManifest, ProtocolError> {
    let raw = std::fs::read_to_string(path)
        .map_err(|_| ProtocolError::not_found("pack.yaml", &path.display().to_string()))?;
    // Reject duplicate keys, anchors, and aliases uniformly across Yunta YAML documents.
    parse_yaml(&raw).map_err(|e| ProtocolError::invalid("pack_manifest", e.to_string()))?;
    serde_saphyr::from_str(&raw)
        .map_err(|e| ProtocolError::invalid("pack_manifest", format!("invalid pack.yaml: {e}")))
}

fn collect_relative_files(root: &Path) -> Result<Vec<String>, ProtocolError> {
    let mut out = Vec::new();
    for entry in walkdir::WalkDir::new(root).follow_links(false) {
        let entry = entry
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
        if entry.file_type().is_symlink() {
            return Err(ProtocolError::refused(
                "pack_symlink",
                format!(
                    "symlinks are forbidden inside pack directories: `{}`",
                    entry.path().display()
                ),
            ));
        }
        if !entry.file_type().is_file() {
            continue;
        }
        if let Ok(rel) = entry.path().strip_prefix(root) {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    out.sort();
    Ok(out)
}

fn write_lock_file_atomic(path: &Path, bytes: &[u8]) -> Result<(), ProtocolError> {
    use std::io::Write as _;

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
    #[cfg(unix)]
    let preserved_mode = std::fs::metadata(path).ok().map(|m| {
        use std::os::unix::fs::PermissionsExt as _;
        m.permissions().mode() & 0o777
    });
    let mut tmp = tempfile::Builder::new()
        .prefix(".packs-lock.tmp.")
        .tempfile_in(parent)
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
    tmp.write_all(bytes)
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
    tmp.as_file()
        .sync_all()
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        /// Default readable file mode (`0644`) for newly created repository lock files.
        const DEFAULT_LOCK_FILE_MODE: u32 = 0o644;
        let mode = preserved_mode.unwrap_or(DEFAULT_LOCK_FILE_MODE);
        // best-effort: preserve or apply standard mode on packs.lock before atomic rename.
        let _ = std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(mode));
    }
    tmp.persist(path)
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.error.to_string()))?;
    Ok(())
}

/// Process-wide per-pack-root mutex table serializing pack staging, directory swaps,
/// and `packs.lock` persistence across concurrent `PackManager` instances.
fn pack_install_lock_for(
    parent_dir: &Path,
) -> Result<std::sync::Arc<std::sync::Mutex<()>>, ProtocolError> {
    static PACK_INSTALL_LOCKS: std::sync::OnceLock<
        std::sync::Mutex<BTreeMap<PathBuf, std::sync::Arc<std::sync::Mutex<()>>>>,
    > = std::sync::OnceLock::new();
    let canon = std::fs::canonicalize(parent_dir).unwrap_or_else(|_| parent_dir.to_path_buf());
    let table = PACK_INSTALL_LOCKS.get_or_init(|| std::sync::Mutex::new(BTreeMap::new()));
    let mut guard = table.lock().map_err(|_| {
        ProtocolError::new(
            ErrorCode::Internal,
            Some("lock"),
            "pack install lock table poisoned",
        )
    })?;
    Ok(std::sync::Arc::clone(guard.entry(canon).or_insert_with(
        || std::sync::Arc::new(std::sync::Mutex::new(())),
    )))
}

/// Rollback guard retaining the replaced pack backup until `packs.lock` persistence succeeds.
struct PackSwapGuard {
    dst: PathBuf,
    backup: Option<PathBuf>,
    committed: bool,
}

impl PackSwapGuard {
    fn commit(mut self) {
        self.committed = true;
        if let Some(bak) = self.backup.take() {
            // best-effort: remove previous pack backup once swap and lockfile persistence succeeded.
            let _ = std::fs::remove_dir_all(&bak);
        }
    }
}

impl Drop for PackSwapGuard {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        // best-effort: remove newly swapped pack directory when lockfile persistence fails.
        let _ = std::fs::remove_dir_all(&self.dst);
        if let Some(ref bak) = self.backup {
            // best-effort: restore backed-up prior pack installation on rollback.
            let _ = std::fs::rename(bak, &self.dst);
        }
    }
}

/// Replaces `dst` with an already-validated `staged` sibling directory, enforcing `force`
/// under the pack-root install lock and returning a [`PackSwapGuard`] that rolls back `dst`
/// if subsequent `packs.lock` persistence fails.
fn swap_staged_pack_dir_guarded(
    staged: PathBuf,
    dst: &Path,
    force: bool,
    pack_name: &str,
) -> Result<PackSwapGuard, ProtocolError> {
    let existed = std::fs::symlink_metadata(dst).is_ok();
    if existed && !force {
        // best-effort: clean up staged pack directory when unconfirmed replacement is refused.
        let _ = std::fs::remove_dir_all(&staged);
        return Err(ProtocolError::refused(
            "pack_confirmation_required",
            format!(
                "pack `{pack_name}` destination already exists; pass `--yes` (`yes: true`) to confirm replacing it"
            ),
        ));
    }
    let backup = if existed {
        let parent = dst.parent().ok_or_else(|| {
            ProtocolError::new(ErrorCode::Internal, Some("io"), "pack parent dir missing")
        })?;
        let fname = dst.file_name().and_then(|n| n.to_str()).unwrap_or("pack");
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let backup_path = parent.join(format!(".pack-bak-{fname}-{nonce}"));
        if let Err(err) = std::fs::rename(dst, &backup_path) {
            // best-effort: clean up staged pack directory when backup rename fails.
            let _ = std::fs::remove_dir_all(&staged);
            return Err(ProtocolError::new(
                ErrorCode::Internal,
                Some("io"),
                format!("backup existing pack before replace: {err}"),
            ));
        }
        Some(backup_path)
    } else {
        None
    };

    if let Err(err) = std::fs::rename(&staged, dst) {
        // best-effort: remove staged directory and restore prior pack directory on swap failure.
        let _ = std::fs::remove_dir_all(&staged);
        if let Some(ref bak) = backup {
            // best-effort: roll back previous pack installation after swap error.
            let _ = std::fs::rename(bak, dst);
        }
        return Err(ProtocolError::new(
            ErrorCode::Internal,
            Some("io"),
            format!("install staged pack: {err}"),
        ));
    }

    Ok(PackSwapGuard {
        dst: dst.to_path_buf(),
        backup,
        committed: false,
    })
}

fn copy_dir_recursive_strict(src: &Path, dst: &Path) -> Result<(), ProtocolError> {
    std::fs::create_dir_all(dst)
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
    for entry in walkdir::WalkDir::new(src).follow_links(false) {
        let entry = entry
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
        if entry.file_type().is_symlink() {
            return Err(ProtocolError::refused(
                "pack_symlink",
                format!(
                    "symlinks are forbidden inside pack directories: `{}`",
                    entry.path().display()
                ),
            ));
        }
        let rel = entry
            .path()
            .strip_prefix(src)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
        if rel.as_os_str().is_empty() {
            continue;
        }
        let target = dst.join(rel);
        if entry.file_type().is_dir() {
            std::fs::create_dir_all(&target)
                .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
        } else if entry.file_type().is_file() {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string())
                })?;
            }
            match std::fs::remove_file(&target) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(ProtocolError::new(
                        ErrorCode::Internal,
                        Some("io"),
                        e.to_string(),
                    ));
                }
            }
            reflink_copy::reflink_or_copy(entry.path(), &target)
                .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
        }
    }
    Ok(())
}

fn hash_directory(root: &Path) -> Result<String, ProtocolError> {
    let files = collect_relative_files(root)?;
    let mut acc = Vec::new();
    for rel in files {
        acc.extend_from_slice(rel.as_bytes());
        acc.push(0);
        let data = std::fs::read(root.join(&rel))
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
        acc.extend_from_slice(&data);
        acc.push(0);
    }
    Ok(sha256_hex(&acc))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn pack_walkers_reject_symlinks_and_traversal_while_allowing_clean_recopy() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("pack");
        let dst = tmp.path().join("copied");
        std::fs::create_dir_all(src.join("workflows")).unwrap();
        std::fs::write(
            src.join("pack.yaml"),
            "name: demo\npublisher: acme\nversion: 1.0.0\ndescription: d\nlicense: Apache-2.0\ncontents:\n  workflows:\n    - workflows/run.yaml\n",
        )
        .unwrap();
        std::fs::write(src.join("workflows/run.yaml"), "version: 1\n").unwrap();
        std::os::unix::fs::symlink(&src, src.join("loop")).unwrap();

        let err = collect_relative_files(&src)
            .expect_err("collect_relative_files must fail closed on symlinks");
        assert_eq!(err.code, ErrorCode::Refused);
        assert_eq!(err.rule.as_deref(), Some("pack_symlink"));

        let copy_err = copy_dir_recursive_strict(&src, &dst)
            .expect_err("copy_dir_recursive_strict must fail closed on symlinks");
        assert_eq!(copy_err.code, ErrorCode::Refused);
        assert_eq!(copy_err.rule.as_deref(), Some("pack_symlink"));

        // Removing the symlink makes repeated copy into an existing destination succeed cleanly.
        std::fs::remove_file(src.join("loop")).unwrap();
        let files = collect_relative_files(&src).unwrap();
        assert_eq!(files, vec!["pack.yaml", "workflows/run.yaml"]);
        copy_dir_recursive_strict(&src, &dst).unwrap();
        assert!(dst.join("pack.yaml").is_file());
        std::fs::write(src.join("workflows/run.yaml"), "version: 1\n# updated\n").unwrap();
        copy_dir_recursive_strict(&src, &dst).unwrap();
        assert!(std::fs::read_to_string(dst.join("workflows/run.yaml"))
            .unwrap()
            .contains("# updated"));

        // Path traversal in manifest.name, remove, and scaffold_new MUST fail before any fs mutation.
        let project_root = tmp.path().join("project");
        let person_root = tmp.path().join("person");
        let victim = project_root.join("important");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("keep.txt"), "do not delete").unwrap();
        let mgr = PackManager::new(project_root.clone(), person_root);

        let evil_src = tmp.path().join("evil-pack");
        std::fs::create_dir_all(evil_src.join("workflows")).unwrap();
        std::fs::write(
            evil_src.join("pack.yaml"),
            "name: \"../../important\"\npublisher: acme\nversion: 1.0.0\ndescription: x\nlicense: Apache-2.0\ncontents:\n  workflows:\n    - workflows/run.yaml\n",
        )
        .unwrap();
        std::fs::write(evil_src.join("workflows/run.yaml"), "version: 1\n").unwrap();
        let add_err = mgr
            .add_from_dir_with_policy(&evil_src, false, None)
            .expect_err("traversal manifest.name must be rejected");
        assert_eq!(add_err.rule.as_deref(), Some("invalid_pack_name"));
        assert!(victim.join("keep.txt").is_file());

        let rem_err = mgr
            .remove("../../important", false)
            .expect_err("traversal remove must be rejected");
        assert_eq!(rem_err.rule.as_deref(), Some("invalid_pack_name"));
        assert!(victim.join("keep.txt").is_file());

        let abs_rem_err = mgr
            .remove(victim.to_str().unwrap(), false)
            .expect_err("absolute remove must be rejected");
        assert_eq!(abs_rem_err.rule.as_deref(), Some("invalid_pack_name"));
        assert!(victim.join("keep.txt").is_file());

        let scaf_err = mgr
            .scaffold_new("../escaped", false)
            .expect_err("traversal scaffold_new must be rejected");
        assert_eq!(scaf_err.rule.as_deref(), Some("invalid_pack_name"));
        assert!(!project_root.join(".yunta/escaped").exists());

        // An uncreated project_root must behave like an uncreated person_root:
        // read-only operations return empty / not_found without creating the directory,
        // and installing a valid pack creates it cleanly while still rejecting symlink roots.
        let fresh_project = tmp.path().join("uncreated-project");
        let fresh_person = tmp.path().join("uncreated-person");
        let fresh_mgr = PackManager::new(fresh_project.clone(), fresh_person);
        assert!(fresh_mgr.list(false).unwrap().is_empty());
        assert!(fresh_mgr.audit(false).unwrap().is_empty());
        let missing_rem = fresh_mgr
            .remove("demo", false)
            .expect_err("remove on uncreated project_root must return not_found");
        assert_eq!(missing_rem.code, ErrorCode::NotFound);
        assert!(!fresh_project.exists());

        let installed = fresh_mgr.add_from_dir(&src, false).unwrap();
        assert_eq!(installed.name, "demo");
        assert!(fresh_project.join(".yunta/packs/demo/pack.yaml").is_file());
        assert!(fresh_mgr.audit(false).unwrap().is_empty());

        let symlink_project = tmp.path().join("symlink-project");
        std::os::unix::fs::symlink(&fresh_project, &symlink_project).unwrap();
        let symlink_mgr = PackManager::new(symlink_project, tmp.path().join("p2"));
        let sym_err = symlink_mgr
            .add_from_dir(&src, false)
            .expect_err("symlinked project_root must be refused");
        assert_eq!(sym_err.code, ErrorCode::Refused);
        assert_eq!(sym_err.rule.as_deref(), Some("pack_symlink"));
    }
}
