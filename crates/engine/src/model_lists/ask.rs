//! Asking one CLI for its models, and what a reader is told when it gives none.
//!
//! The launch is the one a session of the same provider gets, derived read-only in a scratch
//! conversation under the data directory, so a list names what a session can run.
//! `yunta_providers::model_list` has the question each CLI understands.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};

use yunta_domain::config::{Config, KnownCli};
use yunta_domain::launch::{CredentialSource, LaunchIssue, SandboxBackend};
use yunta_domain::model::ProviderModels;
use yunta_domain::network::NetworkSpec;
use yunta_domain::policy::OrgPolicy;
use yunta_providers::launch::{derive_launch, LaunchSite, ProviderRequest, StateAccess};
use yunta_providers::model_list::{list_models, NoList, LIST_TIMEOUT};
use yunta_sandbox::env::SecretRedactor;
use yunta_sandbox::process::ProcessMark;

use super::Reader;
use crate::engine::{sandbox_unavailable, Engine, ProviderBinding};
use crate::exec_loop::confinement::{
    bind_provider_network, build_session_box, resolve_helper_binary, resolve_provider_secrets,
    SessionBoxInput,
};
use crate::exec_loop::gateway::resolve_reading_gateway_source;
use crate::refusal::{launch_refusal, provider_refusal, LaunchFailure};

/// Why a provider has no new list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum NoNewList {
    /// Nobody asked it yet.
    Unasked,
    /// The configuration names the program that would answer, and nobody asked it yet.
    CommandUnasked,
    /// Its agent has no question for its models.
    ListsNone,
    /// The machine has no such program.
    NotInstalled,
    /// Yunta's gateway mints a credential for a run's session and for nothing else.
    GatewayOfRuns,
    TooSlow,
    Empty,
    /// In the words of the CLI, or of the check that stopped its launch.
    Failed(String),
}

impl From<NoList> for NoNewList {
    fn from(why: NoList) -> Self {
        match why {
            NoList::Empty => Self::Empty,
            NoList::TooSlow => Self::TooSlow,
            NoList::Failed(why) => Self::Failed(why),
        }
    }
}

impl NoNewList {
    /// What a reader of the list of `provider` is told. A remote one learns what happened and
    /// nothing in the words of this machine, which can name its paths.
    pub(super) fn note(&self, provider: &str, remote: bool) -> String {
        match (self, remote) {
            (Self::Unasked, false) => format!("Look for new models to list what {provider} offers."),
            (Self::CommandUnasked, false) => {
                "Look for new models to list what this command offers.".to_owned()
            }
            (Self::Unasked | Self::CommandUnasked, true) => format!(
                "The models of {provider} are listed once someone looks for them on the machine that runs Yunta."
            ),
            (Self::ListsNone, _) => format!(
                "{provider} does not list its models, so they appear here as its sessions run them."
            ),
            (Self::GatewayOfRuns, _) => format!(
                "{provider} runs through Yunta's gateway, which serves only runs, so its models appear here as sessions run them."
            ),
            (Self::NotInstalled, false) => {
                format!("Install {provider} on this machine to list its models.")
            }
            (Self::NotInstalled, true) => {
                format!("Install {provider} on the machine that runs Yunta to list its models.")
            }
            (Self::TooSlow, _) => {
                format!("{provider} did not answer in time: look for new models to ask it again.")
            }
            (Self::Empty, _) => format!(
                "{provider} listed no models: check that it is signed in, then look for new models."
            ),
            (Self::Failed(why), false) => format!(
                "{provider} did not list its models: {}.",
                why.trim_end_matches('.')
            ),
            (Self::Failed(_), true) => {
                format!("{provider} did not list its models on the machine that runs Yunta.")
            }
        }
    }
}

/// What stopped the launch, as a reader on this machine may read it: [`NoNewList::note`] keeps
/// it from a remote one.
fn refused(issue: impl Into<LaunchIssue>) -> NoNewList {
    NoNewList::Failed(launch_refusal(issue, false).fix)
}

fn scratch_failure(err: impl std::fmt::Display) -> NoNewList {
    NoNewList::Failed(format!("its scratch directory cannot be created: {err}"))
}

impl Engine {
    /// Asks `cli`, launched as a session of `binding` would be, for its models.
    pub(super) async fn ask_for_models(
        &self,
        cli: KnownCli,
        binding: &ProviderBinding<'_>,
        config: &Config,
        reader: &Reader,
    ) -> Result<ProviderModels, NoNewList> {
        /// Tells apart the questions of one daemon.
        static QUESTIONS: AtomicU64 = AtomicU64::new(1);

        let external_sandbox = self.is_external_sandbox();
        let host_paths = self.host_paths();
        let data_dir = self.data_dir();
        // A question runs no model, and who allows the first one of a provider picks it from its
        // list. So the entries for models stop no question, while the names of providers do.
        let policy = self.active_policy().map(|policy| OrgPolicy {
            models_allow: Vec::new(),
            ..policy
        });
        let policy = policy.as_ref();
        let Some(backend) = SandboxBackend::on_host(external_sandbox) else {
            return Err(NoNewList::Failed(sandbox_unavailable().fix));
        };
        let ca_bundle = crate::trust::load_ca_bundle(
            &config.host,
            host_paths,
            data_dir,
            &[self.project_root()],
        )
        .map_err(refused)?;
        let denied_loopback_ports = self.all_denied_loopback_ports();
        let resolved = resolve_reading_gateway_source(&ProviderRequest {
            provider: &binding.id,
            config,
            loads: reader.loads,
            state_access: StateAccess::ReadOnly,
            host_paths,
            data_dir,
            backend,
            remote: reader.of_server,
            policy,
            denied_loopback_ports: &denied_loopback_ports,
            builtin_gateway: reader.gateway.as_ref(),
            ca_bundle: ca_bundle.clone(),
        })
        .await
        .map_err(|issues| NoNewList::Failed(provider_refusal(issues, false).fix))?;
        if resolved.credential == CredentialSource::RunToken {
            return Err(NoNewList::GatewayOfRuns);
        }
        let secrets =
            resolve_provider_secrets(config, host_paths, &resolved.secrets).map_err(refused)?;
        self.remember_redaction_secrets(secrets.values().cloned());

        // A short directory under `<data_dir>/b/` keeps Unix socket paths well under 96 B. It is
        // the session directory and the conversation's, so the built home lands in it and goes
        // with it.
        let scratch_root = data_dir.join("b");
        let scratch = tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(&scratch_root)?;
            let scratch = tempfile::Builder::new()
                .prefix("d")
                .tempdir_in(&scratch_root)?;
            for part in ["t", "k"] {
                std::fs::create_dir(scratch.path().join(part))?;
            }
            Ok::<_, std::io::Error>(scratch)
        })
        .await
        .map_err(scratch_failure)?
        .map_err(scratch_failure)?;
        let dir = scratch.path();

        let mut opened = resolved.network();
        let list_hosts = cli.profile().list_hosts.iter();
        (opened.declaration.hosts).extend(list_hosts.map(|host| (*host).to_owned()));
        let mut network = bind_provider_network(
            dir,
            &opened,
            Some(&NetworkSpec::default()),
            config,
            &[],
            external_sandbox,
            policy,
        )
        .await
        .map_err(|failure| match failure {
            LaunchFailure::Refused(issue) => refused(issue),
            LaunchFailure::Engine(err) => NoNewList::Failed(err.fix),
        })?;
        let question = QUESTIONS.fetch_add(1, Ordering::Relaxed);
        let process_mark = ProcessMark::new(data_dir, &format!("models-{question}"));
        let pinned_loopback = std::mem::take(&mut network.pinned_loopback);
        let launch = async {
            let mut session_box = build_session_box(&SessionBoxInput {
                tree: &dir.join("t"),
                project_root: self.project_root(),
                data_dir,
                session_dir: dir,
                knowledge_ro_dir: &dir.join("k"),
                process_mark: &process_mark,
                step_id: Some("model-list"),
                writable_tree: false,
                scope: &[],
                approved_judge_paths: &BTreeSet::new(),
                spec_protected_files: &[],
                config,
                provider_env: &resolved.env,
                secrets: &secrets,
                proxy: network
                    .proxy
                    .as_ref()
                    .map(|it| it.endpoint().clone())
                    .as_ref(),
                mcp_socket: None,
                external_sandbox,
                helper_binary: resolve_helper_binary(),
                host_paths,
            })
            .map_err(|err| NoNewList::Failed(format!("its box cannot be built: {err}")))?;
            ca_bundle
                .stage(dir, &mut session_box)
                .await
                .map_err(refused)?;
            session_box.pinned_loopback = pinned_loopback;
            let site = LaunchSite {
                confinement: session_box,
                conversation_dir: dir,
                run_token: None,
            };
            derive_launch(&resolved, site).map_err(refused)
        };
        let answer = match launch.await {
            Ok(launch) => {
                let proxies = network.proxy.iter();
                let mut hidden = self.collect_redaction_secrets();
                hidden.extend(secrets.values().cloned());
                hidden.extend(proxies.flat_map(|proxy| proxy.redaction_values()));
                let patterns = policy.map_or(&[][..], |policy| &policy.redaction_patterns);
                let redactor = SecretRedactor::with_patterns(hidden, patterns);
                let listed = list_models(cli, &launch, &process_mark, &redactor, LIST_TIMEOUT);
                listed.await.map_err(NoNewList::from)
            }
            Err(why) => Err(why),
        };
        network.close().await;
        answer
    }
}
