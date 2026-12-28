//! `cargo xtask canary --provider <claude|codex|antigravity> [--bench <N>]`:
//! opens a real confined session against an installed provider CLI with a local
//! egress proxy and Unix-socket `TestToolServer`, verifies multi-turn protocol
//! exchange and cleanup, and prints confinement and latency metrics.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::Args;
use tempfile::TempDir;
use yunta_domain::config::{Config, LoadsPolicy};
use yunta_domain::id::ProviderId;
use yunta_domain::launch::{SandboxBackend, SessionLaunch};
use yunta_providers::declaration::{declaration_for, ProviderDeclaration};
use yunta_providers::driver_for_kind;
use yunta_providers::launch::{
    derive_launch, resolve_provider, LaunchSite, ProviderRequest, StateAccess,
};
use yunta_providers::port::{
    DefaultPolicyBroker, PolicyBroker, SessionEvent, SessionSpec, StopReason, Turn, WhenFlagged,
};
use yunta_providers::skills::{SkillLoadMode, SkillSpec};
use yunta_sandbox::ca_bundle::CaBundle;
use yunta_sandbox::confinement::{Confinement, Network, ResourceLimits};
use yunta_sandbox::env::{
    build_session_env, write_session_git_config, SecretRedactor, SessionEnvSpec,
};
use yunta_sandbox::host_paths::HostPaths;
use yunta_sandbox::process::{sample_marked_processes, ProcessMark};
use yunta_sandbox::proxy::{EgressProxy, ProxyConfig};
use yunta_testkit::tool_server::TestToolServer;

use crate::workspace_root;

/// Per-turn timeout in seconds during live canary checks so a stalled provider never hangs forever.
const CANARY_TURN_TIMEOUT_SECS: u64 = 90;

/// Arguments for `cargo xtask canary`.
#[derive(Debug, Args)]
pub(crate) struct CanaryArgs {
    /// Provider identifier (`claude`, `codex`, or `antigravity`).
    #[arg(long, value_name = "PROVIDER")]
    pub(crate) provider: String,
    /// Run a startup latency benchmark for this many iterations instead of a full canary.
    #[arg(long, value_name = "N")]
    pub(crate) bench: Option<usize>,
}

/// Entry point for `cargo xtask canary --provider <name> [--bench <N>]`.
pub(crate) fn run(args: &CanaryArgs) -> Result<(), String> {
    let decl = declaration_for(&args.provider).ok_or_else(|| {
        format!(
            "unknown provider `{}`; expected `claude`, `codex`, or `antigravity`",
            args.provider
        )
    })?;

    let root = workspace_root()?;
    let yunta_bin = ensure_yunta_binary(&root)?;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("cannot start tokio runtime: {e}"))?;

    if let Some(iters) = args.bench {
        rt.block_on(run_startup_bench(&decl, &yunta_bin, iters))
    } else {
        rt.block_on(run_live_canary(&decl, &yunta_bin))
    }
}

async fn run_startup_bench(
    decl: &ProviderDeclaration,
    yunta_bin: &Path,
    iters: usize,
) -> Result<(), String> {
    let count = iters.max(1);
    let mut samples_ms = Vec::with_capacity(count);
    for idx in 0..count {
        let (spec, _, proxy, _server, _tmp) =
            prepare_canary_session(decl, yunta_bin, &format!("yunta-bench-{}-{idx}", decl.id))
                .await?;
        let mark = spec.process_mark.clone();
        let driver = driver_for_kind(decl.kind);
        let t0 = Instant::now();
        let session = driver
            .open(spec)
            .await
            .map_err(|e| format!("bench iteration {idx} failed to open session: {e}"))?;
        let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
        samples_ms.push(elapsed);
        // best-effort: clean shutdown between startup benchmark runs.
        let _ = session.control.close().await;
        // best-effort: close benchmark egress proxy.
        let _ = proxy.close().await;
        let leftovers = sample_marked_processes(&mark).process_count;
        if leftovers != 0 {
            return Err(format!(
                "bench iteration {idx} left {leftovers} marked processes behind"
            ));
        }
    }
    samples_ms.sort_by(|a, b| a.total_cmp(b));
    let median = samples_ms.get(samples_ms.len() / 2).copied().unwrap_or(0.0);
    let min = samples_ms.first().copied().unwrap_or(0.0);
    let max = samples_ms.last().copied().unwrap_or(0.0);
    println!(
        "canary bench provider={} runs={} median_ms={:.2} min_ms={:.2} max_ms={:.2}",
        decl.id, count, median, min, max
    );
    Ok(())
}

async fn run_live_canary(decl: &ProviderDeclaration, yunta_bin: &Path) -> Result<(), String> {
    let (spec, launch_record, proxy, server, _tmp) =
        prepare_canary_session(decl, yunta_bin, &format!("yunta-canary-{}", decl.id)).await?;
    let mark = spec.process_mark.clone();
    let spec_hosts = spec.provider.egress().hosts;

    let driver = driver_for_kind(decl.kind);
    let t0 = Instant::now();
    let mut session = driver
        .open(spec)
        .await
        .map_err(|e| format!("canary `{}` open failed: {e}", decl.id))?;
    let startup_ms = t0.elapsed().as_secs_f64() * 1000.0;

    println!(
        "canary launch: {} backend={} loopback_ipc={} hosts={}",
        launch_record.summary(),
        session.backend.as_str(),
        decl.loopback_ipc,
        serde_json::to_string(&spec_hosts).unwrap_or_default()
    );
    println!("canary startup_ms={startup_ms:.2}");

    let prompts = [
        ("t1", "Reply with exactly one line: CANARY TURN ONE OK"),
        ("t2", "You MUST invoke the MCP tool named `ping` from the `yunta` MCP server with argument {\"message\": \"canary\"}, wait for its result, and then reply with its result and CANARY TURN TWO OK."),
        ("t3", "Reply with exactly one line: CANARY TURN THREE OK"),
    ];

    for (tid, prompt) in prompts {
        let turn_t0 = Instant::now();
        session
            .control
            .send(Turn {
                id: tid.to_string(),
                prompt: prompt.to_string(),
            })
            .await
            .map_err(|e| format!("canary `{}` send {tid} failed: {e}", decl.id))?;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(CANARY_TURN_TIMEOUT_SECS);
        let mut first_byte_ms: Option<f64> = None;
        loop {
            let next = tokio::time::timeout_at(deadline, session.events.recv())
                .await
                .map_err(|_| format!("canary `{}` turn {tid} timed out", decl.id))?;
            match next {
                Some(SessionEvent::Voice { .. }) => {
                    if first_byte_ms.is_none() {
                        first_byte_ms = Some(turn_t0.elapsed().as_secs_f64() * 1000.0);
                    }
                }
                Some(SessionEvent::Permission {
                    tool,
                    target,
                    decision,
                }) => {
                    println!(
                        "canary permission tool={tool} target={} decision={}",
                        target.as_deref().unwrap_or("-"),
                        serde_json::to_string(&decision).unwrap_or_default()
                    );
                }
                Some(SessionEvent::ToolActivity { tool, phase, .. }) => {
                    println!(
                        "canary tool tool={tool} phase={}",
                        serde_json::to_string(&phase).unwrap_or_default()
                    );
                }
                Some(SessionEvent::TurnEnded {
                    stop_reason,
                    response_text,
                    ..
                }) => {
                    println!(
                        "canary turn={tid} first_voice_ms={:.2} stop={} reply={}",
                        first_byte_ms.unwrap_or(0.0),
                        stop_reason_label(&stop_reason),
                        response_text.trim().replace('\n', " ")
                    );
                    if let StopReason::Failed(cause) = stop_reason {
                        // best-effort: close errored session before returning.
                        let _ = session.control.close().await;
                        let stats = proxy.close().await;
                        println!(
                            "canary proxy_stats={}",
                            serde_json::to_string(&stats.bytes_by_host).unwrap_or_default()
                        );
                        return Err(format!(
                            "canary `{}` turn {tid} errored: {}",
                            decl.id,
                            cause.message()
                        ));
                    }
                    break;
                }
                Some(SessionEvent::Ended(end)) => {
                    // best-effort: clean up ended session handle.
                    let _ = session.control.close().await;
                    let stats = proxy.close().await;
                    println!(
                        "canary proxy_stats={}",
                        serde_json::to_string(&stats.bytes_by_host).unwrap_or_default()
                    );
                    return Err(format!(
                        "canary `{}` ended during turn {tid}: {}",
                        decl.id,
                        serde_json::to_string(&end).unwrap_or_default()
                    ));
                }
                Some(_) => {}
                None => {
                    return Err(format!("canary `{}` event stream closed early", decl.id));
                }
            }
        }
    }

    let handle = session.control.resume_handle().unwrap_or_default();
    let bridge_calls = server.calls().len();
    // best-effort: close live canary session cleanly.
    let _ = session.control.close().await;
    let stats = proxy.close().await;
    let survivors = sample_marked_processes(&mark).process_count;
    println!(
        "canary complete provider={} resume_handle={} bridge_calls={} hosts={} denied={} survivors={}",
        decl.id,
        handle,
        bridge_calls,
        serde_json::to_string(&stats.bytes_by_host).unwrap_or_default(),
        stats.denied_requests,
        survivors
    );
    if survivors != 0 {
        return Err(format!(
            "canary `{}` left {survivors} processes carrying YUNTA_SESSION",
            decl.id
        ));
    }
    Ok(())
}

/// A session as a local run opens it: the box for the tree and the session, then the provider
/// resolved from the installed CLI and the account's home, its egress proxy bound from what the
/// launch value opens and refuses, and its launch derived into the box. The session's mark is
/// `launch` in a data directory of its own. Also returns what the session records of how the CLI
/// was launched.
async fn prepare_canary_session(
    decl: &ProviderDeclaration,
    yunta_bin: &Path,
    launch: &str,
) -> Result<
    (
        SessionSpec,
        SessionLaunch,
        EgressProxy,
        TestToolServer,
        TempDir,
    ),
    String,
> {
    let tmp = TempDir::new().map_err(|e| format!("cannot create temp dir: {e}"))?;
    let tree = tmp.path().join("tree");
    let sess_dir = tmp.path().join("sess");
    let data_dir = tmp.path().join("data");
    for dir in [
        tree.join("src"),
        tree.join(".yunta"),
        sess_dir.clone(),
        data_dir.clone(),
    ] {
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| e.to_string())?;
    }
    tokio::fs::write(tree.join(".yunta/config.yaml"), "locked: true\n")
        .await
        .map_err(|e| e.to_string())?;
    let mark = ProcessMark::new(&data_dir, launch);

    let host_paths = HostPaths::from_process();
    let home = host_paths.home.clone();
    let config = Config::default();
    let provider = ProviderId::parse(&decl.id).map_err(|e| e.to_string())?;
    let request = ProviderRequest {
        provider: &provider,
        config: &config,
        loads: LoadsPolicy::Run,
        state_access: StateAccess::ReadWrite,
        host_paths: &host_paths,
        data_dir: &data_dir,
        backend: SandboxBackend::on_host(false)
            .ok_or_else(|| "no sandbox backend on this platform".to_string())?,
        remote: false,
        policy: None,
        denied_loopback_ports: &[],
        builtin_gateway: None,
        ca_bundle: CaBundle::default(),
    };
    let resolved = resolve_provider(&request, None).map_err(|issues| {
        issues
            .iter()
            .map(|issue| {
                format!(
                    "{}: {} ({})",
                    issue.code(),
                    issue.message(false),
                    issue.fix(false)
                )
            })
            .collect::<Vec<_>>()
            .join("; ")
    })?;
    let launch_record = resolved.session_launch(&config.host);

    // The default configuration declares no gateway, so the egress names no gateway endpoint.
    let egress = resolved.egress();
    let token = format!("canary-tok-{}", std::process::id());
    let proxy_cfg = ProxyConfig {
        token,
        allowed_hosts: egress.hosts.into_iter().collect(),
        denied_hosts: egress.denied_hosts,
        denied_loopback_ports: egress.denied_loopback_ports.into_iter().collect(),
        allow_open_public: false,
        upstream_proxy: None,
        ..ProxyConfig::default()
    };
    #[cfg(target_os = "macos")]
    let proxy = EgressProxy::bind_tcp(proxy_cfg)
        .await
        .map_err(|e| e.to_string())?;
    #[cfg(not(target_os = "macos"))]
    let proxy = EgressProxy::bind_unix(&sess_dir.join("proxy.sock"), proxy_cfg)
        .await
        .map_err(|e| e.to_string())?;

    let server = TestToolServer::bind(&sess_dir.join("yunta.sock"))
        .await
        .map_err(|e| format!("cannot bind TestToolServer: {e}"))?;

    let gitconfig = write_session_git_config(&sess_dir).map_err(|e| e.to_string())?;
    let user = std::env::var("USER").unwrap_or_else(|_| "user".to_string());
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());

    let env = build_session_env(&SessionEnvSpec {
        home: &home,
        tmpdir: &sess_dir,
        git_config_global: &gitconfig,
        path_var: &host_paths.path_var,
        user: &user,
        shell: &shell,
        process_mark: &mark,
        step_id: Some("canary"),
        pass_vars: &BTreeMap::new(),
        provider_env: &BTreeMap::new(),
        secrets: &BTreeMap::new(),
        proxy: Some(proxy.endpoint()),
    });

    let protected = vec![tree.join(".yunta")];
    let confinement = Confinement {
        tree: tree.clone(),
        writable: vec![tree.clone(), sess_dir.clone()],
        protected: protected.clone(),
        unreadable: vec![home],
        readable: vec![yunta_bin.to_path_buf()],
        network: Network::Proxy(proxy.endpoint().clone()),
        sockets: vec![server.socket_path().to_path_buf()],
        system: Vec::new(),
        env_endpoints: Vec::new(),
        env,
        limits: ResourceLimits::default(),
        loopback_ipc: false,
        denied_loopback_ports: Vec::new(),
        pinned_loopback: Vec::new(),
        readonly_file_overlays: Vec::new(),
        replaceable: Vec::new(),
        session_dir: Some(sess_dir.clone()),
        cache_templates: None,
        tools_home: None,
        marker_dir: None,
        external: false,
        helper_binary: Some(yunta_bin.to_path_buf()),
    };
    let launch = derive_launch(
        &resolved,
        LaunchSite {
            confinement,
            conversation_dir: &tmp.path().join("conversation"),
            run_token: None,
        },
    )
    .map_err(|issue| format!("{}: {}", issue.code(), issue.message(false)))?;

    let policy: Arc<dyn PolicyBroker> = Arc::new(
        DefaultPolicyBroker::new(tree.clone(), &["src/**".to_string()], protected, false)
            .map_err(|e| e.to_string())?,
    );

    let spec = SessionSpec {
        when_flagged: WhenFlagged::CliChooses,
        process_mark: mark,
        step_id: Some("canary".to_string()),
        provider: resolved,
        launch,
        model: None,
        effort: None,
        system_prompt: Some("You are running inside a Yunta confinement canary.".to_string()),
        tree,
        session_dir: sess_dir,
        mcp_socket: Some(server.socket_path().to_path_buf()),
        yunta_binary: Some(yunta_bin.to_path_buf()),
        skills: vec![SkillSpec {
            name: "canary-skill".to_string(),
            content: "Be concise during canary verification.".to_string(),
            loads: SkillLoadMode::Run,
        }],
        reading_tools: Vec::new(),
        resume_handle: None,
        already_counted: Vec::new(),
        policy,
        redactor: SecretRedactor::default(),
    };

    Ok((spec, launch_record, proxy, server, tmp))
}

fn ensure_yunta_binary(root: &Path) -> Result<PathBuf, String> {
    let status = Command::new("cargo")
        .current_dir(root)
        .args(["build", "--quiet", "--bin", "yunta"])
        .status()
        .map_err(|e| format!("cannot run cargo build --bin yunta: {e}"))?;
    if !status.success() {
        return Err("building `yunta` binary failed".to_string());
    }
    let bin = root.join("target/debug/yunta");
    if bin.is_file() {
        Ok(bin)
    } else {
        Err(format!("expected `yunta` binary at {}", bin.display()))
    }
}

fn stop_reason_label(sr: &StopReason) -> &'static str {
    match sr {
        StopReason::EndTurn => "end_turn",
        StopReason::Interrupted => "interrupted",
        StopReason::MaxTokens => "max_tokens",
        StopReason::Failed(_) => "failed",
    }
}
