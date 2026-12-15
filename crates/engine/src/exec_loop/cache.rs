//! Operator-provided cache templates. Names bind private, per-child directories to
//! environment variables. Only the explicit seed is copied. Links into an external
//! cache stay links, so the child's read policy controls all access to their targets.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::{symlink, MetadataExt};
use std::path::Path;

use yunta_sandbox::env::{is_loader_injection_var, is_secret_shaped_var};

pub(super) fn configure(
    env: &mut BTreeMap<String, String>,
    scratch: &Path,
    data_dir: &Path,
) -> io::Result<()> {
    let templates = data_dir.join("cache-templates");
    match templates.symlink_metadata() {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
        Ok(meta) if !meta.is_dir() => return Err(invalid(&templates)),
        _ => {}
    }
    let private = tempfile::Builder::new()
        .prefix("cache-")
        .tempdir_in(scratch)?;
    let root = private.path().canonicalize()?;
    for entry in fs::read_dir(templates)? {
        let entry = entry?;
        let source = entry.path();
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| invalid(&source))?;
        if !entry.file_type()?.is_dir()
            || !name.starts_with(|c: char| c.is_ascii_alphabetic())
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            || is_loader_injection_var(&name)
            || is_secret_shaped_var(&name)
        {
            return Err(invalid(&source));
        }
        if env.contains_key(&name) {
            continue;
        }
        let target = root.join(&name);
        copy_template(&source, &target)?;
        env.insert(
            name,
            target.to_str().ok_or_else(|| invalid(&target))?.into(),
        );
    }
    // The enclosing session owns scratch until every confined process exits.
    drop(private.keep());
    Ok(())
}

fn invalid(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("invalid cache template {}", path.display()),
    )
}

fn copy_template(source: &Path, target: &Path) -> io::Result<()> {
    for item in walkdir::WalkDir::new(source).follow_root_links(false) {
        let item = item?;
        let path = item.path();
        let relative = path.strip_prefix(source).map_err(|_| invalid(path))?;
        let dst = target.join(relative);
        let meta = item.metadata()?;
        if meta.is_dir() {
            fs::create_dir(&dst)?;
        } else if meta.is_file() && meta.nlink() == 1 {
            reflink_copy::reflink_or_copy(path, &dst)?;
            fs::set_permissions(dst, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        } else if meta.is_symlink() && path != source {
            let link = fs::read_link(path)?;
            if !link.is_absolute() {
                return Err(invalid(path));
            }
            symlink(link, dst)?;
        } else {
            return Err(invalid(path));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arbitrary_caches_are_private_per_child_and_links_are_never_traversed() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let templates = home.join("cache-templates");
        let mut env = BTreeMap::new();
        configure(&mut env, home, home).unwrap();
        assert!(env.is_empty());
        fs::create_dir_all(templates.join("TOOL_HOME/index")).unwrap();
        fs::create_dir(templates.join("OTHER_CACHE")).unwrap();
        let seed = templates.join("TOOL_HOME/index/state");
        fs::write(&seed, "clean").unwrap();
        symlink(
            home.join("unavailable"),
            templates.join("TOOL_HOME/packages"),
        )
        .unwrap();
        configure(&mut env, home, home).unwrap();
        let first = Path::new(env.get("TOOL_HOME").unwrap());
        assert!(first.starts_with(home.canonicalize().unwrap()));
        assert_eq!(
            fs::read_link(first.join("packages")).unwrap(),
            home.join("unavailable")
        );
        fs::write(first.join("index/state"), "edited").unwrap();
        let mut next = BTreeMap::from([("OTHER_CACHE".into(), "configured".into())]);
        configure(&mut next, home, home).unwrap();
        let second = Path::new(next.get("TOOL_HOME").unwrap());
        assert_ne!(first, second);
        assert_eq!(
            fs::read_to_string(second.join("index/state")).unwrap(),
            "clean"
        );
        assert_eq!(fs::read_to_string(seed).unwrap(), "clean");
        assert_eq!(next.get("OTHER_CACHE").unwrap(), "configured");
        assert!(Path::new(env.get("OTHER_CACHE").unwrap()).is_dir());
    }

    #[test]
    fn rejects_redirected_or_sensitive_templates() {
        for key in [
            "LD_PRELOAD",
            "TOOL_TOKEN",
            "../outside",
            "TOOL_HOME",
            "TOOL_CACHE",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path();
            let templates = base.join("cache-templates");
            fs::create_dir(&templates).unwrap();
            let source = templates.join(key);
            match key {
                "../outside" => {
                    fs::remove_dir(&templates).unwrap();
                    symlink(base, &templates).unwrap();
                }
                "TOOL_HOME" => symlink(base, source).unwrap(),
                "TOOL_CACHE" => {
                    fs::create_dir(&source).unwrap();
                    let secret = base.join("private");
                    fs::write(&secret, "private").unwrap();
                    fs::hard_link(secret, source.join("file")).unwrap();
                }
                _ => fs::create_dir(source).unwrap(),
            }
            assert!(
                configure(&mut BTreeMap::new(), base, base).is_err(),
                "{key}"
            );
        }
    }
}
