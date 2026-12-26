//! Operator-provided cache templates. Names bind private, per-child directories to
//! environment variables. Only the explicit seed is copied. Links into an external
//! cache stay links, so the child's read policy controls all access to their targets.
//! Build tools can fingerprint absolute source paths and modification times. Sequential
//! commands in a checkout see the same paths and seed timestamps, with no mutable
//! state passing from one process to another.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use yunta_domain::id::Digest;

use crate::env::allows_cache_binding;

pub(super) struct PrivateCopy {
    pub owner: tempfile::TempDir,
    pub root: PathBuf,
}

fn allocate(scratch: &Path, templates: &Path, checkout: Option<&Path>) -> io::Result<PrivateCopy> {
    let private = fs::Permissions::from_mode(0o700);
    let mut parent = scratch;
    if let Some(tree) = checkout {
        let tree = tree.canonicalize()?;
        let key = Digest::of_bytes(tree.as_os_str().as_encoded_bytes());
        let data = templates.parent().ok_or_else(|| invalid(templates))?;
        // Exclusive creation is the lease. Only its child is writable, so the
        // confined process cannot rename the lease or claim another checkout.
        match tempfile::Builder::new()
            .permissions(private.clone())
            .prefix(&format!("cache-{}", key.hex()))
            .rand_bytes(0)
            .tempdir_in(data)
        {
            Ok(owner) => {
                let root = owner.path().canonicalize()?.join("private");
                // Seatbelt grants access to resolved paths, and a descendant can
                // outlive cleanup. Keep the public name stable while each profile
                // grants access only to its own fresh target. A Linux bind mount
                // already pins the private directory to one mount namespace.
                #[cfg(target_os = "macos")]
                {
                    let backing = tempfile::Builder::new()
                        .permissions(private)
                        .prefix("copy-")
                        .tempdir_in(owner.path())?;
                    symlink(backing.path().canonicalize()?, &root)?;
                    // The enclosing TempDir now owns the backing directory.
                    drop(backing.keep());
                }
                #[cfg(not(target_os = "macos"))]
                fs::create_dir(&root)?;
                return Ok(PrivateCopy { owner, root });
            }
            // Never open, reuse or remove a busy or abandoned path.
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => parent = data,
            Err(err) => return Err(err),
        }
    }
    let owner = tempfile::Builder::new()
        .permissions(private)
        .prefix("cache-")
        .tempdir_in(parent)?;
    let root = owner.path().canonicalize()?;
    Ok(PrivateCopy { owner, root })
}

pub(super) fn configure(
    env: &mut BTreeMap<String, String>,
    scratch: &Path,
    templates: &Path,
    checkout: Option<&Path>,
) -> io::Result<Option<PrivateCopy>> {
    match templates.symlink_metadata() {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
        Ok(meta) if !meta.is_dir() => return Err(invalid(templates)),
        _ => {}
    }
    let mut private = None;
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
            || !allows_cache_binding(&name)
        {
            return Err(invalid(&source));
        }
        if env.contains_key(&name) {
            continue;
        }
        let copy = match &private {
            Some(copy) => copy,
            None => private.insert(allocate(scratch, templates, checkout)?),
        };
        let target = copy.root.join(&name);
        yunta_blocking::run(|| copy_template(&source, &target))?;
        env.insert(
            name,
            target.to_str().ok_or_else(|| invalid(&target))?.into(),
        );
    }
    Ok(private)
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
            fs::copy(path, &dst)?;
            fs::set_permissions(&dst, fs::Permissions::from_mode(0o600))?;
            fs::File::open(dst)?.set_modified(meta.modified()?)?;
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
        assert!(configure(&mut env, home, &templates, None)
            .unwrap()
            .is_none());
        assert!(env.is_empty());
        fs::create_dir_all(templates.join("TOOL_HOME/index")).unwrap();
        fs::create_dir(templates.join("OTHER_CACHE")).unwrap();
        fs::create_dir(templates.join("npm_config_cache")).unwrap();
        let seed = templates.join("TOOL_HOME/index/state");
        fs::write(&seed, "clean").unwrap();
        symlink(
            home.join("unavailable"),
            templates.join("TOOL_HOME/packages"),
        )
        .unwrap();
        let guard = configure(&mut env, home, &templates, None).unwrap();
        assert!(Path::new(env.get("npm_config_cache").unwrap()).is_dir());
        let first = Path::new(env.get("TOOL_HOME").unwrap());
        assert!(first.starts_with(home.canonicalize().unwrap()));
        assert_eq!(
            fs::read_link(first.join("packages")).unwrap(),
            home.join("unavailable")
        );
        fs::write(first.join("index/state"), "edited").unwrap();
        let mut next = BTreeMap::from([("OTHER_CACHE".into(), "configured".into())]);
        let _second_guard = configure(&mut next, home, &templates, None).unwrap();
        let second = Path::new(next.get("TOOL_HOME").unwrap());
        assert_ne!(first, second);
        assert!(Path::new(env.get("OTHER_CACHE").unwrap()).is_dir());
        drop(guard);
        assert!(!first.exists());
        assert_eq!(
            fs::read_to_string(second.join("index/state")).unwrap(),
            "clean"
        );
        assert_eq!(fs::read_to_string(seed).unwrap(), "clean");
        assert_eq!(next.get("OTHER_CACHE").unwrap(), "configured");
    }

    #[test]
    fn command_paths_exclude_concurrent_copies_other_checkouts_and_abandoned_links() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let templates = home.join("cache-templates");
        let seed = templates.join("INDEX/state");
        fs::create_dir_all(seed.parent().unwrap()).unwrap();
        fs::write(&seed, "clean").unwrap();
        let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1000);
        fs::File::open(&seed).unwrap().set_modified(time).unwrap();
        let checkout = home.join("tree");
        fs::create_dir(&checkout).unwrap();
        let prepare = |tree: &Path| {
            let mut env = BTreeMap::new();
            configure(&mut env, home, &templates, Some(tree))
                .unwrap()
                .unwrap()
        };
        let first = prepare(&checkout);
        let expected = first.root.clone();
        let lease = first.owner.path().to_owned();
        assert_eq!(lease.metadata().unwrap().permissions().mode() & 0o077, 0);
        assert_eq!(
            expected
                .join("INDEX/state")
                .metadata()
                .unwrap()
                .modified()
                .unwrap(),
            time
        );
        fs::write(expected.join("INDEX/state"), "changed").unwrap();
        let concurrent = prepare(&checkout);
        assert_ne!(concurrent.root, expected);
        assert_eq!(
            fs::read_to_string(concurrent.root.join("INDEX/state")).unwrap(),
            "clean"
        );
        drop(first);
        assert_ne!(prepare(home).root, expected);
        let again = prepare(&checkout.join("."));
        assert_eq!(again.root, expected);
        assert_eq!(
            fs::read_to_string(expected.join("INDEX/state")).unwrap(),
            "clean"
        );
        drop(again);
        symlink(&templates, &lease).unwrap();
        assert_ne!(prepare(&checkout).root, expected);
        assert!(lease.is_symlink());
        assert!(!templates.join("private").exists());
        assert_eq!(fs::read_to_string(seed).unwrap(), "clean");
    }

    #[test]
    fn rejects_redirected_or_sensitive_templates() {
        for key in [
            "LD_PRELOAD",
            "YUNTA_SOCKET",
            "No_Proxy",
            "https_proxy",
            "GIT_CONFIG_PARAMETERS",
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
                configure(&mut BTreeMap::new(), base, &templates, None).is_err(),
                "{key}"
            );
        }
    }
}
