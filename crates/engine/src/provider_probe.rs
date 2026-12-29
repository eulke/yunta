//! `provider.probe`: how one provider would launch on this machine, what the machine imposes, and
//! the proof of each step, as one typed value every surface paints.
//!
//! The probe resolves the launch a session of the provider gets (the same [`ProviderRequest`],
//! with the CLI writing its state), so what refuses a session refuses the probe: its issues are
//! the plan's, with or without a turn. The steps the probe runs itself take that request
//! read-only, so the CLI writes none of the person's state; both read the gateway's host source
//! once. The probe shows the managed settings that value read ([`yunta_providers::machine`]; when
//! the launch does not resolve the files are read for display only, and the issues shown are the
//! resolution's alone), and then proves the launch step by step: the CLI starts inside the
//! sandbox; the login the plan names is found, or the managed credential helper works inside the
//! box a session gets (and, for a local caller and a file the administrator owns, outside it);
//! the protocol's handshake; each host the launch reaches answers through the session's exit with
//! a certificate the launch's roots trust ([`endpoint_trust`]); and one turn in the session's
//! launch, only when asked. A step that needs one that failed does not run and says why. No step
//! spends tokens except the turn. A plan with a problem is not proven: its CLI is still started
//! once, for its version, when the launch resolves.
//!
//! The start, the login and the handshake run with no network, so they cannot refresh or write
//! the person's login. The helper and the turn run with the session's network: the egress proxy
//! bound once per probe with what the launch opens, and its pinned loopback endpoints. A helper
//! that fails there is explained by what the proxy denied during its run, in the words and with
//! the fix a session failure gives; only with no denial does a refused path in its own error line
//! point at `permissions.read.allow`.
//!
//! The words of the plan come from [`SessionLaunch`]'s part methods and each issue's own message
//! and fix, so the probe, a receipt and a failure decision say the same thing. Rejected: a
//! grouping of checks by mechanism (`binary`, `gateway`, `auth`), which described how a probe ran
//! instead of what a launch is.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use yunta_domain::config::{Config, LoadsPolicy};
use yunta_domain::launch::{
    CliHome, CredentialSource, GatewaySource, LaunchIssue, LaunchPart, ProviderIssue, SessionLaunch,
};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{
    readiness_verdict, ProbeCli, ProbeMachine, ProbePlan, ProbePlanLine, ProbeSetting, ProbeStep,
    ProbeStepKind, ProbeStepState, ProviderProbeResult,
};
use yunta_protocol::views::LaunchIssueView;
use yunta_providers::declaration::{PersonalSwitch, ProviderDeclaration, ProviderKind};
use yunta_providers::launch::{
    derive_launch, write_launch_files, EndpointReach, LaunchSite, PrivateFiles, ProviderLaunch,
    ProviderRequest, ResolvedProvider, ResolvedProviderGateway, RunToken, StateAccess,
};
use yunta_providers::machine::{read_machine_settings, MachineSettings, ManagedHelper};
use yunta_providers::port::{
    DefaultPolicyBroker, PolicyBroker, SessionEnd, SessionEvent, SessionFailureCause, SessionSpec,
    StopReason, Turn, WhenFlagged,
};
use yunta_providers::probe::{HelperRun, StartProbe};
use yunta_sandbox::ca_bundle::CaBundle;
use yunta_sandbox::confinement::ProxyEndpoint;
use yunta_sandbox::endpoint_trust::{endpoint_trust, EndpointTrust, NoAnswer};
use yunta_sandbox::env::SecretRedactor;
use yunta_sandbox::process::ProcessMark;
use yunta_sandbox::proxy::ProxyDenial;

use crate::engine::{io_err, provider_declaration, sandbox_unavailable, Engine, HostProjectLayer};
use crate::exec_loop::confinement::{
    bind_provider_network, build_session_box, resolve_helper_binary, resolve_provider_secrets,
    ProviderNetwork, SessionBoxInput,
};
use crate::exec_loop::session::{proxy_denial_fix, proxy_denial_words};
use crate::refusal::{launch_refusal, LaunchFailure};

/// 10 s bounds the certificate verdict of one host: a handshake takes milliseconds, and a host
/// that does not answer must not hold the probe longer.
const HOST_VERDICT_TIMEOUT: Duration = Duration::from_secs(10);

/// 300 ms bounds one TCP connect to a plain-HTTP gateway: it listens on this machine or its
/// network.
const PLAIN_GATEWAY_CONNECT_TIMEOUT: Duration = Duration::from_millis(300);

/// 120 s bounds the one turn `--turn` sends: a one-word answer takes seconds, and a stalled CLI
/// must not hold the probe.
const TURN_TIMEOUT: Duration = Duration::from_secs(120);

/// What an offline probe launches with where a session gets a run token for Yunta's built-in
/// gateway: the probe opens no network for the CLI, so no gateway ever reads it.
const OFFLINE_PROBE_RUN_TOKEN: &str = "offline-probe";

/// The prompt of the one turn `--turn` sends: the shortest answer that proves a round trip.
const TURN_PROMPT: &str = "Reply with the single word OK.";

/// The step id a probe's processes and boxes carry.
const PROBE_STEP: &str = "provider-probe";

/// What `provider.probe` asks.
pub struct ProbeRequest<'a> {
    pub provider: &'a str,
    /// Replaces the run's default `loads:`.
    pub loads: Option<LoadsPolicy>,
    /// Sends one turn, which spends tokens.
    pub turn: bool,
    /// Reads the live project layer.
    pub include_project: bool,
    pub allow_person: bool,
    pub remote: bool,
}

impl Engine {
    /// Runs `provider.probe`: the plan of the launch a session of `request.provider` gets on this
    /// machine, what its managed settings impose, and the proof of each step. A name that names
    /// no single provider is refused with the issue's own code, message and fix.
    pub async fn probe_provider(
        &self,
        request: &ProbeRequest<'_>,
    ) -> Result<ProviderProbeResult, ProtocolError> {
        let remote = request.remote;
        let raw_provider = request.provider.trim();
        let refuse_unknown = || {
            launch_refusal(
                ProviderIssue::UnknownProvider {
                    provider: raw_provider.to_string(),
                },
                remote,
            )
        };
        let pid =
            yunta_domain::id::ProviderId::parse(raw_provider).map_err(|_| refuse_unknown())?;
        let (run, project) = if request.include_project {
            (
                self.load_config_report_scoped(request.allow_person)
                    .effective
                    .run
                    .clone(),
                HostProjectLayer::Live,
            )
        } else {
            (
                self.load_trusted_config_scoped(request.allow_person).run,
                HostProjectLayer::Absent,
            )
        };
        let cfg = Config {
            run,
            host: self.resolve_host_config(project, request.allow_person)?,
        };
        let Some(backend) =
            yunta_domain::launch::SandboxBackend::on_host(self.is_external_sandbox())
        else {
            return Err(sandbox_unavailable());
        };
        let policy = self.active_policy();
        let redaction_patterns = policy
            .as_ref()
            .map_or_else(Vec::new, |p| p.redaction_patterns.clone());
        let mut redaction_values = self.collect_redaction_secrets();

        // Every issue that stops the launch, each shown on the plan's line of its part.
        let mut issues: Vec<LaunchIssue> = Vec::new();
        let ca_bundle = crate::trust::load_ca_bundle(
            &cfg.host,
            self.host_paths(),
            self.data_dir(),
            &[self.project_root()],
        )
        .unwrap_or_else(|issue| {
            issues.push(issue.into());
            CaBundle::default()
        });
        let builtin_gateway = self.builtin_gateway();
        let denied_loopback_ports = self.all_denied_loopback_ports();
        let loads = request.loads.unwrap_or(cfg.run.default_loads);
        let provider_request = |state_access| ProviderRequest {
            provider: &pid,
            config: &cfg,
            loads,
            state_access,
            host_paths: self.host_paths(),
            data_dir: self.data_dir(),
            backend,
            remote,
            policy: policy.as_ref(),
            denied_loopback_ports: &denied_loopback_ports,
            builtin_gateway: builtin_gateway.as_ref(),
            ca_bundle: ca_bundle.clone(),
        };
        // The session's launch first, so what refuses a session refuses the probe; then the same
        // request read-only, for the steps the probe runs itself, with the URL the gateway's host
        // source printed for the first.
        let resolutions = async {
            let (session, gateway_url) = crate::exec_loop::gateway::resolve_keeping_gateway_source(
                &provider_request(StateAccess::ReadWrite),
            )
            .await?;
            let read_only = yunta_providers::launch::resolve_provider(
                &provider_request(StateAccess::ReadOnly),
                gateway_url,
            )?;
            Ok::<_, Vec<ProviderIssue>>((session, read_only))
        }
        .await;
        let (session, resolved) = match resolutions {
            Ok((session, read_only)) => (Some(session), Some(read_only)),
            Err(provider_issues) => {
                if let Some(unnamed) = provider_issues.iter().find(|issue| {
                    matches!(
                        issue,
                        ProviderIssue::UnknownProvider { .. }
                            | ProviderIssue::AmbiguousCliGateway { .. }
                    )
                }) {
                    return Err(launch_refusal(unnamed.clone(), remote));
                }
                issues.extend(provider_issues.into_iter().map(LaunchIssue::from));
                (None, None)
            }
        };
        let Some((canonical_id, decl)) = provider_declaration(&cfg, &pid) else {
            return Err(refuse_unknown());
        };
        // What the launch value read of the machine; a launch that does not resolve carries
        // nothing, so the files are read for display only.
        let machine = match &resolved {
            Some(resolved) => resolved.machine.clone(),
            None => decl
                .builtin
                .and_then(|cli| read_machine_settings(cli, self.host_paths())),
        };

        let secrets = match &resolved {
            Some(resolved) => resolve_provider_secrets(&cfg, self.host_paths(), &resolved.secrets)
                .unwrap_or_else(|issue| {
                    issues.push(issue.into());
                    BTreeMap::new()
                }),
            None => BTreeMap::new(),
        };
        redaction_values.extend(secrets.values().cloned());
        self.remember_redaction_secrets(secrets.values().cloned());
        let redactor = SecretRedactor::with_patterns(redaction_values.clone(), &redaction_patterns);

        let workspace = ProbeWorkspace::create(self.data_dir()).await?;
        let process_mark = ProcessMark::new(
            self.data_dir(),
            &format!("probe-{}", self.next_run_id().short_id()),
        );

        // The launch a session would get, read-only and offline, its files written before the
        // first command and the private ones removed when `offline_private_files` drops.
        let mut launch: Result<ProviderLaunch, String> =
            Err("the plan does not resolve".to_string());
        let mut offline_private_files = None;
        if let Some(resolved) = &resolved {
            match self
                .offline_launch(resolved, &cfg, &secrets, &workspace, &process_mark)
                .await
            {
                Ok((derived, files)) => {
                    launch = Ok(derived);
                    offline_private_files = Some(files);
                }
                Err(LaunchFailure::Refused(issue)) => issues.push(issue),
                Err(LaunchFailure::Engine(err)) => {
                    launch = Err(if remote {
                        "the sandbox could not be prepared".to_string()
                    } else {
                        format!("the sandbox could not be prepared: {}", err.problem)
                    });
                }
            }
        }
        let start = match &launch {
            Ok(launch) => Some(
                yunta_providers::probe::probe_start_confined(
                    launch,
                    &decl,
                    &process_mark,
                    &redactor,
                    remote,
                )
                .await,
            ),
            Err(_) => None,
        };
        let version = start
            .as_ref()
            .and_then(|start| start.version.as_ref())
            .map(ToString::to_string);

        let plan = plan_of(loads, session.as_ref(), &cfg, &issues, remote);
        let proof = match (&session, &resolved, &launch, start) {
            (Some(session), Some(resolved), Ok(launch), Some(start)) if issues.is_empty() => {
                let steps = ProofSteps {
                    engine: self,
                    decl: &decl,
                    resolved,
                    session,
                    launch,
                    machine: machine.as_ref(),
                    cfg: &cfg,
                    secrets: &secrets,
                    workspace: &workspace,
                    process_mark: &process_mark,
                    redactor: &redactor,
                    redaction_values: &redaction_values,
                    redaction_patterns: &redaction_patterns,
                    remote,
                    network: tokio::sync::OnceCell::new(),
                };
                steps.prove(start, request.turn).await
            }
            (_, _, Err(why), _) if issues.is_empty() => vec![failed(
                ProbeStepKind::Starts,
                "does not start inside the sandbox",
                vec![why.clone()],
                None,
            )],
            // A plan with a problem is not proven; a CLI that does not start is still said.
            (
                _,
                _,
                _,
                Some(StartProbe {
                    failure: Some((seen, fix)),
                    ..
                }),
            ) => vec![failed(
                ProbeStepKind::Starts,
                "does not start inside the sandbox",
                vec![seen],
                fix,
            )],
            _ => Vec::new(),
        };
        drop(offline_private_files);

        let cli = ProbeCli {
            // A declared absolute path is the person's machine: its file name is the CLI's name.
            name: std::path::Path::new(&decl.binary)
                .file_name()
                .map_or_else(|| decl.binary.clone(), |n| n.to_string_lossy().into_owned()),
            version,
            path: match (&resolved, remote) {
                (Some(resolved), false) => Some(written_by_the_person(
                    &resolved.binary.launch_path,
                    &self.host_paths().home,
                )),
                _ => None,
            },
        };
        let problems = plan.lines.iter().filter(|l| l.problem.is_some()).count()
            + proof
                .iter()
                .filter(|step| step.state == ProbeStepState::Failed)
                .count();
        let mut result = ProviderProbeResult {
            provider: canonical_id.to_string(),
            cli,
            machine: machine
                .as_ref()
                .map(|m| machine_view(m, remote, &self.host_paths().home)),
            plan,
            proof,
            problems,
            verdict: readiness_verdict(problems),
        };
        redact_probe_result(&mut result, &redactor);
        Ok(result)
    }

    /// The launch a session gets, read-only and with no network: the box, the staged roots and
    /// the derived launch with its files written.
    async fn offline_launch(
        &self,
        resolved: &ResolvedProvider,
        cfg: &Config,
        secrets: &BTreeMap<String, String>,
        workspace: &ProbeWorkspace,
        process_mark: &ProcessMark,
    ) -> Result<(ProviderLaunch, PrivateFiles), LaunchFailure> {
        let mut session_box = build_session_box(&workspace.box_input(
            self,
            cfg,
            &resolved.env,
            secrets,
            process_mark,
            &workspace.session,
            None,
        ))
        .map_err(|err| LaunchFailure::Engine(io_err(err)))?;
        resolved
            .ca_bundle
            .stage(&workspace.session, &mut session_box)
            .await
            .map_err(|issue| LaunchFailure::Refused(issue.into()))?;
        let run_token = (resolved.credential == CredentialSource::RunToken).then(|| RunToken {
            header: "Authorization".to_string(),
            token: OFFLINE_PROBE_RUN_TOKEN.to_string(),
        });
        let derived = derive_launch(
            resolved,
            LaunchSite {
                confinement: session_box,
                conversation_dir: workspace.root(),
                run_token: run_token.as_ref(),
            },
        )
        .map_err(|issue| LaunchFailure::Refused(issue.into()))?;
        let files = write_launch_files(&derived.files)
            .await
            .map_err(|err| LaunchFailure::Engine(io_err(err)))?;
        Ok((derived, files))
    }
}

/// The ephemeral directories of one probe, strictly under `<data_dir>/b/p<nonce>` (never the
/// system's temporary directory), removed when the value drops.
struct ProbeWorkspace {
    temp: tempfile::TempDir,
    session: PathBuf,
    knowledge: PathBuf,
    tree: PathBuf,
}

/// No judge path is approved in a probe.
static NO_JUDGE_PATHS: BTreeSet<String> = BTreeSet::new();

impl ProbeWorkspace {
    async fn create(data_dir: &Path) -> Result<Self, ProtocolError> {
        let parent = data_dir.join("b");
        tokio::fs::create_dir_all(&parent).await.map_err(io_err)?;
        let temp = tempfile::Builder::new()
            .prefix("p")
            .tempdir_in(&parent)
            .map_err(io_err)?;
        let session = temp.path().join("s");
        let knowledge = temp.path().join("k");
        let tree = temp.path().join("t");
        for dir in [&session, &knowledge, &tree] {
            tokio::fs::create_dir_all(dir).await.map_err(io_err)?;
        }
        #[cfg(unix)]
        {
            let dirs = [temp.path().to_path_buf(), session.clone()];
            // best-effort: restrict the ephemeral probe directories to their owner.
            let _ = tokio::task::spawn_blocking(move || {
                crate::engine::restrict_probe_dirs_owner_only(&dirs);
            })
            .await;
        }
        Ok(Self {
            temp,
            session,
            knowledge,
            tree,
        })
    }

    fn root(&self) -> &Path {
        self.temp.path()
    }

    #[allow(clippy::too_many_arguments)]
    fn box_input<'a>(
        &'a self,
        engine: &'a Engine,
        cfg: &'a Config,
        provider_env: &'a BTreeMap<String, String>,
        secrets: &'a BTreeMap<String, String>,
        process_mark: &'a ProcessMark,
        session_dir: &'a Path,
        proxy: Option<&'a ProxyEndpoint>,
    ) -> SessionBoxInput<'a> {
        SessionBoxInput {
            tree: &self.tree,
            project_root: engine.project_root(),
            git_folder: engine.workspace().git_folder(),
            data_dir: engine.data_dir(),
            session_dir,
            knowledge_ro_dir: &self.knowledge,
            process_mark,
            step_id: Some(PROBE_STEP),
            writable_tree: false,
            scope: &[],
            approved_judge_paths: &NO_JUDGE_PATHS,
            spec_protected_files: &[],
            config: cfg,
            provider_env,
            secrets,
            proxy,
            mcp_socket: None,
            external_sandbox: engine.is_external_sandbox(),
            helper_binary: resolve_helper_binary(),
            host_paths: engine.host_paths(),
        }
    }
}

fn passed(step: ProbeStepKind, text: impl Into<String>) -> ProbeStep {
    ProbeStep {
        step,
        state: ProbeStepState::Passed,
        text: text.into(),
        seen: Vec::new(),
        fix: None,
    }
}

fn failed(
    step: ProbeStepKind,
    text: impl Into<String>,
    seen: Vec<String>,
    fix: Option<String>,
) -> ProbeStep {
    ProbeStep {
        step,
        state: ProbeStepState::Failed,
        text: text.into(),
        seen,
        fix,
    }
}

fn not_run(step: ProbeStepKind, why: impl Into<String>) -> ProbeStep {
    ProbeStep {
        step,
        state: ProbeStepState::NotRun,
        text: why.into(),
        seen: Vec::new(),
        fix: None,
    }
}

/// Everything the proof of a plan that holds reads.
struct ProofSteps<'a> {
    engine: &'a Engine,
    decl: &'a ProviderDeclaration,
    /// The launch read-only, which every step but the turn runs.
    resolved: &'a ResolvedProvider,
    /// The launch a session gets, with the CLI writing its state, which the turn runs.
    session: &'a ResolvedProvider,
    launch: &'a ProviderLaunch,
    machine: Option<&'a MachineSettings>,
    cfg: &'a Config,
    secrets: &'a BTreeMap<String, String>,
    workspace: &'a ProbeWorkspace,
    process_mark: &'a ProcessMark,
    redactor: &'a SecretRedactor,
    redaction_values: &'a [String],
    redaction_patterns: &'a [String],
    remote: bool,
    /// The session's network, bound by the first step that needs it (the helper's or the turn)
    /// and closed when the proof ends; the text of why it could not be bound.
    network: tokio::sync::OnceCell<Result<ProviderNetwork, String>>,
}

impl ProofSteps<'_> {
    /// The proof, in order, after the CLI was started once (`start`).
    async fn prove(mut self, start: StartProbe, turn: bool) -> Vec<ProbeStep> {
        let steps = self.steps(start, turn).await;
        if let Some(Ok(network)) = self.network.take() {
            network.close().await;
        }
        steps
    }

    async fn steps(&self, start: StartProbe, turn: bool) -> Vec<ProbeStep> {
        let mut steps = Vec::new();
        let started = start.failure.is_none();
        match start.failure {
            Some((seen, fix)) => {
                steps.push(failed(
                    ProbeStepKind::Starts,
                    "does not start inside the sandbox",
                    vec![seen],
                    fix,
                ));
                let why = "not run: the CLI does not start inside the sandbox";
                steps.push(not_run(self.credential_kind(), why));
                steps.push(not_run(ProbeStepKind::Handshake, why));
            }
            None => {
                steps.push(passed(ProbeStepKind::Starts, "starts inside the sandbox"));
                steps.push(self.credential_step().await);
                steps.push(self.handshake_step().await);
            }
        }
        steps.extend(self.host_steps().await);
        let blocked = !started
            || steps
                .iter()
                .any(|step| step.state == ProbeStepState::Failed);
        steps.push(if !turn {
            not_run(
                ProbeStepKind::Turn,
                "no turn sent. `--turn` sends one and spends tokens.",
            )
        } else if blocked {
            not_run(ProbeStepKind::Turn, "no turn sent: a step above failed")
        } else {
            self.turn_step().await
        });
        steps
    }

    /// The managed helper that replaces the person's login, when the plan uses that login and
    /// the managed settings name one.
    fn managed_helper(&self) -> Option<(&MachineSettings, &ManagedHelper)> {
        let machine = self.machine?;
        let helper = machine.helper.as_ref()?;
        (self.resolved.credential == CredentialSource::CliLogin).then_some((machine, helper))
    }

    fn credential_kind(&self) -> ProbeStepKind {
        if self.managed_helper().is_some() {
            ProbeStepKind::Helper
        } else {
            ProbeStepKind::Login
        }
    }

    /// The login the plan names is found, or the managed helper that replaces it works.
    async fn credential_step(&self) -> ProbeStep {
        if let Some((machine, helper)) = self.managed_helper() {
            return self.helper_step(machine, helper).await;
        }
        let step = ProbeStepKind::Login;
        let login_result = |(ok, seen, fix): (bool, String, Option<String>)| {
            if ok {
                passed(ProbeStepKind::Login, "login found")
            } else {
                failed(ProbeStepKind::Login, "no login found", vec![seen], fix)
            }
        };
        match self.resolved.credential {
            CredentialSource::RunToken => not_run(
                step,
                "no login: the built-in gateway holds the credential and mints a token per session",
            ),
            CredentialSource::Secrets => {
                let variables: Vec<&str> = self.secrets.keys().map(String::as_str).collect();
                passed(
                    step,
                    format!("the declared secrets resolve ({})", variables.join(", ")),
                )
            }
            CredentialSource::CliLogin | CredentialSource::LoginFile => match self.decl.kind {
                ProviderKind::Codex => login_result(
                    yunta_providers::probe::probe_codex_login_status(
                        self.launch,
                        self.process_mark,
                        self.redactor,
                        self.remote,
                    )
                    .await,
                ),
                ProviderKind::Claude => {
                    let res = yunta_providers::probe::probe_claude_confined(
                        self.launch,
                        &self.workspace.session,
                        self.process_mark,
                        self.redactor,
                        self.remote,
                    )
                    .await;
                    match (res.auth_json, res.startup_ok) {
                        (Some(json), _) => login_result(
                            yunta_providers::probe::extract_claude_auth_check(&json, self.remote),
                        ),
                        (None, true) => not_run(step, "this CLI reports no login without a turn"),
                        (None, false) => failed(
                            step,
                            "the login could not be read",
                            vec![res.startup_detail],
                            res.startup_fix,
                        ),
                    }
                }
                ProviderKind::Acp => not_run(
                    step,
                    "the agent keeps its own login, which it reports only in a turn",
                ),
            },
        }
    }

    /// The managed credential helper inside the box a session gets, and outside any sandbox when
    /// it fails inside, the caller is local, and the administrator owns the file that names it.
    /// Its standard output is never read. A failure inside is explained by what the proxy denied
    /// during the helper's run, else by a path its own error line says was refused, else by its
    /// exit and first error line alone.
    async fn helper_step(&self, machine: &MachineSettings, helper: &ManagedHelper) -> ProbeStep {
        let step = ProbeStepKind::Helper;
        let home = &self.engine.host_paths().home;
        let network = match self.session_network().await {
            Ok(network) => network,
            Err(seen) => {
                return failed(
                    step,
                    "the organization's helper cannot run inside the sandbox: the session's network could not be opened",
                    vec![seen],
                    None,
                )
            }
        };
        let denied_targets = || {
            network
                .proxy
                .as_ref()
                .map(|proxy| proxy.stats().denied_targets)
                .unwrap_or_default()
        };
        let denied_before = denied_targets();
        let redactor = self.redactor_with(network);
        let inside = match self
            .run_helper_in_session_box(network, helper, &redactor)
            .await
        {
            Ok(run) => run,
            Err(err) => {
                return failed(
                    step,
                    "the organization's helper cannot start inside the sandbox",
                    if self.remote { Vec::new() } else { vec![err] },
                    None,
                )
            }
        };
        if inside.succeeded() {
            return passed(
                step,
                format!(
                    "the organization's helper works inside the sandbox, as {} runs it",
                    machine.applied_by
                ),
            );
        }
        let denied: Vec<ProxyDenial> = denied_targets()
            .into_iter()
            .filter(|denial| !denied_before.contains(denial))
            .collect();
        let mut seen = vec![format!(
            "inside   {}",
            helper_seen(&inside, home, self.remote)
        )];
        seen.extend(
            denied
                .iter()
                .map(|denial| format!("denied   {}", proxy_denial_words(denial, self.remote))),
        );
        let fix = match denied.first() {
            Some(first) => Some(
                proxy_denial_fix(first.reason, self.cfg.host.upstream_proxy.is_some()).to_string(),
            ),
            None => read_allow_fix(&inside, home),
        };
        if self.remote {
            return failed(
                step,
                "the organization's helper fails inside the sandbox; not run outside it for a remote caller",
                seen,
                fix,
            );
        }
        if !helper.administrator_owned {
            return failed(
                step,
                "the organization's helper fails inside the sandbox; not run outside it: the administrator does not own the file that names it",
                seen,
                fix,
            );
        }
        match yunta_providers::probe::run_helper_on_host(
            &helper.command,
            self.engine.host_paths(),
            &self.workspace.tree,
            self.redactor,
        )
        .await
        {
            Ok(outside) if outside.succeeded() => {
                seen.push(format!("outside  {}", helper_seen(&outside, home, false)));
                failed(
                    step,
                    "the organization's helper fails inside the sandbox and works outside it",
                    seen,
                    fix,
                )
            }
            Ok(outside) => {
                seen.push(format!("outside  {}", helper_seen(&outside, home, false)));
                failed(
                    step,
                    "the organization's helper fails inside and outside the sandbox",
                    seen,
                    Some(format!(
                        "ask the administrator to repair the helper `{}` names",
                        helper.key
                    )),
                )
            }
            Err(err) => {
                seen.push(format!("outside  {err}"));
                failed(
                    step,
                    "the organization's helper fails inside the sandbox and cannot start outside it",
                    seen,
                    fix,
                )
            }
        }
    }

    /// Runs `helper` inside the box a session of the plan gets, with the session's network and
    /// the CLI's state read-only.
    async fn run_helper_in_session_box(
        &self,
        network: &ProviderNetwork,
        helper: &ManagedHelper,
        redactor: &SecretRedactor,
    ) -> Result<HelperRun, String> {
        let dir = self.workspace.root().join("helper");
        let (launch, _private_files) = self.networked_launch(self.resolved, &dir, network).await?;
        yunta_providers::probe::run_helper_confined(
            &launch,
            &helper.command,
            self.process_mark,
            redactor,
        )
        .await
    }

    /// The session's network, bound once per probe from the plan's: the egress proxy with what
    /// the launch opens, and its pinned loopback endpoints. The session's launch, which the turn
    /// runs, is resolved with the same gateway URL and differs only in the state the CLI may
    /// write, which does not change a launch's network, so the helper's read-only box and the
    /// turn's share it.
    async fn session_network(&self) -> Result<&ProviderNetwork, String> {
        self.network
            .get_or_init(|| async {
                let dir = self.workspace.root().join("network");
                tokio::fs::create_dir_all(&dir)
                    .await
                    .map_err(|err| err.to_string())?;
                let policy = self.engine.active_policy();
                bind_provider_network(
                    &dir,
                    &self.resolved.network(),
                    None,
                    self.cfg,
                    &[],
                    self.engine.is_external_sandbox(),
                    policy.as_ref(),
                )
                .await
                .map_err(|failure| failure.into_text(self.remote))
            })
            .await
            .as_ref()
            .map_err(Clone::clone)
    }

    /// The probe's redactor with the secrets of the session's proxy added.
    fn redactor_with(&self, network: &ProviderNetwork) -> SecretRedactor {
        SecretRedactor::with_patterns(
            self.redaction_values
                .iter()
                .cloned()
                .chain(network.proxy.iter().flat_map(|p| p.redaction_values())),
            self.redaction_patterns,
        )
    }

    /// The launch `resolved` derives in the box a session gets, under `dir`: the session's proxy
    /// and pinned loopback endpoints, the staged roots, and the launch's files written.
    async fn networked_launch(
        &self,
        resolved: &ResolvedProvider,
        dir: &Path,
        network: &ProviderNetwork,
    ) -> Result<(ProviderLaunch, PrivateFiles), String> {
        let session_dir = dir.join("s");
        tokio::fs::create_dir_all(&session_dir)
            .await
            .map_err(|err| err.to_string())?;
        let proxy = network.proxy.as_ref().map(|p| p.endpoint().clone());
        let mut session_box = build_session_box(&self.workspace.box_input(
            self.engine,
            self.cfg,
            &resolved.env,
            self.secrets,
            self.process_mark,
            &session_dir,
            proxy.as_ref(),
        ))
        .map_err(|e| e.to_string())?;
        session_box
            .pinned_loopback
            .clone_from(&network.pinned_loopback);
        resolved
            .ca_bundle
            .stage(&session_dir, &mut session_box)
            .await
            .map_err(|issue| LaunchIssue::from(issue).message(self.remote))?;
        let launch = derive_launch(
            resolved,
            LaunchSite {
                confinement: session_box,
                conversation_dir: dir,
                run_token: None,
            },
        )
        .map_err(|issue| issue.message(self.remote))?;
        let files = write_launch_files(&launch.files)
            .await
            .map_err(|e| e.to_string())?;
        Ok((launch, files))
    }

    /// The CLI's own handshake inside the launch's box, with no network.
    async fn handshake_step(&self) -> ProbeStep {
        let step = ProbeStepKind::Handshake;
        match self.decl.kind {
            ProviderKind::Codex => match yunta_providers::probe::probe_codex_startup(
                self.launch,
                &self.workspace.tree,
                self.process_mark,
                self.redactor,
                self.remote,
            )
            .await
            {
                Ok(_) => passed(step, "handshake: initialize, thread/start"),
                Err(seen) => failed(
                    step,
                    "handshake failed: initialize, thread/start",
                    vec![seen],
                    Some("check the CLI's installation and `permissions.read.deny`".to_string()),
                ),
            },
            ProviderKind::Acp => match yunta_providers::probe::probe_acp_startup(
                self.launch,
                self.process_mark,
                self.redactor,
                self.remote,
            )
            .await
            {
                Ok(_) => passed(step, "handshake: initialize"),
                Err(seen) => failed(
                    step,
                    "handshake failed: initialize",
                    vec![seen],
                    Some("check the agent's command and `permissions.read.deny`".to_string()),
                ),
            },
            ProviderKind::Claude => not_run(
                step,
                "no handshake: Claude Code opens its protocol with the first turn",
            ),
        }
    }

    /// Each host the launch reaches over TLS answers through the session's exit with a
    /// certificate the launch's roots trust; a plain-HTTP gateway answers a connection.
    async fn host_steps(&self) -> Vec<ProbeStep> {
        let upstream = self.resolved.upstream_proxy.clone();
        let mut steps = Vec::new();
        for host in self.resolved.model_hosts() {
            let name = self.host_name(&host.host, host.gateway);
            let step = ProbeStepKind::Host { host: name.clone() };
            let through = if host.reach == EndpointReach::Loopback {
                ""
            } else {
                " through the proxy"
            };
            let endpoint = host.tls_endpoint(upstream.as_ref());
            let verdict =
                endpoint_trust(&endpoint, &self.resolved.ca_bundle, HOST_VERDICT_TIMEOUT).await;
            steps.push(match verdict {
                EndpointTrust::Trusted => {
                    passed(step, format!("{name} answers{through}, certificate trusted"))
                }
                EndpointTrust::UnknownIssuer => failed(
                    step,
                    format!(
                        "{name} answers{through} with a certificate whose issuer the trusted roots lack"
                    ),
                    Vec::new(),
                    Some(if self.remote {
                        "contact a server administrator to add the issuer's root to `network.ca_bundle`".to_string()
                    } else {
                        "add the issuer's root certificate to the file `network.ca_bundle` names"
                            .to_string()
                    }),
                ),
                EndpointTrust::NoAnswer(why) => {
                    let (seen, fix) = no_answer(&why, upstream.is_some());
                    failed(
                        step,
                        format!("{name} does not answer{through}"),
                        vec![seen],
                        Some(fix),
                    )
                }
            });
        }
        if let Some(gateway) = self
            .resolved
            .gateway
            .as_ref()
            .filter(|gateway| gateway.url().scheme == "http")
        {
            steps.push(self.plain_gateway_step(gateway).await);
        }
        steps
    }

    /// A host as its reader may see it: a gateway a host source printed is hidden from a remote
    /// reader.
    fn host_name(&self, host: &str, source: Option<GatewaySource>) -> String {
        if self.remote && source == Some(GatewaySource::Dynamic) {
            "the gateway".to_string()
        } else {
            host.to_string()
        }
    }

    /// A plain-HTTP gateway has no certificate: it answers a TCP connection or it does not.
    async fn plain_gateway_step(&self, gateway: &ResolvedProviderGateway) -> ProbeStep {
        let name = self.host_name(&gateway.url().origin, Some(gateway.source()));
        let step = ProbeStepKind::Host { host: name.clone() };
        let endpoint = gateway.endpoint();
        let targets: Vec<std::net::SocketAddr> = if endpoint.loopback_targets.is_empty() {
            tokio::net::lookup_host((endpoint.host.as_str(), endpoint.port))
                .await
                .map(Iterator::collect)
                .unwrap_or_default()
        } else {
            endpoint.loopback_targets.clone()
        };
        for addr in targets {
            let connected = tokio::time::timeout(
                PLAIN_GATEWAY_CONNECT_TIMEOUT,
                tokio::net::TcpStream::connect(addr),
            )
            .await;
            if matches!(connected, Ok(Ok(_))) {
                return passed(step, format!("{name} answers"));
            }
        }
        let fix = match gateway {
            ResolvedProviderGateway::Builtin { .. } => {
                "start the Yunta server's gateway listener".to_string()
            }
            ResolvedProviderGateway::Declared { .. } if self.remote => {
                "contact a server administrator to start the provider's gateway".to_string()
            }
            ResolvedProviderGateway::Declared { .. } => format!(
                "start the gateway `providers.{}.gateway` names",
                self.resolved.provider
            ),
        };
        failed(
            step,
            format!("{name} does not answer"),
            Vec::new(),
            Some(fix),
        )
    }

    /// One turn through the provider's driver in the launch a session gets: the session's network
    /// and the read-write state.
    async fn turn_step(&self) -> ProbeStep {
        let step = ProbeStepKind::Turn;
        if self.session.credential == CredentialSource::RunToken {
            return not_run(
                step,
                "no turn sent: the built-in gateway mints a token only for a run's session",
            );
        }
        let network = match self.session_network().await {
            Ok(network) => network,
            Err(seen) => {
                return failed(
                    step,
                    "no turn sent: the session's network could not be opened",
                    vec![seen],
                    None,
                )
            }
        };
        let redactor = self.redactor_with(network);
        match self.send_turn(network, &redactor).await {
            Ok(()) => passed(step, "one turn sent and answered"),
            Err(_) if self.remote => failed(
                step,
                "the turn failed",
                vec![REMOTE_TURN_FAILURE.to_string()],
                None,
            ),
            Err(seen) => failed(step, "the turn failed", vec![redactor.redact(&seen)], None),
        }
    }

    async fn send_turn(
        &self,
        network: &ProviderNetwork,
        redactor: &SecretRedactor,
    ) -> Result<(), String> {
        let engine = self.engine;
        let turn_dir = self.workspace.root().join("turn");
        let (launch, _private_files) = self
            .networked_launch(self.session, &turn_dir, network)
            .await?;
        let policy: Arc<dyn PolicyBroker> = Arc::new(
            DefaultPolicyBroker::new(self.workspace.tree.clone(), &[], Vec::new(), false)
                .map_err(|e| e.to_string())?,
        );
        let driver = (engine.provider_factory())(self.decl.kind);
        let spec = SessionSpec {
            when_flagged: WhenFlagged::CliChooses,
            process_mark: self.process_mark.within("turn"),
            step_id: Some(PROBE_STEP.to_string()),
            provider: self.session.clone(),
            launch,
            model: None,
            effort: None,
            system_prompt: None,
            tree: self.workspace.tree.clone(),
            session_dir: turn_dir.join("s"),
            mcp_socket: None,
            yunta_binary: None,
            skills: Vec::new(),
            reading_tools: Vec::new(),
            resume_handle: None,
            already_counted: Vec::new(),
            policy,
            redactor: redactor.clone(),
        };
        let mut session = driver.open(spec).await.map_err(|e| e.to_string())?;
        let control = Arc::clone(&session.control);
        let turn_id = "probe-turn".to_string();
        let mut payer = engine.payer_of(&self.cfg.host, self.session);
        let answer = async {
            control
                .send(Turn {
                    id: turn_id.clone(),
                    prompt: TURN_PROMPT.to_string(),
                })
                .await
                .map_err(|e| e.to_string())?;
            while let Some(event) = session.events.recv().await {
                payer.hears(engine, &event);
                match event {
                    SessionEvent::TurnEnded {
                        turn_id: ended,
                        stop_reason,
                        ..
                    } if ended == turn_id => {
                        return match stop_reason {
                            StopReason::EndTurn => Ok(()),
                            StopReason::Failed(cause) => Err(cause.message().to_owned()),
                            StopReason::Interrupted => Err("the turn was interrupted".to_string()),
                            StopReason::MaxTokens => {
                                Err("the turn stopped at its token limit".to_string())
                            }
                        };
                    }
                    SessionEvent::Ended(end) => return Err(ended_before_the_turn(&end)),
                    _ => {}
                }
            }
            Err("the session closed before the turn ended".to_string())
        };
        let outcome = tokio::time::timeout(TURN_TIMEOUT, answer)
            .await
            .unwrap_or_else(|_| Err(format!("no answer in {}s", TURN_TIMEOUT.as_secs())));
        // best-effort: the session is closed whatever the turn did.
        let _ = control.close().await;
        outcome
    }
}

/// What a remote caller reads for a failed turn. The CLI's error text, its standard error, a
/// spawn error and a sandbox error name paths, accounts and hosts of the daemon's machine, so
/// none of them leaves it; a local caller reads the text itself.
const REMOTE_TURN_FAILURE: &str =
    "the CLI's error stays on the daemon's machine; a probe run there shows it";

/// A helper run as one line: exit and first error line, the home written as `~`; a remote
/// reader gets the exit alone.
fn helper_seen(run: &HelperRun, home: &Path, remote: bool) -> String {
    if remote {
        return HelperRun {
            first_error_line: None,
            ..run.clone()
        }
        .summary();
    }
    let summary = run.summary();
    if home == Path::new("/") || home.as_os_str().is_empty() {
        return summary;
    }
    summary.replace(&home.display().to_string(), "~")
}

/// The fix for a helper the sandbox stopped from reading: the directory of the path its first
/// error line says it could not open, under `permissions.read.allow`, when that path exists on
/// this machine. The line says refused where Seatbelt denies the read and absent where `bwrap`
/// leaves the path out of the box, so a path that exists outside the box is what tells the
/// sandbox hid it. `None` when the line names no such path, since then nothing says a read was
/// the cause.
fn read_allow_fix(run: &HelperRun, home: &Path) -> Option<String> {
    /// How a shell, `cat` and the C library say a path could not be opened.
    const NOT_OPENED: &[&str] = &[
        "operation not permitted",
        "permission denied",
        "no such file or directory",
        "not found",
    ];
    let line = run.first_error_line.as_deref()?;
    let parts: Vec<&str> = line.split(": ").collect();
    let refused = parts.windows(2).find_map(|pair| {
        let [path, error] = pair else {
            return None;
        };
        let error = error.to_ascii_lowercase();
        // GNU tools quote a path that holds a space; BSD tools print it bare.
        let path = Path::new(path.trim_matches(['\'', '"']));
        (path.is_absolute()
            && NOT_OPENED.iter().any(|said| error.starts_with(said))
            && path.exists())
        .then(|| path.to_path_buf())
    })?;
    let dir = refused.parent().unwrap_or(&refused);
    Some(format!(
        "permissions.read.allow: [\"{}\"]",
        written_by_the_person(dir, home)
    ))
}

/// Why a session ended before its turn did, in words.
fn ended_before_the_turn(end: &SessionEnd) -> String {
    let why = match end {
        SessionEnd::Clean => return "the session ended before the turn did".to_string(),
        SessionEnd::Failed(
            SessionFailureCause::Limit { message, .. }
            | SessionFailureCause::QuotaExhausted { message }
            | SessionFailureCause::RefusedAuthentication { message }
            | SessionFailureCause::RefusedModel { message }
            | SessionFailureCause::FlaggedRequest { message }
            | SessionFailureCause::ProtocolError { message },
        ) => message.clone(),
        SessionEnd::Failed(SessionFailureCause::Died {
            exit_code,
            stderr_tail,
        }) => {
            let exit = exit_code.map_or_else(|| "a signal".to_string(), |c| format!("code {c}"));
            if stderr_tail.is_empty() {
                format!("the CLI exited ({exit})")
            } else {
                format!("the CLI exited ({exit}): {stderr_tail}")
            }
        }
        SessionEnd::Failed(SessionFailureCause::Silent) => "the CLI went silent".to_string(),
        SessionEnd::Failed(SessionFailureCause::CapExceeded(stop)) => {
            let notation = stop.cap.notation();
            format!(
                "the session went past `{}` ({} of {})",
                stop.cap,
                notation.reading(notation.round_up(stop.used)),
                notation.reading(stop.allowed)
            )
        }
    };
    format!("the session ended before the turn did: {why}")
}

/// What a host that gave no verdict showed, and its fix.
fn no_answer(why: &NoAnswer, through_upstream: bool) -> (String, String) {
    let network_fix = if through_upstream {
        "check `network.upstream_proxy`"
    } else {
        "check this machine's network, or set `network.upstream_proxy`"
    };
    match why {
        NoAnswer::InvalidName => (
            "its name cannot carry a certificate".to_string(),
            "name the host by its DNS name".to_string(),
        ),
        NoAnswer::Dns => (
            "the name does not resolve".to_string(),
            network_fix.to_string(),
        ),
        NoAnswer::Connect(kind) => (
            format!("no address accepted a connection ({kind})"),
            network_fix.to_string(),
        ),
        NoAnswer::UpstreamProxy(failure) => (
            format!(
                "the upstream proxy opened no tunnel: {}",
                failure.response_body().trim_end()
            ),
            "check `network.upstream_proxy`".to_string(),
        ),
        NoAnswer::Io(kind) => (
            format!("the connection broke during the handshake ({kind})"),
            network_fix.to_string(),
        ),
        NoAnswer::Handshake(error) => (
            format!("the TLS handshake failed: {error}"),
            "check `network.ca_bundle` and `network.upstream_proxy`".to_string(),
        ),
        NoAnswer::TimedOut => (
            format!("no verdict in {}s", HOST_VERDICT_TIMEOUT.as_secs()),
            network_fix.to_string(),
        ),
    }
}

/// The plan: each part of the launch in the words [`SessionLaunch`] holds, the managed helper
/// included, with what this machine adds, and each issue on the line of the part it stops.
fn plan_of(
    loads: LoadsPolicy,
    resolved: Option<&ResolvedProvider>,
    cfg: &Config,
    issues: &[LaunchIssue],
    remote: bool,
) -> ProbePlan {
    let mut lines: Vec<ProbePlanLine> = Vec::new();
    if let Some(resolved) = resolved {
        let launch = resolved.session_launch(&cfg.host);
        let launch: SessionLaunch = if remote {
            launch.redacted_for_remote()
        } else {
            launch
        };
        let profile = resolved.declaration.builtin.map(|cli| cli.profile());
        let home_detail = match (launch.cli_home, profile.map(|p| p.switch)) {
            (CliHome::InPlace, Some(PersonalSwitch::Flags(flags))) => Some(
                flags
                    .iter()
                    .map(|flag| {
                        if flag.is_empty() {
                            "\"\"".to_string()
                        } else {
                            (*flag).to_string()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            _ => None,
        };
        lines.push(line(
            LaunchPart::Home,
            launch.home_words(profile.and_then(|p| p.settings_home)),
            home_detail,
        ));
        let cli = resolved.declaration.builtin;
        let credential_detail = match launch.credential {
            CredentialSource::CliLogin if launch.names_managed_helper(cli) => None,
            CredentialSource::CliLogin | CredentialSource::LoginFile => profile
                .and_then(|p| p.login_file)
                .filter(|_| !remote)
                .map(|login| format!("~/{}", login.target)),
            CredentialSource::Secrets => Some(
                resolved
                    .secrets
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
            CredentialSource::RunToken => None,
        };
        lines.push(line(
            LaunchPart::Credential,
            launch.credential_words(cli),
            credential_detail,
        ));
        let route_detail = launch.gateway.is_none().then(|| {
            resolved
                .model_hosts()
                .iter()
                .map(|host| host.host.clone())
                .collect::<Vec<_>>()
                .join(", ")
        });
        lines.push(line(LaunchPart::Route, launch.route_words(), route_detail));
        let trust_detail = cfg.host.network_ca_bundle.clone().filter(|_| !remote);
        lines.push(line(LaunchPart::Trust, launch.trust_words(), trust_detail));
    }
    for issue in issues {
        let problem = ProbePlanLine {
            part: issue.part(),
            text: issue.message(remote),
            detail: None,
            problem: Some(LaunchIssueView::for_reader(issue, remote)),
        };
        match lines
            .iter_mut()
            .find(|l| l.part == problem.part && l.problem.is_none())
        {
            Some(existing) => *existing = problem,
            None => lines.push(problem),
        }
    }
    lines.sort_by_key(|l| l.part);
    ProbePlan {
        loads: resolved.map_or(loads, |r| r.loads),
        lines,
    }
}

fn line(part: LaunchPart, text: impl Into<String>, detail: Option<String>) -> ProbePlanLine {
    ProbePlanLine {
        part,
        text: text.into(),
        detail: detail.filter(|d| !d.is_empty()),
        problem: None,
    }
}

/// The machine's managed settings as the reader may see them: a remote reader gets the keys,
/// never a file or a value.
fn machine_view(machine: &MachineSettings, remote: bool, home: &Path) -> ProbeMachine {
    ProbeMachine {
        files: if remote {
            Vec::new()
        } else {
            machine
                .files
                .iter()
                .map(|file| written_by_the_person(file, home))
                .collect()
        },
        settings: machine
            .settings
            .iter()
            .map(|s| ProbeSetting {
                key: s.key.clone(),
                value: s.value.clone().filter(|_| !remote),
            })
            .collect(),
        unreadable: machine
            .unreadable
            .iter()
            .map(|(file, why)| {
                if remote {
                    format!("a managed settings file cannot be read: {why}")
                } else {
                    format!(
                        "{} cannot be read: {why}",
                        written_by_the_person(file, home)
                    )
                }
            })
            .collect(),
        note: format!(
            "{} applies these above anything Yunta passes.",
            machine.applied_by
        ),
    }
}

/// `path` with the home written as `~`.
fn written_by_the_person(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) if home != Path::new("/") => format!("~/{}", rest.display()),
        _ => path.display().to_string(),
    }
}

/// A pass over every text `result` carries, so no secret a step saw leaves the daemon: the
/// probe's own last pass, and the server's with the secrets it knows.
pub fn redact_probe_result(result: &mut ProviderProbeResult, redactor: &SecretRedactor) {
    for line in &mut result.plan.lines {
        line.text = redactor.redact(&line.text);
        if let Some(problem) = &mut line.problem {
            problem.message = redactor.redact(&problem.message);
            problem.fix = redactor.redact(&problem.fix);
        }
    }
    for step in &mut result.proof {
        step.text = redactor.redact(&step.text);
        for seen in &mut step.seen {
            *seen = redactor.redact(seen);
        }
        if let Some(fix) = &mut step.fix {
            *fix = redactor.redact(fix);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fix for a helper the sandbox stopped names the directory of the path its first error
    /// line could not open, in the words of either system's tools: refused and bare (Seatbelt and
    /// BSD `cat`), absent and quoted (`bwrap` and GNU `cat`), or a program the shell did not
    /// find. A path that does not exist on this machine was not hidden by the sandbox, so it gets
    /// no fix.
    #[test]
    fn a_helper_the_sandbox_stopped_gets_the_directory_it_could_not_open() {
        let td = tempfile::tempdir().unwrap();
        let home = td.path().join("home");
        let session = home.join("Library/Application Support/CorpAuth/session.json");
        let helper = td.path().join("corp-bin/claude-token");
        for file in [&session, &helper] {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "").unwrap();
        }
        let failed_with = |line: String| HelperRun {
            exit_code: Some(1),
            timed_out: false,
            first_error_line: Some(line),
        };
        let allow_session =
            r#"permissions.read.allow: ["~/Library/Application Support/CorpAuth"]"#.to_string();
        for line in [
            format!("cat: {}: Operation not permitted", session.display()),
            format!("cat: '{}': No such file or directory", session.display()),
        ] {
            assert_eq!(
                read_allow_fix(&failed_with(line.clone()), &home),
                Some(allow_session.clone()),
                "{line}"
            );
        }
        assert_eq!(
            read_allow_fix(
                &failed_with(format!("/bin/sh: 1: {}: not found", helper.display())),
                &home
            ),
            Some(format!(
                "permissions.read.allow: [\"{}\"]",
                helper.parent().unwrap().display()
            ))
        );
        let absent = home.join("absent/token");
        assert_eq!(
            read_allow_fix(
                &failed_with(format!(
                    "cat: {}: No such file or directory",
                    absent.display()
                )),
                &home
            ),
            None
        );
    }
}
