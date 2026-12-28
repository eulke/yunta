//! The home that the tools of a box find.
//!
//! A box hides the home of the person, and nearly every tool writes in it: a cache, a history, a
//! lock. So the tools get a home of their own. It is empty but for what the box may read of the
//! person's, each thing at the place where a tool looks for it, and it goes with the process: what
//! the commands of an agent leave there never reaches the checks that judge its work.
//!
//! On Linux it is at the path of the person's, which `bwrap` covers with an empty folder. macOS
//! cannot put a folder in the place of another, so there it is a folder of the session, and `HOME`
//! names it. Not the home of the CLI of an agent, which keeps its login and its conversations in
//! the person's: only the commands it runs get this one.
//!
//! # What tools write in the folders of the person
//!
//! The box reads those folders and never writes in them, and a package manager writes each download
//! beside the others. On Linux every place that the box reads has a layer over it, which takes what
//! the tools write. macOS has no layers, so a tool that would stop there finds something else. In a
//! box that reaches hosts it is a copy, which the file system makes in one call and without copying
//! a file. A box that reaches none has nothing to add: it reads the person's, or finds no folder
//! when its tool does not start in one that it cannot write. A `bwrap` that is too old for layers
//! does the same, with an empty folder where macOS has a copy.
//!
//! # Adding a tool
//!
//! A tool that works outside and stops in a box of macOS, with its folder in
//! `permissions.read.allow`, goes in one of the two lists here. `NAMED` is for a tool that can be
//! told where the folder of the person is, and `WRITTEN` for one that writes in it. Run it in a
//! box with a network and in one without, and keep the first of `Stand` that lets it work.
//!
//! Cargo is only in `NAMED`: a copy would be at another path in each box, and it builds every
//! dependency again when the path changes. So a box of macOS has no place for a new crate, but for
//! the cache template of `CARGO_HOME`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::{fs, io};

use serde::{Deserialize, Serialize};

#[cfg(unix)]
mod furnish;

/// The home of the tools of one box.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolsHome {
    /// Where the tools find it.
    pub path: PathBuf,
    /// The home of the person, whose place it takes.
    pub person: PathBuf,
    /// The places of the person's that the box may read, relative to it. None is inside another.
    pub shown: Vec<PathBuf>,
    /// Whether the box reaches hosts to download from, more than those of the CLI in it.
    pub downloads: bool,
}

/// A folder that a tool reads, and the variable that names it. The tools of every box are told the
/// path of the person's. What most of them build in a tree names the folder, and a home is at
/// another path in each box: a Python environment would lose its interpreter. Gradle finds there
/// the dependencies that its own folder has not.
const NAMED: [(&str, &str); 10] = [
    (".asdf", "ASDF_DATA_DIR"),
    (".cargo", "CARGO_HOME"),
    (".fnm", "FNM_DIR"),
    (".gradle/caches", "GRADLE_RO_DEP_CACHE"),
    (".local/share/mise", "MISE_DATA_DIR"),
    (".nvm", "NVM_DIR"),
    (".pyenv", "PYENV_ROOT"),
    (".rbenv", "RBENV_ROOT"),
    (".rustup", "RUSTUP_HOME"),
    (".volta", "VOLTA_HOME"),
];

/// What a tool finds in the place of a folder of the person that it writes in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stand {
    /// The folder of the person, which it can only read.
    Theirs,
    /// A copy.
    Copy,
    /// Nothing, so the tool starts a folder of its own.
    Nothing,
}

/// A folder that a tool writes in, what stands for it in a box that reaches hosts, and what in one
/// that reaches none.
const WRITTEN: [(&str, Stand, Stand); 13] = [
    (".bun/install/cache", Stand::Copy, Stand::Theirs),
    (".cache/pip", Stand::Copy, Stand::Theirs),
    (".cache/uv", Stand::Copy, Stand::Nothing),
    (".gradle", Stand::Nothing, Stand::Nothing),
    (".gradle/wrapper", Stand::Copy, Stand::Copy),
    (".local/share/pnpm", Stand::Copy, Stand::Nothing),
    (".m2/repository", Stand::Copy, Stand::Theirs),
    (".m2/wrapper", Stand::Copy, Stand::Theirs),
    (".npm", Stand::Copy, Stand::Theirs),
    (".pnpm-store", Stand::Copy, Stand::Nothing),
    ("Library/Caches/pip", Stand::Copy, Stand::Theirs),
    ("Library/pnpm", Stand::Copy, Stand::Nothing),
    ("go/pkg", Stand::Copy, Stand::Theirs),
];

impl ToolsHome {
    /// The home of a box that writes in `session_dir`, hides `person` and may read `readable`.
    #[must_use]
    pub fn new(session_dir: &Path, person: &Path, readable: &[PathBuf]) -> Self {
        let mut shown: Vec<PathBuf> = readable
            .iter()
            .filter_map(|path| path.strip_prefix(person).ok())
            .filter(|place| !place.as_os_str().is_empty() && person.join(place).exists())
            .map(Path::to_path_buf)
            .collect();
        shown.sort();
        shown.dedup_by(|inner, outer| inner.starts_with(outer));
        let path = if cfg!(target_os = "macos") {
            // `home` in there is the one of a CLI that has its own, as Codex does.
            session_dir.join("tools-home")
        } else {
            person.to_path_buf()
        };
        Self {
            path,
            person: person.to_path_buf(),
            shown,
            downloads: false,
        }
    }

    /// What a tool finds at `place` when no layer over the folder of the person takes what it writes.
    fn stand(&self, place: &Path) -> Stand {
        WRITTEN
            .iter()
            .filter(|(folder, ..)| place.starts_with(folder))
            .max_by_key(|(folder, ..)| folder.len())
            .map_or(Stand::Theirs, |(_, with_hosts, with_none)| {
                if self.downloads {
                    *with_hosts
                } else {
                    *with_none
                }
            })
    }

    /// The folders of the person that a box with no layers and no copies covers with an empty one:
    /// their tools do not start in one that they cannot write.
    pub(crate) fn emptied(&self) -> impl Iterator<Item = PathBuf> + '_ {
        let inside = WRITTEN
            .iter()
            .map(|(folder, ..)| PathBuf::from(folder))
            .filter(|folder| self.shown.iter().any(|place| folder.starts_with(place)));
        self.shown
            .iter()
            .cloned()
            .chain(inside)
            .filter(|place| self.stand(place) != Stand::Theirs)
            .map(|place| self.person.join(place))
    }

    /// The place of the person's that `path` stands for, when it is in this home.
    pub(crate) fn place_of_the_person(&self, path: &Path) -> Option<PathBuf> {
        let place = path.strip_prefix(&self.path).ok()?;
        Some(self.person.join(place))
    }

    /// Whether it is a folder of its own, which the tools have to be told of, and not one that
    /// covers the person's.
    #[must_use]
    pub fn stands_apart(&self) -> bool {
        self.path != self.person
    }

    /// The variables that lead the tools there. `given` says which ones the box has already: they
    /// stay as they are, but for the home itself.
    pub(crate) fn variables(&self, given: impl Fn(&str) -> bool) -> BTreeMap<String, PathBuf> {
        if !self.stands_apart() {
            return BTreeMap::new();
        }
        let folders = NAMED
            .into_iter()
            .filter(|(place, name)| {
                self.shown
                    .iter()
                    .any(|shown| Path::new(place).starts_with(shown))
                    && !given(name)
            })
            .map(|(place, name)| (name, self.person.join(place)))
            .filter(|(_, folder)| folder.exists());
        // Programs that leave it to macOS, as Java and Swift do, read the second.
        ["HOME", "CFFIXED_USER_HOME"]
            .into_iter()
            .map(|name| (name, self.path.clone()))
            .chain(folders)
            .map(|(name, path)| (name.to_string(), path))
            .collect()
    }
}

/// Removes `folder` with all that is in it, also what a tool closed to writing, as Go does with
/// every module. For a folder where no process of a box writes any more.
pub fn remove_all(folder: &Path) -> io::Result<()> {
    if fs::remove_dir_all(folder).is_ok() {
        return Ok(());
    }
    #[cfg(unix)]
    for entry in walkdir::WalkDir::new(folder).into_iter().flatten() {
        use std::os::unix::fs::PermissionsExt as _;
        if entry.file_type().is_dir() {
            fs::set_permissions(entry.path(), fs::Permissions::from_mode(0o700))?;
        }
    }
    fs::remove_dir_all(folder)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// The one table that decides what a tool finds: the most specific folder wins, and a box that
    /// reaches hosts and one that reaches none differ.
    #[test]
    fn the_folder_nearest_to_a_place_says_what_stands_for_it() {
        let mut home = ToolsHome::new(Path::new("/data/s"), Path::new("/people/ana"), &[]);
        let stands = |home: &ToolsHome| {
            [
                ".cargo",
                ".npm/_cacache",
                ".gradle/caches",
                ".gradle/wrapper/dists",
                "go/bin",
            ]
            .map(|place| home.stand(Path::new(place)))
        };
        let (theirs, copy, nothing) = (Stand::Theirs, Stand::Copy, Stand::Nothing);
        assert_eq!(stands(&home), [theirs, theirs, nothing, copy, theirs]);
        home.downloads = true;
        assert_eq!(stands(&home), [theirs, copy, nothing, copy, theirs]);
    }

    /// A tool that is told where the folder of the person is keeps the path it has outside, and
    /// only when the box may read it. What the box has already wins over that, never over the home.
    #[test]
    fn a_home_that_stands_apart_tells_the_tools_where_the_folders_are() {
        let root = tempfile::tempdir().unwrap();
        let person = root.path().join("ana");
        for folder in [".cargo/registry", ".rustup", ".nvm", ".pyenv"] {
            fs::create_dir_all(person.join(folder)).unwrap();
        }
        let readable = [".cargo", ".cargo/registry", ".rustup", ".nvm", ".volta"];
        let readable = readable.map(|place| person.join(place));
        let mut home = ToolsHome::new(&root.path().join("s"), &person, &readable);
        let shown = [".cargo", ".nvm", ".rustup"].map(PathBuf::from);
        assert_eq!(home.shown, shown);

        home.path = root.path().join("s/home");
        let told = home.variables(|name| ["RUSTUP_HOME", "HOME"].contains(&name));
        let expected = [
            ("CARGO_HOME", person.join(".cargo")),
            ("CFFIXED_USER_HOME", home.path.clone()),
            ("HOME", home.path.clone()),
            ("NVM_DIR", person.join(".nvm")),
        ];
        assert_eq!(
            told,
            expected.map(|(name, path)| (name.to_string(), path)).into()
        );

        home.path.clone_from(&home.person);
        assert!(home.variables(|_| false).is_empty());
    }
}
