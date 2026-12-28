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
use crate::sight::Sight;

impl ToolsHome {
    /// Puts it in its place, for the one process that starts next. `None` where it covers the
    /// person's: the backend makes it. It has nothing of what `sight` hides, nor the name of it.
    pub(crate) fn furnish(&self, sight: &Sight) -> io::Result<Option<FurnishedHome>> {
        if !self.stands_apart() {
            return Ok(None);
        }
        // A process that ran before in this session may have left one, and this one starts clean.
        discard(&self.path)?;
        let aside = aside(&self.path)?;
        let home = aside.path().join("home");
        fs::create_dir(&home)?;
        for place in &self.shown {
            self.show(place, &home, sight)?;
        }
        fs::rename(&home, &self.path)?;
        Ok(Some(FurnishedHome(self.path.clone())))
    }

    /// Puts what the person has at `place` in the same place of `home`, or what stands for it.
    fn show(&self, place: &Path, home: &Path, sight: &Sight) -> io::Result<()> {
        let (theirs, own) = (self.person.join(place), home.join(place));
        if sight.hides(&theirs) {
            return Ok(());
        }
        let holds_another = |(folder, ..): &(&str, Stand, Stand)| {
            Path::new(folder) != place && Path::new(folder).starts_with(place)
        };
        if WRITTEN.iter().any(holds_another) {
            fs::create_dir_all(&own)?;
            // What the daemon cannot read, a box of the same account cannot either.
            for entry in fs::read_dir(&theirs).into_iter().flatten().flatten() {
                self.show(&place.join(entry.file_name()), home, sight)?;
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
        if !sight.hides_inside(&theirs) && reflink_copy::reflink(&theirs, &own).is_err() {
            // best-effort: without a copy, the tool starts a folder of its own.
            let _ = remove_all(&own);
        }
        Ok(())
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
        let places = [".cargo", ".cache/uv", ".m2", ".npm", "go", "tool.conf"];
        for file in [
            ".cargo/bin/cargo",
            ".cache/uv/wheel",
            ".npm/index",
            ".npm/keys/one.key",
            ".m2/settings.xml",
            ".m2/repository/one",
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

        let hides = |hidden: &[&str]| {
            let hidden: Vec<PathBuf> = hidden.iter().map(|place| person.join(place)).collect();
            Sight::with(readable.clone(), &hidden)
        };
        let kept = home.furnish(&hides(&["", ".m2/settings.xml"])).unwrap();
        for link in [
            ".cargo",
            ".m2/repository",
            ".npm",
            "go/bin",
            "go/pkg",
            "tool.conf",
        ] {
            assert!(is_link(link), "{link}");
        }
        for absent in [".cache/uv", ".m2/settings.xml", ".ssh"] {
            assert!(own.join(absent).symlink_metadata().is_err(), "{absent}");
        }
        drop(kept);
        assert!(!own.exists());

        home.downloads = true;
        let _kept = home.furnish(&hides(&["", ".npm/keys/*.key"])).unwrap();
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
        let kept = home.furnish(&Sight::with(vec![root], &[])).unwrap();
        assert!(home.path.is_dir() && !home.path.is_symlink());
        drop(kept);
        assert_eq!(fs::read_dir(person.join("notes")).unwrap().count(), 1);
    }
}
