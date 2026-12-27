//! The GitHub ticket a run answers to, read from the two places that name it: the fingerprint of the
//! work item that started the run and the web address of the pull request the run opened. The daemon
//! finds the runs of a ticket with it and the GitHub connector finds the ticket of a run, so both
//! agree on what one ticket is.

use url::Url;

/// An issue or a pull request of a GitHub repository. GitHub numbers both in one sequence, so a
/// comment on either names a repository and a number and says nothing else.
///
/// Not a work item's fingerprint, which any source writes: this is what a GitHub one names, with the
/// repository in lowercase because GitHub takes any case for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubTicket {
    repository: String,
    number: u64,
}

impl GitHubTicket {
    /// The ticket `number` of `<owner>/<name>`, or `None` when that names no repository.
    #[must_use]
    pub fn new(repository: &str, number: u64) -> Option<Self> {
        let (owner, name) = repository.split_once('/')?;
        let (owner, name) = (owner.trim(), name.trim());
        if owner.is_empty() || name.is_empty() || name.contains('/') {
            return None;
        }
        Some(Self {
            repository: format!("{owner}/{name}").to_ascii_lowercase(),
            number,
        })
    }

    /// Reads `github:<owner>/<name>#<number>`, whatever its case.
    #[must_use]
    pub fn from_fingerprint(fingerprint: &str) -> Option<Self> {
        let (source, reference) = fingerprint.trim().split_once(':')?;
        if !source.eq_ignore_ascii_case("github") {
            return None;
        }
        Self::from_reference(reference)
    }

    /// Reads `<owner>/<name>#<number>`, as GitHub writes a ticket of another repository.
    #[must_use]
    pub fn from_reference(reference: &str) -> Option<Self> {
        let (repository, number) = reference.rsplit_once('#')?;
        Self::new(repository, number.trim().parse().ok()?)
    }

    /// Reads the web address of an issue or a pull request, on any GitHub host.
    #[must_use]
    pub fn from_url(address: &str) -> Option<Self> {
        let address = Url::parse(address.trim()).ok()?;
        if !matches!(address.scheme(), "https" | "http") {
            return None;
        }
        let mut path = address.path_segments()?;
        let (owner, name) = (path.next()?, path.next()?);
        if !matches!(path.next()?, "pull" | "issues") {
            return None;
        }
        Self::new(&format!("{owner}/{name}"), path.next()?.parse().ok()?)
    }

    /// `<owner>/<name>` in lowercase.
    #[must_use]
    pub fn repository(&self) -> &str {
        &self.repository
    }

    #[must_use]
    pub const fn number(&self) -> u64 {
        self.number
    }

    /// Whether the ticket belongs to `repository`, whatever its case.
    #[must_use]
    pub fn is_of(&self, repository: &str) -> bool {
        self.repository.eq_ignore_ascii_case(repository.trim())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// The fingerprint a connector writes and the address GitHub gives lead to one ticket, and what
    /// names no ticket leads to none.
    /// Reached by: `crates/engine/src/engine.rs`, `crates/bridge-github/src/lib.rs`, `crates/bridge-github/src/server.rs`
    #[test]
    fn a_fingerprint_and_a_web_address_name_one_ticket() {
        let ticket = GitHubTicket::new("acme/app", 42).unwrap();
        for fingerprint in ["github:acme/app#42", " GitHub:Acme/App#42 "] {
            assert_eq!(
                GitHubTicket::from_fingerprint(fingerprint).as_ref(),
                Some(&ticket),
                "{fingerprint}"
            );
        }
        for address in [
            "https://github.com/acme/app/pull/42",
            "https://github.com/Acme/App/issues/42",
            "https://github.acme.test/acme/app/pull/42/files?w=1#diff",
        ] {
            assert_eq!(
                GitHubTicket::from_url(address).as_ref(),
                Some(&ticket),
                "{address}"
            );
        }
        assert!(ticket.is_of("Acme/App") && !ticket.is_of("acme/other"));

        for fingerprint in [
            "jira:acme:PAY-1",
            "github:acme/app",
            "github:acme#42",
            "github:/app#42",
            "github:acme/app/more#42",
            "github:acme/app#forty",
        ] {
            assert_eq!(GitHubTicket::from_fingerprint(fingerprint), None);
        }
        for address in [
            "https://github.com/acme/app",
            "https://github.com/acme/app/tree/main",
            "https://github.com/acme/app/pull/latest",
            "file:///acme/app/pull/42",
            "acme/app/pull/42",
        ] {
            assert_eq!(GitHubTicket::from_url(address), None, "{address}");
        }
    }
}
