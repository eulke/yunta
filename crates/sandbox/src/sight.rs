//! What a box sees of the disk, for whoever has to know it besides the backend that enforces it:
//! the text that says what a box refused, and the home of its tools, which has no copy of what the
//! box hides.
//!
//! The nearest rule to a path decides, and hiding wins a tie, as in both backends. A rule and a
//! path are compared where their links lead and by the names that the disk has for them, because
//! one file can be reached by many.

use std::path::{Path, PathBuf};

use crate::confinement::{canonicalize_best_effort, is_leaf_glob, leaf_glob_matches, Confinement};

/// The rules of a box about what it sees.
pub(crate) struct Sight {
    shown: Vec<PathBuf>,
    hidden: Vec<PathBuf>,
}

impl Sight {
    pub(crate) fn of(confinement: &Confinement) -> Self {
        let mut shown: Vec<PathBuf> = confinement
            .readable
            .iter()
            .chain(&confinement.writable)
            .map(|path| canonicalize_best_effort(path))
            .chain(confinement.named_places())
            .collect();
        if cfg!(target_os = "macos") {
            shown.extend(crate::seatbelt::SYSTEM_PLACES.map(PathBuf::from));
        }
        Self::with(shown, &confinement.unreadable)
    }

    /// The sight of a box that shows `shown` and hides `hidden`, a path or a leaf glob each.
    pub(crate) fn with(shown: Vec<PathBuf>, hidden: &[PathBuf]) -> Self {
        let in_place = |rule: &PathBuf| match (rule.parent(), rule.file_name()) {
            (Some(folder), Some(glob)) if is_leaf_glob(rule) => {
                canonicalize_best_effort(folder).join(glob)
            }
            _ => canonicalize_best_effort(rule),
        };
        Self {
            shown,
            hidden: hidden.iter().map(in_place).collect(),
        }
    }

    /// Whether the box hides `path`.
    pub(crate) fn hides(&self, path: &Path) -> bool {
        let path = canonicalize_best_effort(path);
        let nearest = |rules: &[PathBuf]| {
            rules
                .iter()
                .filter(|rule| covers(rule, &path))
                .map(|rule| rule.components().count())
                .max()
        };
        let (shown, hidden) = (nearest(&self.shown), nearest(&self.hidden));
        (hidden.is_some() && hidden >= shown) || (shown.is_none() && is_temporary_of_all(&path))
    }

    /// Whether the box hides something that is inside `folder`.
    pub(crate) fn hides_inside(&self, folder: &Path) -> bool {
        let folder = canonicalize_best_effort(folder);
        self.hidden.iter().any(|rule| match rule.parent() {
            Some(names) if is_leaf_glob(rule) => names.starts_with(&folder),
            _ => *rule != folder && rule.starts_with(&folder),
        })
    }
}

/// Whether `path` is in a temporary folder that every program shares. A box of Linux has empty
/// ones of its own in their place.
pub(crate) fn is_temporary_of_all(path: &Path) -> bool {
    cfg!(target_os = "macos")
        && crate::seatbelt::TEMPORARY_OF_ALL
            .iter()
            .any(|root| path.starts_with(root))
}

/// Whether `rule`, a path or a leaf glob, is about `path` or a folder that holds it.
fn covers(rule: &Path, path: &Path) -> bool {
    if !is_leaf_glob(rule) {
        return path.starts_with(rule);
    }
    let (Some(folder), Some(glob)) = (
        rule.parent(),
        rule.file_name().and_then(|name| name.to_str()),
    ) else {
        return false;
    };
    path.strip_prefix(folder)
        .ok()
        .and_then(|rest| rest.components().next()?.as_os_str().to_str())
        .is_some_and(|name| leaf_glob_matches(glob, name))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The home is hidden and some of it is shown, with something hidden inside again.
    #[test]
    fn the_nearest_rule_decides_and_hiding_wins_a_tie() {
        let ana = |place: &str| Path::new("/people/ana").join(place);
        let hidden = ["", ".npm/_auth", "keys/*.key", ".ssh"].map(ana);
        let sight = Sight::with([".npm", "keys", ".ssh"].map(ana).to_vec(), &hidden);
        for place in [
            ".netrc",
            ".npm/_auth",
            ".npm/_auth/token",
            "keys/one.key",
            ".ssh/id",
        ] {
            assert!(sight.hides(&ana(place)), "{place}");
        }
        for place in [".npm/index", "keys/readme"] {
            assert!(!sight.hides(&ana(place)), "{place}");
        }
        assert!(!sight.hides(Path::new("/usr/lib/x")));
        for folder in [".npm", "keys", ""] {
            assert!(sight.hides_inside(&ana(folder)), "{folder}");
        }
        for folder in [".npm/_cacache", ".ssh", ".npm-other"] {
            assert!(!sight.hides_inside(&ana(folder)), "{folder}");
        }
    }

    /// A folder that a person keeps in another place, and a rule in another letter case than the
    /// name on the disk, are about the same files.
    #[cfg(unix)]
    #[test]
    fn a_rule_is_about_the_file_and_not_about_its_name() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("store/pip")).unwrap();
        std::fs::write(root.join("store/pip/token"), "").unwrap();
        std::os::unix::fs::symlink(root.join("store/pip"), root.join("pip")).unwrap();
        let mut spellings = vec![root.join("store/pip/token")];
        let in_another_case = root.join("STORE/pip/token");
        if in_another_case.exists() {
            spellings.push(in_another_case);
        }
        for hidden in spellings {
            let sight = Sight::with(vec![root.clone()], std::slice::from_ref(&hidden));
            assert!(sight.hides(&root.join("pip/token")), "{hidden:?}");
            assert!(sight.hides_inside(&root.join("pip")), "{hidden:?}");
            assert!(!sight.hides(&root.join("pip/index")), "{hidden:?}");
        }
    }
}
