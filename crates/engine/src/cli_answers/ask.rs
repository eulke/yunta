//! Starting one CLI to ask it something that takes no turn.
//!
//! The launch is the one a session of the same provider gets, derived read-only in a scratch
//! conversation under the data directory, so the answer is the one that session would live by.
//! `yunta_providers` has the questions each CLI understands.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};

use futures_util::future::BoxFuture;
use yunta_domain::config::{Config, KnownCli};
use yunta_domain::launch::{CredentialSource, LaunchIssue, SandboxBackend};
use yunta_domain::network::NetworkSpec;
use yunta_domain::policy::OrgPolicy;
use yunta_protocol::error::ProtocolError;
use yunta_providers::launch::{
    derive_launch, LaunchSite, ProviderLaunch, ProviderRequest, StateAccess,
};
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

/// Why a CLI could not be started to be asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NoLaunch {
    /// Yunta's gateway mints a credential for a run's session and for nothing else.
    GatewayOfRuns,
    /// In the words of the check that stopped it, for a reader on this machine: they can name its
    /// paths.
    Failed(String),
}

/// A CLI ready to be asked.
pub(crate) struct Asked<'a> {
    pub(crate) launch: &'a ProviderLaunch,
    pub(crate) process_mark: &'a ProcessMark,
    pub(crate) redactor: &'a SecretRedactor,
}

fn failed_text(err: ProtocolError) -> NoLaunch {
    let text = match err.fix.as_deref() {
        Some(fix) => format!("{}; {fix}", err.problem),
        None => err.into_inner().problem,
    };
    NoLaunch::Failed(text)
}

fn refused(issue: impl Into<LaunchIssue>) -> NoLaunch {
    failed_text(launch_refusal(issue, false))
}

fn scratch_failure(err: impl std::fmt::Display) -> NoLaunch {
    NoLaunch::Failed(format!("its scratch directory cannot be created: {err}"))
}

impl Engine {
    /// Has `ask` put its question to `cli`, launched as a session of `binding` would be. `about`
    /// names the question in the process it starts.
    pub(crate) async fn ask_a_cli<T, E: From<NoLaunch>>(
        &self,
        cli: KnownCli,
        binding: &ProviderBinding<'_>,
        config: &Config,
        reader: &Reader,
        about: &'static str,
        ask: impl for<'a> FnOnce(Asked<'a>) -> BoxFuture<'a, Result<T, E>>,
    ) -> Result<T, E> {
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
            return Err(failed_text(sandbox_unavailable()).into());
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
        .map_err(|issues| failed_text(provider_refusal(issues, false)))?;
        if resolved.credential == CredentialSource::RunToken {
            return Err(NoLaunch::GatewayOfRuns.into());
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
            LaunchFailure::Engine(err) => failed_text(err),
        })?;
        let question = QUESTIONS.fetch_add(1, Ordering::Relaxed);
        let process_mark = ProcessMark::new(data_dir, &format!("{about}-{question}"));
        let pinned_loopback = std::mem::take(&mut network.pinned_loopback);
        let launch = async {
            let mut session_box = build_session_box(&SessionBoxInput {
                tree: &dir.join("t"),
                project_root: self.project_root(),
                git_folder: self.workspace().git_folder(),
                data_dir,
                session_dir: dir,
                knowledge_ro_dir: &dir.join("k"),
                process_mark: &process_mark,
                step_id: Some(about),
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
            .map_err(|err| NoLaunch::Failed(format!("its box cannot be built: {err}")))?;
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
                ask(Asked {
                    launch: &launch,
                    process_mark: &process_mark,
                    redactor: &redactor,
                })
                .await
            }
            Err(why) => Err(why.into()),
        };
        network.close().await;
        answer
    }
}
