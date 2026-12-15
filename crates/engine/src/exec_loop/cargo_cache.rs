//! Private Cargo locks, Git databases and checkouts for Rust worktrees. Git alternates
//! reuse allowed objects without copying host configuration, credentials or writable refs.
//! The existing sandbox read policy still applies to the registry and every object read.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use yunta_domain::config::{Config, ReadMode};

use super::confinement::expand_home_path;

pub(super) fn configure(
    env: &mut BTreeMap<String, String>,
    tree: &Path,
    scratch: &Path,
    home: &Path,
    config: &Config,
    readable: &[PathBuf],
) -> io::Result<()> {
    if !tree.join("Cargo.toml").is_file() {
        return Ok(());
    }
    let cargo = home.join(".cargo");
    let db = cargo.join("git/db");
    let denied = |path: &Path| {
        config.permissions.read_deny.iter().any(|raw| {
            let deny = expand_home_path(raw, home);
            path.starts_with(&deny) || deny.starts_with(path)
        })
    };
    // Only enumerate the host cache when the entire directory is readable.
    if (config.permissions.read_mode != ReadMode::Open
        && !readable.iter().any(|p| db.starts_with(p)))
        || denied(&db)
        || [&cargo, &cargo.join("git"), &db]
            .iter()
            .any(|p| !p.symlink_metadata().is_ok_and(|m| m.is_dir()))
    {
        return Ok(());
    }
    let private = tempfile::Builder::new()
        .prefix("cargo-")
        .tempdir_in(scratch)?;
    let root = private.path().canonicalize()?;
    let registry = cargo.join("registry");
    if !denied(&registry) && registry.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        std::os::unix::fs::symlink(&registry, root.join("registry"))?;
    }
    for source in fs::read_dir(db)? {
        let source = source?;
        if !source.file_type()?.is_dir() {
            continue;
        }
        let objects = source.path().join("objects");
        if !objects.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let Some(path) = objects.to_str().filter(|p| !p.contains(['\r', '\n'])) else {
            continue;
        };
        let target = root.join("git/db").join(source.file_name());
        fs::create_dir_all(target.join("objects/info"))?;
        fs::create_dir_all(target.join("refs/heads"))?;
        fs::write(target.join("HEAD"), "ref: refs/heads/main\n")?;
        fs::write(target.join("config"), "[core]\n\tbare = true\n")?;
        fs::write(target.join("objects/info/alternates"), format!("{path}\n"))?;
    }
    let value = root
        .to_str()
        .ok_or_else(|| io::Error::other("Cargo scratch path requires UTF-8"))?;
    env.insert("CARGO_HOME".into(), value.into());
    // The session owns its scratch directory for the full lifetime of the child.
    drop(private.keep());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_database_reuses_only_readable_objects_and_never_host_credentials() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let cache = home.join(".cargo");
        let db = cache.join("git/db/repo");
        fs::create_dir_all(db.join("objects")).unwrap();
        fs::write(db.join("config"), "private").unwrap();
        fs::write(cache.join("credentials.toml"), "private").unwrap();
        fs::write(home.join("Cargo.toml"), "").unwrap();
        let mut config = Config::default();
        let mut env = BTreeMap::new();
        let allowed = std::slice::from_ref(&cache);
        configure(&mut env, home, home, home, &config, allowed).unwrap();
        let first = PathBuf::from(env.get("CARGO_HOME").unwrap());
        assert!(!first.join("credentials.toml").exists());
        let copy = first.join("git/db/repo");
        assert_eq!(
            fs::read_to_string(copy.join("objects/info/alternates"))
                .unwrap()
                .trim(),
            db.join("objects").to_str().unwrap()
        );
        fs::remove_file(copy.join("config")).unwrap();
        assert_eq!(fs::read_to_string(db.join("config")).unwrap(), "private");
        configure(&mut env, home, home, home, &config, allowed).unwrap();
        assert_ne!(PathBuf::from(env.get("CARGO_HOME").unwrap()), first);
        config.permissions.read_deny.push("~/.cargo/git".into());
        env.clear();
        configure(&mut env, home, home, home, &config, allowed).unwrap();
        assert!(!env.contains_key("CARGO_HOME"));
    }
}
