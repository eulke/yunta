//! Machine-only `packs.mirrors` resolution (`org > user`), never reading
//! repository config. Rewrites canonical source prefixes to an internal git
//! mirror, HTTPS tarball, or local path on segment boundaries while keeping
//! the canonical source untouched for `yunta.lock`.

use std::collections::BTreeMap;

use yunta_core::Env;

use crate::{Error, Failure};

/// Prefix-rewrite rules loaded exclusively from machine layers (`org > user`),
/// ordered longest-prefix first.
#[derive(Debug, Clone, Default)]
pub(super) struct MirrorTable {
    entries: Vec<(String, String)>,
}

impl MirrorTable {
    /// Loads `packs.mirrors` exclusively from `machine_layers` (`org` then
    /// `user`). Repository `.yunta/config.yaml` is never consulted, so an
    /// untrusted repo cannot redirect pack fetches.
    pub(super) fn of(env: &Env) -> Result<Self, Error> {
        let layers = crate::project::machine_layers(env)
            .map_err(|failed| Error::Failed(Failure::new(failed)))?;
        let mut merged: BTreeMap<String, String> = BTreeMap::new();
        // `machine_layers` yields `org` first, then `user`. Normalizing
        // trailing `/` collapses `"prefix/"` and `"prefix"` to one key so
        // `org` always takes precedence via `or_insert`.
        for (_, layer) in layers {
            if let Some(packs) = layer.packs {
                for (prefix, target) in packs.mirrors {
                    merged
                        .entry(normalize_mirror_prefix(prefix))
                        .or_insert(target);
                }
            }
        }
        let mut entries: Vec<(String, String)> = merged.into_iter().collect();
        entries.sort_by(|(a, _), (b, _)| {
            let a_len = a.trim_end_matches('/').len();
            let b_len = b.trim_end_matches('/').len();
            b_len.cmp(&a_len).then_with(|| a.cmp(b))
        });
        Ok(Self { entries })
    }

    /// Rewrites `canonical_repo` (and optional `directory`) using the longest
    /// matching prefix on a segment boundary. Returns `None` if no mirror
    /// matches.
    pub(super) fn rewrite(
        &self,
        canonical_repo: &str,
        directory: Option<&str>,
    ) -> Option<(String, Option<String>)> {
        if let Some(dir) = directory {
            let full = format!("{canonical_repo}//{dir}");
            for (prefix, target) in &self.entries {
                if has_subdir(prefix) {
                    if let Some(rest) = match_prefix(&full, prefix) {
                        let joined = join_target(target, rest);
                        return Some(split_target_dir(&joined));
                    }
                }
            }
        }
        for (prefix, target) in &self.entries {
            if let Some(rest) = match_prefix(canonical_repo, prefix) {
                let joined = join_target(target, rest);
                return Some(compose_target_dir(&joined, directory));
            }
        }
        None
    }
}

/// Whether `prefix` names a `//<subdir>` after any URL scheme.
fn has_subdir(prefix: &str) -> bool {
    let after_scheme = prefix.find("://").map_or(0, |s| s + "://".len());
    prefix[after_scheme..].contains("//")
}

/// Trims trailing `/` from non-empty mirror prefixes so `"prefix/"` and
/// `"prefix"` collapse to the same key.
fn normalize_mirror_prefix(prefix: String) -> String {
    let trimmed = prefix.trim_end_matches('/');
    if trimmed.is_empty() {
        prefix
    } else {
        trimmed.to_string()
    }
}

/// Checks whether `candidate` matches `prefix` on a path/URL boundary (`""`,
/// `'/'`, `':'`, or `'?'` following the prefix without trailing `/`).
fn match_prefix<'a>(candidate: &'a str, prefix: &str) -> Option<&'a str> {
    let clean = prefix.trim_end_matches('/');
    if clean.is_empty() {
        return None;
    }
    let rest = candidate.strip_prefix(clean)?;
    if rest.is_empty() || rest.starts_with(['/', ':', '?']) {
        Some(rest)
    } else {
        None
    }
}

/// Joins `target` with matched suffix `rest` without introducing double
/// slashes (`//`).
fn join_target(target: &str, rest: &str) -> String {
    if rest.is_empty() {
        target.to_string()
    } else {
        format!("{}{}", target.trim_end_matches('/'), rest)
    }
}

/// Splits a rewritten target that may itself carry `//<subdir>` after any scheme.
fn split_target_dir(joined: &str) -> (String, Option<String>) {
    let after_scheme = joined.find("://").map_or(0, |s| s + "://".len());
    match joined[after_scheme..].find("//") {
        Some(at) => {
            let split = after_scheme + at;
            let dir = &joined[split + "//".len()..];
            let dir_opt = (!dir.is_empty()).then(|| dir.to_string());
            (joined[..split].to_string(), dir_opt)
        }
        None => (joined.to_string(), None),
    }
}

/// Composes any `//<subdir>` inside a rewritten repo target with the canonical
/// `directory` when the mirror matched the repository URL alone.
fn compose_target_dir(joined: &str, directory: Option<&str>) -> (String, Option<String>) {
    let (repo, target_dir) = split_target_dir(joined);
    let combined = match (target_dir, directory) {
        (Some(t), Some(d)) => Some(format!("{}/{}", t.trim_end_matches('/'), d)),
        (Some(t), None) => Some(t),
        (None, Some(d)) => Some(d.to_string()),
        (None, None) => None,
    };
    (repo, combined)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use yunta_core::Env;

    use super::MirrorTable;

    fn write_layer(path: &Path, yaml: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, yaml).unwrap();
    }

    #[test]
    fn org_beats_user_and_longest_prefix_wins_on_segment_boundaries() {
        let root = tempfile::tempdir().unwrap();
        let org = root.path().join("org.yaml");
        let home = root.path().join("home");
        write_layer(
            &org,
            "packs:\n  mirrors:\n    \"https://github.com/acme/\": \"https://org.corp/git/\"\n",
        );
        write_layer(
            &home.join("config.yaml"),
            "packs:\n  mirrors:\n    \"https://github.com/acme/\": \"https://user.corp/git/\"\n    \"https://github.com/acme/special\": \"https://user.corp/special.tar.gz\"\n    \"https://github.com/foo\": \"https://wrong.corp/foo\"\n",
        );
        let env = Env {
            home: Some(home.clone()),
            yunta_home: Some(home),
            org_config: Some(org),
            ..Env::default()
        };

        let table = MirrorTable::of(&env).unwrap();
        assert_eq!(
            table.rewrite("https://github.com/acme/review", None),
            Some(("https://org.corp/git/review".to_string(), None))
        );
        assert_eq!(
            table.rewrite("https://github.com/acme/special", Some("packs/sub")),
            Some((
                "https://user.corp/special.tar.gz".to_string(),
                Some("packs/sub".to_string())
            ))
        );
        assert_eq!(
            table.rewrite("https://github.com/foobar", None),
            None,
            "foo must never match foobar"
        );
    }

    #[test]
    fn mirror_table_composes_target_subdir_and_does_not_match_ssh_shorthand_for_https_rule() {
        let root = tempfile::tempdir().unwrap();
        let org = root.path().join("org.yaml");
        let home = root.path().join("home");
        write_layer(
            &org,
            "packs:\n  mirrors:\n    \"https://github.com/acme/mono\": \"https://mirror.corp/mono.git//vendor\"\n",
        );
        let env = Env {
            home: Some(home.clone()),
            yunta_home: Some(home),
            org_config: Some(org),
            ..Env::default()
        };

        let table = MirrorTable::of(&env).unwrap();
        assert_eq!(
            table.rewrite("https://github.com/acme/mono", Some("packs/review")),
            Some((
                "https://mirror.corp/mono.git".to_string(),
                Some("vendor/packs/review".to_string())
            ))
        );
        assert_eq!(
            table.rewrite("https://github.com/acme/mono", None),
            Some((
                "https://mirror.corp/mono.git".to_string(),
                Some("vendor".to_string())
            ))
        );
        assert_eq!(
            table.rewrite("git@github.com:acme/mono.git", None),
            None,
            "SSH shorthand must not match https:// mirror prefix"
        );
    }
}
