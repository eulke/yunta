//! What a run changed against the commit it started from, file by file and without the lines
//! ([`RunChange`]).
//!
//! Git says it while the commits are there. The run keeps it in its log each time its head moves
//! (`change_recorded`), so a run that ended reads the same once its branch is gone. The lines stay
//! out: they are many, and whoever opens a file reads them from git or from the diff a gate kept.
//!
//! Not `yunta_protocol::thread::FileChange`, which is a file with its lines for a screen.

use serde::{Deserialize, Serialize};

use crate::test_files::is_test;

/// Every file a run changed, by path.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunChange {
    pub files: Vec<TouchedFile>,
}

/// One file that is not as the run found it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TouchedFile {
    /// Where it is now, or where it was for one that is gone.
    pub path: String,
    /// Where the run found it, for one that moved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub was: Option<String>,
    pub fate: FileFate,
    /// What it holds now, for a test that was there before the run. A review answers for this
    /// content and for no other.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test: Option<TestContent>,
}

/// What became of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileFate {
    Added,
    /// Its content, its mode or its name.
    Changed,
    Removed,
}

/// What is left of a test.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestContent {
    /// Its content now, by the name git gives it.
    Holds(String),
    Gone,
}

/// A file as git tells it from two commits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitChange {
    pub path: String,
    pub was: Option<String>,
    pub fate: FileFate,
    /// The object it is now. `None` for one that is gone.
    pub object: Option<String>,
}

impl RunChange {
    /// `changes` are git's, and `test_paths` where the project keeps its tests.
    #[must_use]
    pub fn of(changes: Vec<GitChange>, test_paths: &[String]) -> Self {
        let files = changes.into_iter().map(|change| {
            let found = change.was.as_ref().unwrap_or(&change.path);
            let was_there = change.fate != FileFate::Added;
            let test = was_there && is_test(found, test_paths);
            TouchedFile {
                test: test.then(|| change.object.map_or(TestContent::Gone, TestContent::Holds)),
                path: change.path,
                was: change.was,
                fate: change.fate,
            }
        });
        Self {
            files: files.collect(),
        }
    }

    /// The tests that were there before the run and are not as it found them.
    pub fn existing_tests(&self) -> impl Iterator<Item = (&TouchedFile, &TestContent)> {
        let files = self.files.iter();
        files.filter_map(|file| Some((file, file.test.as_ref()?)))
    }
}

impl TestContent {
    /// The name git gives to what it holds. `None` for one that is gone.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        match self {
            Self::Holds(name) => Some(name),
            Self::Gone => None,
        }
    }
}

impl TouchedFile {
    /// How it looks at one of its names. Of one that moved there is a new file at the one it goes
    /// by, and none at the one it had.
    #[must_use]
    pub fn seen_at(&self, name: &str) -> Self {
        if self.was.is_none() {
            return self.clone();
        }
        let fate = match self.path == name {
            true => FileFate::Added,
            false => FileFate::Removed,
        };
        Self {
            path: name.to_owned(),
            was: None,
            fate,
            test: None,
        }
    }

    /// Every name it has or had: the one it goes by first.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.path.as_str()).chain(self.was.as_deref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(path: &str, was: Option<&str>, fate: FileFate) -> GitChange {
        GitChange {
            path: path.to_owned(),
            was: was.map(str::to_owned),
            fate,
            object: (fate != FileFate::Removed).then(|| "0b".to_owned()),
        }
    }

    #[test]
    fn only_a_test_the_run_found_there_is_an_existing_one() {
        let kept = RunChange::of(
            vec![
                change("src/limit.rs", None, FileFate::Changed),
                change("tests/gone.rs", None, FileFate::Removed),
                change("tests/new.rs", None, FileFate::Added),
                change("tests/old.rs", None, FileFate::Changed),
                // Where the run found it says what it is, wherever it went.
                change("checks/moved.rs", Some("tests/moved.rs"), FileFate::Changed),
                change("tests/helper.rs", Some("src/helper.rs"), FileFate::Changed),
            ],
            &[],
        );
        let tests: Vec<_> = kept.existing_tests().collect();
        let tests = tests
            .into_iter()
            .map(|(file, now)| (file.path.as_str(), now.name()));
        assert_eq!(
            tests.collect::<Vec<_>>(),
            [
                ("tests/gone.rs", None),
                ("tests/old.rs", Some("0b")),
                ("checks/moved.rs", Some("0b")),
            ]
        );
        // The run keeps it as text, and a test that is gone is still one there.
        let text = serde_json::to_vec(&kept).unwrap();
        assert_eq!(serde_json::from_slice::<RunChange>(&text).unwrap(), kept);
    }
}
