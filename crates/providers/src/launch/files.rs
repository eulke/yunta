//! [`write_launch_files`]: puts a launch's files in place before its process starts, and
//! [`PrivateFiles`], which removes the ones holding a credential once the process ends.
//!
//! Whoever spawns the launch's processes writes them and holds the [`PrivateFiles`] until the
//! last one ends, not the caller that derived the launch: a private file must disappear when its
//! process ends, and only the spawner sees that moment. A session's driver writes them per
//! process; model discovery writes them for its one process; the provider probe writes them once
//! for the several short processes it runs under one launch.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::{LaunchEntry, LaunchFile};

/// The private files one launch wrote. Each holds a credential, so they are removed when the
/// process ends, when the session closes, or when this value drops, whichever comes first.
#[derive(Debug, Default)]
pub struct PrivateFiles {
    paths: Mutex<Vec<PathBuf>>,
}

impl PrivateFiles {
    /// Removes the files now; a later call or the drop removes nothing more.
    pub fn remove_now(&self) {
        let taken = self
            .paths
            .lock()
            .map(|mut paths| std::mem::take(&mut *paths))
            .unwrap_or_default();
        for path in taken {
            // best-effort: a file already gone has nothing left to remove.
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Drop for PrivateFiles {
    fn drop(&mut self) {
        self.remove_now();
    }
}

/// Writes `files` in order. A file replaces whatever name sits at its path, a symbolic link
/// included, through a sibling temporary renamed over it, so a link planted at the path is never
/// followed; a private file is readable by its owner alone. A link replaces a file or link at its
/// path unless it already points at its target. An absent entry removes a file or link at its
/// path. A directory at any of these paths is an error.
///
/// # Errors
///
/// The first I/O error; the private files written before it are removed when the returned
/// error drops them.
pub async fn write_launch_files(files: &[LaunchFile]) -> std::io::Result<PrivateFiles> {
    let files = files.to_vec();
    tokio::task::spawn_blocking(move || {
        let written = PrivateFiles::default();
        for file in &files {
            if let Some(parent) = file.path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            match &file.entry {
                LaunchEntry::File { text, private } => {
                    if *private {
                        if let Ok(mut paths) = written.paths.lock() {
                            paths.push(file.path.clone());
                        }
                    }
                    write_replacing(&file.path, text.as_bytes(), *private)?;
                }
                LaunchEntry::Link { target } => link_replacing(&file.path, target)?,
                LaunchEntry::Absent => remove_entry(&file.path)?,
            }
        }
        Ok(written)
    })
    .await
    .map_err(std::io::Error::other)?
}

/// How deep [`remove_private_files_left_by_a_crash`] looks under each root: a session's private
/// file sits at `r/<run>/s/<session>/<file>` and the probe's at `b/<scratch>/s/<file>`, so six
/// levels reach both without walking a whole worktree.
const LEFT_PRIVATE_FILES_MAX_DEPTH: usize = 6;

/// Removes the private launch files, and their interrupted temporaries, that a daemon crash or
/// `SIGKILL` left under `<data_dir>/r` (sessions) and `<data_dir>/b` (model discovery and the
/// probe): the [`PrivateFiles`] that would have removed them never dropped. It follows no
/// symbolic link. The daemon calls it once at start, before it launches anything.
///
/// The one private file a launch writes is Claude Code's gateway settings, which can carry the
/// credential, so that name and its temporary are what it removes.
pub fn remove_private_files_left_by_a_crash(data_dir: &Path) {
    let name = crate::claude::CLAUDE_GATEWAY_SETTINGS_FILENAME;
    let temporary = temporary_name(name);
    for root in ["r", "b"] {
        remove_named_files(&data_dir.join(root), &[name, &temporary], 0);
    }
}

fn remove_named_files(dir: &Path, names: &[&str], depth: usize) {
    if depth > LEFT_PRIVATE_FILES_MAX_DEPTH {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        // The entry's own type: a symbolic link is neither a directory nor a file here.
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            remove_named_files(&entry.path(), names, depth + 1);
        } else if kind.is_file()
            && entry
                .file_name()
                .to_str()
                .is_some_and(|found| names.contains(&found))
        {
            // best-effort: a file another process removed first has nothing left to remove.
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// The sibling a file is written to before it is renamed over its path.
fn temporary_name(name: &str) -> String {
    format!(".{name}.yunta-write")
}

fn write_replacing(path: &Path, bytes: &[u8], private: bool) -> std::io::Result<()> {
    let name = path
        .file_name()
        .map_or_else(|| "file".into(), |name| name.to_string_lossy().into_owned());
    let temporary = path.with_file_name(temporary_name(&name));
    // best-effort: a temporary left by an interrupted write is replaced below.
    let _ = std::fs::remove_file(&temporary);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    set_owner_only(&mut options, private);
    let out = options.open(&temporary)?;
    // Every step after the temporary exists ends here: it holds what the file would have held, a
    // credential included, so a failure removes it before returning.
    let placed = fill_and_rename(out, bytes, &temporary, path);
    if placed.is_err() {
        // best-effort: the write already failed, and that error is the one returned.
        let _ = std::fs::remove_file(&temporary);
    }
    placed
}

/// Writes `bytes` into `out`, the open `temporary`, and renames it over `path`.
fn fill_and_rename(
    mut out: std::fs::File,
    bytes: &[u8],
    temporary: &Path,
    path: &Path,
) -> std::io::Result<()> {
    use std::io::Write as _;

    out.write_all(bytes)?;
    out.sync_all()?;
    drop(out);
    if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir()) {
        return Err(std::io::Error::other(format!(
            "`{}` is a directory",
            path.display()
        )));
    }
    std::fs::rename(temporary, path)
}

/// Makes the file `options` creates readable by its owner alone when `private`, and by anyone
/// otherwise.
#[cfg(unix)]
fn set_owner_only(options: &mut std::fs::OpenOptions, private: bool) {
    use std::os::unix::fs::OpenOptionsExt as _;
    options.mode(if private { 0o600 } else { 0o644 });
}

/// A system without Unix modes has no owner-only bit to set.
#[cfg(not(unix))]
fn set_owner_only(_options: &mut std::fs::OpenOptions, _private: bool) {}

fn link_replacing(path: &Path, target: &Path) -> std::io::Result<()> {
    if std::fs::read_link(path).is_ok_and(|current| current == target) {
        return Ok(());
    }
    remove_entry(path)?;
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, path)
    }
    #[cfg(not(unix))]
    {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            format!(
                "cannot link `{}` to `{}` on this system",
                path.display(),
                target.display()
            ),
        ))
    }
}

fn remove_entry(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Err(std::io::Error::other(format!(
            "`{}` is a directory",
            path.display()
        ))),
        Ok(_) => std::fs::remove_file(path),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    #[tokio::test]
    async fn files_replace_planted_links_private_ones_go_when_the_guard_drops() {
        let dir = tempfile::TempDir::new().unwrap();
        let outside = dir.path().join("outside.txt");
        std::fs::write(&outside, "untouched").unwrap();
        let home = dir.path().join("conversation/home");
        std::fs::create_dir_all(&home).unwrap();
        std::os::unix::fs::symlink(&outside, home.join("config.toml")).unwrap();
        std::fs::write(home.join("auth.lock"), "stale").unwrap();
        let login = dir.path().join("person-auth.json");
        let settings = dir.path().join("session/settings.json");

        let files = vec![
            LaunchFile {
                path: home.join("config.toml"),
                entry: LaunchEntry::File {
                    text: "cli_auth_credentials_store = \"file\"\n".to_string(),
                    private: false,
                },
            },
            LaunchFile {
                path: home.join("auth.json"),
                entry: LaunchEntry::Link {
                    target: login.clone(),
                },
            },
            LaunchFile {
                path: home.join("auth.lock"),
                entry: LaunchEntry::Absent,
            },
            LaunchFile {
                path: settings.clone(),
                entry: LaunchEntry::File {
                    text: "{\"env\":{}}".to_string(),
                    private: true,
                },
            },
        ];
        let private = write_launch_files(&files).await.unwrap();

        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "untouched");
        assert!(!std::fs::symlink_metadata(home.join("config.toml"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read_link(home.join("auth.json")).unwrap(), login);
        assert!(std::fs::symlink_metadata(home.join("auth.lock")).is_err());
        let mode = std::fs::metadata(&settings).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // A second launch of the same conversation keeps the link and rewrites the file.
        let again = write_launch_files(&files[..2]).await.unwrap();
        assert_eq!(std::fs::read_link(home.join("auth.json")).unwrap(), login);
        drop(again);

        drop(private);
        assert!(!settings.exists());
        assert!(home.join("config.toml").exists());
    }

    /// A write that fails once its temporary exists removes the temporary, which holds what the
    /// file would have held: a directory at the path refuses the write, and so does a rename the
    /// file system refuses, as APFS refuses a name that is not UTF-8.
    #[tokio::test]
    async fn a_write_that_fails_after_its_temporary_exists_leaves_no_temporary() {
        let dir = tempfile::TempDir::new().unwrap();
        let temporaries_left = || {
            std::fs::read_dir(dir.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|name| name.ends_with(".yunta-write"))
                .collect::<Vec<_>>()
        };
        let file = |path: PathBuf| LaunchFile {
            path,
            entry: LaunchEntry::File {
                text: r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"sk-private"}}"#.to_string(),
                private: true,
            },
        };
        let occupied = dir.path().join("settings.json");
        std::fs::create_dir_all(occupied.join("inside")).unwrap();
        assert!(write_launch_files(&[file(occupied)]).await.is_err());
        assert_eq!(temporaries_left(), Vec::<String>::new());

        #[cfg(target_os = "macos")]
        {
            use std::os::unix::ffi::OsStrExt as _;

            let refused = dir
                .path()
                .join(std::ffi::OsStr::from_bytes(b"settings-\xff.json"));
            assert!(write_launch_files(&[file(refused)]).await.is_err());
            assert_eq!(temporaries_left(), Vec::<String>::new());
        }
    }

    #[test]
    fn the_private_files_a_crash_left_go_at_the_next_start_and_no_link_is_followed() {
        let dir = tempfile::TempDir::new().unwrap();
        let data_dir = dir.path().join("data");
        let name = crate::claude::CLAUDE_GATEWAY_SETTINGS_FILENAME;
        let session = data_dir.join("r/run-1/s/sess-1").join(name);
        let interrupted = data_dir.join("r/run-1/s/sess-2").join(temporary_name(name));
        let probe = data_dir.join("b/p1/s").join(name);
        for left in [&session, &interrupted, &probe] {
            std::fs::create_dir_all(left.parent().unwrap()).unwrap();
            std::fs::write(left, r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"left"}}"#).unwrap();
        }
        let unrelated = data_dir.join("r/run-1/s/sess-1/settings.json");
        std::fs::write(&unrelated, "{}").unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join(name), "{}").unwrap();
        std::os::unix::fs::symlink(&outside, data_dir.join("r/run-link")).unwrap();
        std::os::unix::fs::symlink(outside.join(name), data_dir.join("b").join(name)).unwrap();

        remove_private_files_left_by_a_crash(&data_dir);

        for left in [&session, &interrupted, &probe] {
            assert!(!left.exists(), "{}", left.display());
        }
        assert!(unrelated.exists());
        assert!(outside.join(name).exists());
        assert!(std::fs::symlink_metadata(data_dir.join("b").join(name)).is_ok());
    }
}
