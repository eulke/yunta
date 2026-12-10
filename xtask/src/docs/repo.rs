//! Git-backed repository view for the docs checker and `--about` digest.

use std::path::{Component, Path, PathBuf};
use std::process::Command;

use globset::{GlobBuilder, GlobMatcher};

pub(super) struct Repo {
    root: PathBuf,
    tracked: Vec<String>,
}

/// Compiles a scope glob where `*` never crosses `/`.
pub(super) fn compile_glob(pattern: &str) -> Result<GlobMatcher, String> {
    GlobBuilder::new(pattern)
        .literal_separator(true)
        .build()
        .map(|g| g.compile_matcher())
        .map_err(|error| format!("`{pattern}` is not a valid glob: {error}"))
}

impl Repo {
    pub(super) fn open() -> Result<Repo, String> {
        let root = crate::workspace_root()?;
        Repo::at(root)
    }

    pub(super) fn at(root: PathBuf) -> Result<Repo, String> {
        let listed = git(
            &root,
            &[
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
            ],
        )?;
        let tracked = listed
            .split('\0')
            .filter(|path| !path.is_empty() && root.join(path).symlink_metadata().is_ok())
            .map(str::to_string)
            .collect();
        Ok(Repo { root, tracked })
    }

    pub(super) fn tracked(&self) -> &[String] {
        &self.tracked
    }

    pub(super) fn selected(&self, glob: &str) -> Result<Vec<&str>, String> {
        let matcher = compile_glob(glob)?;
        Ok(self
            .tracked
            .iter()
            .filter(|path| matcher.is_match(path.as_str()))
            .map(String::as_str)
            .collect())
    }

    pub(super) fn holds(&self, path: &str) -> bool {
        let dir = format!("{}/", path.trim_end_matches('/'));
        self.tracked
            .iter()
            .any(|tracked| tracked == path || tracked.starts_with(&dir))
    }

    pub(super) fn tracks(&self, path: &str) -> bool {
        self.tracked.iter().any(|tracked| tracked == path)
    }

    pub(super) fn relative(&self, named: &str) -> Result<String, String> {
        let here = std::env::current_dir()
            .map_err(|error| format!("cannot read the current directory: {error}"))?;
        relative_to(&here, &self.root, named)
    }

    pub(super) fn read(&self, path: &str) -> Result<String, String> {
        std::fs::read_to_string(self.root.join(path))
            .map_err(|error| format!("cannot read `{path}`: {error}"))
    }

    pub(super) fn read_if_there(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(self.root.join(path)).ok()
    }

    pub(super) fn modes_under(&self, dir: &str) -> Result<Vec<(String, String)>, String> {
        let listed = git(&self.root, &["ls-files", "-s", "-z", "--", dir])?;
        Ok(listed
            .split('\0')
            .filter_map(|entry| {
                let (fields, path) = entry.split_once('\t')?;
                let mode = fields.split(' ').next()?;
                Some((mode.to_string(), path.to_string()))
            })
            .collect())
    }

    pub(super) fn changed(&self) -> Result<Vec<String>, String> {
        let mut paths: Vec<String> = Vec::new();
        if let Ok(base) = git(&self.root, &["merge-base", "HEAD", "origin/main"]) {
            let since = format!("{}..HEAD", base.trim());
            if let Ok(diff) = git(&self.root, &["diff", "--name-only", "--no-renames", &since]) {
                paths.extend(lines(&diff));
            }
        }
        paths.extend(lines(&git(
            &self.root,
            &["diff", "--name-only", "--no-renames", "HEAD"],
        )?));
        paths.extend(lines(&git(
            &self.root,
            &["ls-files", "--others", "--exclude-standard"],
        )?));
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}

fn relative_to(here: &Path, root: &Path, named: &str) -> Result<String, String> {
    let mut lexical = PathBuf::new();
    for part in here.join(named).components() {
        match part {
            Component::ParentDir => {
                lexical.pop();
            }
            Component::CurDir => {}
            other => lexical.push(other),
        }
    }
    let full = match (lexical.parent(), lexical.file_name()) {
        (Some(dir), Some(name)) => dir
            .canonicalize()
            .map(|dir| dir.join(name))
            .unwrap_or_else(|_| lexical.clone()),
        _ => lexical.clone(),
    };
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    match full.strip_prefix(&root) {
        Ok(inside) if !inside.as_os_str().is_empty() => {
            Ok(inside.to_string_lossy().replace('\\', "/"))
        }
        _ => Err(format!(
            "`{named}` names no file inside the repository; name files inside the workspace"
        )),
    }
}

fn lines(text: &str) -> Vec<String> {
    text.lines()
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

fn git(root: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .map_err(|error| format!("git does not start: {error}"))?;
    match output.status.success() {
        true => Ok(String::from_utf8_lossy(&output.stdout).into_owned()),
        false => Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )),
    }
}
