//! Workflow discovery, revision hashing, compare-and-swap saving, static checking,
//! graph construction, and project initialization.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use sha2::{Digest as Sha2Digest, Sha256};
use yunta_domain::check::{check_workflow, CheckContext};
use yunta_domain::config::Config;
use yunta_domain::workflow::{parse_workflow, FailureRoute, NodeKind, ReadKind, Workflow};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::views::{
    ExpectedRevision, GraphEdgeView, GraphNodeView, ProjectInitView, WorkflowCheckView,
    WorkflowDiagnosticView, WorkflowGraphView, WorkflowInputView, WorkflowPlace,
    WorkflowSourceView, WorkflowSummaryView,
};
use yunta_sandbox::host_paths::HostPaths;

/// Maximum number of parsed workflow files retained in memory per [`WorkflowStore`].
const MAX_WORKFLOW_CACHE_ENTRIES: usize = 256;

/// Returns `true` when `path` directly contains a `.git` directory or git worktree/submodule file.
#[must_use]
pub fn is_git_toplevel(path: &Path) -> bool {
    std::fs::symlink_metadata(path.join(".git")).is_ok()
}

/// Resolves the canonical local project root for `cwd` by walking ancestors to the nearest
/// `.git` directory or worktree file, falling back to canonicalized `cwd` when outside git.
#[must_use]
pub fn resolve_local_project_root(cwd: &Path) -> PathBuf {
    let canonical = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    for ancestor in canonical.ancestors() {
        if is_git_toplevel(ancestor) {
            return ancestor.to_path_buf();
        }
    }
    canonical
}

/// Returns `true` when `project_root` is `/` or collides with the user's home directory
/// (`home`) or personal configuration root (`person_root`), preventing `project.init` from
/// silently writing project config into filesystem root or overwriting `~/.yunta/config.yaml`
/// (even when `$HOME/.git` exists for a dotfiles repository).
#[must_use]
pub fn is_unsafe_implicit_init_root(project_root: &Path, person_root: &Path, home: &Path) -> bool {
    let canonical_root =
        std::fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
    if canonical_root == Path::new("/") {
        return true;
    }
    if crate::engine::project_yunta_collides_with_person(&canonical_root, person_root) {
        return true;
    }
    std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf()) == canonical_root
}

/// Verifies that every existing path component from `base` through `rel_components`
/// is free of symlinks and resolves strictly inside canonical `base`.
///
/// Must run before reading, creating, writing, or deleting inside an untrusted
/// repository's `.yunta/` tree so committed symlinks cannot escape `project_root`.
pub fn ensure_no_symlink_escape_under(
    base: &Path,
    rel_components: &[&str],
) -> Result<PathBuf, ProtocolError> {
    let canon_base = std::fs::canonicalize(base).map_err(crate::engine::io_error_to_protocol)?;
    let mut cur = canon_base.clone();
    for seg in rel_components {
        if seg.is_empty()
            || *seg == "."
            || *seg == ".."
            || seg.contains('/')
            || seg.contains('\\')
            || seg.contains('\0')
        {
            return Err(ProtocolError::invalid(
                "path_escape",
                format!("invalid path segment `{seg}`"),
            ));
        }
        cur = cur.join(seg);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(ProtocolError::refused(
                        "path_symlink",
                        format!("path `{}` must not be a symlink", cur.display()),
                    ));
                }
                let canon_cur =
                    std::fs::canonicalize(&cur).map_err(crate::engine::io_error_to_protocol)?;
                if !canon_cur.starts_with(&canon_base) {
                    return Err(ProtocolError::refused(
                        "path_escape",
                        format!(
                            "path `{}` escapes `{}`",
                            cur.display(),
                            canon_base.display()
                        ),
                    ));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(crate::engine::io_error_to_protocol(err));
            }
        }
    }
    Ok(cur)
}

fn parse_lexical_relative_segments(base: &Path, rel: &str) -> Result<Vec<String>, ProtocolError> {
    let trimmed = rel.trim();
    if trimmed.is_empty()
        || trimmed.contains('\0')
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
    {
        return Err(ProtocolError::refused(
            "path_escape",
            format!("path `{rel}` must be relative to `{}`", base.display()),
        ));
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2
        && bytes.first().is_some_and(u8::is_ascii_alphabetic)
        && bytes.get(1) == Some(&b':')
    {
        return Err(ProtocolError::refused(
            "path_escape",
            format!("path `{rel}` must not include a drive prefix"),
        ));
    }
    let mut segments: Vec<String> = Vec::new();
    for comp in Path::new(trimmed).components() {
        match comp {
            std::path::Component::Normal(os) => {
                let Some(seg) = os.to_str() else {
                    return Err(ProtocolError::invalid(
                        "path_escape",
                        format!("path `{rel}` contains non-UTF-8 segment"),
                    ));
                };
                segments.push(seg.to_string());
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir
            | std::path::Component::RootDir
            | std::path::Component::Prefix(_) => {
                return Err(ProtocolError::refused(
                    "path_escape",
                    format!("path `{rel}` escapes `{}`", base.display()),
                ));
            }
        }
    }
    if segments.is_empty() {
        return Err(ProtocolError::invalid(
            "path_escape",
            format!("path `{rel}` resolves to directory root"),
        ));
    }
    Ok(segments)
}

/// Validates that `rel` is a strictly relative path (no leading `/`, `\`, Windows drive
/// prefix, `..`, or NUL bytes) and joins it under `base` while permitting symlinks for
/// trusted personal workflows.
pub fn resolve_lexical_relative_path(base: &Path, rel: &str) -> Result<PathBuf, ProtocolError> {
    let segments = parse_lexical_relative_segments(base, rel)?;
    let mut cur = base.to_path_buf();
    for seg in segments {
        cur.push(seg);
    }
    Ok(cur)
}

/// Validates that `rel` is a strictly relative path (no leading `/`, `\`, Windows drive
/// prefix, `..`, or NUL bytes) and verifies every path component from `base` downward
/// contains zero symlinks and resolves inside canonical `base`.
pub fn ensure_no_symlink_escape_relpath(base: &Path, rel: &str) -> Result<PathBuf, ProtocolError> {
    let segments = parse_lexical_relative_segments(base, rel)?;
    let refs: Vec<&str> = segments.iter().map(String::as_str).collect();
    ensure_no_symlink_escape_under(base, &refs)
}

/// Hard upper bound (16 MiB) on text files read by [`read_confined_text_file`] to prevent
/// hostile repositories from triggering unbounded daemon memory allocation.
pub(crate) const MAX_CONFINED_TEXT_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// Opens the regular file `rel` leads to inside `base`, following no link: neither one that is
/// there nor one an agent puts there while this looks.
pub(crate) fn open_confined_regular_file(
    base: &Path,
    rel: &str,
) -> Result<std::fs::File, ProtocolError> {
    let segments = parse_lexical_relative_segments(base, rel)?;
    let names: Vec<&str> = segments.iter().map(String::as_str).collect();
    ensure_no_symlink_escape_under(base, &names)?;
    let file = open_name_by_name(base, &names).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ProtocolError::not_found("file", rel)
        } else {
            #[cfg(unix)]
            if e.raw_os_error() == Some(nix::libc::ELOOP) {
                return ProtocolError::refused(
                    "path_symlink",
                    format!("cannot open `{rel}` through a symbolic link"),
                );
            }
            crate::engine::io_error_to_protocol(e)
        }
    })?;
    let meta = file
        .metadata()
        .map_err(crate::engine::io_error_to_protocol)?;
    if !meta.is_file() {
        return Err(ProtocolError::not_found("file", rel));
    }
    Ok(file)
}

/// Each of `names` is opened in the directory opened before it, so a directory swapped for a link
/// after it was checked leads nowhere.
#[cfg(unix)]
fn open_name_by_name(base: &Path, names: &[&str]) -> std::io::Result<std::fs::File> {
    use nix::fcntl::{open, openat, OFlag};
    use nix::sys::stat::Mode;

    let Some((file, directories)) = names.split_last() else {
        return Err(std::io::ErrorKind::NotFound.into());
    };
    let directory = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    let mut at = open(base, directory, Mode::empty())?;
    for name in directories {
        at = openat(&at, *name, directory | OFlag::O_NOFOLLOW, Mode::empty())?;
    }
    // A FIFO would keep whoever opens it waiting for a writer.
    let regular = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    Ok(openat(&at, *file, regular, Mode::empty())?.into())
}

#[cfg(not(unix))]
fn open_name_by_name(base: &Path, names: &[&str]) -> std::io::Result<std::fs::File> {
    std::fs::File::open(
        names
            .iter()
            .fold(base.to_path_buf(), |at, name| at.join(name)),
    )
}

/// Safely reads a UTF-8 text file located at relative path `rel` strictly inside `base`,
/// rejecting absolute paths, `..`, oversized files, and any symlink component, and opening
/// with `O_NOFOLLOW | O_NONBLOCK` on Unix to close final-component symlink and FIFO races.
pub fn read_confined_text_file(base: &Path, rel: &str) -> Result<String, ProtocolError> {
    read_confined_text_file_bounded(base, rel, MAX_CONFINED_TEXT_FILE_BYTES)
}

pub(crate) fn read_confined_text_file_bounded(
    base: &Path,
    rel: &str,
    max_bytes: u64,
) -> Result<String, ProtocolError> {
    use std::io::Read as _;

    let file = open_confined_regular_file(base, rel)?;
    let mut buf = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(crate::engine::io_error_to_protocol)?;
    if u64::try_from(buf.len()).unwrap_or(u64::MAX) > max_bytes {
        return Err(ProtocolError::refused(
            "file_too_large",
            format!("file `{rel}` exceeds the {max_bytes}-byte limit"),
        ));
    }
    String::from_utf8(buf)
        .map_err(|_| ProtocolError::invalid("utf8", format!("file `{rel}` is not valid UTF-8")))
}

/// Safely reads up to `max_bytes` of a confined file without rejecting oversized inputs so
/// audits such as silencer detection still inspect the leading prefix of large new files.
pub(crate) fn read_confined_text_file_prefix(
    base: &Path,
    rel: &str,
    max_bytes: u64,
) -> Result<String, ProtocolError> {
    use std::io::Read as _;

    let file = open_confined_regular_file(base, rel)?;
    let mut buf = Vec::new();
    file.take(max_bytes)
        .read_to_end(&mut buf)
        .map_err(crate::engine::io_error_to_protocol)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

struct CachedWorkflow {
    raw: Vec<u8>,
    source: String,
    revision: String,
    inputs: Vec<WorkflowInputView>,
    gates: BTreeMap<String, Vec<String>>,
    workflow: Workflow,
}

/// Manages reading, checking, and compare-and-swap saving of workflow YAML files
/// across project and person layers.
pub struct WorkflowStore {
    project_root: PathBuf,
    person_root: PathBuf,
    write_lock: Mutex<()>,
    parse_cache: Mutex<BTreeMap<PathBuf, CachedWorkflow>>,
}

impl WorkflowStore {
    /// Creates a workflow store rooted at `project_root` (`.yunta/workflows/`)
    /// and `person_root` (`~/.yunta/workflows/`).
    pub fn new(project_root: PathBuf, person_root: PathBuf) -> Self {
        Self {
            project_root,
            person_root,
            write_lock: Mutex::new(()),
            parse_cache: Mutex::new(BTreeMap::new()),
        }
    }

    /// Initializes `.yunta/workflows/` and `.yunta/config.yaml` in `project_root`,
    /// probing installed local providers and project test toolchains. Detected
    /// providers supply starter profiles so later owner assignments still apply.
    ///
    /// When `dry_run` is `true`, performs zero disk writes (skips directory creation and
    /// writing `.yunta/config.yaml`) and returns the full preview [`ProjectInitView`].
    ///
    /// `host_paths` is the account the daemon runs as: its home is never a project, its `PATH`
    /// finds the installed providers, and the toolchains under its home become `read.allow`.
    pub fn init_project(
        &self,
        force: bool,
        dry_run: bool,
        host_paths: &HostPaths,
    ) -> Result<ProjectInitView, ProtocolError> {
        if is_unsafe_implicit_init_root(&self.project_root, &self.person_root, &host_paths.home) {
            return Err(ProtocolError::refused(
                "unsafe_project_root",
                format!(
                    "refusing to initialize a project at `{}`; move into a git repository directory instead of `/` or your home directory",
                    self.project_root.display()
                ),
            ));
        }
        let detected_providers =
            probe_installed_providers(&host_paths.path_var, &self.project_root);
        let primary_provider = detected_providers.first().cloned().unwrap_or_else(|| {
            yunta_domain::config::KnownCli::DEFAULT
                .profile()
                .id
                .to_string()
        });
        let secondary_provider = detected_providers.get(1).cloned();
        let reviewer_alt_provider = secondary_provider.as_deref().unwrap_or(&primary_provider);
        let test_command = detect_project_test_command(&self.project_root);
        let test_paths = detect_project_test_paths(&self.project_root);
        let read_allow = detect_toolchain_read_allow(&host_paths.home);
        let config_yaml = render_starter_config(
            &primary_provider,
            reviewer_alt_provider,
            &test_command,
            &test_paths,
            &read_allow,
        );

        let wrote_config = if dry_run {
            false
        } else {
            let wf_dir =
                ensure_no_symlink_escape_under(&self.project_root, &[".yunta", "workflows"])?;
            let cfg_path =
                ensure_no_symlink_escape_under(&self.project_root, &[".yunta", "config.yaml"])?;
            std::fs::create_dir_all(&wf_dir).map_err(|e| {
                ProtocolError::new(
                    ErrorCode::Internal,
                    Some("io"),
                    format!("cannot create `.yunta/workflows`: {e}"),
                )
            })?;
            if !cfg_path.exists() || force {
                std::fs::write(&cfg_path, &config_yaml).map_err(|e| {
                    ProtocolError::new(
                        ErrorCode::Internal,
                        Some("io"),
                        format!("cannot write `.yunta/config.yaml`: {e}"),
                    )
                })?;
                true
            } else {
                false
            }
        };

        Ok(ProjectInitView {
            ok: true,
            dry_run,
            wrote_config,
            project_root: self.project_root.display().to_string(),
            primary_provider,
            secondary_provider,
            detected_providers,
            test_command,
            read_allow,
            config_yaml,
            starter_pack: None,
            detail: None,
        })
    }

    /// Lists all workflows discovered across project workflows, personal workflows,
    /// and installed packs (project `.yunta/packs`, repository `packs/`, and `~/.yunta/packs`).
    pub fn list(&self) -> Result<Vec<WorkflowSummaryView>, ProtocolError> {
        self.list_scoped(true)
    }

    /// Lists workflows across project workflows and packs, skipping `~/.yunta/workflows`
    /// and `~/.yunta/packs` without reading them when `allow_person` is `false`.
    pub fn list_scoped(
        &self,
        allow_person: bool,
    ) -> Result<Vec<WorkflowSummaryView>, ProtocolError> {
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();

        let mut roots = Vec::new();
        if let Ok(proj_wf_dir) =
            ensure_no_symlink_escape_under(&self.project_root, &[".yunta", "workflows"])
        {
            roots.push((proj_wf_dir, WorkflowPlace::Project));
        }
        if allow_person {
            roots.push((self.person_root.join("workflows"), WorkflowPlace::Person));
        }

        for (dir, place) in roots {
            if !dir.is_dir() {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
            paths.sort();
            for path in paths {
                if place == WorkflowPlace::Project
                    && std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink())
                {
                    continue;
                }
                if !path.is_file() || path.extension().and_then(|e| e.to_str()) != Some("yaml") {
                    continue;
                }
                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                if seen.contains(stem) {
                    continue;
                }
                if let Ok(source) = std::fs::read_to_string(&path) {
                    if let Ok(wf) = parse_workflow(&source) {
                        seen.insert(stem.to_string());
                        let place = place.clone();
                        out.push(WorkflowSummaryView::of(stem.to_string(), place, &wf));
                    }
                }
            }
        }

        for (place, pack_dir, publisher) in self.pack_dirs(allow_person) {
            let Ok(wf_dir) = ensure_no_symlink_escape_under(&pack_dir, &["workflows"]) else {
                continue;
            };
            if !wf_dir.is_dir() {
                continue;
            }
            let Ok(wf_entries) = std::fs::read_dir(&wf_dir) else {
                continue;
            };
            let mut wf_paths: Vec<PathBuf> = wf_entries.flatten().map(|e| e.path()).collect();
            wf_paths.sort();
            for path in wf_paths {
                if std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
                    continue;
                }
                if !path.is_file() || path.extension().and_then(|e| e.to_str()) != Some("yaml") {
                    continue;
                }
                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                let qualified = format!("{publisher}/{stem}");
                if seen.contains(&qualified) {
                    continue;
                }
                if let Ok(source) = std::fs::read_to_string(&path) {
                    if let Ok(wf) = parse_workflow(&source) {
                        seen.insert(qualified.clone());
                        out.push(WorkflowSummaryView::of(qualified, place.clone(), &wf));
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
        let filename = format!("{name}.yaml");
        match place {
            WorkflowPlace::Project => {
                if self.project_root.exists() {
                    ensure_no_symlink_escape_under(
                        &self.project_root,
                        &[".yunta", "workflows", &filename],
                    )
                } else {
                    Ok(self.project_root.join(".yunta/workflows").join(filename))
                }
            }
            WorkflowPlace::Person => Ok(self.person_root.join("workflows").join(filename)),
            WorkflowPlace::OtherProject { project } => Err(ProtocolError::refused(
                "other_project_unavailable",
                format!("project `{project}` is not registered in this local daemon"),
            )),
        }
    }

    /// Resolves the `(place, file_path)` on disk for workflow `name`.
    pub fn resolve_path(
        &self,
        name: &str,
        place: Option<WorkflowPlace>,
    ) -> Result<(WorkflowPlace, PathBuf), ProtocolError> {
        self.resolve_path_scoped(name, place, true)
    }

    /// Resolves the `(place, file_path)` on disk for workflow `name`, excluding host
    /// `WorkflowPlace::Person` workflows and `~/.yunta/packs` when `allow_person` is `false`.
    pub fn resolve_path_scoped(
        &self,
        name: &str,
        place: Option<WorkflowPlace>,
        allow_person: bool,
    ) -> Result<(WorkflowPlace, PathBuf), ProtocolError> {
        if let Some(p) = place {
            if !allow_person && p == WorkflowPlace::Person {
                return Err(ProtocolError::refused(
                    "remote_person_workflow_forbidden",
                    "remote servers have no personal workflow layer",
                ));
            }
            let path = self.path_for(name, &p)?;
            if !path.is_file() {
                return Err(ProtocolError::not_found("workflow", name));
            }
            Ok((p, path))
        } else if name.contains('/') {
            validate_qualified_workflow_name(name)?;
            if let Some((pack_place, pack_path)) = self.find_in_packs_scoped(name, allow_person) {
                Ok((pack_place, pack_path))
            } else {
                Err(ProtocolError::not_found("workflow", name))
            }
        } else {
            let proj = self.path_for(name, &WorkflowPlace::Project)?;
            if proj.is_file() {
                Ok((WorkflowPlace::Project, proj))
            } else {
                if allow_person {
                    let person = self.path_for(name, &WorkflowPlace::Person)?;
                    if person.is_file() {
                        return Ok((WorkflowPlace::Person, person));
                    }
                }
                if let Some((pack_place, pack_path)) = self.find_in_packs_scoped(name, allow_person)
                {
                    Ok((pack_place, pack_path))
                } else {
                    Err(ProtocolError::not_found("workflow", name))
                }
            }
        }
    }

    /// Returns the base directory against which `prompt: { file: ... }` paths resolve
    /// for a workflow stored at `workflow_path`.
    pub fn prompt_base_dir(workflow_path: &Path) -> PathBuf {
        if let Some(parent) = workflow_path.parent() {
            if parent.file_name().and_then(|s| s.to_str()) == Some("workflows") {
                if let Some(grand) = parent.parent() {
                    return grand.to_path_buf();
                }
            }
            return parent.to_path_buf();
        }
        PathBuf::from(".")
    }

    /// Builds a [`CheckContext`] populated lazily for the references present in `wf`:
    /// `known_workflows` is scanned only when `wf` contains `call` nodes, and
    /// `known_prompt_files` checks only the concrete `prompt: { file: ... }` paths `wf` names.
    pub fn build_check_context(
        &self,
        wf: &Workflow,
        workflow_path: Option<&Path>,
        profile: yunta_domain::check::CheckProfile,
    ) -> CheckContext {
        self.build_check_context_scoped(wf, workflow_path, profile, true)
    }

    /// Variant of [`Self::build_check_context`] that excludes host `WorkflowPlace::Person`
    /// workflows and `~/.yunta/packs` from `known_workflows` when `allow_person` is `false`.
    pub fn build_check_context_scoped(
        &self,
        wf: &Workflow,
        workflow_path: Option<&Path>,
        profile: yunta_domain::check::CheckProfile,
        allow_person: bool,
    ) -> CheckContext {
        self.build_check_context_for_workflow(
            wf,
            None,
            workflow_path,
            profile,
            allow_person,
            yunta_domain::config::LimitsConfig::default().call_depth,
        )
    }

    /// Variant of [`Self::build_check_context_scoped`] that records `workflow_name` (or infers it
    /// from `workflow_path`) and preloads transitively called sub-workflows up to `max_call_depth`.
    pub fn build_check_context_for_workflow(
        &self,
        wf: &Workflow,
        workflow_name: Option<&str>,
        workflow_path: Option<&Path>,
        profile: yunta_domain::check::CheckProfile,
        allow_person: bool,
        max_call_depth: u32,
    ) -> CheckContext {
        self.build_check_context_for_workflow_at_depth(
            wf,
            workflow_name,
            workflow_path,
            profile,
            allow_person,
            0,
            max_call_depth,
        )
    }

    /// Variant of [`Self::build_check_context_for_workflow`] starting at `start_depth` for nested
    /// call rehydration or execution, bounding transitive discovery by `max_call_depth`.
    #[allow(clippy::too_many_arguments)]
    pub fn build_check_context_for_workflow_at_depth(
        &self,
        wf: &Workflow,
        workflow_name: Option<&str>,
        workflow_path: Option<&Path>,
        profile: yunta_domain::check::CheckProfile,
        allow_person: bool,
        start_depth: u32,
        max_call_depth: u32,
    ) -> CheckContext {
        let mut has_call = false;
        for node in wf.nodes.values() {
            if matches!(&node.kind, NodeKind::Call(_)) {
                has_call = true;
                break;
            }
        }

        let current_workflow = workflow_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .or_else(|| {
                workflow_path.and_then(|p| self.infer_workflow_name_from_path(p, allow_person))
            });

        let mut known_workflows = BTreeSet::new();
        if has_call {
            self.collect_known_workflows_into(allow_person, &mut known_workflows);
        }

        let (known_prompt_files, prompt_file_contents) =
            self.collect_prompt_files_for_workflow(wf, workflow_path, allow_person);

        let mut ctx = CheckContext {
            profile,
            known_workflows,
            known_workflows_authoritative: has_call,
            known_prompt_files,
            prompt_file_contents,
            call_depth: start_depth,
            current_workflow,
            call_stack: Vec::new(),
            called_workflows: BTreeMap::new(),
            called_revisions: BTreeMap::new(),
            called_workflow_prompts: BTreeMap::new(),
            called_workflow_errors: BTreeMap::new(),
            call_path_prefix: None,
            agent_profile_overrides: BTreeMap::new(),
            called_workflows_by_path: BTreeMap::new(),
            called_workflow_prompts_by_path: BTreeMap::new(),
        };
        if has_call {
            self.discover_called_workflows_into(
                &[(wf, start_depth)],
                max_call_depth,
                allow_person,
                &mut ctx,
            );
        }
        ctx
    }

    fn collect_known_workflows_into(
        &self,
        allow_person: bool,
        known_workflows: &mut BTreeSet<String>,
    ) {
        let mut dirs = Vec::new();
        if let Ok(proj_wf_dir) =
            ensure_no_symlink_escape_under(&self.project_root, &[".yunta", "workflows"])
        {
            dirs.push((proj_wf_dir, true));
        }
        if allow_person {
            dirs.push((self.person_root.join("workflows"), false));
        }
        for (dir, is_project) in dirs {
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if is_project
                        && std::fs::symlink_metadata(&path)
                            .is_ok_and(|m| m.file_type().is_symlink())
                    {
                        continue;
                    }
                    if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("yaml") {
                        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                            known_workflows.insert(stem.to_string());
                        }
                    }
                }
            }
        }
        for (_place, pack_dir, publisher) in self.pack_dirs(allow_person) {
            let Ok(wf_dir) = ensure_no_symlink_escape_under(&pack_dir, &["workflows"]) else {
                continue;
            };
            if let Ok(entries) = std::fs::read_dir(&wf_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
                        continue;
                    }
                    if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("yaml") {
                        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                            known_workflows.insert(format!("{publisher}/{stem}"));
                        }
                    }
                }
            }
        }
    }

    /// Breadth-first discovers unentered transitive `kind: call` targets from `seed_wfs` into
    /// `ctx` up to `max_call_depth`, skipping workflows already populated or exceeding the depth cap.
    pub(crate) fn discover_called_workflows_into(
        &self,
        seed_wfs: &[(&Workflow, u32)],
        max_call_depth: u32,
        allow_person: bool,
        ctx: &mut CheckContext,
    ) {
        if !ctx.known_workflows_authoritative {
            self.collect_known_workflows_into(allow_person, &mut ctx.known_workflows);
            ctx.known_workflows_authoritative = true;
        }
        let mut queue: std::collections::VecDeque<(String, u32)> =
            std::collections::VecDeque::new();
        let mut best_depth: BTreeMap<String, u32> = BTreeMap::new();
        let enqueue = |target: String,
                       next_depth: u32,
                       queue: &mut std::collections::VecDeque<(String, u32)>,
                       best_depth: &mut BTreeMap<String, u32>| {
            if next_depth > max_call_depth {
                return;
            }
            if best_depth
                .get(&target)
                .is_some_and(|&seen_depth| seen_depth <= next_depth)
            {
                return;
            }
            best_depth.insert(target.clone(), next_depth);
            queue.push_back((target, next_depth));
        };
        for &(wf, seed_depth) in seed_wfs {
            let next_depth = seed_depth.saturating_add(1);
            if next_depth > max_call_depth {
                continue;
            }
            for node in wf.nodes.values() {
                if let NodeKind::Call(c) = &node.kind {
                    enqueue(
                        c.workflow.as_str().to_string(),
                        next_depth,
                        &mut queue,
                        &mut best_depth,
                    );
                }
            }
        }
        while let Some((target, depth)) = queue.pop_front() {
            if best_depth
                .get(&target)
                .is_some_and(|&seen_depth| seen_depth < depth)
            {
                continue;
            }
            if !ctx.known_workflows.contains(&target) {
                continue;
            }
            let next_depth = depth.saturating_add(1);
            if let Some(existing) = ctx.called_workflows.get(&target) {
                if next_depth <= max_call_depth {
                    for node in existing.nodes.values() {
                        if let NodeKind::Call(c) = &node.kind {
                            enqueue(
                                c.workflow.as_str().to_string(),
                                next_depth,
                                &mut queue,
                                &mut best_depth,
                            );
                        }
                    }
                }
                continue;
            }
            if ctx.called_workflow_errors.contains_key(&target) {
                continue;
            }
            match self.get_with_path_scoped(&target, None, allow_person) {
                Ok((view, sub_wf, sub_path)) => {
                    ctx.called_revisions.insert(target.clone(), view.revision);
                    if next_depth <= max_call_depth {
                        for node in sub_wf.nodes.values() {
                            if let NodeKind::Call(c) = &node.kind {
                                enqueue(
                                    c.workflow.as_str().to_string(),
                                    next_depth,
                                    &mut queue,
                                    &mut best_depth,
                                );
                            }
                        }
                    }
                    let sub_prompts = self.collect_prompt_files_for_workflow(
                        &sub_wf,
                        Some(&sub_path),
                        allow_person,
                    );
                    ctx.called_workflow_prompts
                        .insert(target.clone(), sub_prompts);
                    ctx.called_workflows.insert(target, sub_wf);
                }
                Err(err) => {
                    ctx.called_workflow_errors
                        .insert(target, err.into_inner().problem);
                }
            }
        }
    }

    fn infer_workflow_name_from_path(&self, wf_path: &Path, allow_person: bool) -> Option<String> {
        let stem = wf_path.file_stem()?.to_str()?;
        for (_place, pack_dir, publisher) in self.pack_dirs(allow_person) {
            if let Ok(wf_dir) = ensure_no_symlink_escape_under(&pack_dir, &["workflows"]) {
                if wf_path.parent() == Some(wf_dir.as_path()) {
                    return Some(format!("{publisher}/{stem}"));
                }
            }
        }
        Some(stem.to_string())
    }

    fn collect_prompt_files_for_workflow(
        &self,
        wf: &Workflow,
        workflow_path: Option<&Path>,
        allow_person: bool,
    ) -> (Option<BTreeSet<String>>, BTreeMap<String, String>) {
        let mut referenced_prompts: Vec<&str> = Vec::new();
        for node in wf.nodes.values() {
            match &node.kind {
                NodeKind::Agent(a) => {
                    if let Some((_, yunta_domain::workflow::PromptSource::File(p))) = &a.prompt {
                        referenced_prompts.push(p.as_str());
                    }
                }
                NodeKind::Tasks(t) => {
                    if let Some((_, yunta_domain::workflow::PromptSource::File(p))) = &t.prompt {
                        referenced_prompts.push(p.as_str());
                    }
                }
                _ => {}
            }
        }

        /// Maximum prompt file size read during static `${...}` template validation (1 MiB).
        const MAX_CHECK_PROMPT_BYTES: u64 = 1024 * 1024;
        let mut prompt_file_contents = BTreeMap::new();
        let known_prompt_files = if referenced_prompts.is_empty() {
            None
        } else {
            workflow_path.map(|wf_path| {
                let mut found = BTreeSet::new();
                let base = Self::prompt_base_dir(wf_path);
                let is_person_workflow = allow_person && wf_path.starts_with(&self.person_root);
                let proj_yunta =
                    ensure_no_symlink_escape_under(&self.project_root, &[".yunta"]).ok();
                for rel in referenced_prompts {
                    let norm = rel.trim().trim_start_matches("./");
                    if norm.is_empty() {
                        continue;
                    }
                    let base_path = if is_person_workflow {
                        resolve_lexical_relative_path(&base, norm)
                            .ok()
                            .filter(|p| p.is_file())
                    } else {
                        ensure_no_symlink_escape_relpath(&base, norm)
                            .ok()
                            .filter(|p| p.is_file())
                    };
                    let resolved = base_path.or_else(|| {
                        proj_yunta.as_ref().and_then(|py| {
                            (py != &base)
                                .then(|| {
                                    ensure_no_symlink_escape_relpath(py, norm)
                                        .ok()
                                        .filter(|p| p.is_file())
                                })
                                .flatten()
                        })
                    });
                    if let Some(prompt_path) = resolved {
                        found.insert(rel.to_string());
                        if std::fs::metadata(&prompt_path)
                            .is_ok_and(|m| m.len() <= MAX_CHECK_PROMPT_BYTES)
                        {
                            if let Ok(content) = std::fs::read_to_string(&prompt_path) {
                                prompt_file_contents.insert(rel.to_string(), content);
                            }
                        }
                    }
                }
                found
            })
        };
        (known_prompt_files, prompt_file_contents)
    }

    /// Reads workflow `name` from `place` (or project-first, then person layer, then bundled packs),
    /// returning the view, parsed workflow, and resolved path in one pass.
    pub fn get_with_path(
        &self,
        name: &str,
        place: Option<WorkflowPlace>,
    ) -> Result<(WorkflowSourceView, Workflow, PathBuf), ProtocolError> {
        self.get_with_path_scoped(name, place, true)
    }

    /// Reads workflow `name` from `place`, excluding host `WorkflowPlace::Person` workflows and
    /// person-installed packs when `allow_person` is `false`.
    pub fn get_with_path_scoped(
        &self,
        name: &str,
        place: Option<WorkflowPlace>,
        allow_person: bool,
    ) -> Result<(WorkflowSourceView, Workflow, PathBuf), ProtocolError> {
        let (chosen_place, path) = self.resolve_path_scoped(name, place, allow_person)?;

        let bytes = std::fs::read(&path).map_err(|_| ProtocolError::not_found("workflow", name))?;
        let mut cache_guard = self.parse_cache.lock().ok();
        if let Some(entry) = cache_guard.as_ref().and_then(|c| c.get(&path)) {
            if entry.raw == bytes {
                let view = WorkflowSourceView {
                    name: name.to_string(),
                    place: chosen_place,
                    source: entry.source.clone(),
                    revision: entry.revision.clone(),
                    inputs: entry.inputs.clone(),
                    gates: entry.gates.clone(),
                };
                return Ok((view, entry.workflow.clone(), path));
            }
        }
        let revision = sha256_hex(&bytes);
        let source = String::from_utf8(bytes.clone()).map_err(|e| {
            ProtocolError::invalid("utf8", format!("workflow file must be UTF-8: {e}"))
        })?;
        let wf = parse_workflow(&source).map_err(crate::engine::yaml_error_to_protocol)?;

        let inputs = WorkflowInputView::declared(&wf);
        let mut gates: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (nid, node) in &wf.nodes {
            if let NodeKind::Gate(g) = &node.kind {
                gates.insert(
                    nid.to_string(),
                    g.options.iter().map(|o| o.id.to_string()).collect(),
                );
            }
        }

        if let Some(cache) = cache_guard.as_mut() {
            if cache.len() >= MAX_WORKFLOW_CACHE_ENTRIES && !cache.contains_key(&path) {
                cache.clear();
            }
            cache.insert(
                path.clone(),
                CachedWorkflow {
                    raw: bytes,
                    source: source.clone(),
                    revision: revision.clone(),
                    inputs: inputs.clone(),
                    gates: gates.clone(),
                    workflow: wf.clone(),
                },
            );
        }

        let view = WorkflowSourceView {
            name: name.to_string(),
            place: chosen_place,
            source,
            revision,
            inputs,
            gates,
        };
        Ok((view, wf, path))
    }

    /// Reads workflow `name` from `place` (or project-first, then person layer, then bundled packs).
    pub fn get(
        &self,
        name: &str,
        place: Option<WorkflowPlace>,
    ) -> Result<(WorkflowSourceView, Workflow), ProtocolError> {
        self.get_scoped(name, place, true)
    }

    /// Reads workflow `name` from `place`, excluding host `WorkflowPlace::Person` workflows and
    /// person-installed packs when `allow_person` is `false`.
    pub fn get_scoped(
        &self,
        name: &str,
        place: Option<WorkflowPlace>,
        allow_person: bool,
    ) -> Result<(WorkflowSourceView, Workflow), ProtocolError> {
        let (view, wf, _) = self.get_with_path_scoped(name, place, allow_person)?;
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
        let _parsed = parse_workflow(source).map_err(crate::engine::yaml_error_to_protocol)?;

        let _guard = self.write_lock.lock().map_err(|_| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("lock"),
                "workflow write lock poisoned",
            )
        })?;

        let current_rev = if target.is_file() {
            let existing = std::fs::read(&target).map_err(crate::engine::io_error_to_protocol)?;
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
                    format!("workflow `{name}` already exists"),
                )
                .with_fix("Pass the current revision or `--force` to overwrite."));
            }
            (ExpectedRevision::Revision { sha256 }, Some(found)) if sha256 == found => {}
            (ExpectedRevision::Revision { .. }, found) => {
                return Err(ProtocolError::conflict(
                    "stale_revision",
                    serde_json::json!({ "found": found }),
                    format!("workflow `{name}` changed on disk"),
                )
                .with_fix("Reload the workflow and retry saving."));
            }
        }

        let parent = target.parent().unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent).map_err(crate::engine::io_error_to_protocol)?;
        let mut tmp = tempfile::Builder::new()
            .prefix(".workflow.yaml.tmp.")
            .tempfile_in(parent)
            .map_err(crate::engine::io_error_to_protocol)?;
        tmp.write_all(source.as_bytes())
            .map_err(crate::engine::io_error_to_protocol)?;
        tmp.as_file()
            .sync_all()
            .map_err(crate::engine::io_error_to_protocol)?;
        tmp.persist(&target)
            .map_err(|e| crate::engine::io_error_to_protocol(e.error))?;

        Ok(sha256_hex(source.as_bytes()))
    }

    /// Runs the domain static checker on `source` against `config` using the standard profile.
    pub fn check_source(&self, source: &str, config: &Config) -> WorkflowCheckView {
        self.check_source_with_profile(source, config, yunta_domain::check::CheckProfile::Standard)
    }

    /// Runs the domain static checker on `source` against `config` under `profile`,
    /// optionally anchored to `workflow_path` so `prompt: { file: ... }` paths are verified on disk.
    pub fn check_source_with_context(
        &self,
        source: &str,
        config: &Config,
        workflow_path: Option<&Path>,
        profile: yunta_domain::check::CheckProfile,
    ) -> WorkflowCheckView {
        self.check_source_with_context_scoped(source, config, workflow_path, profile, true)
    }

    /// Variant of [`Self::check_source_with_context`] that excludes host `WorkflowPlace::Person`
    /// workflows and `~/.yunta/packs` from `known_workflows` when `allow_person` is `false`.
    pub fn check_source_with_context_scoped(
        &self,
        source: &str,
        config: &Config,
        workflow_path: Option<&Path>,
        profile: yunta_domain::check::CheckProfile,
        allow_person: bool,
    ) -> WorkflowCheckView {
        self.check_source_with_name_and_context_scoped(
            source,
            config,
            None,
            workflow_path,
            profile,
            allow_person,
        )
    }

    /// Variant of [`Self::check_source_with_context_scoped`] that carries an explicit workflow
    /// name for static `call` cycle detection.
    pub fn check_source_with_name_and_context_scoped(
        &self,
        source: &str,
        config: &Config,
        workflow_name: Option<&str>,
        workflow_path: Option<&Path>,
        profile: yunta_domain::check::CheckProfile,
        allow_person: bool,
    ) -> WorkflowCheckView {
        let wf = match parse_workflow(source) {
            Ok(w) => w,
            Err(err) => {
                let (line, column, length) = err.span.to_caret(source);
                return WorkflowCheckView {
                    ok: false,
                    diagnostics: vec![WorkflowDiagnosticView {
                        rule: err.rule.to_string(),
                        message: err.message,
                        fix: err
                            .fix
                            .unwrap_or_else(|| "fix YAML syntax or schema field".to_string()),
                        line: Some(line),
                        column: Some(column),
                        length: Some(length),
                    }],
                };
            }
        };
        let ctx = self.build_check_context_for_workflow(
            &wf,
            workflow_name,
            workflow_path,
            profile,
            allow_person,
            config.run.limits.call_depth,
        );
        match check_workflow(wf, config, &ctx) {
            Ok(_) => WorkflowCheckView {
                ok: true,
                diagnostics: Vec::new(),
            },
            Err(diags) => WorkflowCheckView {
                ok: false,
                diagnostics: diags
                    .into_iter()
                    .map(|d| {
                        let (line, column, length) = d.span.to_caret(source);
                        WorkflowDiagnosticView {
                            rule: d.rule.as_str().to_string(),
                            message: d.message,
                            fix: d.fix,
                            line: Some(line),
                            column: Some(column),
                            length: Some(length),
                        }
                    })
                    .collect(),
            },
        }
    }

    /// Runs the domain static checker on `source` against `config` under `profile`.
    pub fn check_source_with_profile(
        &self,
        source: &str,
        config: &Config,
        profile: yunta_domain::check::CheckProfile,
    ) -> WorkflowCheckView {
        self.check_source_with_context(source, config, None, profile)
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
                standing: None,
                sign: None,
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

    /// Discovers installed pack directories across `.yunta/packs`, `packs/`, and
    /// (when `allow_person` is `true`) `~/.yunta/packs`, returning
    /// `(place, pack_dir, publisher)` in deterministic order without touching
    /// `~/.yunta/packs` when `allow_person` is `false`.
    fn pack_dirs(&self, allow_person: bool) -> Vec<(WorkflowPlace, PathBuf, String)> {
        let mut out = Vec::new();
        let mut roots = Vec::new();
        if let Ok(yunta_packs) =
            ensure_no_symlink_escape_under(&self.project_root, &[".yunta", "packs"])
        {
            roots.push((yunta_packs, WorkflowPlace::Project));
        }
        if let Ok(repo_packs) = ensure_no_symlink_escape_under(&self.project_root, &["packs"]) {
            roots.push((repo_packs, WorkflowPlace::Project));
        }
        if allow_person {
            if let Ok(person_packs) = ensure_no_symlink_escape_under(&self.person_root, &["packs"])
            {
                roots.push((person_packs, WorkflowPlace::Person));
            }
        }
        for (packs_root, place) in roots {
            if !packs_root.is_dir() {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(&packs_root) else {
                continue;
            };
            let mut dirs: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    if p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|name| name.starts_with('.'))
                    {
                        return false;
                    }
                    if std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()) {
                        return false;
                    }
                    p.is_dir()
                })
                .collect();
            dirs.sort();
            for pack_dir in dirs {
                let manifest = pack_dir.join("pack.yaml");
                if std::fs::symlink_metadata(&manifest).is_ok_and(|m| m.file_type().is_symlink()) {
                    continue;
                }
                if !manifest.is_file() {
                    continue;
                }
                let Ok(raw_manifest) = std::fs::read_to_string(&manifest) else {
                    continue;
                };
                if yunta_domain::yaml::parse_yaml(&raw_manifest).is_err() {
                    continue;
                }
                let Ok(parsed_manifest) =
                    serde_saphyr::from_str::<yunta_domain::document::PackManifest>(&raw_manifest)
                else {
                    continue;
                };
                if parsed_manifest.pack_ref().is_err() {
                    continue;
                }
                if pack_dir.file_name().and_then(|n| n.to_str())
                    != Some(parsed_manifest.name.as_str())
                {
                    continue;
                }
                out.push((place.clone(), pack_dir, parsed_manifest.publisher));
            }
        }
        out
    }

    fn find_in_packs_scoped(
        &self,
        name: &str,
        allow_person: bool,
    ) -> Option<(WorkflowPlace, PathBuf)> {
        let resolve_pack_wf =
            |_place: &WorkflowPlace, dir: &Path, filename: &str| -> Option<PathBuf> {
                let candidate =
                    ensure_no_symlink_escape_under(dir, &["workflows", filename]).ok()?;
                candidate.is_file().then_some(candidate)
            };
        let packs = self.pack_dirs(allow_person);
        if let Some((prefix, wf)) = name.split_once('/') {
            let filename = format!("{wf}.yaml");
            // Prefer publisher match first (matching `list()`'s `{publisher}/{stem}`),
            // then fall back to pack directory name.
            for (place, dir, publisher) in &packs {
                if publisher == prefix {
                    if let Some(candidate) = resolve_pack_wf(place, dir, &filename) {
                        return Some((place.clone(), candidate));
                    }
                }
            }
            for (place, dir, _) in &packs {
                if dir.file_name().and_then(|n| n.to_str()) == Some(prefix) {
                    if let Some(candidate) = resolve_pack_wf(place, dir, &filename) {
                        return Some((place.clone(), candidate));
                    }
                }
            }
            return None;
        }
        let filename = format!("{name}.yaml");
        for (place, dir, _) in &packs {
            if let Some(candidate) = resolve_pack_wf(place, dir, &filename) {
                return Some((place.clone(), candidate));
            }
        }
        None
    }
}

fn probe_installed_providers(path_var: &str, cwd: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for decl in yunta_providers::declaration::builtin_declarations() {
        if which::which_in(&decl.binary, Some(path_var), cwd).is_ok() {
            found.push(decl.id);
        }
    }
    found
}

/// Detects the repository's primary test command from standard project manifests.
#[must_use]
pub fn detect_project_test_command(project_root: &Path) -> String {
    if project_root.join("Cargo.toml").is_file() {
        return "cargo test".to_string();
    }
    if project_root.join("package.json").is_file() {
        if project_root.join("pnpm-lock.yaml").is_file() {
            return "pnpm test".to_string();
        }
        if project_root.join("yarn.lock").is_file() {
            return "yarn test".to_string();
        }
        if project_root.join("bun.lock").is_file() || project_root.join("bun.lockb").is_file() {
            return "bun test".to_string();
        }
        return "npm test".to_string();
    }
    if project_root.join("go.mod").is_file() {
        return "go test ./...".to_string();
    }
    if project_root.join("pyproject.toml").is_file()
        || project_root.join("pytest.ini").is_file()
        || project_root.join("setup.py").is_file()
    {
        return "pytest".to_string();
    }
    if project_root.join("Makefile").is_file() {
        return "make test".to_string();
    }
    "true".to_string()
}

fn detect_project_test_paths(project_root: &Path) -> Vec<String> {
    if project_root.join("Cargo.toml").is_file() {
        return vec!["tests/**".to_string(), "crates/*/tests/**".to_string()];
    }
    if project_root.join("package.json").is_file() {
        return vec![
            "tests/**".to_string(),
            "**/*.test.*".to_string(),
            "**/*.spec.*".to_string(),
        ];
    }
    if project_root.join("go.mod").is_file() {
        return vec!["**/*_test.go".to_string(), "tests/**".to_string()];
    }
    if project_root.join("pyproject.toml").is_file()
        || project_root.join("pytest.ini").is_file()
        || project_root.join("setup.py").is_file()
    {
        return vec!["tests/**".to_string(), "**/test_*.py".to_string()];
    }
    vec!["tests/**".to_string()]
}

fn render_starter_config(
    primary_provider: &str,
    secondary_provider: &str,
    test_cmd: &str,
    test_paths: &[String],
    read_allow: &[String],
) -> String {
    #[derive(serde::Serialize)]
    struct StarterAgentProfile<'a> {
        provider: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        effort: Option<&'a str>,
    }
    #[derive(serde::Serialize)]
    struct StarterAgentProfiles<'a> {
        builder: StarterAgentProfile<'a>,
        reviewer: StarterAgentProfile<'a>,
        #[serde(rename = "reviewer-alt")]
        reviewer_alt: StarterAgentProfile<'a>,
        triage: StarterAgentProfile<'a>,
        fixer: StarterAgentProfile<'a>,
    }
    #[derive(serde::Serialize)]
    struct StarterCommand<'a> {
        cmd: &'a str,
    }
    #[derive(serde::Serialize)]
    struct StarterCommands<'a> {
        test: StarterCommand<'a>,
    }
    #[derive(serde::Serialize)]
    struct StarterWorkspace {
        test_paths: Vec<String>,
    }
    #[derive(serde::Serialize)]
    struct StarterReadPermissions {
        allow: Vec<String>,
    }
    #[derive(serde::Serialize)]
    struct StarterPermissions {
        read: StarterReadPermissions,
    }
    #[derive(serde::Serialize)]
    struct StarterConfig<'a> {
        version: u32,
        starter_agent_profiles: StarterAgentProfiles<'a>,
        commands: StarterCommands<'a>,
        #[serde(skip_serializing_if = "Option::is_none")]
        workspace: Option<StarterWorkspace>,
        #[serde(skip_serializing_if = "Option::is_none")]
        permissions: Option<StarterPermissions>,
    }

    let effort = |level| {
        yunta_domain::config::KnownCli::lookup(primary_provider)
            .filter(|cli| cli.profile().efforts.contains(&level))
            .map(|_| level)
    };
    let doc = StarterConfig {
        version: 1,
        starter_agent_profiles: StarterAgentProfiles {
            builder: StarterAgentProfile {
                provider: primary_provider,
                effort: None,
            },
            reviewer: StarterAgentProfile {
                provider: primary_provider,
                effort: None,
            },
            reviewer_alt: StarterAgentProfile {
                provider: secondary_provider,
                effort: None,
            },
            triage: StarterAgentProfile {
                provider: primary_provider,
                effort: effort("low"),
            },
            fixer: StarterAgentProfile {
                provider: primary_provider,
                effort: effort("medium"),
            },
        },
        commands: StarterCommands {
            test: StarterCommand { cmd: test_cmd },
        },
        workspace: (!test_paths.is_empty()).then_some(StarterWorkspace {
            test_paths: test_paths.to_vec(),
        }),
        permissions: (!read_allow.is_empty()).then_some(StarterPermissions {
            read: StarterReadPermissions {
                allow: read_allow.to_vec(),
            },
        }),
    };
    serde_saphyr::to_string(&doc).unwrap_or_default()
}

fn detect_toolchain_read_allow(home: &Path) -> Vec<String> {
    yunta_domain::config::KNOWN_PROJECT_TOOLCHAIN_READ_DIRS
        .iter()
        .filter(|rel| home.join(rel).is_dir())
        .map(|rel| format!("~/{rel}"))
        .collect()
}

fn validate_qualified_workflow_name(name: &str) -> Result<(), ProtocolError> {
    let Some((ns, wf)) = name.split_once('/') else {
        return validate_workflow_filename(name);
    };
    if wf.contains('/') {
        return Err(ProtocolError::invalid(
            "workflow_name",
            format!("invalid workflow name `{name}`"),
        ));
    }
    validate_workflow_filename(ns)?;
    validate_workflow_filename(wf)
}

/// Computes lowercase hex SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    const_hex::encode(Sha256::digest(bytes))
}

/// Validates a single workflow filename stem (no path separators or traversal components).
pub fn validate_workflow_filename(name: &str) -> Result<(), ProtocolError> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use yunta_domain::workflow::workflow_skeleton;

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

    #[test]
    fn list_and_get_discover_project_repo_and_person_packs() {
        let tmp = TempDir::new().unwrap();
        let proj = tmp.path().join("proj");
        let person = tmp.path().join("person");

        // Project installed pack (.yunta/packs/alpha)
        let alpha_dir = proj.join(".yunta/packs/alpha");
        std::fs::create_dir_all(alpha_dir.join("workflows")).unwrap();
        std::fs::write(
            alpha_dir.join("pack.yaml"),
            "name: alpha\npublisher: acme\nversion: 1.0.0\ndescription: Alpha\nlicense: Apache-2.0\ncontents:\n  workflows: [workflows/ship.yaml]\n",
        )
        .unwrap();
        std::fs::write(
            alpha_dir.join("workflows/ship.yaml"),
            workflow_skeleton("ship", "one-node"),
        )
        .unwrap();

        // Global person installed pack (~/.yunta/packs/fragua)
        let fragua_dir = person.join("packs/fragua");
        std::fs::create_dir_all(fragua_dir.join("workflows")).unwrap();
        std::fs::write(
            fragua_dir.join("pack.yaml"),
            "name: fragua\npublisher: yunta\nversion: 1.0.0\ndescription: Fragua\nlicense: Apache-2.0\ncontents:\n  workflows: [workflows/fragua.yaml]\n",
        )
        .unwrap();
        std::fs::write(
            fragua_dir.join("workflows/fragua.yaml"),
            workflow_skeleton("fragua", "tasks"),
        )
        .unwrap();

        let store = WorkflowStore::new(proj, person);
        let listed = store.list().unwrap();
        let names: Vec<&str> = listed.iter().map(|w| w.name.as_str()).collect();
        assert!(
            names.contains(&"acme/ship"),
            "missing project pack workflow: {names:?}"
        );
        assert!(
            names.contains(&"yunta/fragua"),
            "missing global pack workflow: {names:?}"
        );

        // Both publisher/workflow and bare workflow names resolve cleanly.
        let (view_qual, _) = store.get("yunta/fragua", None).unwrap();
        assert_eq!(view_qual.place, WorkflowPlace::Person);
        let (view_bare, _) = store.get("fragua", None).unwrap();
        assert_eq!(view_bare.place, WorkflowPlace::Person);
        let (view_acme, _) = store.get("acme/ship", None).unwrap();
        assert_eq!(view_acme.place, WorkflowPlace::Project);
    }

    #[test]
    fn init_project_detects_toolchain_and_generates_valid_config() {
        let tmp = TempDir::new().unwrap();
        let rust_proj = tmp.path().join("rust-repo");
        std::fs::create_dir_all(&rust_proj).unwrap();
        std::fs::write(rust_proj.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        assert_eq!(detect_project_test_command(&rust_proj), "cargo test");

        let py_proj = tmp.path().join("py-repo");
        std::fs::create_dir_all(&py_proj).unwrap();
        std::fs::write(
            py_proj.join("pyproject.toml"),
            "[project]\nname = \"demo\"\n",
        )
        .unwrap();
        assert_eq!(detect_project_test_command(&py_proj), "pytest");

        let empty_proj = tmp.path().join("empty-repo");
        std::fs::create_dir_all(&empty_proj).unwrap();
        assert_eq!(detect_project_test_command(&empty_proj), "true");

        let host_paths = yunta_testkit::host::host_paths(tmp.path().join("home"));
        std::fs::create_dir_all(host_paths.home.join(".cargo")).unwrap();
        let store = WorkflowStore::new(rust_proj.clone(), tmp.path().join("person"));
        // Dry-run must leave `.yunta` completely absent and emit zero pinned model strings.
        let preview = store.init_project(false, true, &host_paths).unwrap();
        assert!(preview.ok);
        assert!(preview.dry_run);
        assert!(!preview.wrote_config);
        assert!(!rust_proj.join(".yunta").exists());
        assert!(!preview.config_yaml.contains("model:"));
        assert!(!preview.config_yaml.contains("claude-"));
        assert!(!preview.config_yaml.contains("gpt-"));
        assert!(!preview.config_yaml.contains("gemini-"));

        let summary = store.init_project(false, false, &host_paths).unwrap();
        assert!(summary.wrote_config);
        assert!(!summary.dry_run);
        assert_eq!(summary.test_command, "cargo test");

        let cfg_text = std::fs::read_to_string(rust_proj.join(".yunta/config.yaml")).unwrap();
        assert!(
            cfg_text.contains("~/.cargo"),
            "a toolchain in the daemon's home becomes `read.allow`: {cfg_text}"
        );
        assert!(!cfg_text.contains("~/.rustup"), "{cfg_text}");
        assert!(!cfg_text.contains("model:"));
        assert!(cfg_text.contains("effort: low"));
        assert!(cfg_text.contains("effort: medium"));
        let parsed = yunta_domain::config::parse_config(
            &cfg_text,
            yunta_domain::config::ConfigScope::Project,
        )
        .expect("generated config.yaml must parse cleanly");
        assert!(parsed.config.run.agent_profiles.is_empty());
        let effective = yunta_domain::config::resolve_layers(&[parsed]);
        let provider = |name: &str| {
            let name = yunta_domain::id::AgentName::parse(name).unwrap();
            effective.run.agent_profiles[&name].provider.as_str()
        };
        assert_eq!(provider("builder"), preview.primary_provider);
        assert_eq!(
            provider("reviewer-alt"),
            preview
                .secondary_provider
                .as_deref()
                .unwrap_or(&preview.primary_provider)
        );
        assert!(effective
            .run
            .agent_profiles
            .values()
            .all(|r| r.model.is_none()));

        let empty_store = WorkflowStore::new(empty_proj.clone(), tmp.path().join("person2"));
        let empty_summary = empty_store.init_project(false, false, &host_paths).unwrap();
        assert_eq!(empty_summary.test_command, "true");
        let empty_cfg = std::fs::read_to_string(empty_proj.join(".yunta/config.yaml")).unwrap();
        yunta_domain::config::parse_config(&empty_cfg, yunta_domain::config::ConfigScope::Project)
            .expect("empty repo config.yaml with `true` command must parse as a string");
    }

    #[test]
    fn list_and_find_in_packs_handle_shadowing_missing_manifest_and_publisher_precedence() {
        let tmp = TempDir::new().unwrap();
        let proj = tmp.path().join("proj");
        let person = tmp.path().join("person");
        let store = WorkflowStore::new(proj.clone(), person.clone());

        // Malformed project file must not shadow valid personal workflow of the same name.
        std::fs::create_dir_all(proj.join(".yunta/workflows")).unwrap();
        std::fs::write(proj.join(".yunta/workflows/demo.yaml"), "version: 99\n").unwrap();
        std::fs::create_dir_all(person.join("workflows")).unwrap();
        std::fs::write(
            person.join("workflows/demo.yaml"),
            workflow_skeleton("demo", "one-node"),
        )
        .unwrap();

        // Unrelated `packs/not-a-pack/workflows/*.yaml` without `pack.yaml` must be ignored.
        std::fs::create_dir_all(proj.join("packs/not-a-pack/workflows")).unwrap();
        std::fs::write(
            proj.join("packs/not-a-pack/workflows/fake.yaml"),
            workflow_skeleton("fake", "one-node"),
        )
        .unwrap();

        // Pack dir named `yunta` with `publisher: acme` must not hijack `yunta/fix`
        // away from a pack whose publisher is `yunta`.
        let decoy = proj.join(".yunta/packs/yunta");
        std::fs::create_dir_all(decoy.join("workflows")).unwrap();
        std::fs::write(
            decoy.join("pack.yaml"),
            "name: yunta\npublisher: acme\nversion: 1.0.0\ndescription: Decoy pack\nlicense: Apache-2.0\ncontents:\n  workflows:\n    - workflows/fix.yaml\n",
        )
        .unwrap();
        std::fs::write(
            decoy.join("workflows/fix.yaml"),
            workflow_skeleton("decoy-fix", "one-node"),
        )
        .unwrap();

        let real_pack = person.join("packs/starter");
        std::fs::create_dir_all(real_pack.join("workflows")).unwrap();
        std::fs::write(
            real_pack.join("pack.yaml"),
            "name: starter\npublisher: yunta\nversion: 1.0.0\ndescription: Starter pack\nlicense: Apache-2.0\ncontents:\n  workflows:\n    - workflows/fix.yaml\n",
        )
        .unwrap();
        std::fs::write(
            real_pack.join("workflows/fix.yaml"),
            workflow_skeleton("real-fix", "one-node"),
        )
        .unwrap();

        let listed = store.list().unwrap();
        let names: Vec<&str> = listed.iter().map(|w| w.name.as_str()).collect();
        assert!(
            names.contains(&"demo"),
            "valid person demo shadowed: {names:?}"
        );
        assert!(
            !names.iter().any(|n| n.ends_with("/fake")),
            "directory without pack.yaml should be ignored: {names:?}"
        );
        assert!(names.contains(&"acme/fix"), "missing acme/fix: {names:?}");
        assert!(names.contains(&"yunta/fix"), "missing yunta/fix: {names:?}");

        let (resolved, _) = store.get("yunta/fix", None).unwrap();
        assert!(
            resolved.source.contains("real-fix"),
            "publisher match must beat directory name hijack: {}",
            resolved.source
        );
    }

    #[test]
    fn starter_config_quotes_boolean_like_test_command_as_string() {
        let yaml = render_starter_config("claude", "codex", "true", &[], &[]);
        let parsed =
            yunta_domain::config::parse_config(&yaml, yunta_domain::config::ConfigScope::Project)
                .expect("starter config with `true` test command must parse");
        assert_eq!(
            parsed
                .config
                .run
                .commands
                .iter()
                .find(|(k, _)| k.as_str() == "test")
                .map(|(_, c)| c.cmd.as_str()),
            Some("true")
        );
    }

    #[test]
    fn workflow_parse_cache_detects_same_millisecond_byte_edits() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let person = dir.path().join("person");
        let wf_path = project.join(".yunta/workflows/demo.yaml");
        std::fs::create_dir_all(wf_path.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&person).unwrap();

        let src_a = "version: 1\ndescription: first\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  g:\n    kind: gate\n    options:\n      - { id: ok, label: Ok }\n";
        let src_b = "version: 1\ndescription: second\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  g:\n    kind: gate\n    options:\n      - { id: ok, label: Ok }\n";
        std::fs::write(&wf_path, src_a).unwrap();

        let store = WorkflowStore::new(project, person);
        let (first_view, wf1, _) = store.get_with_path("demo", None).unwrap();
        let (cached_view, wf1_cached, _) = store.get_with_path("demo", None).unwrap();
        assert_eq!(first_view.revision, cached_view.revision);
        assert_eq!(wf1.description.as_deref(), Some("first"));
        assert_eq!(wf1_cached.description.as_deref(), Some("first"));

        // Overwrite immediately without sleeping (potentially identical mtime): cache must invalidate on byte mismatch.
        std::fs::write(&wf_path, src_b).unwrap();
        let (second_view, wf2, _) = store.get_with_path("demo", None).unwrap();
        assert_ne!(first_view.revision, second_view.revision);
        assert_eq!(wf2.description.as_deref(), Some("second"));
    }

    /// An agent can change its tree between the look at a path and the opening of it.
    #[cfg(unix)]
    #[test]
    fn a_name_swapped_for_a_link_after_it_was_checked_opens_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("tree");
        let hidden = dir.path().join("hidden");
        std::fs::create_dir_all(base.join("src")).unwrap();
        std::fs::create_dir_all(&hidden).unwrap();
        std::fs::write(base.join("src/a.rs"), "code").unwrap();
        std::fs::write(hidden.join("a.rs"), "secret").unwrap();
        assert!(open_name_by_name(&base, &["src", "a.rs"]).is_ok());

        std::os::unix::fs::symlink(&hidden, base.join("swapped")).unwrap();
        std::os::unix::fs::symlink(hidden.join("a.rs"), base.join("src/b.rs")).unwrap();
        assert!(open_name_by_name(&base, &["swapped", "a.rs"]).is_err());
        assert!(open_name_by_name(&base, &["src", "b.rs"]).is_err());
    }

    #[test]
    fn read_confined_text_file_enforces_size_limit_and_prefix_scans_oversized_files() {
        let dir = tempfile::tempdir().unwrap();
        let big_body = "x".repeat(64);
        std::fs::write(dir.path().join("big.txt"), &big_body).unwrap();

        let err = read_confined_text_file_bounded(dir.path(), "big.txt", 32)
            .expect_err("oversized file must fail with file_too_large");
        assert_eq!(err.code, ErrorCode::Refused);
        assert_eq!(err.rule.as_deref(), Some("file_too_large"));

        let prefix = read_confined_text_file_prefix(dir.path(), "big.txt", 32)
            .expect("prefix reader must return bounded prefix without failing");
        assert_eq!(prefix.len(), 32);
    }

    #[test]
    fn build_check_context_for_workflow_bounds_discovery_at_max_call_depth() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let person = dir.path().join("person");
        let wf_dir = project.join(".yunta/workflows");
        std::fs::create_dir_all(&wf_dir).unwrap();
        std::fs::create_dir_all(&person).unwrap();

        let mk_hop = |next: &str| {
            format!(
                "version: 1\ndescription: hop\ndefaults:\n  on_failure: {{ \"*\": ask }}\nnodes:\n  c:\n    kind: call\n    workflow: {next}\n"
            )
        };
        std::fs::write(wf_dir.join("root.yaml"), mk_hop("h1")).unwrap();
        std::fs::write(wf_dir.join("h1.yaml"), mk_hop("h2")).unwrap();
        std::fs::write(wf_dir.join("h2.yaml"), mk_hop("h3")).unwrap();
        std::fs::write(
            wf_dir.join("h3.yaml"),
            "version: [\n:::invalid-yaml-beyond-depth:::\n",
        )
        .unwrap();

        let store = WorkflowStore::new(project, person);
        let (_, root_wf, root_path) = store.get_with_path("root", None).unwrap();
        let ctx = store.build_check_context_for_workflow(
            &root_wf,
            Some("root"),
            Some(&root_path),
            yunta_domain::check::CheckProfile::Standard,
            true,
            2,
        );
        assert!(ctx.called_workflows.contains_key("h1"));
        assert!(ctx.called_workflows.contains_key("h2"));
        assert!(
            !ctx.called_workflows.contains_key("h3")
                && !ctx.called_workflow_errors.contains_key("h3"),
            "discovery with max_call_depth=2 must never load or parse depth-3 workflow `h3`"
        );
    }

    #[test]
    fn check_source_preserves_yaml_error_fix_guidance() {
        let dir = tempfile::tempdir().unwrap();
        let store = WorkflowStore::new(dir.path().join("project"), dir.path().join("person"));
        let cfg = Config::default();
        let view = store.check_source(
            "version: 1\nnodes:\n  step:\n    kind: command\n    script: \"true\"\n    unknown_field: 1\n",
            &cfg,
        );
        assert!(!view.ok);
        assert_eq!(view.diagnostics.len(), 1);
        assert_ne!(
            view.diagnostics[0].fix, "fix YAML syntax or schema field",
            "YamlError.fix should be preserved when provided"
        );
    }
}
