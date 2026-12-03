//! See [`super`]. Where a pack is fetched from, as a person or lock names
//! it: `<source>[//<directory>][@<ref>]`. Sources are parsed, validated
//! against option injection (`-`-prefixed repository or ref) and path traversal
//! (`//..` or `///abs`), rewritten through machine-only `packs.mirrors`, and
//! classified into `Git`, `Archive`, or `Directory` transports without mutating
//! the canonical source recorded in `yunta.lock`.

use std::path::{Component, Path, PathBuf};

use yunta_core::refusal::{PackRefusal, SourceDirectoryFault, SourcePart};
use yunta_core::Env;

use crate::packs::refused;
use crate::Error;

use super::mirrors::MirrorTable;

/// Parsed pack source before mirror resolution: canonical repository/archive/path
/// string, optional validated subdirectory inside it, and optional `@ref`.
pub(super) struct PackSource {
    /// Source string as given without `@<ref>`, used in refusal messages.
    pub(super) named: String,
    /// Canonical repository URL, archive URL/path, or local directory string.
    pub(super) repository: String,
    /// Validated relative subdirectory inside the source, if any.
    pub(super) directory: Option<String>,
}

/// What of a git pack repository is checked out.
#[derive(Debug, Clone, Copy)]
pub(super) enum Checkout<'r> {
    /// Default branch a clone lands on.
    Landed,
    /// Explicit tag, branch, or commit-ish checked out after full clone.
    Ref(&'r str),
    /// Known release tag cloned at depth one.
    Tag(&'r str),
}

/// Classified transport target after applying `packs.mirrors`.
pub(super) enum TransportKind {
    Git {
        url: String,
        directory: Option<String>,
    },
    ArchiveHttp {
        url: String,
        directory: Option<String>,
    },
    ArchiveFile {
        path: PathBuf,
        directory: Option<String>,
    },
    Directory {
        path: PathBuf,
        directory: Option<String>,
    },
}

/// Mirror-resolved transport target paired with the canonical source metadata
/// that `yunta.lock` records.
pub(super) struct ResolvedSource {
    pub(super) named: String,
    pub(super) canonical_repo: String,
    pub(super) canonical_directory: Option<String>,
    pub(super) target: TransportKind,
    pub(super) effective_ref: Option<String>,
}

impl PackSource {
    /// Parses `<source>[//<directory>][@<ref>]` without hitting the network,
    /// guarding local paths that contain `@` in their filename.
    pub(super) fn named_at<'a>(
        spec: &'a str,
        from: &Path,
        home: Option<&Path>,
    ) -> Result<(PackSource, Option<&'a str>), Error> {
        let (source, reference) = split_spec_at(spec, from, home);
        let source = PackSource::read_at(source, Some(from), home)?;
        let reference = reference.map(|r| source.reference(r)).transpose()?;
        Ok((source, reference))
    }

    /// Validates that `reference` does not begin with `-`.
    pub(super) fn reference<'r>(&self, reference: &'r str) -> Result<&'r str, Error> {
        if !reference.starts_with('-') {
            return Ok(reference);
        }
        Err(refused(PackRefusal::ReadsAsAnOption {
            named: self.named.clone(),
            part: SourcePart::Ref(reference.to_string()),
        }))
    }

    /// Parses and validates `<source>[//<directory>]` without `@<ref>`.
    #[cfg(test)]
    pub(super) fn read(source: &str) -> Result<PackSource, Error> {
        Self::read_at(source, None, None)
    }

    /// Parses and validates `<source>[//<directory>]`, preserving relative
    /// local files and directories under `from` (or `~` under `home`) even
    /// without a leading `./`.
    pub(super) fn read_at(
        source: &str,
        from: Option<&Path>,
        home: Option<&Path>,
    ) -> Result<PackSource, Error> {
        let (repository, written) = split_directory(source);
        if repository.starts_with('-') {
            return Err(refused(PackRefusal::ReadsAsAnOption {
                named: source.to_string(),
                part: SourcePart::Repository(repository.to_string()),
            }));
        }
        let directory = validate_directory(source, written)?;
        Ok(PackSource {
            named: source.to_string(),
            repository: clone_url_at(repository, from, home),
            directory,
        })
    }

    /// Reconstructs a `PackSource` from a stored lock entry's canonical fields,
    /// preserving relative local repositories under `from` (or `~` under `home`)
    /// without a leading `./`.
    pub(super) fn from_lock_at(
        repository: &str,
        directory: Option<&str>,
        from: Option<&Path>,
        home: Option<&Path>,
    ) -> Result<PackSource, Error> {
        let named = match directory {
            Some(dir) => format!("{repository}//{dir}"),
            None => repository.to_string(),
        };
        if repository.starts_with('-') {
            return Err(refused(PackRefusal::ReadsAsAnOption {
                named,
                part: SourcePart::Repository(repository.to_string()),
            }));
        }
        let validated_dir = validate_directory(&named, directory)?;
        Ok(PackSource {
            named,
            repository: clone_url_at(repository, from, home),
            directory: validated_dir,
        })
    }

    /// Canonical `<repository>[//<directory>]` string recorded for `self`.
    #[cfg(test)]
    pub(super) fn recorded(&self) -> String {
        match &self.directory {
            Some(dir) => format!("{}//{dir}", self.repository),
            None => self.repository.clone(),
        }
    }

    /// Applies machine-only `packs.mirrors` and classifies the transport target.
    pub(super) fn resolve(
        self,
        reference: Option<&str>,
        from: &Path,
        env: &Env,
    ) -> Result<ResolvedSource, Error> {
        let mirrors = MirrorTable::of(env)?;
        let mirrored = mirrors.rewrite(&self.repository, self.directory.as_deref());
        let was_mirrored = mirrored.is_some();
        let (eff_repo, eff_dir) =
            mirrored.unwrap_or_else(|| (self.repository.clone(), self.directory.clone()));
        let target = classify_target(
            &self.named,
            &eff_repo,
            eff_dir,
            from,
            env.home.as_deref(),
            reference.is_some() && !was_mirrored,
        )?;
        let is_git = matches!(target, TransportKind::Git { .. });
        if !was_mirrored && !is_git {
            if let Some(r) = reference {
                return Err(refused(PackRefusal::RefOnNonGitSource {
                    named: self.named,
                    reference: r.to_string(),
                }));
            }
        }
        let effective_ref = if is_git {
            reference.map(str::to_string)
        } else {
            None
        };
        Ok(ResolvedSource {
            named: self.named,
            canonical_repo: self.repository,
            canonical_directory: self.directory,
            target,
            effective_ref,
        })
    }
}

/// Validates every component of an optional `//<directory>` suffix.
fn validate_directory(named: &str, written: Option<&str>) -> Result<Option<String>, Error> {
    let Some(raw) = written else {
        return Ok(None);
    };
    let refused_for = |why| {
        refused(PackRefusal::SourceDirectory {
            named: named.to_string(),
            directory: raw.to_string(),
            why,
        })
    };
    let mut directory = PathBuf::new();
    for part in Path::new(raw).components() {
        match part {
            Component::Normal(name) => directory.push(name),
            Component::CurDir => {}
            Component::ParentDir => return Err(refused_for(SourceDirectoryFault::Climbs)),
            Component::RootDir | Component::Prefix(_) => {
                return Err(refused_for(SourceDirectoryFault::Absolute))
            }
        }
    }
    Ok((!directory.as_os_str().is_empty()).then(|| directory.display().to_string()))
}

/// Classifies an effective (mirror-rewritten) target into `Git`, `Archive`, or `Directory`.
fn classify_target(
    named: &str,
    eff_repo: &str,
    eff_dir: Option<String>,
    from: &Path,
    home: Option<&Path>,
    has_direct_ref: bool,
) -> Result<TransportKind, Error> {
    if let Some(local) = file_url_to_path(eff_repo) {
        return classify_local(local, eff_dir, eff_repo.to_string(), has_direct_ref);
    }
    if eff_repo.starts_with("https://") || eff_repo.starts_with("http://") {
        if is_archive_url(eff_repo) {
            if eff_repo.starts_with("http://") && !is_loopback_http(eff_repo) {
                return Err(refused(PackRefusal::InsecureArchiveUrl {
                    named: named.to_string(),
                }));
            }
            return Ok(TransportKind::ArchiveHttp {
                url: eff_repo.to_string(),
                directory: eff_dir,
            });
        }
        return Ok(TransportKind::Git {
            url: eff_repo.to_string(),
            directory: eff_dir,
        });
    }
    if looks_like_git_remote(eff_repo) {
        return Ok(TransportKind::Git {
            url: eff_repo.to_string(),
            directory: eff_dir,
        });
    }
    let resolved = resolve_local_path(eff_repo, from, home);
    classify_local(resolved, eff_dir, eff_repo.to_string(), has_direct_ref)
}

fn classify_local(
    path: PathBuf,
    directory: Option<String>,
    raw: String,
    has_direct_ref: bool,
) -> Result<TransportKind, Error> {
    if has_archive_extension(&path.to_string_lossy()) {
        return Ok(TransportKind::ArchiveFile { path, directory });
    }
    if is_git_repo(&path) {
        return Ok(TransportKind::Git {
            url: path.to_string_lossy().into_owned(),
            directory,
        });
    }
    if has_direct_ref && !path.exists() {
        return Ok(TransportKind::Git {
            url: raw,
            directory,
        });
    }
    Ok(TransportKind::Directory { path, directory })
}

fn looks_like_git_remote(target: &str) -> bool {
    if target.starts_with("ssh://") || target.starts_with("git://") || target.ends_with(".git") {
        return true;
    }
    if let Some(at) = target.find('@') {
        let after = &target[at + 1..];
        return after.contains(':') && !target[..at].contains('/');
    }
    false
}

fn is_git_repo(path: &Path) -> bool {
    path.join(".git").exists() || (path.join("HEAD").is_file() && path.join("objects").is_dir())
}

fn has_archive_extension(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.ends_with(".tar.gz") || lower.ends_with(".tgz")
}

fn is_archive_url(url: &str) -> bool {
    let without_frag = url.split('#').next().unwrap_or(url);
    let path_only = without_frag.split('?').next().unwrap_or(without_frag);
    has_archive_extension(path_only)
}

/// Allows plain `http://` strictly for loopback hosts (`127.0.0.1`, `[::1]`, `localhost`).
pub(super) fn is_loopback_http(url: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|parsed| is_loopback_url(&parsed))
}

/// Returns `true` when `url` is plain `http://` targeting a loopback host
/// (`127.0.0.1`, `[::1]`, or `localhost`).
pub(super) fn is_loopback_url(url: &reqwest::Url) -> bool {
    url.scheme() == "http" && matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"))
}

fn file_url_to_path(url: &str) -> Option<PathBuf> {
    let rest = url.strip_prefix("file://")?;
    let path = rest
        .strip_prefix("localhost")
        .filter(|p| p.starts_with('/'))
        .unwrap_or(rest);
    if path.starts_with('/') {
        Some(PathBuf::from(path))
    } else {
        None
    }
}

fn resolve_local_path(raw: &str, from: &Path, home: Option<&Path>) -> PathBuf {
    let expanded = if let (Some(rest), Some(h)) = (raw.strip_prefix("~/"), home) {
        h.join(rest)
    } else if raw == "~" {
        home.map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(raw))
    } else {
        let p = Path::new(raw);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            from.join(p)
        }
    };
    clean_lexical_path(&expanded)
}

/// Normalizes `.` and internal `..` segments lexically without resolving
/// symlinks (preserving `/var/folders/...` on macOS).
pub(super) fn clean_lexical_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp);
                }
            }
            other => out.push(other),
        }
    }
    out
}

fn split_spec_at<'a>(
    spec: &'a str,
    from: &Path,
    home: Option<&Path>,
) -> (&'a str, Option<&'a str>) {
    if !spec.contains("://") && split_directory(spec).1.is_none() {
        let full = resolve_local_path(spec, from, home);
        if full.exists() {
            return (spec, None);
        }
    }
    split_source_and_ref(spec)
}

/// `<source>[@<ref>]` split on the last `@` only when it follows the last `/`
/// and what follows it holds no `:`, so SSH shorthands stay intact.
fn split_source_and_ref(spec: &str) -> (&str, Option<&str>) {
    let Some(at) = spec.rfind('@') else {
        return (spec, None);
    };
    let (source, reference) = (&spec[..at], &spec[at + 1..]);
    let after_the_path = spec.rfind('/').is_none_or(|slash| at > slash);
    match after_the_path && !reference.contains(':') {
        true => (source, Some(reference)),
        false => (spec, None),
    }
}

/// `<repository>//<directory>` split on the first `//` after a scheme's `://`.
fn split_directory(source: &str) -> (&str, Option<&str>) {
    let after_scheme = source.find("://").map_or(0, |scheme| scheme + "://".len());
    match source[after_scheme..].find("//") {
        Some(at) => {
            let at = after_scheme + at;
            (&source[..at], Some(&source[at + "//".len()..]))
        }
        None => (source, None),
    }
}

/// Prepends `https://` to a bare `host/path` shorthand while leaving local
/// paths, scheme URLs, SSH shorthands, and existing relative paths under
/// `from`/`home` untouched.
fn clone_url_at(source: &str, from: Option<&Path>, home: Option<&Path>) -> String {
    let looks_local = source.starts_with('.') || source.starts_with('/') || source.starts_with('~');
    let has_scheme = source.contains("://");
    let looks_ssh_shorthand = source.contains('@');
    let exists_locally =
        from.is_some_and(|from_dir| resolve_local_path(source, from_dir, home).exists());
    if looks_local || has_scheme || looks_ssh_shorthand || exists_locally {
        source.to_string()
    } else {
        format!("https://{source}")
    }
}

#[cfg(test)]
mod tests;
