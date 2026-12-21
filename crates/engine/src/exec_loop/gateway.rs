//! Gateway reading and policy shared by every launch and check: the bounded read of a gateway
//! URL's host source before [`yunta_providers::launch::resolve_provider`] (every launch resolves
//! its provider through `resolve_reading_gateway_source`, and a command boxed with a provider's
//! network through `resolve_network_reading_gateway_source`), and organization policy on a
//! declared gateway at run start. A gateway is `providers.<id>.gateway`: it carries no credential
//! of its own (the provider's `secrets` do) and its trust is the rank of the layer that declares
//! the provider.

use std::time::Duration;

use yunta_domain::config::{
    ConfigScope, GatewayAccess, ParsedGatewayUrl, ProviderConfig, ProviderGateway, SecretSource,
};
use yunta_domain::id::Digest;
use yunta_domain::policy::{NetworkCeiling, OrgPolicy};
use yunta_protocol::error::ProtocolError;
use yunta_providers::launch::{BuiltinGateway, ProviderIssue, ProviderRequest};
use yunta_sandbox::host_paths::HostPaths;

/// Five-second timeout bounds a host command, file, or variable resolving a dynamic gateway URL.
pub const GATEWAY_SOURCE_TIMEOUT_SECS: u64 = 5;

/// 4 KiB ceiling prevents runaway or binary output from a dynamic gateway URL source.
pub const GATEWAY_SOURCE_MAX_BYTES: usize = 4 * 1024;

/// 500 ms async TCP dial timeout keeps `run.preflight` responsive when a local gateway is down.
pub const PREFLIGHT_LOOPBACK_PROBE_TIMEOUT_MS: u64 = 500;

/// What the host variable, file or command `source` printed, bounded in time and size, or why it
/// could not be read; `None` when the gateway URL needs no source.
pub(crate) async fn read_gateway_source(
    source: Option<&SecretSource>,
    host_paths: &HostPaths,
) -> Option<Result<String, String>> {
    let source = source?;
    Some(
        yunta_sandbox::env::resolve_source_bounded_async(
            source,
            host_paths,
            Duration::from_secs(GATEWAY_SOURCE_TIMEOUT_SECS),
            GATEWAY_SOURCE_MAX_BYTES,
        )
        .await
        .map_err(|err| err.to_string()),
    )
}

/// Resolves `request` into the launch value: [`check_provider`], then the host variable, file or
/// command that prints the gateway URL when the provider names one, then [`resolve_provider`]
/// with what it printed. Every launch the engine starts or a request asks for resolves its
/// provider here, so the source runs only after the checks pass.
///
/// [`check_provider`]: yunta_providers::launch::check_provider
/// [`resolve_provider`]: yunta_providers::launch::resolve_provider
pub(crate) async fn resolve_reading_gateway_source(
    request: &ProviderRequest<'_>,
) -> Result<yunta_providers::launch::ResolvedProvider, Vec<ProviderIssue>> {
    resolve_keeping_gateway_source(request)
        .await
        .map(|(resolved, _)| resolved)
}

/// [`resolve_reading_gateway_source`], handing back with the launch value what the source
/// printed. A caller that resolves the same provider a second time (the probe's turn, with the
/// state a session writes) passes it to [`resolve_provider`], so both values hold the URL of one
/// read and the network bound for the first serves the second.
///
/// [`resolve_provider`]: yunta_providers::launch::resolve_provider
pub(crate) async fn resolve_keeping_gateway_source(
    request: &ProviderRequest<'_>,
) -> Result<
    (
        yunta_providers::launch::ResolvedProvider,
        Option<Result<String, String>>,
    ),
    Vec<ProviderIssue>,
> {
    let source = yunta_providers::launch::check_provider(request)?;
    let gateway_url = read_gateway_source(source.as_ref(), request.host_paths).await;
    yunta_providers::launch::resolve_provider(request, gateway_url.clone())
        .map(|resolved| (resolved, gateway_url))
}

/// [`resolve_reading_gateway_source`] for a launch's network alone, which needs neither the CLI's
/// binary nor its login: a command boxed with a provider's network runs no CLI.
pub(crate) async fn resolve_network_reading_gateway_source(
    request: &ProviderRequest<'_>,
) -> Result<yunta_providers::launch::ResolvedNetwork, Vec<ProviderIssue>> {
    let checked = yunta_providers::launch::check_provider_network(request)?;
    let gateway_url =
        read_gateway_source(checked.gateway_url_source.as_ref(), request.host_paths).await;
    yunta_providers::launch::resolve_provider_network(request, gateway_url)
}

/// Evaluates active [`OrgPolicy`] rules against `provider`'s gateway (and optional parsed URL).
/// `scope` is the layer that declares the provider: the gateway's trust.
pub fn evaluate_gateway_policy(
    provider: &str,
    gw: &ProviderGateway,
    scope: Option<ConfigScope>,
    parsed: Option<&ParsedGatewayUrl>,
    policy: &OrgPolicy,
    is_remote: bool,
) -> Result<(), ProtocolError> {
    let trusted_org_or_machine = matches!(
        scope,
        Some(ConfigScope::Machine | ConfigScope::Organization)
    );
    if !policy.allow_personal_private_gateways
        && gw.access == GatewayAccess::Private
        && !trusted_org_or_machine
    {
        return Err(ProtocolError::refused(
            "policy_personal_private_gateway_denied",
            format!(
                "the gateway of provider `{provider}` uses `access: private` from a personal layer, which is forbidden by organization policy"
            ),
        ));
    }
    if policy.network_ceiling == NetworkCeiling::None && !trusted_org_or_machine {
        return Err(ProtocolError::refused(
            "policy_gateway_denied",
            format!(
                "the gateway of provider `{provider}` is forbidden under organization `network.ceiling: none` unless the provider is declared at organization or machine scope"
            ),
        ));
    }
    if let Some(p) = parsed {
        let host_denied = policy.is_host_denied(&p.host)
            || (p.is_loopback
                && (policy.is_host_denied("localhost")
                    || policy.is_host_denied("127.0.0.1")
                    || policy.is_host_denied("::1")));
        if host_denied {
            let msg = if is_remote {
                format!("the gateway of provider `{provider}` targets a host denied by organization policy")
            } else {
                format!(
                    "the gateway of provider `{provider}` host `{}` is denied by organization policy",
                    p.host
                )
            };
            return Err(ProtocolError::refused("policy_host_denied", msg));
        }
    }
    Ok(())
}

/// A purely static key that changes whenever the gateway a model discovery would use may change:
/// the built-in gateway (its URL and the API it serves, which decide whether it serves the CLI)
/// and the provider's declared gateway.
#[must_use]
pub fn static_gateway_cache_key(
    pcfg: Option<&ProviderConfig>,
    builtin_gateway: Option<&BuiltinGateway>,
) -> String {
    let builtin = builtin_gateway.map_or_else(
        || "none".to_string(),
        |gateway| format!("{}:{}", gateway.url, gateway.api.endpoint()),
    );
    let Some(pcfg) = pcfg.filter(|p| p.gateway.is_some()) else {
        return format!("builtin:{builtin}\0direct");
    };
    let payload = serde_json::json!({
        "gateway": pcfg.gateway,
        "secrets": pcfg.secrets,
        "hosts": pcfg.hosts,
    });
    let bytes = serde_json::to_vec(&payload).unwrap_or_default();
    let digest = Digest::of_bytes(&bytes);
    format!("builtin:{builtin}\0ext:{}", digest.as_str())
}
