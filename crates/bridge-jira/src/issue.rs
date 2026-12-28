//! An issue, as Yunta gives it back and as Jira names it.
//!
//! Two sites can have a project with one key, so its key alone does not say which issue it is. The
//! bridge writes the site before it, and leaves every issue of another site to the bridge of that
//! site.

use std::fmt;

use crate::api::validate_issue_key;

/// An issue of a site. It is written `<site>:<KEY>`, which is what this bridge calls its items in
/// Yunta.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Issue {
    site: String,
    key: String,
}

impl Issue {
    /// The issue `key` of `site`, a key that [`validate_issue_key`] let through.
    pub(crate) fn new(site: &str, key: &str) -> Self {
        Self {
            site: site.into(),
            key: key.into(),
        }
    }

    /// Reads `<site>:<KEY>`. A site can have colons and a key has none.
    pub(crate) fn parse(written: &str) -> Option<Self> {
        let (site, key) = written.rsplit_once(':')?;
        let is_whole = !site.is_empty() && validate_issue_key(key) == Ok(key);
        is_whole.then(|| Self::new(site, key))
    }

    pub(crate) fn site(&self) -> &str {
        &self.site
    }

    pub(crate) fn key(&self) -> &str {
        &self.key
    }

    /// The key of its project, `PAY` of `PAY-42`.
    pub(crate) fn project(&self) -> &str {
        let number = self.key.rsplit_once('-');
        number.map_or(self.key.as_str(), |(project, _)| project)
    }
}

impl fmt::Display for Issue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.site, self.key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_issue_is_read_back_as_it_was_written() {
        for (site, key, project) in [
            ("acme", "PAY-42", "PAY"),
            ("https://acme.atlassian.net", "WEB_SHOP-7", "WEB_SHOP"),
        ] {
            let issue = Issue::new(site, key);
            assert_eq!(Issue::parse(&issue.to_string()), Some(issue.clone()));
            assert_eq!(issue.project(), project);
        }
        for written in [
            "PAY-42",
            ":PAY-42",
            "acme:",
            "acme:PAY 42",
            "acme:../PAY-42",
        ] {
            assert_eq!(Issue::parse(written), None, "{written}");
        }
    }
}
