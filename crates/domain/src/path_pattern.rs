//! Paths of a repository's tree written as patterns: which entry of a list a file falls in
//! ([`path_matches_pattern_list`]), and an entry checked where a person writes it
//! ([`PathPattern`]).
//!
//! `src/api` names a file or everything beneath a directory, `src/**` the same, and `*` stays
//! inside one component. A list that a step's scope is read from has one more rule, `tree`, and
//! stays where that rule is.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::path::Path;
use std::{fmt, iter};

use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};

use crate::config::{has_unsafe_path_components, AllowedPath, AllowedPlace};
use crate::expr::{glob_matches_literal_sep, validate_glob_literal_sep};

/// A place of the tree, as a person wrote it.
///
/// Not a path: `migrations/**` is many files, and `migrations` is that directory whole.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, JsonSchema)]
#[serde(transparent)]
#[schemars(transparent)]
pub struct PathPattern(String);

impl PathPattern {
    /// Reads one, or says why no file of the tree can be in it.
    pub fn parse(written: &str) -> Result<Self, String> {
        let place = written.trim();
        if place.is_empty() {
            return Err("a place is empty; write a path such as `docs/**`".to_string());
        }
        if place.chars().any(char::is_control) {
            let shown = place.escape_debug();
            return Err(format!("the place `{shown}` has a control character"));
        }
        if leaves_the_tree(place) {
            return Err(format!(
                "`{place}` leaves the project; write it from the project's root, such as `docs/**`"
            ));
        }
        validate_glob_literal_sep(place)
            .map_err(|reason| format!("`{place}` is not a path pattern: {reason}"))?;
        Ok(Self(place.to_string()))
    }

    /// The pattern as it was written.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Whether a pattern can name a file above the tree or outside it: `..` in any component, a
/// root, a home or a Windows drive.
fn leaves_the_tree(place: &str) -> bool {
    let drive = {
        let mut start = place.chars();
        start.next().is_some_and(|c| c.is_ascii_alphabetic()) && start.next() == Some(':')
    };
    drive || place.starts_with(['/', '\\', '~']) || has_unsafe_path_components(place)
}

impl AsRef<str> for PathPattern {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PathPattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for PathPattern {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        let written = String::deserialize(from)?;
        Self::parse(&written).map_err(serde::de::Error::custom)
    }
}

/// What makes an entry a pattern instead of a name.
const GLOB: [char; 4] = ['*', '?', '[', '{'];

/// Whether a place is one file by its name. `src/api` is not: it is a directory as often as a file
/// with no extension, and nobody can count what is in it.
#[must_use]
pub fn is_one_file(place: &str) -> bool {
    let stands_for_many = place.ends_with('/') || place.contains(GLOB);
    !stands_for_many && Path::new(place).extension().is_some()
}

/// Whether a path falls in one of the patterns: it is the entry, it is beneath it, or the glob
/// matches it. A path that ends in `/` or `/**` stands for a directory, and falls in the list when
/// an entry is inside that directory.
pub fn path_matches_pattern_list<S: AsRef<str>>(rel_path: &str, patterns: &[S]) -> bool {
    let clean = rel_path.trim().trim_start_matches("./");
    if clean.is_empty() {
        return false;
    }
    let directory = clean.strip_suffix("/**").or(clean.strip_suffix('/'));
    let beneath = |path: &str, dir: &str| {
        path.strip_prefix(dir)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    };
    patterns.iter().any(|pattern| {
        let entry = pattern.as_ref().trim().trim_start_matches("./");
        let entry = entry.trim_end_matches('/');
        !entry.is_empty()
            && (beneath(clean, entry.strip_suffix("/**").unwrap_or(entry))
                || directory.is_some_and(|directory| beneath(entry, directory))
                || glob_matches_literal_sep(entry, clean).unwrap_or(false))
    })
}

/// Whether every file a path stands for is in one of the places: `docs/` and `docs/*.md` are in
/// `docs/**`, and `docs/**` is not in `docs/*.md`. Not [`path_matches_pattern_list`], where one
/// file in common is enough.
pub fn is_within<S: AsRef<str>>(path: &str, places: &[S]) -> bool {
    Places::read(places).hold(path)
}

/// Several places, read once to be asked about many paths: a run can change thousands of files,
/// and a step can name each of them.
#[derive(Debug, Clone)]
pub struct Places {
    /// The ones that can be a name: a file, or a directory with everything beneath it.
    plain: BTreeSet<String>,
    patterns: Vec<Pattern>,
}

#[derive(Debug, Clone)]
struct Pattern {
    itself: AllowedPlace,
    is_recursive: bool,
}

/// All that a directory holds.
fn whole(directory: &str) -> String {
    format!("{}/**", directory.trim_end_matches('/'))
}

impl Pattern {
    fn read(place: &str) -> Self {
        // `.` is the whole tree, and no path has it among the directories it is in.
        let place = if place.contains(GLOB) {
            Cow::Borrowed(place)
        } else {
            Cow::Owned(whole(place))
        };
        Self {
            itself: AllowedPlace::read(&place),
            is_recursive: place == "**" || place.ends_with("/**"),
        }
    }
}

impl Places {
    #[must_use]
    pub fn read<S: AsRef<str>>(places: &[S]) -> Self {
        let mut read = Self {
            plain: BTreeSet::new(),
            patterns: Vec::new(),
        };
        for place in places {
            let place = place.as_ref().trim();
            let is_a_pattern = place.contains(GLOB);
            // `app/[id]/**` is a pattern, and also all that is in a directory called `[id]`.
            let name = place.strip_suffix("/**").unwrap_or(place);
            let can_be_a_name = is_a_pattern == name.contains(GLOB) && !name.contains(['*', '?']);
            let name = AllowedPath::read(name).filter(|name| name.as_str() != "/");
            let name = name.filter(|_| can_be_a_name);
            if is_a_pattern || name.is_none() {
                read.patterns.push(Pattern::read(place));
            }
            read.plain
                .extend(name.map(|name| name.as_str().to_string()));
        }
        read
    }

    /// Whether the plain ones have `path` or a directory it is in.
    fn have_it_or_its_directory(&self, path: &AllowedPath) -> bool {
        let mut itself_and_above = iter::successors(Some(path.as_str()), |path| {
            path.rsplit_once('/').map(|(above, _)| above)
        });
        itself_and_above.any(|path| self.plain.contains(path))
    }

    /// Whether the file called `name` is in one of them, or the directory, which ends in `/`, with
    /// all it can hold. Not [`Self::hold`], where `app/[id]` is a pattern instead of a name.
    #[must_use]
    pub fn hold_named(&self, name: &str) -> bool {
        let is_a_directory = name.ends_with('/');
        let Some(name) = AllowedPath::named(name) else {
            return false;
        };
        // Where a place is recursive, a directory is in it when one file right inside it is.
        let inside = format!("{}/_", name.as_str());
        let inside = AllowedPath::named(&inside).filter(|_| is_a_directory);
        self.have_it_or_its_directory(&name)
            || self.patterns.iter().any(|place| match &inside {
                Some(inside) => place.is_recursive && place.itself.takes_in(inside),
                None => place.itself.takes_in(&name),
            })
    }

    /// [`is_within`] of `path` and these.
    #[must_use]
    pub fn hold(&self, path: &str) -> bool {
        let path = path.trim();
        let path = if path.ends_with('/') {
            Cow::Owned(whole(path))
        } else {
            Cow::Borrowed(path)
        };
        // Where a place is recursive, a directory is in it when one file right inside it is.
        let inside = path.strip_suffix("/**").filter(|dir| !dir.contains(GLOB));
        let inside = inside.and_then(|dir| AllowedPath::read(&format!("{dir}/_")));
        let Some(path) = AllowedPath::read(&path) else {
            return false;
        };
        self.have_it_or_its_directory(&path)
            || self.patterns.iter().any(|place| {
                let inside = inside.as_ref().filter(|_| place.is_recursive);
                place.itself.takes_in(&path)
                    || inside.is_some_and(|file| place.itself.takes_in(file))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_is_kept_as_written_and_refused_when_no_file_of_the_tree_is_in_it() {
        for place in [
            "docs/**", "docs", "src/*.rs", "./docs/", "{a,b}/**", "a..b", "**",
        ] {
            let read = PathPattern::parse(&format!(" {place} ")).unwrap();
            assert_eq!(read.as_str(), place);
        }
        for (place, reason) in [
            ("", "a place is empty"),
            ("  ", "a place is empty"),
            ("a\u{7}b", "has a control character"),
            ("/etc/**", "`/etc/**` leaves the project"),
            ("~/x", "`~/x` leaves the project"),
            ("\\\\host", "leaves the project"),
            ("C:/x", "`C:/x` leaves the project"),
            ("../x", "`../x` leaves the project"),
            ("docs/../../x", "leaves the project"),
            ("{docs,..}/x", "leaves the project"),
            ("src/{a", "`src/{a` is not a path pattern"),
        ] {
            let refused = PathPattern::parse(place).unwrap_err();
            assert!(refused.contains(reason), "{place:?}: {refused}");
        }
    }

    #[test]
    fn a_path_falls_in_an_entry_that_names_it_holds_it_or_matches_it() {
        let falls = |path: &str, entry: &str| path_matches_pattern_list(path, &[entry]);
        for (path, entry) in [
            ("docs/a.md", "docs/a.md"),
            ("./docs/a.md", "docs/a.md"),
            ("docs/a.md", "docs"),
            ("docs/a.md", "docs/"),
            ("docs", "docs/**"),
            ("docs/x/a.md", "docs/**"),
            ("docs/a.md", "docs/*.md"),
            ("x/y/a.md", "**/a.md"),
            ("docs/**", "docs/x/a.md"),
            ("docs/", "docs/x/a.md"),
            ("docs/", "docs/x/**"),
            ("docs/", "docs/**"),
            ("docs/x/", "docs"),
        ] {
            assert!(falls(path, entry), "{path} in {entry}");
        }
        for (path, entry) in [
            ("docs2/a.md", "docs"),
            ("docs/x/a.md", "docs/*.md"),
            ("docs", "docs/a.md"),
            ("", "docs"),
            ("docs/a.md", ""),
            ("docs/a.md", "docs/{a"),
            ("docs/", "docs2/a.md"),
            ("docs/x/", "docs/a.md"),
        ] {
            assert!(!falls(path, entry), "{path} not in {entry}");
        }
        assert!(!path_matches_pattern_list::<&str>("docs/a.md", &[]));
    }

    #[test]
    fn a_path_is_within_a_place_when_all_it_stands_for_is() {
        for (path, place) in [
            ("docs/a.md", "docs/**"),
            ("docs/a.md", "docs"),
            ("docs/", "docs/**"),
            ("docs/", "docs"),
            ("docs/x/", "docs/**"),
            ("docs/*.md", "docs/**"),
            ("docs/a.md", "docs/*.md"),
            ("docs/a.md", "docs/a.md"),
            ("app/tests/", "**/tests/**"),
            ("app/tests/data/**", "**/tests/**"),
            ("docs/a.md", "."),
            ("docs/", "./"),
        ] {
            assert!(is_within(path, &[place]), "{path} within {place}");
        }
        for (path, place) in [
            ("docs/", "docs/*.md"),
            ("docs/**", "docs/a.md"),
            ("docs/**", "docs/*"),
            ("docs2/a.md", "docs"),
            ("docs/../x", "docs/**"),
            ("app/**", "**/tests/**"),
            ("app/tests/**", "**/tests/*"),
        ] {
            assert!(!is_within(path, &[place]), "{path} not within {place}");
        }
    }

    /// Projects have folders called `[id]` and `{slug}`, and a name is no pattern.
    ///
    /// Reached by: `crates/domain/src/config.rs`
    #[test]
    fn a_file_or_a_folder_is_in_a_place_by_its_very_name() {
        let page = "app/[id]/page.tsx";
        for (name, place) in [
            (page, page),
            (page, "app/[id]"),
            (page, "app/[id]/"),
            (page, "app/[id]/**"),
            (page, "app/**"),
            (page, "app/**/*.tsx"),
            (page, "app/*/page.tsx"),
            (page, "**"),
            ("app/{slug}/a.ts", "app/**/*.ts"),
            ("app/[id]/", "app/[id]"),
            ("app/[id]/", "app/**"),
            ("docs/a.md", "docs/*.md"),
            ("docs/", "docs/**"),
            ("docs/", "docs"),
        ] {
            assert!(Places::read(&[place]).hold_named(name), "{name} in {place}");
        }
        for (name, place) in [
            (page, "app/new/**"),
            (page, "app/*.tsx"),
            ("app/[id]/", "app/*/page.tsx"),
            ("app/[id]/", page),
            ("app/", page),
            ("docs/", "docs/*.md"),
            ("docs/../x", "docs/**"),
        ] {
            let held = Places::read(&[place]).hold_named(name);
            assert!(!held, "{name} not in {place}");
        }
    }

    /// A whole directory is told by its name alone, and says what its glob says.
    ///
    /// Reached by: `crates/domain/src/config.rs`
    #[test]
    fn a_whole_directory_holds_what_its_glob_matches() {
        let paths = [
            "gen",
            "gen/a.ts",
            "gen/x/a.ts",
            "gen/.a",
            "gen2/a.ts",
            "x/gen/a.ts",
            "ge",
            "g[n/a",
            "gen]/a",
            "/gen/a",
        ];
        for place in [
            "gen/**",
            "gen/x/**",
            "**/gen/**",
            "/gen/**",
            "gen]/**",
            "**",
            "/**",
        ] {
            for path in paths {
                let by_glob =
                    path == place || crate::expr::glob_matches_literal_sep(place, path).unwrap();
                let is_literal = !path.contains(['[', ']']);
                if is_literal {
                    assert_eq!(is_within(path, &[place]), by_glob, "{path} in {place}");
                }
            }
        }
    }
}
