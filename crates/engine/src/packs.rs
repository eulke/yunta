//! Pack installation, lockfile tracking, auditing, removal, and scaffolding.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use yunta_domain::check::check_pack_contents;
use yunta_domain::document::{
    AcceptedCapabilities, LockedPack, PackManifest, PackOrigin, PacksLock,
};
use yunta_domain::id::Digest;
use yunta_domain::yaml::{parse_yaml, YamlValue};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::views::PackSummary;

use crate::workflows::sha256_hex;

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

    fn base_dir(&self, global: bool) -> PathBuf {
        if global {
            self.person_root.clone()
        } else {
            self.project_root.join(".yunta")
        }
    }

    /// Lists all installed packs in the selected scope.
    pub fn list(&self, global: bool) -> Result<Vec<PackSummary>, ProtocolError> {
        let packs_dir = self.base_dir(global).join("packs");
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
            let manifest_path = dir.join("pack.yaml");
            if !manifest_path.is_file() {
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

    /// Installs or updates a pack from a local directory path, enforcing any active
    /// organization policy (`packs.publishers.allow`) before writing to disk.
    pub fn add_from_dir_with_policy(
        &self,
        source_dir: &Path,
        global: bool,
        policy: Option<&yunta_domain::policy::OrgPolicy>,
    ) -> Result<PackSummary, ProtocolError> {
        let manifest_path = source_dir.join("pack.yaml");
        let manifest = load_manifest(&manifest_path)?;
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

        let dst = self.base_dir(global).join("packs").join(&manifest.name);
        if dst.exists() {
            std::fs::remove_dir_all(&dst).map_err(|e| {
                ProtocolError::new(
                    ErrorCode::Internal,
                    Some("io"),
                    format!("replace pack: {e}"),
                )
            })?;
        }
        copy_dir_recursive(source_dir, &dst)?;

        let digest_hex = hash_directory(&dst)?;
        let digest = Digest::parse(format!("sha256:{digest_hex}"))
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("digest"), e.to_string()))?;
        let pack_ref = manifest
            .pack_ref()
            .map_err(|e| ProtocolError::invalid("pack_ref", e.to_string()))?;

        self.write_lock_entry(
            global,
            pack_ref,
            LockedPack {
                version: manifest.version.clone(),
                origin: PackOrigin::Local {
                    path: source_dir.to_string_lossy().into_owned(),
                },
                content_hash: digest,
                accepted: AcceptedCapabilities::default(),
                signature: None,
            },
        )?;

        Ok(PackSummary {
            name: manifest.name.clone(),
            publisher: manifest.publisher.clone(),
            version: manifest.version.clone(),
            source: source_dir.to_string_lossy().into_owned(),
            manifest,
        })
    }

    /// Removes an installed pack by name and deletes its `packs.lock` entry.
    pub fn remove(&self, name: &str, global: bool) -> Result<(), ProtocolError> {
        let dst = self.base_dir(global).join("packs").join(name);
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
            if let Ok(pref) = p.manifest.pack_ref() {
                if let Some(locked) = lock.packs.get(&pref) {
                    let actual = format!("sha256:{}", hash_directory(&dir)?);
                    if locked.content_hash.as_str() != actual {
                        findings.push(format!(
                            "{}: digest mismatch (lock {}, disk {actual})",
                            p.name, locked.content_hash
                        ));
                    }
                    if let Some(org) = policy.filter(|pol| pol.packs_require_signature) {
                        if let Err(sig_err) = yunta_domain::ingestion::verify_locked_pack_signature(
                            &pref,
                            locked,
                            &org.packs_publisher_keys,
                        ) {
                            findings.push(format!("{}: {sig_err}", p.name));
                        }
                    }
                } else if policy.is_some_and(|pol| pol.packs_require_signature) {
                    findings.push(format!(
                        "{}: missing packs.lock entry while signature verification is required",
                        p.name
                    ));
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
        let mut lock = self.read_lock(global)?;
        let Some(entry) = lock.packs.get_mut(pack_ref) else {
            return Err(ProtocolError::not_found("pack", pack_ref.as_str()));
        };
        entry.signature = Some(yunta_domain::ingestion::sign_locked_pack(
            pack_ref, entry, keypair,
        ));
        let base = self.base_dir(global);
        let raw = serde_json::to_string_pretty(&lock)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("serde"), e.to_string()))?;
        std::fs::write(base.join("packs.lock"), raw)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
        Ok(())
    }

    /// Scaffolds a new empty pack directory with a valid `pack.yaml`.
    pub fn scaffold_new(&self, name: &str, global: bool) -> Result<PathBuf, ProtocolError> {
        let dst = self.base_dir(global).join("packs").join(name);
        if dst.exists() {
            return Err(ProtocolError::conflict(
                "pack_exists",
                serde_json::json!({ "path": dst.display().to_string() }),
                format!("pack `{name}` already exists"),
            ));
        }
        std::fs::create_dir_all(dst.join("workflows"))
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
        let manifest = format!(
            "name: {name}\npublisher: local\nversion: 0.1.0\ndescription: Custom workflow pack\nlicense: Apache-2.0\ncontents:\n  workflows: []\n"
        );
        std::fs::write(dst.join("pack.yaml"), manifest)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
        Ok(dst)
    }

    /// Installs the bundled `starter` workflow pack into `.yunta/packs/starter`
    /// and locks its digest in `.yunta/packs.lock`.
    pub fn install_bundled_starter(&self, force: bool) -> Result<PackSummary, ProtocolError> {
        const FILES: &[(&str, &str)] = &[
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
        ];

        let dst = self.base_dir(false).join("packs").join("starter");
        if dst.join("pack.yaml").is_file() && !force {
            let manifest = load_manifest(&dst.join("pack.yaml"))?;
            return Ok(PackSummary {
                name: manifest.name.clone(),
                publisher: manifest.publisher.clone(),
                version: manifest.version.clone(),
                source: dst.to_string_lossy().into_owned(),
                manifest,
            });
        }
        if dst.exists() {
            std::fs::remove_dir_all(&dst).map_err(|e| {
                ProtocolError::new(
                    ErrorCode::Internal,
                    Some("io"),
                    format!("replace starter pack: {e}"),
                )
            })?;
        }
        for (rel, content) in FILES {
            let target = dst.join(rel);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string())
                })?;
            }
            std::fs::write(&target, content.as_bytes())
                .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
        }

        let manifest = load_manifest(&dst.join("pack.yaml"))?;
        let rel_files = collect_relative_files(&dst)?;
        let actual: BTreeSet<String> = rel_files.into_iter().collect();
        if let Err(issues) = check_pack_contents(&manifest, &actual, &[]) {
            let msg = issues
                .iter()
                .map(|d| d.message.clone())
                .collect::<Vec<_>>()
                .join("; ");
            return Err(ProtocolError::refused("pack_contents", msg));
        }

        let digest_hex = hash_directory(&dst)?;
        let digest = Digest::parse(format!("sha256:{digest_hex}"))
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("digest"), e.to_string()))?;
        let pack_ref = manifest
            .pack_ref()
            .map_err(|e| ProtocolError::invalid("pack_ref", e.to_string()))?;
        self.write_lock_entry(
            false,
            pack_ref,
            LockedPack {
                version: manifest.version.clone(),
                origin: PackOrigin::Local {
                    path: "bundled:starter".to_string(),
                },
                content_hash: digest,
                accepted: AcceptedCapabilities::default(),
                signature: None,
            },
        )?;

        Ok(PackSummary {
            name: manifest.name.clone(),
            publisher: manifest.publisher.clone(),
            version: manifest.version.clone(),
            source: dst.to_string_lossy().into_owned(),
            manifest,
        })
    }

    fn read_lock(&self, global: bool) -> Result<PacksLock, ProtocolError> {
        let lock_path = self.base_dir(global).join("packs.lock");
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
        let base = self.base_dir(global);
        std::fs::create_dir_all(&base)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
        let raw = serde_json::to_string_pretty(&lock)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("serde"), e.to_string()))?;
        std::fs::write(base.join("packs.lock"), raw)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
        Ok(())
    }

    fn remove_lock_entry(
        &self,
        global: bool,
        pack_ref: &yunta_domain::id::PackRef,
    ) -> Result<(), ProtocolError> {
        let mut lock = self.read_lock(global)?;
        lock.packs.remove(pack_ref);
        let lock_path = self.base_dir(global).join("packs.lock");
        if lock_path.is_file() {
            let raw = serde_json::to_string_pretty(&lock).map_err(|e| {
                ProtocolError::new(ErrorCode::Internal, Some("serde"), e.to_string())
            })?;
            std::fs::write(&lock_path, raw)
                .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
        }
        Ok(())
    }
}

fn yaml_to_json(node: &yunta_domain::yaml::YamlNode) -> serde_json::Value {
    match &node.value {
        YamlValue::Null => serde_json::Value::Null,
        YamlValue::Bool(b) => serde_json::Value::Bool(*b),
        YamlValue::Int(i) => serde_json::json!(i),
        YamlValue::String(s) => serde_json::Value::String(s.clone()),
        YamlValue::Sequence(items) => {
            serde_json::Value::Array(items.iter().map(yaml_to_json).collect())
        }
        YamlValue::Mapping(entries) => {
            let mut map = serde_json::Map::new();
            for (k, (_, v)) in entries {
                map.insert(k.clone(), yaml_to_json(v));
            }
            serde_json::Value::Object(map)
        }
    }
}

fn load_manifest(path: &Path) -> Result<PackManifest, ProtocolError> {
    let raw = std::fs::read_to_string(path)
        .map_err(|_| ProtocolError::not_found("pack.yaml", &path.display().to_string()))?;
    let root =
        parse_yaml(&raw).map_err(|e| ProtocolError::invalid("pack_manifest", e.to_string()))?;
    let json = yaml_to_json(&root);
    serde_json::from_value(json)
        .map_err(|e| ProtocolError::invalid("pack_manifest", format!("invalid pack.yaml: {e}")))
}

fn collect_relative_files(root: &Path) -> Result<Vec<String>, ProtocolError> {
    let mut out = Vec::new();
    walk_rel(root, root, &mut out)?;
    out.sort();
    Ok(out)
}

fn walk_rel(root: &Path, dir: &Path, out: &mut Vec<String>) -> Result<(), ProtocolError> {
    let entries = std::fs::read_dir(dir)
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            walk_rel(root, &p, out)?;
        } else if let Ok(rel) = p.strip_prefix(root) {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), ProtocolError> {
    std::fs::create_dir_all(dst)
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
    let entries = std::fs::read_dir(src)
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
    for entry in entries.flatten() {
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else {
            std::fs::copy(&from, &to)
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
