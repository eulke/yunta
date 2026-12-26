//! The directories of the daemon's machine a text can name, and that text without them.
//!
//! An agent writes the path it worked in, and so does the CLI that answers. Neither helps the
//! person who asks, and a remote one learns the layout of somebody else's machine from it.

use std::path::Path;

/// Directories as a text may write them, the longest first.
#[derive(Debug, Clone, Default)]
pub(super) struct Places(Vec<String>);

impl Places {
    /// Each of `dirs` as it was given and with its links resolved.
    pub(super) fn of<'a>(dirs: impl IntoIterator<Item = &'a Path>) -> Self {
        Self::default().and(dirs)
    }

    /// These places, and `dirs` beside them.
    pub(super) fn and<'a>(&self, dirs: impl IntoIterator<Item = &'a Path>) -> Self {
        let mut ways: Vec<String> = dirs
            .into_iter()
            .flat_map(|dir| [std::fs::canonicalize(dir).ok(), Some(dir.to_path_buf())])
            .flatten()
            .map(|dir| dir.display().to_string())
            // A place this short would take apart words that have nothing to do with it.
            .filter(|dir| dir.matches('/').count() > 1)
            .chain(self.0.iter().cloned())
            .collect();
        ways.sort_by_key(|way| std::cmp::Reverse(way.len()));
        ways.dedup();
        Self(ways)
    }

    /// `text` with every path under these directories written from the directory on.
    pub(super) fn left_out(&self, text: &str) -> String {
        self.0.iter().fold(text.to_string(), |text, place| {
            text.replace(&format!("{place}/"), "").replace(place, ".")
        })
    }

    /// `text` as far as it can be read while more of it comes: without an end that could be the
    /// start of one of these directories.
    pub(super) fn settled<'t>(&self, text: &'t str) -> &'t str {
        let begun = |place: &String| {
            (1..place.len())
                .rev()
                .filter_map(|len| place.get(..len))
                .find_map(|start| text.strip_suffix(start))
        };
        let shortest = self
            .0
            .iter()
            .filter_map(begun)
            .min_by_key(|text| text.len());
        shortest.unwrap_or(text)
    }

    /// The path `text` names under the longest of these directories it names, from the
    /// directory on. None when it names the directory itself.
    pub(super) fn first_in<'t>(&self, text: &'t str) -> Option<&'t str> {
        let (_, after) = self
            .0
            .iter()
            .find_map(|place| text.split_once(place.as_str()))?;
        let path = after.strip_prefix('/')?;
        let end = path.find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '\\'));
        let path = path.get(..end.unwrap_or(path.len()))?;
        (!path.is_empty()).then_some(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_keeps_its_paths_and_loses_the_machine() {
        let places = Places::of([Path::new("/data/yunta"), Path::new("/data/yunta/r/ab12")]);
        assert_eq!(
            places.left_out("read /data/yunta/r/ab12/src/a.rs in /data/yunta/r/ab12, not /data/x"),
            "read src/a.rs in ., not /data/x"
        );
        assert_eq!(
            places.first_in(r#"{"file_path":"/data/yunta/r/ab12/src/a.rs"}"#),
            Some("src/a.rs")
        );
        assert_eq!(places.first_in("ls /data/yunta/r/ab12"), None);
        assert_eq!(places.settled("It is in /data/yu"), "It is in ");
        assert_eq!(places.settled("It is in /data/yunta/r/"), "It is in ");
        assert_eq!(places.settled("It is in src/a"), "It is in src/a");
        assert_eq!(Places::of([Path::new("/")]).left_out("a/b"), "a/b");
    }
}
