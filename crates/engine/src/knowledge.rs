//! Federated Local and Git knowledge registry, symlink/binary-safe directory scanner,
//! mtime/commit-cached document index, RBAC-enforced search, and 1-based line-range reader.
//!
//! Git mirroring delegates strictly to [`yunta_workspace::git::HermeticGit`] so subprocess
//! ownership remains inside `yunta-workspace`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use yunta_domain::document::{split_lines, KnowledgePin};
use yunta_domain::knowledge::{
    compile_knowledge, is_document_authorized, merge_knowledge_sources, parse_frontmatter,
    parse_index_yaml, KnowledgeDocument, KnowledgeError, KnowledgeMetadata, KnowledgeSourceKind,
    KnowledgeSourceSpec, KnowledgeVisibility, DEFAULT_KNOWLEDGE_INJECT_BUDGET,
};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    KnowledgeGetParams, KnowledgeGetResult, KnowledgeResolveParams, KnowledgeResolveResult,
    KnowledgeSearchHit, KnowledgeSearchParams, KnowledgeSearchResult, KnowledgeSyncResult,
};
use yunta_workspace::git::{HermeticGit, RemoteGitAuth};

use crate::workflows::sha256_hex;

/// Default maximum search hits returned by `knowledge.search` and `search_knowledge`.
const DEFAULT_SEARCH_LIMIT: usize = 10;

/// Default maximum lines returned by `knowledge.get` and `read_knowledge`.
const DEFAULT_READ_MAX_LINES: usize = 120;

/// Maximum snippet byte length shown in one search hit.
const MAX_SNIPPET_BYTES: usize = 200;

/// Maximum bytes read from a single knowledge file before skipping it as oversized (1 MiB).
const MAX_KNOWLEDGE_FILE_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone)]
struct CachedSourceDocs {
    fingerprint: String,
    pinned_sha: Option<String>,
    docs: Vec<KnowledgeDocument>,
}

/// Manages mounted Local and Git federated knowledge sources with deterministic
/// precedence merging, Git mirror pinning, and cached document indexing.
pub struct KnowledgeRegistry {
    project_root: PathBuf,
    mirrors_root: PathBuf,
    org_catalog: Mutex<BTreeMap<String, KnowledgeSourceSpec>>,
    project_sources: Mutex<BTreeMap<String, KnowledgeSourceSpec>>,
    cache: Mutex<BTreeMap<String, CachedSourceDocs>>,
    allow_local_git_paths: AtomicBool,
}

impl KnowledgeRegistry {
    /// Creates a new registry anchored at `project_root` storing Git mirrors under `mirrors_root`.
    pub fn new(project_root: PathBuf, mirrors_root: PathBuf) -> Self {
        Self {
            project_root,
            mirrors_root,
            org_catalog: Mutex::new(BTreeMap::new()),
            project_sources: Mutex::new(BTreeMap::new()),
            cache: Mutex::new(BTreeMap::new()),
            allow_local_git_paths: AtomicBool::new(false),
        }
    }

    /// Permits local absolute filesystem paths for `kind: git` fixtures in integration tests.
    #[doc(hidden)]
    pub fn allow_local_git_paths_for_testing(&self) {
        self.allow_local_git_paths.store(true, Ordering::SeqCst);
    }

    fn validate_git_location(&self, location: &str) -> Result<(), ProtocolError> {
        let trimmed = location.trim();
        if self.allow_local_git_paths.load(Ordering::SeqCst)
            && !trimmed.starts_with('-')
            && Path::new(trimmed).is_absolute()
        {
            return Ok(());
        }
        validate_git_knowledge_url(location)
    }

    /// Registers or replaces an organization catalog source (may use required / `>= 900` precedence).
    pub fn register_org_source(&self, spec: KnowledgeSourceSpec) -> Result<(), ProtocolError> {
        let mut org = self.org_catalog.lock().map_err(|_| lock_err())?;
        org.insert(spec.source_id.clone(), spec);
        self.invalidate_cache();
        Ok(())
    }

    /// Registers a project/person knowledge source after enforcing org-catalog anti-hijack
    /// and reserved-precedence checks.
    pub fn register_project_source(&self, spec: KnowledgeSourceSpec) -> Result<(), ProtocolError> {
        let org = self.org_catalog.lock().map_err(|_| lock_err())?;
        let mut proj = self.project_sources.lock().map_err(|_| lock_err())?;
        let mut candidate = proj.clone();
        candidate.insert(spec.source_id.clone(), spec);
        merge_knowledge_sources(&org, &candidate).map_err(knowledge_err)?;
        *proj = candidate;
        self.invalidate_cache();
        Ok(())
    }

    /// Select sources before reading documents or fetching mirrors. A scoped session
    /// owns its catalog and cache, so concurrent work never changes another session's scope.
    pub fn scoped(&self, allowed: impl Fn(&str) -> bool) -> Result<Self, ProtocolError> {
        let registry = Self::new(self.project_root.clone(), self.mirrors_root.clone());
        let sources = self
            .merged_specs()?
            .into_iter()
            .filter(|(key, _)| allowed(key))
            .collect();
        *registry.org_catalog.lock().map_err(|_| lock_err())? = sources;
        registry.allow_local_git_paths.store(
            self.allow_local_git_paths.load(Ordering::SeqCst),
            Ordering::SeqCst,
        );
        Ok(registry)
    }

    /// Returns all merged knowledge sources in deterministic `SourceId` order.
    pub fn sources(&self) -> Result<Vec<KnowledgeSourceSpec>, ProtocolError> {
        let merged = self.merged_specs()?;
        let cache = self.cache.lock().map_err(|_| lock_err())?;
        let mut out = Vec::with_capacity(merged.len());
        for (id, mut spec) in merged {
            if let Some(entry) = cache.get(&id) {
                if entry.pinned_sha.is_some() {
                    spec.pinned_sha = entry.pinned_sha.clone();
                }
            }
            out.push(spec);
        }
        Ok(out)
    }

    /// Syncs Git mirrors (or all mounted sources when `source_id` is `None`), pins exact
    /// commit SHAs, refreshes the document cache, and returns [`KnowledgeSyncResult`].
    pub fn sync(
        &self,
        git: &HermeticGit,
        source_id: Option<&str>,
    ) -> Result<KnowledgeSyncResult, ProtocolError> {
        self.sync_with_auth(git, source_id, RemoteGitAuth::default)
    }

    /// Syncs Git mirrors using lazily resolved host-filtered remote credentials and SSH forwarding.
    ///
    /// `auth_fn` is invoked at most once and only when a `KnowledgeSourceKind::Git` source
    /// actually needs a network sync so local-only sources never invoke credential helpers.
    pub fn sync_with_auth(
        &self,
        git: &HermeticGit,
        source_id: Option<&str>,
        auth_fn: impl FnOnce() -> RemoteGitAuth,
    ) -> Result<KnowledgeSyncResult, ProtocolError> {
        let merged = self.merged_specs()?;
        let mut synced = Vec::new();
        let mut auth_provider = Some(auth_fn);
        let mut cached_auth: Option<RemoteGitAuth> = None;
        for (id, spec) in merged {
            if let Some(filter) = source_id {
                if id != filter {
                    continue;
                }
            }
            let (root, pinned_sha) = match spec.kind {
                KnowledgeSourceKind::Local => (self.resolve_local_root(&spec.location), None),
                KnowledgeSourceKind::Git => {
                    self.validate_git_location(&spec.location)?;
                    let mirror_dir = self.mirror_dir_for(&id);
                    let auth = cached_auth.get_or_insert_with(|| {
                        auth_provider
                            .take()
                            .map_or_else(RemoteGitAuth::default, |f| f())
                    });
                    let sha = git
                        .sync_knowledge_mirror_with_auth(
                            &spec.location,
                            spec.git_ref.as_deref(),
                            &mirror_dir,
                            auth,
                        )
                        .map_err(|e| {
                            ProtocolError::new(
                                ErrorCode::Internal,
                                Some("knowledge_sync"),
                                format!("failed to sync git knowledge source `{id}`: {e}"),
                            )
                        })?;
                    self.update_pinned_sha(&id, Some(sha.clone()));
                    (mirror_dir, Some(sha))
                }
                KnowledgeSourceKind::Rag => continue,
            };

            let docs = scan_source_dir(&root, &spec)?;
            let doc_count = docs.len();
            let fp = pinned_sha
                .clone()
                .unwrap_or_else(|| yunta_blocking::run(|| dir_mtime_fingerprint(&root)));
            if let Ok(mut cache) = self.cache.lock() {
                cache.insert(
                    id.clone(),
                    CachedSourceDocs {
                        fingerprint: fp,
                        pinned_sha: pinned_sha.clone(),
                        docs,
                    },
                );
            }
            synced.push(KnowledgePin {
                source_id: id,
                kind: kind_label(spec.kind).to_string(),
                pinned_sha,
                doc_count,
            });
        }
        Ok(KnowledgeSyncResult { synced })
    }

    /// Resolves and compiles authorized, relevant knowledge documents deterministically under budget.
    pub fn resolve(
        &self,
        params: &KnowledgeResolveParams,
        git: Option<&HermeticGit>,
    ) -> Result<KnowledgeResolveResult, ProtocolError> {
        self.resolve_with_auth(params, git, RemoteGitAuth::default)
    }

    /// Resolves and compiles authorized knowledge documents using lazily resolved remote credentials.
    pub fn resolve_with_auth(
        &self,
        params: &KnowledgeResolveParams,
        git: Option<&HermeticGit>,
        auth_fn: impl FnOnce() -> RemoteGitAuth,
    ) -> Result<KnowledgeResolveResult, ProtocolError> {
        let project_id = params.project_id.as_deref().unwrap_or("default");
        let budget = params
            .budget_bytes
            .unwrap_or(DEFAULT_KNOWLEDGE_INJECT_BUDGET);
        let (all_docs, pins) = self.load_all_documents(git, auth_fn)?;
        let compiled = compile_knowledge(
            &all_docs,
            project_id,
            &params.actor_groups,
            &params.attributes,
            budget,
        )
        .map_err(knowledge_err)?;
        Ok(KnowledgeResolveResult { compiled, pins })
    }

    /// Compiles knowledge and writes `knowledge.md` into `ro_dir` (e.g. `runs/<run>/ro`).
    pub fn materialize_for_run(
        &self,
        ro_dir: &Path,
        params: &KnowledgeResolveParams,
        git: Option<&HermeticGit>,
    ) -> Result<KnowledgeResolveResult, ProtocolError> {
        self.materialize_for_run_with_auth(ro_dir, params, git, RemoteGitAuth::default)
    }

    /// Compiles knowledge using lazily resolved remote git credentials and writes `knowledge.md` into `ro_dir`.
    pub fn materialize_for_run_with_auth(
        &self,
        ro_dir: &Path,
        params: &KnowledgeResolveParams,
        git: Option<&HermeticGit>,
        auth_fn: impl FnOnce() -> RemoteGitAuth,
    ) -> Result<KnowledgeResolveResult, ProtocolError> {
        let resolved = self.resolve_with_auth(params, git, auth_fn)?;
        std::fs::create_dir_all(ro_dir).map_err(io_err)?;
        std::fs::write(ro_dir.join("knowledge.md"), &resolved.compiled.markdown).map_err(io_err)?;
        Ok(resolved)
    }

    /// Executes RBAC-enforced deterministic keyword search across mounted sources.
    pub fn search(
        &self,
        params: &KnowledgeSearchParams,
        git: Option<&HermeticGit>,
    ) -> Result<KnowledgeSearchResult, ProtocolError> {
        self.search_with_auth(params, git, RemoteGitAuth::default)
    }

    /// Executes RBAC-enforced keyword search using lazily resolved remote credentials.
    pub fn search_with_auth(
        &self,
        params: &KnowledgeSearchParams,
        git: Option<&HermeticGit>,
        auth_fn: impl FnOnce() -> RemoteGitAuth,
    ) -> Result<KnowledgeSearchResult, ProtocolError> {
        let project_id = params.project_id.as_deref().unwrap_or("default");
        let limit = params.limit.unwrap_or(DEFAULT_SEARCH_LIMIT).max(1);
        let tokens: Vec<String> = params
            .query
            .split_whitespace()
            .map(|t| t.to_ascii_lowercase())
            .filter(|t| !t.is_empty())
            .collect();

        let (all_docs, pins) = self.load_all_documents(git, auth_fn)?;
        let pin_map: BTreeMap<&str, Option<&str>> = pins
            .iter()
            .map(|p| (p.source_id.as_str(), p.pinned_sha.as_deref()))
            .collect();

        let mut scored: Vec<KnowledgeSearchHit> = Vec::new();
        for doc in &all_docs {
            if let Some(ref wanted) = params.source_id {
                if doc.source_id != *wanted {
                    continue;
                }
            }
            if !is_document_authorized(doc, project_id, &params.actor_groups) {
                continue;
            }
            let hay_path = doc.path.to_ascii_lowercase();
            let hay_body = doc.content.to_ascii_lowercase();
            let mut score: u32 = 0;
            if tokens.is_empty() {
                score = 1;
            } else {
                for tok in &tokens {
                    if hay_path.contains(tok) {
                        score = score.saturating_add(5);
                    }
                    let hits = u32::try_from(hay_body.matches(tok.as_str()).count()).unwrap_or(100);
                    score = score.saturating_add(hits);
                }
            }
            if score == 0 {
                continue;
            }
            let snippet = build_snippet(&doc.content, &tokens);
            scored.push(KnowledgeSearchHit {
                source_id: doc.source_id.clone(),
                path: doc.path.clone(),
                precedence: doc.precedence,
                pinned_sha: pin_map
                    .get(doc.source_id.as_str())
                    .and_then(|s| s.map(str::to_string)),
                snippet,
                score,
            });
        }

        scored.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| b.precedence.cmp(&a.precedence))
                .then_with(|| a.source_id.cmp(&b.source_id))
                .then_with(|| a.path.cmp(&b.path))
        });
        scored.truncate(limit);
        Ok(KnowledgeSearchResult { hits: scored })
    }

    /// Reads an RBAC-authorized document slice using 1-based `start_line` and `max_lines`.
    pub fn get(
        &self,
        params: &KnowledgeGetParams,
        git: Option<&HermeticGit>,
    ) -> Result<KnowledgeGetResult, ProtocolError> {
        self.get_with_auth(params, git, RemoteGitAuth::default)
    }

    /// Reads an RBAC-authorized document slice using lazily resolved remote credentials.
    pub fn get_with_auth(
        &self,
        params: &KnowledgeGetParams,
        git: Option<&HermeticGit>,
        auth_fn: impl FnOnce() -> RemoteGitAuth,
    ) -> Result<KnowledgeGetResult, ProtocolError> {
        let project_id = params.project_id.as_deref().unwrap_or("default");
        let (all_docs, pins) = self.load_all_documents(git, auth_fn)?;
        let Some(doc) = all_docs
            .iter()
            .find(|d| d.source_id == params.source_id && d.path == params.path)
        else {
            return Err(ProtocolError::new(
                ErrorCode::NotFound,
                Some("knowledge_not_found"),
                format!(
                    "knowledge document `{}:{}` not found",
                    params.source_id, params.path
                ),
            ));
        };
        if !is_document_authorized(doc, project_id, &params.actor_groups) {
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("knowledge_forbidden"),
                format!(
                    "knowledge document `{}:{}` is not authorized for project `{project_id}`",
                    params.source_id, params.path
                ),
            ));
        }

        let lines = split_lines(&doc.content);
        let total_lines = lines.len();
        let start_line = params.start_line.unwrap_or(1).max(1);
        let max_lines = params.max_lines.unwrap_or(DEFAULT_READ_MAX_LINES).max(1);
        let start_idx = start_line.saturating_sub(1).min(total_lines);
        let end_idx = start_idx.saturating_add(max_lines).min(total_lines);
        let content = lines
            .get(start_idx..end_idx)
            .map(|slice| slice.join("\n"))
            .unwrap_or_default();
        let end_line = if end_idx == start_idx {
            start_line
        } else {
            end_idx
        };
        let pinned_sha = pins
            .iter()
            .find(|p| p.source_id == doc.source_id)
            .and_then(|p| p.pinned_sha.clone());

        Ok(KnowledgeGetResult {
            source_id: doc.source_id.clone(),
            path: doc.path.clone(),
            pinned_sha,
            start_line,
            end_line,
            total_lines,
            content,
        })
    }

    /// Returns current [`KnowledgePin`] provenance records for all mounted sources.
    pub fn current_pins(&self) -> Result<Vec<KnowledgePin>, ProtocolError> {
        let (_, pins) = self.load_all_documents(None, RemoteGitAuth::default)?;
        Ok(pins)
    }

    fn merged_specs(&self) -> Result<BTreeMap<String, KnowledgeSourceSpec>, ProtocolError> {
        let org = self.org_catalog.lock().map_err(|_| lock_err())?;
        let proj = self.project_sources.lock().map_err(|_| lock_err())?;
        merge_knowledge_sources(&org, &proj).map_err(knowledge_err)
    }

    fn load_all_documents(
        &self,
        git: Option<&HermeticGit>,
        auth_fn: impl FnOnce() -> RemoteGitAuth,
    ) -> Result<(Vec<KnowledgeDocument>, Vec<KnowledgePin>), ProtocolError> {
        let merged = self.merged_specs()?;
        let mut all_docs = Vec::new();
        let mut pins = Vec::new();
        let mut auth_provider = Some(auth_fn);
        let mut cached_auth: Option<RemoteGitAuth> = None;

        for (id, spec) in merged {
            if spec.kind == KnowledgeSourceKind::Rag {
                continue;
            }
            let (root, mut pinned_sha) = match spec.kind {
                KnowledgeSourceKind::Local => (self.resolve_local_root(&spec.location), None),
                KnowledgeSourceKind::Git => {
                    self.validate_git_location(&spec.location)?;
                    let mirror_dir = self.mirror_dir_for(&id);
                    if !mirror_dir.join(".git").exists() {
                        if let Some(g) = git {
                            let auth = cached_auth.get_or_insert_with(|| {
                                auth_provider
                                    .take()
                                    .map_or_else(RemoteGitAuth::default, |f| f())
                            });
                            let sha = g
                                .sync_knowledge_mirror_with_auth(
                                    &spec.location,
                                    spec.git_ref.as_deref(),
                                    &mirror_dir,
                                    auth,
                                )
                                .map_err(|e| {
                                    ProtocolError::new(
                                        ErrorCode::Internal,
                                        Some("knowledge_sync"),
                                        format!("failed to mirror git source `{id}`: {e}"),
                                    )
                                })?;
                            self.update_pinned_sha(&id, Some(sha.clone()));
                            (mirror_dir, Some(sha))
                        } else {
                            (mirror_dir, spec.pinned_sha.clone())
                        }
                    } else {
                        let sha = spec
                            .pinned_sha
                            .clone()
                            .or_else(|| git.and_then(|g| g.rev_parse(&mirror_dir, "HEAD").ok()));
                        (mirror_dir, sha)
                    }
                }
                KnowledgeSourceKind::Rag => continue,
            };

            let fp = pinned_sha
                .clone()
                .unwrap_or_else(|| yunta_blocking::run(|| dir_mtime_fingerprint(&root)));

            let cached_docs = {
                let cache = self.cache.lock().map_err(|_| lock_err())?;
                cache.get(&id).and_then(|entry| {
                    if entry.fingerprint == fp {
                        if pinned_sha.is_none() {
                            pinned_sha = entry.pinned_sha.clone();
                        }
                        Some(entry.docs.clone())
                    } else {
                        None
                    }
                })
            };

            let docs = match cached_docs {
                Some(d) => d,
                None => {
                    let scanned = if root.is_dir() {
                        scan_source_dir(&root, &spec)?
                    } else {
                        Vec::new()
                    };
                    if let Ok(mut cache) = self.cache.lock() {
                        cache.insert(
                            id.clone(),
                            CachedSourceDocs {
                                fingerprint: fp,
                                pinned_sha: pinned_sha.clone(),
                                docs: scanned.clone(),
                            },
                        );
                    }
                    scanned
                }
            };

            pins.push(KnowledgePin {
                source_id: id,
                kind: kind_label(spec.kind).to_string(),
                pinned_sha,
                doc_count: docs.len(),
            });
            all_docs.extend(docs);
        }

        Ok((all_docs, pins))
    }

    fn resolve_local_root(&self, location: &str) -> PathBuf {
        let p = PathBuf::from(location);
        if p.is_absolute() {
            p
        } else {
            self.project_root.join(p)
        }
    }

    fn mirror_dir_for(&self, source_id: &str) -> PathBuf {
        let safe: String = source_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        self.mirrors_root.join(safe)
    }

    fn update_pinned_sha(&self, source_id: &str, sha: Option<String>) {
        if let Ok(mut org) = self.org_catalog.lock() {
            if let Some(spec) = org.get_mut(source_id) {
                spec.pinned_sha = sha.clone();
            }
        }
        if let Ok(mut proj) = self.project_sources.lock() {
            if let Some(spec) = proj.get_mut(source_id) {
                spec.pinned_sha = sha;
            }
        }
    }

    fn invalidate_cache(&self) {
        if let Ok(mut c) = self.cache.lock() {
            c.clear();
        }
    }
}

fn scan_source_dir(
    root: &Path,
    spec: &KnowledgeSourceSpec,
) -> Result<Vec<KnowledgeDocument>, ProtocolError> {
    if !root.is_dir() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    yunta_blocking::run(|| walk_knowledge_dir(root, spec, &mut out))?;
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

fn walk_knowledge_dir(
    root: &Path,
    spec: &KnowledgeSourceSpec,
    out: &mut Vec<KnowledgeDocument>,
) -> Result<(), ProtocolError> {
    let root_meta = std::fs::symlink_metadata(root).map_err(io_err)?;
    if root_meta.file_type().is_symlink() {
        // Security boundary: symlinks inside knowledge sources are never followed.
        return Ok(());
    }

    let mut dir_meta: BTreeMap<PathBuf, KnowledgeMetadata> = BTreeMap::new();
    let mut it = walkdir::WalkDir::new(root)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter();
    while let Some(entry_res) = it.next() {
        let entry = match entry_res {
            Ok(e) => e,
            Err(err) => {
                if err.depth() == 0 {
                    return Err(ProtocolError::new(
                        ErrorCode::Internal,
                        Some("io"),
                        err.to_string(),
                    ));
                }
                continue;
            }
        };
        let path = entry.path();
        // Security boundary: symlinks inside knowledge sources are never followed.
        if entry.file_type().is_symlink() {
            continue;
        }
        if entry.depth() > 0 {
            let Some(name) = entry.file_name().to_str() else {
                if entry.file_type().is_dir() {
                    it.skip_current_dir();
                }
                continue;
            };
            if name == ".git" {
                if entry.file_type().is_dir() {
                    it.skip_current_dir();
                }
                continue;
            }
            if name == "_index.yaml" {
                continue;
            }
        }
        if entry.file_type().is_dir() {
            let parent_meta = path
                .parent()
                .and_then(|p| dir_meta.get(p))
                .cloned()
                .unwrap_or_default();
            let mut folder_meta = parent_meta;
            let index_path = path.join("_index.yaml");
            if let Ok(idx_meta) = std::fs::symlink_metadata(&index_path) {
                if !idx_meta.file_type().is_symlink() && idx_meta.is_file() {
                    let parsed = match std::fs::read_to_string(&index_path) {
                        Ok(raw) => parse_index_yaml(&raw),
                        Err(_) => KnowledgeMetadata {
                            mode: None,
                            visibility: KnowledgeVisibility::AllowedProjects,
                            allowed_projects: Vec::new(),
                            applies_when: BTreeMap::new(),
                            area: None,
                        },
                    };
                    folder_meta = merge_metadata(&folder_meta, &parsed);
                }
            }
            dir_meta.insert(path.to_path_buf(), folder_meta);
            continue;
        }
        if !entry.file_type().is_file() {
            continue;
        }
        let Ok(entry_meta) = entry.metadata() else {
            continue;
        };
        if entry_meta.len() > MAX_KNOWLEDGE_FILE_BYTES {
            continue;
        }
        if !is_text_knowledge_extension(path) {
            continue;
        }
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        // Security & quality boundary: reject binary files containing NUL bytes or non-UTF-8.
        if bytes.contains(&0) {
            continue;
        }
        let Ok(raw_text) = String::from_utf8(bytes) else {
            continue;
        };

        let folder_meta = path
            .parent()
            .and_then(|p| dir_meta.get(p))
            .cloned()
            .unwrap_or_default();
        let (fm, body) = parse_frontmatter(&raw_text);
        let merged_meta = merge_metadata(&folder_meta, &fm);
        let rel = path
            .strip_prefix(root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");

        out.push(KnowledgeDocument {
            source_id: spec.source_id.clone(),
            path: rel,
            precedence: spec.precedence,
            required: spec.required,
            mode: merged_meta.mode.unwrap_or(spec.mode),
            visibility: merged_meta.visibility,
            source_allowed_projects: spec.allowed_projects.clone(),
            source_allowed_groups: spec.allowed_groups.clone(),
            doc_allowed_projects: merged_meta.allowed_projects,
            applies_when: merged_meta.applies_when,
            sha256: sha256_hex(body.as_bytes()),
            content: body,
        });
    }

    Ok(())
}

fn merge_metadata(parent: &KnowledgeMetadata, child: &KnowledgeMetadata) -> KnowledgeMetadata {
    let mut applies_when = parent.applies_when.clone();
    for (k, v) in &child.applies_when {
        applies_when.insert(k.clone(), v.clone());
    }
    let (visibility, allowed_projects) = match (parent.visibility, child.visibility) {
        (KnowledgeVisibility::AllAuthorized, KnowledgeVisibility::AllAuthorized) => {
            (KnowledgeVisibility::AllAuthorized, Vec::new())
        }
        (KnowledgeVisibility::AllowedProjects, KnowledgeVisibility::AllAuthorized) => {
            if child.allowed_projects.is_empty() {
                (
                    KnowledgeVisibility::AllowedProjects,
                    parent.allowed_projects.clone(),
                )
            } else {
                (
                    KnowledgeVisibility::AllowedProjects,
                    narrow_allowed_projects(&parent.allowed_projects, &child.allowed_projects),
                )
            }
        }
        (KnowledgeVisibility::AllAuthorized, KnowledgeVisibility::AllowedProjects) => (
            KnowledgeVisibility::AllowedProjects,
            child.allowed_projects.clone(),
        ),
        (KnowledgeVisibility::AllowedProjects, KnowledgeVisibility::AllowedProjects) => (
            KnowledgeVisibility::AllowedProjects,
            narrow_allowed_projects(&parent.allowed_projects, &child.allowed_projects),
        ),
    };
    KnowledgeMetadata {
        mode: child.mode.or(parent.mode),
        visibility,
        allowed_projects,
        area: child.area.clone().or_else(|| parent.area.clone()),
        applies_when,
    }
}

fn narrow_allowed_projects(parent: &[String], child: &[String]) -> Vec<String> {
    use yunta_domain::knowledge::project_matches;

    if parent.is_empty() || child.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for c in child {
        if parent.iter().any(|p| project_matches(p, c)) && !out.contains(c) {
            out.push(c.clone());
        }
    }
    for p in parent {
        if child.iter().any(|c| project_matches(c, p)) && !out.contains(p) {
            out.push(p.clone());
        }
    }
    out
}

fn is_text_knowledge_extension(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    matches!(ext.as_deref(), Some("md" | "markdown" | "txt" | "rst"))
}

fn dir_mtime_fingerprint(root: &Path) -> String {
    let mut max_ns: u128 = 0;
    let mut count: u64 = 0;
    let mut total_size: u64 = 0;
    for entry in walkdir::WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| e.file_name() != ".git")
        .flatten()
    {
        if entry.file_type().is_symlink() {
            continue;
        }
        count = count.saturating_add(1);
        if let Ok(m) = entry.metadata() {
            total_size = total_size.saturating_add(m.len());
            if let Ok(modified) = m.modified() {
                if let Ok(d) = modified.duration_since(UNIX_EPOCH) {
                    max_ns = max_ns.max(d.as_nanos());
                }
            }
        }
    }
    format!("local:{count}:{total_size}:{max_ns}")
}

/// Validates a `kind: git` knowledge mirror URL against scheme injection (`ext::`, `file://`,
/// `http://`, leading `-` git options), local filesystem paths, and cloud metadata / SSRF targets
/// while permitting `https://`, `ssh://`, and validated SCP `user@host:path` locations.
pub fn validate_git_knowledge_url(location: &str) -> Result<(), ProtocolError> {
    let trimmed = location.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') || trimmed.chars().any(char::is_whitespace) {
        return Err(ProtocolError::new(
            ErrorCode::Forbidden,
            Some("knowledge_git_url_invalid"),
            format!("rejected unsafe git knowledge location `{trimmed}`"),
        ));
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("ext::") || lower.starts_with("file://") || lower.starts_with("http://") {
        return Err(ProtocolError::new(
            ErrorCode::Forbidden,
            Some("knowledge_git_scheme_forbidden"),
            format!(
                "git knowledge source `{trimmed}` must use `https://` or `ssh://` (not cleartext HTTP, `file://`, or `ext::`)"
            ),
        ));
    }
    if lower.starts_with("https://") || lower.starts_with("ssh://") {
        let parsed = url::Url::parse(trimmed).map_err(|e| {
            ProtocolError::invalid(
                "knowledge_git_url",
                format!("invalid git knowledge URL `{trimmed}`: {e}"),
            )
        })?;
        let Some(host) = parsed.host() else {
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("knowledge_git_url_invalid"),
                format!("git knowledge URL `{trimmed}` must include a host"),
            ));
        };
        match host {
            url::Host::Ipv4(v4) => validate_git_ip(trimmed, std::net::IpAddr::V4(v4))?,
            url::Host::Ipv6(v6) => validate_git_ip(trimmed, std::net::IpAddr::V6(v6))?,
            url::Host::Domain(dom) => validate_git_domain(trimmed, dom)?,
        }
        return Ok(());
    }
    // Permit SCP-style `user@host:path` only after validating `host` with the same SSRF rules.
    if !trimmed.contains("://") && !Path::new(trimmed).is_absolute() {
        if let Some((user, rest)) = trimmed.split_once('@') {
            if !user.is_empty() && !user.starts_with('-') {
                let host_and_path = if let Some(after_open) = rest.strip_prefix('[') {
                    after_open.split_once("]:")
                } else {
                    rest.split_once(':')
                };
                if let Some((host, path)) = host_and_path {
                    if !host.is_empty() && !host.starts_with('-') && !path.is_empty() {
                        if let Ok(ip) = host.parse::<std::net::IpAddr>() {
                            validate_git_ip(trimmed, ip)?;
                        } else {
                            validate_git_domain(trimmed, host)?;
                        }
                        return Ok(());
                    }
                }
            }
        }
    }
    Err(ProtocolError::new(
        ErrorCode::Forbidden,
        Some("knowledge_git_scheme_forbidden"),
        format!("git knowledge source `{trimmed}` must use `https://` or `ssh://`"),
    ))
}

fn validate_git_ip(trimmed: &str, ip: std::net::IpAddr) -> Result<(), ProtocolError> {
    if yunta_domain::network_address::is_cloud_metadata_ip(ip)
        || yunta_domain::network_address::is_non_global_ip(ip)
    {
        return Err(ProtocolError::new(
            ErrorCode::Forbidden,
            Some("knowledge_ssrf_blocked"),
            format!("git knowledge URL `{trimmed}` targets a blocked non-global IP"),
        ));
    }
    Ok(())
}

fn validate_git_domain(trimmed: &str, dom: &str) -> Result<(), ProtocolError> {
    let dom_low = dom.trim_end_matches('.').to_ascii_lowercase();
    if dom_low.is_empty()
        || dom_low == "localhost"
        || dom_low.ends_with(".localhost")
        || dom_low == "metadata.google.internal"
        || dom_low == "metadata.goog"
    {
        return Err(ProtocolError::new(
            ErrorCode::Forbidden,
            Some("knowledge_ssrf_blocked"),
            format!("git knowledge URL `{trimmed}` targets a blocked host `{dom}`"),
        ));
    }
    Ok(())
}

fn build_snippet(content: &str, tokens: &[String]) -> String {
    let first_match = content
        .lines()
        .find(|line| {
            let low = line.to_ascii_lowercase();
            !line.trim().is_empty() && tokens.iter().any(|t| low.contains(t.as_str()))
        })
        .or_else(|| content.lines().find(|l| !l.trim().is_empty()))
        .unwrap_or("");
    let trimmed = first_match.trim();
    if trimmed.len() <= MAX_SNIPPET_BYTES {
        trimmed.to_string()
    } else {
        let mut end = MAX_SNIPPET_BYTES;
        while end > 0 && !trimmed.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", trimmed.get(..end).unwrap_or(""))
    }
}

fn kind_label(kind: KnowledgeSourceKind) -> &'static str {
    match kind {
        KnowledgeSourceKind::Local => "local",
        KnowledgeSourceKind::Git => "git",
        KnowledgeSourceKind::Rag => "rag",
    }
}

fn knowledge_err(err: KnowledgeError) -> ProtocolError {
    let code = match err {
        KnowledgeError::CatalogHijack(_) | KnowledgeError::ReservedPrecedence { .. } => {
            ErrorCode::Forbidden
        }
        KnowledgeError::RequiredBudgetOverflow { .. } => ErrorCode::Invalid,
    };
    ProtocolError::new(code, Some("knowledge"), err.to_string())
}

fn io_err(err: std::io::Error) -> ProtocolError {
    ProtocolError::new(ErrorCode::Internal, Some("io"), err.to_string())
}

fn lock_err() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Internal,
        Some("lock"),
        "knowledge registry lock poisoned",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_metadata_preserves_fail_closed_child_and_narrows_allowed_projects() {
        let parent = KnowledgeMetadata {
            mode: None,
            visibility: KnowledgeVisibility::AllowedProjects,
            allowed_projects: vec!["acme/finance".into(), "acme/ops".into()],
            applies_when: BTreeMap::new(),
            area: None,
        };
        // Malformed / fail-closed child MUST stay denied (`allowed_projects: []`).
        let fail_closed_child = KnowledgeMetadata {
            mode: None,
            visibility: KnowledgeVisibility::AllowedProjects,
            allowed_projects: Vec::new(),
            applies_when: BTreeMap::new(),
            area: None,
        };
        let merged_closed = merge_metadata(&parent, &fail_closed_child);
        assert_eq!(
            merged_closed.visibility,
            KnowledgeVisibility::AllowedProjects
        );
        assert!(merged_closed.allowed_projects.is_empty());

        // Disjoint child cannot widen parent allowlist.
        let disjoint_child = KnowledgeMetadata {
            mode: None,
            visibility: KnowledgeVisibility::AllowedProjects,
            allowed_projects: vec!["acme/marketing".into()],
            applies_when: BTreeMap::new(),
            area: None,
        };
        let merged_disjoint = merge_metadata(&parent, &disjoint_child);
        assert_eq!(
            merged_disjoint.visibility,
            KnowledgeVisibility::AllowedProjects
        );
        assert!(merged_disjoint.allowed_projects.is_empty());

        // Narrowing subset succeeds.
        let subset_child = KnowledgeMetadata {
            mode: None,
            visibility: KnowledgeVisibility::AllowedProjects,
            allowed_projects: vec!["acme/finance".into()],
            applies_when: BTreeMap::new(),
            area: None,
        };
        let merged_subset = merge_metadata(&parent, &subset_child);
        assert_eq!(merged_subset.allowed_projects, vec!["acme/finance"]);

        // Wildcard parent (`acme/*`) narrowed by exact child (`acme/finance`) yields `acme/finance`.
        let wildcard_parent = KnowledgeMetadata {
            mode: None,
            visibility: KnowledgeVisibility::AllowedProjects,
            allowed_projects: vec!["acme/*".into()],
            applies_when: BTreeMap::new(),
            area: None,
        };
        let narrowed_exact = merge_metadata(&wildcard_parent, &subset_child);
        assert_eq!(narrowed_exact.allowed_projects, vec!["acme/finance"]);

        // Exact parent (`acme/finance`) resists wildcard child (`acme/*`) without widening.
        let wildcard_child = KnowledgeMetadata {
            mode: None,
            visibility: KnowledgeVisibility::AllowedProjects,
            allowed_projects: vec!["acme/*".into()],
            applies_when: BTreeMap::new(),
            area: None,
        };
        let resisted_wildcard = merge_metadata(&subset_child, &wildcard_child);
        assert_eq!(resisted_wildcard.allowed_projects, vec!["acme/finance"]);
    }
}
