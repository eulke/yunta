//! `cargo xtask canary --provider <claude|codex|antigravity> [--bench <N>]`:
//! opens a real confined session against an installed provider CLI with a local
//! egress proxy and Unix-socket `TestToolServer`, verifies multi-turn protocol
//! exchange and cleanup, and prints confinement and latency metrics.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use yunta_providers::declaration::{declaration_for, expand_home_paths, ProviderDeclaration};
use yunta_providers::driver_for_kind;
use yunta_providers::port::{
    DefaultPolicyBroker, PolicyBroker, SessionEvent, SessionSpec, StopReason, Turn,
};
use yunta_providers::skills::{SkillLoadMode, SkillSpec};
use yunta_sandbox::confinement::{Confinement, ConfinementRecord, Network, ResourceLimits};
use yunta_sandbox::env::{
    build_session_env, write_session_git_config, SecretRedactor, SessionEnvSpec,
};
use yunta_sandbox::process::sample_marked_processes;
use yunta_sandbox::proxy::{EgressProxy, ProxyConfig};
use yunta_testkit::tool_server::TestToolServer;

use crate::workspace_root;

/// Per-turn timeout in seconds during live canary checks so a stalled provider never hangs forever.
const CANARY_TURN_TIMEOUT_SECS: u64 = 90;

/// Entry point for `cargo xtask canary --provider <name> [--bench <N>]`.
pub fn run(args: &[&str]) -> Result<(), String> {
    let mut provider_id: Option<&str> = None;
    let mut bench_runs: Option<usize> = None;

    let mut i = 0;
    while i < args.len() {
        match args.get(i).copied() {
            Some("--provider") => {
                provider_id = args.get(i + 1).copied();
                i += 2;
            }
            Some("--bench") => {
                let raw = args
                    .get(i + 1)
                    .copied()
                    .ok_or_else(|| "missing iteration count for `--bench`".to_string())?;
                bench_runs = Some(
                    raw.parse::<usize>()
                        .map_err(|_| format!("invalid `--bench` count `{raw}`"))?,
                );
                i += 2;
            }
            Some(other) => {
                return Err(format!(
                    "unknown `canary` flag `{other}`; expected `--provider <claude|codex|antigravity> [--bench <N>]`"
                ));
            }
            None => break,
        }
    }

    let id = provider_id.ok_or_else(|| {
        "usage: cargo xtask canary --provider <claude|codex|antigravity> [--bench <N>]".to_string()
    })?;
    let decl = declaration_for(id).ok_or_else(|| {
        format!("unknown provider `{id}`; expected `claude`, `codex`, or `antigravity`")
    })?;

    let root = workspace_root()?;
    let yunta_bin = ensure_yunta_binary(&root)?;
    let cli_bin = find_on_path(&decl.binary).ok_or_else(|| {
        format!(
            "provider binary `{}` not found on PATH; install it before running canary",
            decl.binary
        )
    })?;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("cannot start tokio runtime: {e}"))?;

    if let Some(iters) = bench_runs {
        rt.block_on(run_startup_bench(&decl, &cli_bin, &yunta_bin, iters))
    } else {
        rt.block_on(run_live_canary(&decl, &cli_bin, &yunta_bin))
    }
}

async fn run_startup_bench(
    decl: &ProviderDeclaration,
    cli_bin: &Path,
    yunta_bin: &Path,
    iters: usize,
) -> Result<(), String> {
    let count = iters.max(1);
    let mut samples_ms = Vec::with_capacity(count);
    for idx in 0..count {
        let mark = format!("yunta-bench-{}-{idx}-{}", decl.id, std::process::id());
        let (spec, proxy, _server, _tmp) =
            prepare_canary_session(decl, cli_bin, yunta_bin, &mark).await?;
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

async fn run_live_canary(
    decl: &ProviderDeclaration,
    cli_bin: &Path,
    yunta_bin: &Path,
) -> Result<(), String> {
    let mark = format!("yunta-canary-{}-{}", decl.id, std::process::id());
    let (spec, proxy, server, _tmp) =
        prepare_canary_session(decl, cli_bin, yunta_bin, &mark).await?;

    let driver = driver_for_kind(decl.kind);
    let t0 = Instant::now();
    let mut session = driver
        .open(spec)
        .await
        .map_err(|e| format!("canary `{}` open failed: {e}", decl.id))?;
    let startup_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let record = ConfinementRecord {
        backend: session.backend,
        read_mode: "private-home".to_string(),
        network_mode: "proxy-allowlist".to_string(),
        loopback_ipc: decl.loopback_ipc,
        allowed_hosts: decl.hosts.clone(),
    };
    println!(
        "canary confinement: {}",
        serde_json::to_string(&record).unwrap_or_default()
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
                    if let StopReason::Error { message } = stop_reason {
                        // best-effort: close errored session before returning.
                        let _ = session.control.close().await;
                        let stats = proxy.close().await;
                        println!(
                            "canary proxy_stats={}",
                            serde_json::to_string(&stats.bytes_by_host).unwrap_or_default()
                        );
                        return Err(format!(
                            "canary `{}` turn {tid} errored: {message}",
                            decl.id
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

async fn prepare_canary_session(
    decl: &ProviderDeclaration,
    cli_bin: &Path,
    yunta_bin: &Path,
    mark: &str,
) -> Result<(SessionSpec, EgressProxy, TestToolServer, TempDir), String> {
    let tmp = TempDir::new().map_err(|e| format!("cannot create temp dir: {e}"))?;
    let tree = tmp.path().join("tree");
    let sess_dir = tmp.path().join("sess");
    tokio::fs::create_dir_all(tree.join("src"))
        .await
        .map_err(|e| e.to_string())?;
    tokio::fs::create_dir_all(tree.join(".yunta"))
        .await
        .map_err(|e| e.to_string())?;
    tokio::fs::create_dir_all(&sess_dir)
        .await
        .map_err(|e| e.to_string())?;
    tokio::fs::write(tree.join(".yunta/config.yaml"), "locked: true\n")
        .await
        .map_err(|e| e.to_string())?;

    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "HOME environment variable is unset".to_string())?;

    let allowed_hosts: BTreeSet<String> = decl.hosts.iter().cloned().collect();
    let token = format!("canary-tok-{}", std::process::id());
    let proxy_cfg = ProxyConfig {
        token,
        allowed_hosts,
        denied_hosts: BTreeSet::new(),
        private_hosts: BTreeSet::new(),
        host_overrides: BTreeMap::new(),
        allow_open_public: false,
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
    let path_var = std::env::var("PATH")
        .unwrap_or_else(|_| "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin".to_string());
    let user = std::env::var("USER").unwrap_or_else(|_| "user".to_string());
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());

    let env = build_session_env(&SessionEnvSpec {
        home: &home,
        tmpdir: &sess_dir,
        git_config_global: &gitconfig,
        path_var: &path_var,
        user: &user,
        shell: &shell,
        session_mark: mark,
        step_id: Some("canary"),
        pass_vars: &BTreeMap::new(),
        provider_env: &BTreeMap::new(),
        secrets: &BTreeMap::new(),
        proxy: Some(proxy.endpoint()),
    });

    let mut writable = vec![tree.clone(), sess_dir.clone()];
    writable.extend(expand_home_paths(&home, &decl.state));

    let mut readable = expand_home_paths(&home, &decl.readable);
    readable.push(yunta_bin.to_path_buf());
    readable.push(cli_bin.to_path_buf());
    if let Some(parent) = cli_bin.parent() {
        readable.push(parent.to_path_buf());
    }
    if let Ok(canon_cli) = tokio::fs::canonicalize(cli_bin).await {
        if let Some(parent) = canon_cli.parent() {
            readable.push(parent.to_path_buf());
        }
    }

    let mut protected = vec![tree.join(".yunta")];
    protected.extend(expand_home_paths(&home, &decl.protected));

    let confinement = Confinement {
        tree: tree.clone(),
        writable,
        protected: protected.clone(),
        unreadable: vec![home],
        readable,
        network: Network::Proxy(proxy.endpoint().clone()),
        sockets: vec![server.socket_path().to_path_buf()],
        env_endpoints: Vec::new(),
        env,
        limits: ResourceLimits::default(),
        loopback_ipc: decl.loopback_ipc,
        external: false,
        helper_binary: Some(yunta_bin.to_path_buf()),
    };

    let policy: Arc<dyn PolicyBroker> = Arc::new(
        DefaultPolicyBroker::new(tree.clone(), &["src/**".to_string()], protected, false)
            .map_err(|e| e.to_string())?,
    );

    let spec = SessionSpec {
        session_id: mark.to_string(),
        step_id: Some("canary".to_string()),
        provider: decl.clone(),
        program_override: Some(cli_bin.to_path_buf()),
        extra_args: Vec::new(),
        model: None,
        system_prompt: Some("You are running inside a Yunta confinement canary.".to_string()),
        tree,
        session_dir: sess_dir,
        confinement,
        mcp_socket: Some(server.socket_path().to_path_buf()),
        yunta_binary: Some(yunta_bin.to_path_buf()),
        skills: vec![SkillSpec {
            name: "canary-skill".to_string(),
            content: "Be concise during canary verification.".to_string(),
            loads: SkillLoadMode::Run,
        }],
        load_person_config: false,
        resume_handle: None,
        policy,
        redactor: SecretRedactor::default(),
    };

    Ok((spec, proxy, server, tmp))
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

fn find_on_path(binary: &str) -> Option<PathBuf> {
    let direct = PathBuf::from(binary);
    if direct.is_absolute() && direct.is_file() {
        return Some(direct);
    }
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|d| d.join(binary))
        .find(|p| p.is_file())
}

fn stop_reason_label(sr: &StopReason) -> &'static str {
    match sr {
        StopReason::EndTurn => "end_turn",
        StopReason::Interrupted => "interrupted",
        StopReason::MaxTokens => "max_tokens",
        StopReason::Error { .. } => "error",
    }
}
