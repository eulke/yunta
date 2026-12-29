//! What the CLIs of this machine answer without a turn of a model, and how long an answer serves.
//!
//! A CLI takes seconds to answer, so nothing that checks or starts a run waits for one: it reads
//! the last answer the daemon has. [`crate::model_lists`] asks for the models a provider offers,
//! and [`crate::quotas`] for what is left of a person's plan. Both share what is here.
//!
//! An answer belongs to a launch, not to a provider's name ([`LaunchKey`]): two projects that
//! configure a provider alike share it, and a profile with another login, behind another gateway,
//! has its own. `kept` has the answers, their file and one question at a time for each launch.
//! `ask` starts a CLI the way a session of the same provider would.
//!
//! The configuration can name the program to start, and a project's file is part of the
//! configuration. So a provider whose launch it changes that way is asked only when a person asks
//! for news on this machine ([`asked_only_by_a_person`]): opening a project starts nothing the
//! project chose.

mod ask;
mod kept;

use yunta_domain::config::{Config, ConfigScope, HostConfig, KnownCli, LoadsPolicy, RunConfig};
use yunta_domain::id::Digest;
use yunta_protocol::error::ProtocolError;
use yunta_providers::binary::installed_version;
use yunta_providers::declaration::ProviderDeclaration;
use yunta_providers::launch::BuiltinGateway;

use crate::engine::{Engine, HostProjectLayer, ProviderBinding};
pub(crate) use ask::NoLaunch;
pub(crate) use kept::{is_within, Answer, Answers, LaunchKey};

/// Five minutes: someone who opens a screen several times in a row waits once, and what changed
/// while they work is there the next time they look.
pub(crate) const FRESH_MS: i64 = 5 * 60 * 1_000;

/// On whose behalf an answer is read, and what of this daemon decides which one it is.
pub(crate) struct Reader {
    /// What the sessions the answer is for load by default: `run` on a server, which never gives
    /// one the person's own configuration.
    pub(crate) loads: LoadsPolicy,
    /// Whether a server would launch them.
    pub(crate) of_server: bool,
    /// Whether who reads it is on another machine. Not [`Self::of_server`]: the person at the
    /// machine of a server asks for news as at any other.
    pub(crate) is_remote: bool,
    pub(crate) gateway: Option<BuiltinGateway>,
}

/// What tells apart two launches of `binding` that may answer differently. `loads` is what the
/// sessions load, for a question whose answer depends on it. It reads no file: every check of a
/// run makes one for each provider.
pub(crate) fn launch_key(
    host: &HostConfig,
    binding: &ProviderBinding<'_>,
    gateway: Option<&BuiltinGateway>,
    loads: Option<LoadsPolicy>,
) -> LaunchKey {
    let profile = binding.profile;
    let sources = profile.map(|profile| {
        let names = profile.secrets.values();
        names.map(|name| host.secrets.get(name)).collect::<Vec<_>>()
    });
    let launch = serde_json::json!({
        "provider": binding.id.as_str(),
        "profile": profile,
        "secrets": sources,
        "loads": loads,
        "gateway": gateway.map(|it| (&it.url, it.api.endpoint())),
        "proxy": host.upstream_proxy,
        "ca_bundle": host.network_ca_bundle,
    });
    LaunchKey::from(Digest::of_bytes(launch.to_string().as_bytes()))
}

/// Whether the configuration, which a project's file is part of, says what starts or where the
/// person's credential goes.
fn asked_only_by_a_person(binding: &ProviderBinding<'_>) -> bool {
    let redirected = binding.profile.is_some_and(|profile| {
        let of_project = profile.source_scope == Some(ConfigScope::Project);
        of_project && !(profile.env.is_empty() && profile.hosts.is_empty())
    });
    redirected || runs_a_command(binding)
}

pub(crate) fn runs_a_command(binding: &ProviderBinding<'_>) -> bool {
    (binding.profile).is_some_and(|profile| !profile.launch_command().is_empty())
}

impl Engine {
    /// Whoever reads the answers that hold for sessions that load what `run` says by default.
    pub(crate) fn answers_reader(&self, run: &RunConfig, is_remote: bool) -> Reader {
        let of_server = is_remote || self.is_remote_mode();
        Reader {
            loads: if of_server {
                LoadsPolicy::Run
            } else {
                run.default_loads
            },
            of_server,
            is_remote,
            gateway: self.builtin_gateway(),
        }
    }

    /// The live configuration, and who reads the answers of its CLIs.
    pub(crate) fn config_to_ask_with(
        &self,
        is_remote: bool,
    ) -> Result<(Config, Reader), ProtocolError> {
        let live = self.load_config_report_scoped(!is_remote).effective;
        let reader = self.answers_reader(&live.run, is_remote);
        let host = self.resolve_host_config(HostProjectLayer::Live, !reader.of_server)?;
        let run = live.run.clone();
        Ok((Config { run, host }, reader))
    }

    /// The CLI of `binding`, when a question may start it. `by_a_person` is a person on this
    /// machine who asks for news.
    pub(crate) fn cli_to_ask(
        &self,
        binding: &ProviderBinding<'_>,
        by_a_person: bool,
    ) -> Option<KnownCli> {
        let may_start = by_a_person || !asked_only_by_a_person(binding);
        (binding.cli).filter(|_| may_start && !self.has_custom_provider_factory())
    }

    /// Which version of its program `binding` starts now. `None` when it is not installed.
    pub(crate) fn version_of(&self, binding: &ProviderBinding<'_>) -> Option<String> {
        let declaration =
            ProviderDeclaration::resolve_checked(binding.id.as_str(), binding.profile);
        let program = declaration.ok()?.binary;
        installed_version(program.as_ref(), &self.host_paths().path_var)
    }
}
