//! Trusted settings select the connector and the token source. A project may opt out
//! and may name a repository, but cannot enable the connector or supply credentials.

use yunta_domain::config::{ForgeConfig, SecretSource};
use yunta_forge::port::GitCredentials;

use crate::github::{parse_github_owner_repo, GitHubForgeConfig};

fn enabled(kind: &str) -> bool {
    kind.eq_ignore_ascii_case("github")
}

impl GitHubForgeConfig {
    /// Loads the project only when the trusted configuration enables GitHub. Secret resolution
    /// can run a command, so it waits for both layers to agree on the connector.
    pub fn from_project(
        trusted: &ForgeConfig,
        load_project: impl FnOnce() -> ForgeConfig,
        resolve_token: impl FnOnce(&SecretSource) -> Option<String>,
        remote_url: impl FnOnce(&str) -> Option<String>,
    ) -> Result<Self, String> {
        if !enabled(&trusted.kind) {
            return Err(format!(
                "forge kind `{}` is not enabled in trusted configuration. \
                 Configure `forge.kind: github` in person or machine config.",
                trusted.kind
            ));
        }
        let project = load_project();
        if !enabled(&project.kind) {
            return Err(format!(
                "forge kind `{}` is not supported. Configure `forge.kind: github`.",
                project.kind
            ));
        }

        let token = trusted
            .token
            .as_ref()
            .and_then(resolve_token)
            .or_else(|| token_in(environment));
        let repo_slug = project.repo.or_else(|| remote_url(&project.remote));

        let Some(token) = token else {
            return Err(
                "forge token not configured. Set `forge.token` in `~/.yunta/config.yaml` \
                 or export `GITHUB_TOKEN`."
                    .to_string(),
            );
        };
        let Some((owner, repo)) = repo_slug.as_deref().and_then(parse_github_owner_repo) else {
            return Err(format!(
                "cannot determine GitHub owner/repo from `forge.repo` or git remote `{}`. \
                 Set `forge.repo: owner/repo` in `.yunta/config.yaml`.",
                project.remote
            ));
        };

        let mut gh_cfg = Self::new(owner, repo, token);
        if let Some(api_url) = api_url_in(environment) {
            gh_cfg = gh_cfg.with_api_base_url(api_url);
        }
        Ok(gh_cfg)
    }
}

/// Git over HTTPS can still use trusted credentials when a project opts out of pull requests.
#[must_use]
pub fn git_credentials(trusted_kind: &str) -> Option<GitCredentials> {
    enabled(trusted_kind).then(|| GitCredentials {
        token: token_in(environment),
        hosts: token_hosts_in(environment),
    })
}

fn token_in(variable: impl Fn(&str) -> Option<String>) -> Option<String> {
    variable("GITHUB_TOKEN").or_else(|| variable("GH_TOKEN"))
}

fn api_url_in(variable: impl Fn(&str) -> Option<String>) -> Option<String> {
    variable("YUNTA_GITHUB_API_URL")
}

fn token_hosts_in(variable: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let mut hosts = vec!["github.com".to_owned()];
    let api = api_url_in(variable).and_then(|url| url::Url::parse(url.trim()).ok());
    hosts.extend(api.and_then(|url| url.host_str().map(str::to_ascii_lowercase)));
    hosts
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
    fn a_project_cannot_trigger_a_secret_command_on_a_disabled_connector() {
        let disabled = ForgeConfig {
            kind: "none".to_owned(),
            token: Some(SecretSource::Exec(vec!["credential-helper".to_owned()])),
            ..ForgeConfig::default()
        };
        let enabled = ForgeConfig {
            kind: "GitHub".to_owned(),
            ..disabled.clone()
        };
        let untrusted = GitHubForgeConfig::from_project(
            &disabled,
            || unreachable!(),
            |_| unreachable!(),
            |_| unreachable!(),
        );
        assert!(untrusted.is_err());
        let opted_out = GitHubForgeConfig::from_project(
            &enabled,
            || disabled,
            |_| unreachable!(),
            |_| unreachable!(),
        );
        assert!(opted_out.is_err());
    }

    #[test]
    fn the_project_selects_the_repository_and_only_trusted_settings_supply_the_token() {
        let trusted = ForgeConfig {
            token: Some(SecretSource::Env("TRUSTED".to_owned())),
            ..ForgeConfig::default()
        };
        let project = ForgeConfig {
            repo: Some("owner/repo".to_owned()),
            token: Some(SecretSource::Exec(vec!["untrusted".to_owned()])),
            ..ForgeConfig::default()
        };
        let config = GitHubForgeConfig::from_project(
            &trusted,
            || project,
            |source| {
                assert_eq!(Some(source), trusted.token.as_ref());
                Some("trusted".to_owned())
            },
            |_| unreachable!(),
        )
        .unwrap();
        assert_eq!(config.token, "trusted");
        assert_eq!(config.owner, "owner");
        assert_eq!(config.repo, "repo");
    }

    #[test]
    fn github_says_where_its_token_is_and_who_gets_it() {
        let of = |variables: &'static [(&str, &str)]| {
            move |name: &str| {
                let found = variables.iter().find(|(known, _)| *known == name)?;
                Some(found.1.to_owned())
            }
        };
        assert_eq!(token_in(of(&[])), None);
        assert_eq!(
            token_in(of(&[("GH_TOKEN", "of gh")])).as_deref(),
            Some("of gh")
        );
        let both = of(&[("GH_TOKEN", "of gh"), ("GITHUB_TOKEN", "of the daemon")]);
        assert_eq!(token_in(both).as_deref(), Some("of the daemon"));

        assert_eq!(token_hosts_in(of(&[])), ["github.com"]);
        let enterprise = of(&[("YUNTA_GITHUB_API_URL", "https://GitHub.acme.test/api/v3")]);
        assert_eq!(
            token_hosts_in(enterprise),
            ["github.com", "github.acme.test"]
        );
    }
}
