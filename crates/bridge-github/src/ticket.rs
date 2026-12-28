//! The issue or the pull request a run is about, as Yunta gives it back and as GitHub names it.
//!
//! A run holds two texts that lead to one: the reference this bridge wrote when it brought the work,
//! and the web address of the pull request the run opened. GitHub takes any case for the name of a
//! repository, so both are read into the same [`Repository`], in lowercase.

use std::fmt;

use url::Url;

/// A repository, `<owner>/<name>`, whatever the case it was written in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repository(String);

impl Repository {
    /// Reads `<owner>/<name>`, or gives `None` when that names no repository.
    #[must_use]
    pub fn parse(written: &str) -> Option<Self> {
        let (owner, name) = written.split_once('/')?;
        let (owner, name) = (owner.trim(), name.trim());
        let is_whole = !owner.is_empty() && !name.is_empty() && !name.contains('/');
        is_whole.then(|| Self(format!("{owner}/{name}").to_ascii_lowercase()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn ticket(&self, number: u64) -> Ticket {
        Ticket {
            repository: self.clone(),
            number,
        }
    }
}

impl fmt::Display for Repository {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// An issue or a pull request. GitHub numbers both in one sequence, so a comment on either names a
/// repository and a number and says nothing else.
///
/// It is written `<owner>/<name>#<number>`, which is what this bridge calls its items in Yunta.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Ticket {
    repository: Repository,
    number: u64,
}

impl Ticket {
    /// Reads `<owner>/<name>#<number>`.
    pub(crate) fn parse(written: &str) -> Option<Self> {
        let (repository, number) = written.rsplit_once('#')?;
        let number = number.parse().ok()?;
        Repository::parse(repository).map(|repository| repository.ticket(number))
    }

    /// Reads the web address of an issue or a pull request, on any GitHub host.
    pub(crate) fn from_url(address: &str) -> Option<Self> {
        let address = Url::parse(address).ok()?;
        if !matches!(address.scheme(), "https" | "http") {
            return None;
        }
        let mut path = address.path_segments()?;
        let (owner, name, kind) = (path.next()?, path.next()?, path.next()?);
        if !matches!(kind, "pull" | "issues") {
            return None;
        }
        let number = path.next()?.parse().ok()?;
        Repository::parse(&format!("{owner}/{name}")).map(|repository| repository.ticket(number))
    }

    pub(crate) const fn repository(&self) -> &Repository {
        &self.repository
    }

    pub(crate) const fn number(&self) -> u64 {
        self.number
    }

    /// How a comment on this ticket names `other`. GitHub reads a bare number as one of the same
    /// repository.
    pub(crate) fn name_of(&self, other: &Self) -> String {
        if self.repository == other.repository {
            format!("#{}", other.number)
        } else {
            other.to_string()
        }
    }
}

impl fmt::Display for Ticket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}#{}", self.repository, self.number)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// What this bridge writes and the address GitHub gives lead to one ticket, and what names no
    /// ticket leads to none.
    #[test]
    fn a_reference_and_a_web_address_name_one_ticket() {
        let ticket = Repository::parse("acme/app").unwrap().ticket(42);
        for written in [ticket.to_string().as_str(), "Acme/App#42"] {
            assert_eq!(Ticket::parse(written).as_ref(), Some(&ticket), "{written}");
        }
        for address in [
            "https://github.com/acme/app/pull/42",
            "https://github.com/Acme/App/issues/42",
            "https://github.acme.test/acme/app/pull/42/files?w=1#diff",
        ] {
            let named = Ticket::from_url(address);
            assert_eq!(named.as_ref(), Some(&ticket), "{address}");
        }
        for written in [
            "acme/app",
            "acme#42",
            "/app#42",
            "acme/app/more#42",
            "acme/app#forty",
        ] {
            assert_eq!(Ticket::parse(written), None, "{written}");
        }
        for address in [
            "https://github.com/acme/app",
            "https://github.com/acme/app/tree/main",
            "https://github.com/acme/app/pull/latest",
            "file:///acme/app/pull/42",
            "acme/app/pull/42",
        ] {
            assert_eq!(Ticket::from_url(address), None, "{address}");
        }
    }

    /// A number of another repository names something else in this one.
    #[test]
    fn a_comment_names_a_ticket_of_another_repository_whole() {
        let ticket = |written| Ticket::parse(written).unwrap();
        let here = ticket("acme/app#7");
        assert_eq!(here.name_of(&ticket("Acme/App#42")), "#42");
        assert_eq!(here.name_of(&ticket("acme/mobile#42")), "acme/mobile#42");
    }
}
