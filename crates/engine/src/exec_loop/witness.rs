//! What Yunta reads itself to name why a session failed, when the CLI names no cause.
//!
//! A CLI's error text changes with every release and mentions words such as "certificate" or
//! "permission" in failures they do not explain, so no fragment of it decides a cause. Two facts
//! Yunta can establish on its own do:
//!
//! - [`CertificateCheck`]: after a session fails with no cause the egress proxy recorded or the
//!   CLI's protocol reported, a TLS handshake Yunta makes to each model host the session reached,
//!   through the session's exit and against the session's roots. A host whose issuer those roots
//!   lack fails the session with `UntrustedCertificate`.
//! - [`LoginWatch`]: before a session that can replace the person's login file, the account the
//!   file names; after the process ends, and after each turn of a task session integration keeps
//!   open, the account again. A change fails the session with `LoginAccountChanged`, whatever
//!   else the session did.
//!
//! Neither is a gate: a launch never waits on a handshake, and a session that reads no login
//! file is never watched.

use std::collections::BTreeSet;
use std::time::Duration;

use yunta_domain::event::{Failure, SessionFailureCause};
use yunta_domain::id::ProviderId;
use yunta_domain::launch::CredentialSource;
use yunta_providers::launch::{
    normalize_host, EndpointReach, LinkedLogin, LoginAccount, ModelHost, ResolvedProvider,
    StateAccess,
};
use yunta_sandbox::ca_bundle::CaBundle;
use yunta_sandbox::endpoint_trust::{endpoint_trust, EndpointTrust};
use yunta_sandbox::proxy::{ProxyStats, UpstreamProxy};

/// 10 s bounds the whole certificate check after a failed session: a handshake takes
/// milliseconds, and a host that does not answer must not hold the step's failure longer.
const CERTIFICATE_CHECK_TIMEOUT: Duration = Duration::from_secs(10);

/// The model hosts of one session, and what a handshake to them needs: the session's exit and
/// roots.
#[derive(Debug, Clone)]
pub(crate) struct CertificateCheck {
    hosts: Vec<ModelHost>,
    upstream_proxy: Option<UpstreamProxy>,
    roots: CaBundle,
}

impl CertificateCheck {
    /// The check for a session of `resolved`, whose public traffic leaves through the upstream
    /// proxy the launch's checks parsed, when one is configured.
    pub(crate) fn new(resolved: &ResolvedProvider) -> Self {
        Self {
            hosts: resolved.model_hosts(),
            upstream_proxy: resolved.upstream_proxy.clone(),
            roots: resolved.ca_bundle.clone(),
        }
    }

    /// `UntrustedCertificate` for the first model host the session reached whose certificate
    /// the session's roots do not trust, or `None`. A host the session's proxy saw no traffic
    /// for is not checked: the CLI never reached for it. A loopback gateway is dialed straight,
    /// not through the proxy, so it is always checked.
    pub(crate) async fn untrusted_host(
        &self,
        proxy_stats: Option<&ProxyStats>,
    ) -> Option<SessionFailureCause> {
        let reached: BTreeSet<String> = proxy_stats
            .map(|stats| {
                stats
                    .bytes_by_host
                    .keys()
                    .map(|h| normalize_host(h))
                    .collect()
            })
            .unwrap_or_default();
        let candidates: Vec<&ModelHost> = self
            .hosts
            .iter()
            .filter(|host| {
                host.reach == EndpointReach::Loopback
                    || reached.contains(&normalize_host(&host.host))
            })
            .collect();
        let deadline = tokio::time::Instant::now() + CERTIFICATE_CHECK_TIMEOUT;
        for host in candidates {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let endpoint = host.tls_endpoint(self.upstream_proxy.as_ref());
            if endpoint_trust(&endpoint, &self.roots, remaining).await
                == EndpointTrust::UnknownIssuer
            {
                return Some(SessionFailureCause::UntrustedCertificate {
                    host: host.host.clone(),
                    gateway: host.gateway,
                });
            }
        }
        None
    }
}

/// The login file a session can replace, and the account it named before the session.
#[derive(Debug, Clone)]
pub(crate) struct LoginWatch {
    provider: ProviderId,
    login: LinkedLogin,
    before: LoginAccount,
}

impl LoginWatch {
    /// The watch for a session of `resolved`: `None` unless the session reads the person's login
    /// file with state access that writes, and the file names an account now.
    pub(crate) fn before(resolved: &ResolvedProvider) -> Option<Self> {
        if resolved.credential != CredentialSource::LoginFile
            || resolved.state_access != StateAccess::ReadWrite
        {
            return None;
        }
        let login = resolved.built_home.as_ref()?.login.clone()?;
        let before = login.account()?;
        Some(Self {
            provider: resolved.provider.clone(),
            login,
            before,
        })
    }

    /// The change when the file names another account now, or none: gone, unreadable, or
    /// without an account counts as changed.
    pub(crate) fn changed(&self) -> Option<LoginChange> {
        (self.login.account().as_ref() != Some(&self.before)).then(|| LoginChange {
            provider: self.provider.clone(),
        })
    }
}

/// A login account a session replaced: the one finding recorded as a visit's failure even once
/// the daemon stops, so a restarted daemon never resumes work on the swapped login. Not any
/// session failure: only the watch and a recorded `LoginAccountChanged` failure make one, so the
/// write that passes the shutdown gate carries nothing else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LoginChange {
    provider: ProviderId,
}

impl LoginChange {
    /// The change `failure` records, when it is a `LoginAccountChanged` session failure.
    pub(crate) fn recorded(failure: &Failure) -> Option<Self> {
        match failure {
            Failure::Session {
                cause: SessionFailureCause::LoginAccountChanged { provider },
            } => Some(Self {
                provider: provider.clone(),
            }),
            _ => None,
        }
    }

    /// The visit's failure: `LoginAccountChanged` for the provider whose login changed.
    pub(crate) fn into_failure(self) -> Failure {
        Failure::Session {
            cause: SessionFailureCause::LoginAccountChanged {
                provider: self.provider,
            },
        }
    }
}
