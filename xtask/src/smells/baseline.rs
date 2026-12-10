//! Reading, writing, and comparing `xtask/smells.baseline`.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

pub(super) fn read(path: &Path) -> Result<BTreeMap<String, usize>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read `{}`: {error}", path.display()))?;
    parse(&text)
}

pub(super) fn parse(text: &str) -> Result<BTreeMap<String, usize>, String> {
    let mut map = BTreeMap::new();
    for (idx, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((name, val_s)) = line.split_once(' ') else {
            return Err(format!("invalid baseline line {}: `{line}`", idx + 1));
        };
        let count: usize = val_s
            .trim()
            .parse()
            .map_err(|error| format!("invalid baseline count at line {}: {error}", idx + 1))?;
        map.insert(name.to_string(), count);
    }
    Ok(map)
}

pub(super) fn write(path: &Path, counts: &BTreeMap<String, usize>) -> Result<(), String> {
    let rendered: String = counts
        .iter()
        .map(|(name, count)| format!("{name} {count}\n"))
        .collect();
    std::fs::write(path, rendered)
        .map_err(|error| format!("cannot write `{}`: {error}", path.display()))
}

pub(super) fn compare(
    current: &BTreeMap<String, usize>,
    baseline: &BTreeMap<String, usize>,
    label: &str,
) -> Vec<String> {
    let mut failures = Vec::new();
    for (name, &now) in current {
        let limit = baseline.get(name).copied().unwrap_or(0);
        if now > limit {
            failures.push(format!(
                "`{name}` rose from {limit} ({label}) to {now}: fix the violation instead of raising the baseline"
            ));
        }
    }
    failures
}

/// Reads `xtask/smells.baseline` from the merge base with `origin/main` when
/// available, so a PR cannot raise a count and the baseline together.
pub(super) fn read_merge_base(root: &Path) -> Option<BTreeMap<String, usize>> {
    let base = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["merge-base", "HEAD", "origin/main"])
        .output()
        .ok()?;
    if !base.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&base.stdout).trim().to_string();
    let show = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["show", &format!("{sha}:xtask/smells.baseline")])
        .output()
        .ok()?;
    if !show.status.success() {
        return None;
    }
    parse(&String::from_utf8_lossy(&show.stdout)).ok()
}
