//! Puts the home of the tools on the disk of a macOS box, and takes it away.
//!
//! A box writes in the folder of its session, and so may a process of it that outlived it. The
//! daemon makes the home and removes it in a folder beside that one, where no box writes, and
//! moves it in and out whole. Done inside, a link put there in the middle of the work would lead
//! the daemon to the files of the person.

use std::fs;
use std::io;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use rustix::fs::{chmodat, AtFlags, Mode, CWD};

use super::{remove_all, Stand, ToolsHome, WRITTEN};
use crate::confinement::{is_leaf_glob, leaf_glob_matches};

impl ToolsHome {
    /// Puts it in its place, for the one process that starts next. `None` where it covers the
    /// person's: the backend makes it. What the box hides, in `hidden`, is in no copy.
    pub(crate) fn furnish(&self, hidden: &[PathBuf]) -> io::Result<Option<FurnishedHome>> {
        if !self.stands_apart() {
            return Ok(None);
        }
        // A process that ran before in this session may have left one, and this one starts clean.
        discard(&self.path)?;
        let aside = aside(&self.path)?;
        let home = aside.path().join("home");
        fs::create_dir(&home)?;
        for place in &self.shown {
            self.show(place, &home, hidden)?;
        }
        fs::rename(&home, &self.path)?;
        Ok(Some(FurnishedHome(self.path.clone())))
    }

    /// Puts what the person has at `place` in the same place of `home`, or what stands for it.
    fn show(&self, place: &Path, home: &Path, hidden: &[PathBuf]) -> io::Result<()> {
        let (theirs, own) = (self.person.join(place), home.join(place));
        let holds_another = |(folder, ..): &(&str, Stand, Stand)| {
            Path::new(folder) != place && Path::new(folder).starts_with(place)
        };
        if WRITTEN.iter().any(holds_another) {
            fs::create_dir_all(&own)?;
            // What the daemon cannot read, a box of the same account cannot either.
            for entry in fs::read_dir(&theirs).into_iter().flatten().flatten() {
                self.show(&place.join(entry.file_name()), home, hidden)?;
            }
            return Ok(());
        }
        let stand = self.stand(place);
        if stand == Stand::Nothing {
            return Ok(());
        }
        if let Some(parent) = own.parent() {
            fs::create_dir_all(parent)?;
        }
        if stand == Stand::Theirs {
            return symlink(&theirs, &own);
        }
        let whole = !hidden.iter().any(|path| self.hides(path, &theirs));
        if whole && reflink_copy::reflink(&theirs, &own).is_err() {
            // best-effort: without a copy, the tool starts a folder of its own.
            let _ = remove_all(&own);
        }
        Ok(())
    }

    /// Whether `hidden`, a path or a leaf glob that the box hides, takes something of `folder`
    /// away: the folder itself, one above it in the home of the person, or something inside.
    fn hides(&self, hidden: &Path, folder: &Path) -> bool {
        if self.person.starts_with(hidden) {
            // The whole home is hidden, and the folder is one of the places the box may read.
            return false;
        }
        let (Some(parent), Some(name)) = (hidden.parent(), hidden.file_name()) else {
            return true;
        };
        let inside = if is_leaf_glob(hidden) { parent } else { hidden };
        inside.starts_with(folder)
            || folder.ancestors().any(|path| {
                path.parent() == Some(parent)
                    && path
                        .file_name()
                        .zip(name.to_str())
                        .is_some_and(|(it, glob)| {
                            it.to_str().is_some_and(|it| leaf_glob_matches(glob, it))
                        })
            })
    }
}

/// The home of one process, on the disk for as long as the process runs.
pub(crate) struct FurnishedHome(PathBuf);

impl Drop for FurnishedHome {
    fn drop(&mut self) {
        // best-effort: what is left goes with the folder of the session.
        let _ = discard(&self.0);
    }
}

/// A folder beside the one of the session that `home` is in, for the work of the daemon.
fn aside(home: &Path) -> io::Result<tempfile::TempDir> {
    let beside = home.parent().and_then(Path::parent).ok_or_else(|| {
        let text = format!("`{}` is in the folder of no session", home.display());
        io::Error::new(io::ErrorKind::InvalidInput, text)
    })?;
    tempfile::Builder::new().prefix("home-").tempdir_in(beside)
}

/// Takes `home` out of its place now, and removes what it holds on a thread of its own: a copy of
/// what a package manager downloaded has a file for each thing in it, which can take the file
/// system many seconds, and nobody has to wait for that.
fn discard(home: &Path) -> io::Result<()> {
    if home.symlink_metadata().is_err() {
        return Ok(());
    }
    // best-effort: a folder that a tool closed to writing does not move, and the move says so.
    let _ = chmodat(CWD, home, Mode::RWXU, AtFlags::SYMLINK_NOFOLLOW);
    let gone = aside(home)?;
    fs::rename(home, gone.path().join("home"))?;
    std::thread::Builder::new()
        .name("remove-home".to_string())
        .spawn(move || {
            // best-effort: what stays goes with the folders of the run.
            let _ = remove_all(gone.path());
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    fn write(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "theirs").unwrap();
    }

    /// Go closes each module to writing, and the folder that holds one cannot be removed as it is.
    #[test]
    fn what_a_tool_closed_to_writing_is_removed_too() {
        let root = tempfile::tempdir().unwrap();
        let module = root.path().join("home/go/pkg/mod/left@v1.0.0");
        write(&module.join("inner/go.mod"));
        for folder in [module.join("inner"), module.clone()] {
            fs::set_permissions(folder, fs::Permissions::from_mode(0o555)).unwrap();
        }
        assert!(fs::remove_dir_all(root.path().join("home")).is_err());
        remove_all(&root.path().join("home")).unwrap();
        assert!(!root.path().join("home").exists());
    }

    /// Each thing is where its tool looks for it: a link where the tool only reads, a copy where
    /// it writes in a box that can download, and nothing where it would not start.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_home_has_each_thing_of_the_person_in_its_place() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let person = root.join("person");
        let places = [".cargo", ".cache/uv", ".npm", "go", "tool.conf"];
        for file in [
            ".cargo/bin/cargo",
            ".cache/uv/wheel",
            ".npm/index",
            ".npm/keys/one.key",
            "go/bin/gopls",
            "go/pkg/mod/one",
            "tool.conf",
            ".ssh/id",
        ] {
            write(&person.join(file));
        }
        fs::create_dir(root.join("session")).unwrap();
        let readable: Vec<PathBuf> = places.iter().map(|place| person.join(place)).collect();
        let mut home = ToolsHome::new(&root.join("session"), &person, &readable);
        let own = home.path.clone();
        let is_link = |place: &str| own.join(place).is_symlink();

        let kept = home.furnish(std::slice::from_ref(&person)).unwrap();
        for link in [".cargo", ".npm", "go/bin", "go/pkg", "tool.conf"] {
            assert!(is_link(link), "{link}");
        }
        for absent in [".cache/uv", ".ssh"] {
            assert!(!own.join(absent).exists(), "{absent}");
        }
        drop(kept);
        assert!(!own.exists());

        home.downloads = true;
        let hidden = [person.clone(), person.join(".npm/keys/*.key")];
        let _kept = home.furnish(&hidden).unwrap();
        assert!(is_link(".cargo") && is_link("go/bin"));
        for copy in [".cache/uv/wheel", "go/pkg/mod/one"] {
            assert_eq!(fs::read_to_string(own.join(copy)).unwrap(), "theirs");
        }
        assert!(!is_link(".cache/uv") && !is_link("go/pkg"));
        assert!(!own.join(".npm").exists(), "a copy holds a hidden file");
        assert!(!person.join("go/pkg/mod/one").is_symlink());
    }

    /// A process of a box that outlived it can put a link where the home of the next one goes.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_link_in_the_place_of_a_home_leads_the_daemon_nowhere() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let (session, person) = (root.join("session"), root.join("person"));
        write(&person.join("notes/one"));
        fs::create_dir(&session).unwrap();
        let home = ToolsHome::new(&session, &person, &[]);
        symlink(person.join("notes"), &home.path).unwrap();
        let kept = home.furnish(&[]).unwrap();
        assert!(home.path.is_dir() && !home.path.is_symlink());
        drop(kept);
        assert_eq!(fs::read_dir(person.join("notes")).unwrap().count(), 1);
    }

    /// A copy would show what the box hides, wherever in it that is.
    #[test]
    fn a_hidden_path_takes_away_the_copy_of_a_folder_it_touches() {
        let home = ToolsHome {
            path: "/data/session/home".into(),
            person: "/people/ana".into(),
            shown: vec![".npm".into()],
            downloads: true,
        };
        let folder = Path::new("/people/ana/.npm");
        for hidden in [
            "/people/ana/.npm",
            "/people/ana/.npm/_auth",
            "/people/ana/.npm/keys/*.key",
            "/people/ana/.n*",
        ] {
            assert!(home.hides(Path::new(hidden), folder), "{hidden}");
        }
        for hidden in [
            "/people/ana",
            "/people",
            "/people/ana/.ssh",
            "/people/ana/.npm-other",
            "/people/ana/*.key",
        ] {
            assert!(!home.hides(Path::new(hidden), folder), "{hidden}");
        }
    }
}
