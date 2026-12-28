//! What the `forge.kind` of a configuration stands for on this machine: the token when the
//! configuration names none, the hosts that may get it, and the address of the API.
//!
//! The engine and the CLI ask here, so neither knows the variables or the hosts of a forge. A
//! project can name a kind and never a token or a host, because its configuration is not trusted.

/// A forge Yunta can open pull requests on.
///
/// Not a bridge, which is a program of its own that brings work: a run without a forge cannot
/// deliver, and a run without a bridge starts from a person.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForgeKind {
    GitHub,
}

impl ForgeKind {
    /// The forge that `forge.kind` names, in any case, or `None` when Yunta has no such forge.
    #[must_use]
    pub fn parse(kind: &str) -> Option<Self> {
        kind.eq_ignore_ascii_case("github").then_some(Self::GitHub)
    }

    /// The token this forge finds in the environment.
    #[must_use]
    pub fn ambient_token(self) -> Option<String> {
        self.token_in(environment)
    }

    /// The address of the API, when the environment names another one than the forge's own.
    #[must_use]
    pub fn ambient_api_url(self) -> Option<String> {
        self.api_url_in(environment)
    }

    /// The hosts that get the token of this forge over HTTPS.
    #[must_use]
    pub fn token_hosts(self) -> Vec<String> {
        self.token_hosts_in(environment)
    }

    fn token_in(self, variable: impl Fn(&str) -> Option<String>) -> Option<String> {
        let Self::GitHub = self;
        variable("GITHUB_TOKEN").or_else(|| variable("GH_TOKEN"))
    }

    fn api_url_in(self, variable: impl Fn(&str) -> Option<String>) -> Option<String> {
        let Self::GitHub = self;
        variable("YUNTA_GITHUB_API_URL")
    }

    fn token_hosts_in(self, variable: impl Fn(&str) -> Option<String>) -> Vec<String> {
        let Self::GitHub = self;
        let mut hosts = vec!["github.com".to_owned()];
        let api = self.api_url_in(variable);
        let api = api.and_then(|url| url::Url::parse(url.trim()).ok());
        hosts.extend(api.and_then(|url| url.host_str().map(str::to_ascii_lowercase)));
        hosts
    }
}

/// What the environment says under `name`, or `None` when it is blank.
fn environment(name: &str) -> Option<String> {
    let value = std::env::var(name).ok()?;
    (!value.trim().is_empty()).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_says_where_its_token_is_and_who_gets_it() {
        let github = ForgeKind::parse("GitHub").unwrap();
        assert_eq!(ForgeKind::parse("none"), None);

        let of = |variables: &'static [(&str, &str)]| {
            move |name: &str| {
                let found = variables.iter().find(|(known, _)| *known == name)?;
                Some(found.1.to_owned())
            }
        };
        assert_eq!(github.token_in(of(&[])), None);
        assert_eq!(
            github.token_in(of(&[("GH_TOKEN", "of gh")])).as_deref(),
            Some("of gh")
        );
        let both = of(&[("GH_TOKEN", "of gh"), ("GITHUB_TOKEN", "of the daemon")]);
        assert_eq!(github.token_in(both).as_deref(), Some("of the daemon"));

        assert_eq!(github.token_hosts_in(of(&[])), ["github.com"]);
        let enterprise = of(&[("YUNTA_GITHUB_API_URL", "https://GitHub.acme.test/api/v3")]);
        assert_eq!(
            github.token_hosts_in(enterprise),
            ["github.com", "github.acme.test"]
        );
    }
}
