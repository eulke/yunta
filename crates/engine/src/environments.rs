//! Per-run ephemeral environment orchestration for `Step::ProvisionEnv`, `Step::ReleaseEnv`,
//! virgin delivery judgment environments, confined `seed_command` execution, and
//! [`EnvEndpoint`] / `YUNTA_ENV_*` propagation into confined sessions and commands.
//!
//! A seed command whose launch is refused (a secret with no value, the trust store) returns
//! `LaunchFailure::Refused`: the caller fails the step the environment serves, never the run.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use yunta_domain::config::Config;
use yunta_domain::environment::env_vars_for_endpoints;
use yunta_domain::event::{Actor, EventBody};
use yunta_domain::id::{CommandName, EnvName, RunId, StepId};
use yunta_environments::ProvisionedEnvironment;
use yunta_exec::command::run_confined_command;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_sandbox::confinement::EnvEndpoint;
use yunta_sandbox::process::ProcessMark;

use crate::engine::Engine;
use crate::exec_loop::confinement::{
    apply_env_endpoints, build_command_confinement, resolve_helper_binary, CommandConfinementInput,
};
use crate::refusal::LaunchFailure;

/// Default timeout in seconds for executing a confined environment `seed_command`.
const SEED_COMMAND_TIMEOUT_SECS: u64 = 120;

/// Active virgin environment guard for `DeliveryJudge`, carrying endpoints and stack IDs
/// that must always be torn down when delivery judgment finishes.
pub struct VirginEnvLease {
    pub stack_ids: Vec<String>,
    pub stack_envs: Vec<(String, EnvName)>,
    pub sandbox_endpoints: Vec<EnvEndpoint>,
    pub env_vars: BTreeMap<String, String>,
}

/// Provisions `env_name` for `run_id` (`Step::ProvisionEnv`), enforcing policy registry allowlists
/// and `limits.parallel_environments`, running any declared `seed_command` inside OS confinement
/// over `tree`, and appending `EventBody::EnvironmentProvisioned` to the run log.
pub(crate) async fn execute_provision_env(
    engine: &Engine,
    run_id: &RunId,
    config: &Config,
    env_name: &EnvName,
    tree: &Path,
    step: &StepId,
) -> Result<ProvisionedEnvironment, LaunchFailure> {
    let spec = config
        .run
        .workspace
        .environments
        .get(env_name)
        .ok_or_else(|| {
            ProtocolError::invalid(
                "missing_environment",
                format!("environment `{env_name}` is not declared under `workspace.environments`"),
            )
        })?
        .clone();

    let policy = engine.active_policy();
    let allowed: Vec<String> = policy
        .as_ref()
        .map_or_else(Vec::new, |p| p.environments_registries_allow.clone());

    // best-effort: align compose environment concurrency cap with current run config.
    let _ = engine
        .compose_envs()
        .set_parallel_limit(config.run.limits.parallel_environments);
    let provisioned = engine
        .compose_envs()
        .provision_async(run_id.as_str(), &spec, &allowed)
        .await
        .map_err(|e| {
            ProtocolError::new(
                ErrorCode::Refused,
                Some("environment_policy"),
                e.to_string(),
            )
        })?;

    if let Some(ref seed_cmd) = spec.seed_command {
        if let Err(err) = run_confined_seed_command(
            engine,
            run_id,
            config,
            tree,
            step.as_str(),
            seed_cmd,
            &provisioned,
        )
        .await
        {
            // best-effort: release provisioned stack when its seed command fails.
            let _ = engine
                .compose_envs()
                .release_async(&provisioned.stack_id)
                .await;
            return Err(err);
        }
    }

    engine.record_run_environment(run_id, env_name.clone(), provisioned.clone())?;

    let mut endpoint_map = BTreeMap::new();
    for ep in &provisioned.endpoints {
        let label = if ep.port > 0 {
            format!("{}:{}", ep.host, ep.port)
        } else if let Some(ref sock) = ep.unix_socket {
            format!("unix:{sock}")
        } else {
            format!("{}:{}", ep.host, ep.port)
        };
        endpoint_map.insert(ep.service.clone(), label);
    }
    engine.append_next_event(
        run_id,
        Actor::engine(),
        EventBody::EnvironmentProvisioned {
            env_name: env_name.clone(),
            endpoints: endpoint_map,
        },
    )?;
    Ok(provisioned)
}

/// Releases `env_name` for `run_id` (`Step::ReleaseEnv`) and appends `EnvironmentReleased`.
pub async fn execute_release_env(
    engine: &Engine,
    run_id: &RunId,
    env_name: &EnvName,
    reason: &str,
) -> Result<(), ProtocolError> {
    if let Some(prov) = engine.take_run_environment(run_id, env_name)? {
        // best-effort: ensure stack containers and sockets are torn down even if already reaped.
        let _ = engine.compose_envs().release_async(&prov.stack_id).await;
    }
    engine.append_next_event(
        run_id,
        Actor::engine(),
        EventBody::EnvironmentReleased {
            env_name: env_name.clone(),
            reason: reason.to_string(),
        },
    )?;
    Ok(())
}

/// Releases every active ephemeral environment associated with `run_id` without failing
/// teardown on already-reaped stacks.
pub async fn release_all_run_environments(engine: &Engine, run_id: &RunId, reason: &str) {
    let envs = engine.take_all_run_environments(run_id);
    for (env_name, prov) in envs {
        // best-effort: tear down stack resources during run cleanup.
        let _ = engine.compose_envs().release_async(&prov.stack_id).await;
        // best-effort: record environment release audit event if run log is still open.
        let _ = engine.append_next_event(
            run_id,
            Actor::engine(),
            EventBody::EnvironmentReleased {
                env_name,
                reason: reason.to_string(),
            },
        );
    }
}

/// Provisions fresh virgin environment stacks isolated from any agent session's disposable
/// instance for `DeliveryJudge`, executing any declared `seed_command` inside the confined
/// judgment tree.
pub(crate) async fn provision_virgin_envs_for_delivery(
    engine: &Engine,
    run_id: &RunId,
    config: &Config,
    env_names: &[EnvName],
    judge_tree: &Path,
    nonce: u64,
) -> Result<VirginEnvLease, LaunchFailure> {
    let policy = engine.active_policy();
    let allowed: Vec<String> = policy
        .as_ref()
        .map_or_else(Vec::new, |p| p.environments_registries_allow.clone());

    // best-effort: align compose environment concurrency cap with active config.
    let _ = engine
        .compose_envs()
        .set_parallel_limit(config.run.limits.parallel_environments);
    let mut stack_ids = Vec::new();
    let mut stack_envs = Vec::new();
    let mut sandbox_endpoints = Vec::new();
    let mut env_vars = BTreeMap::new();

    for env_name in env_names {
        let Some(spec) = config.run.workspace.environments.get(env_name) else {
            release_virgin_envs(engine, &stack_ids).await;
            return Err(LaunchFailure::Engine(ProtocolError::invalid(
                "missing_environment",
                format!(
                    "delivery environment `{env_name}` is not declared in `workspace.environments`"
                ),
            )));
        };
        let virgin_run_key = format!("{}-delivery-{nonce}", run_id.as_str());
        let prov = match engine
            .compose_envs()
            .provision_async(&virgin_run_key, spec, &allowed)
            .await
        {
            Ok(p) => p,
            Err(err) => {
                release_virgin_envs(engine, &stack_ids).await;
                return Err(LaunchFailure::Engine(ProtocolError::new(
                    ErrorCode::Refused,
                    Some("environment_policy"),
                    err.to_string(),
                )));
            }
        };
        stack_ids.push(prov.stack_id.clone());
        stack_envs.push((prov.stack_id.clone(), env_name.clone()));
        if let Some(ref seed_cmd) = spec.seed_command {
            if let Err(err) = run_confined_seed_command(
                engine,
                run_id,
                config,
                judge_tree,
                "delivery-seed",
                seed_cmd,
                &prov,
            )
            .await
            {
                release_virgin_envs(engine, &stack_ids).await;
                return Err(err);
            }
        }
        sandbox_endpoints.extend(prov.sandbox_endpoints.iter().cloned());
        env_vars.extend(env_vars_for_endpoints(&prov.endpoints));
    }

    Ok(VirginEnvLease {
        stack_ids,
        stack_envs,
        sandbox_endpoints,
        env_vars,
    })
}

/// Resets every virgin stack in `lease` according to its `reset_strategy`, re-runs any declared
/// confined `seed_command` over `judge_tree`, and refreshes the lease's forwarder endpoints.
pub(crate) async fn reset_virgin_envs_and_reseed(
    engine: &Engine,
    run_id: &RunId,
    config: &Config,
    judge_tree: &Path,
    lease: &mut VirginEnvLease,
) -> Result<(), LaunchFailure> {
    let mut refreshed_sandbox = Vec::new();
    let mut refreshed_vars = BTreeMap::new();
    for (stack_id, env_name) in &lease.stack_envs {
        let prov = engine
            .compose_envs()
            .reset_async(stack_id)
            .await
            .map_err(|e| {
                ProtocolError::new(ErrorCode::Internal, Some("env_reset"), e.to_string())
            })?;
        if let Some(spec) = config.run.workspace.environments.get(env_name) {
            if let Some(ref seed_cmd) = spec.seed_command {
                run_confined_seed_command(
                    engine,
                    run_id,
                    config,
                    judge_tree,
                    "delivery-reseed",
                    seed_cmd,
                    &prov,
                )
                .await?;
            }
        }
        refreshed_sandbox.extend(prov.sandbox_endpoints.iter().cloned());
        refreshed_vars.extend(env_vars_for_endpoints(&prov.endpoints));
    }
    lease.sandbox_endpoints = refreshed_sandbox;
    lease.env_vars = refreshed_vars;
    Ok(())
}

/// Tears down all virgin stacks created for `DeliveryJudge`.
pub async fn release_virgin_envs(engine: &Engine, stack_ids: &[String]) {
    for stack_id in stack_ids {
        // best-effort: release virgin delivery-judgment stack after checks finish.
        let _ = engine.compose_envs().release_async(stack_id).await;
    }
}

/// Runs `seed_command` from `config.commands` inside OS confinement over `tree` (never via
/// container bind-mounts), injecting the provisioned environment endpoints and `YUNTA_ENV_*` vars.
async fn run_confined_seed_command(
    engine: &Engine,
    run_id: &RunId,
    config: &Config,
    tree: &Path,
    step_label: &str,
    seed_command_name: &str,
    provisioned: &ProvisionedEnvironment,
) -> Result<(), LaunchFailure> {
    let cmd_name = CommandName::parse(seed_command_name).map_err(|e| {
        ProtocolError::invalid(
            "invalid_seed_command",
            format!("invalid seed_command `{seed_command_name}`: {e}"),
        )
    })?;
    let cmd_spec = config.run.commands.get(&cmd_name).ok_or_else(|| {
        ProtocolError::invalid(
            "unknown_seed_command",
            format!("seed_command `{seed_command_name}` is not declared under `commands:`"),
        )
    })?;

    let sess_dir = engine
        .data_dir()
        .join("r")
        .join(run_id.short_id())
        .join(format!("seed-{}", provisioned.env_name));
    let process_mark = ProcessMark::new(
        engine.data_dir(),
        &format!("seed-{run_id}-{}", provisioned.env_name),
    );
    let active_policy = engine.active_policy();
    let spec_runtime = crate::exec_loop::confinement::prepare_command_spec_runtime(
        &sess_dir,
        tree,
        engine.project_root(),
        engine.data_dir(),
        engine.host_paths(),
        Some(cmd_spec),
        config,
        engine.is_external_sandbox(),
        active_policy.as_ref(),
        engine.collect_redaction_secrets(),
    )
    .await?;
    engine.remember_redaction_secrets(spec_runtime.secrets.values().cloned());
    let mut conf = build_command_confinement(&CommandConfinementInput {
        tree,
        project_root: engine.project_root(),
        git_folder: engine.workspace().git_folder(),
        data_dir: engine.data_dir(),
        session_dir: &sess_dir,
        process_mark: &process_mark,
        step_id: Some(step_label),
        writable_tree: false,
        scope: &[],
        config,
        secrets: &spec_runtime.secrets,
        proxy: spec_runtime.proxy.as_ref().map(|p| p.endpoint()),
        localhost: spec_runtime.localhost,
        external_sandbox: engine.is_external_sandbox(),
        helper_binary: resolve_helper_binary(),
        host_paths: engine.host_paths(),
    })
    .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("sandbox"), e.to_string()))?;
    spec_runtime
        .ca_bundle
        .stage(&sess_dir, &mut conf)
        .await
        .map_err(|issue| LaunchFailure::Refused(issue.into()))?;

    let env_vars = env_vars_for_endpoints(&provisioned.endpoints);
    apply_env_endpoints(&mut conf, &provisioned.sandbox_endpoints, &env_vars);

    let res = run_confined_command(
        &conf,
        &cmd_spec.cmd,
        &process_mark,
        Duration::from_secs(SEED_COMMAND_TIMEOUT_SECS),
        crate::exec_loop::effective_inline_limit(&config.run),
        &spec_runtime.redactor,
        spec_runtime.proxy.as_ref(),
    )
    .await
    .map_err(|e| {
        ProtocolError::new(
            ErrorCode::Internal,
            Some("seed_command"),
            format!("seed_command `{seed_command_name}` failed to launch: {e}"),
        )
    })?;
    drop(spec_runtime.proxy);

    if res.exit_code != Some(0) {
        let exit_label = res
            .exit_code
            .map_or_else(|| "signal".to_string(), |c| c.to_string());
        return Err(LaunchFailure::Engine(ProtocolError::new(
            ErrorCode::Internal,
            Some("seed_command"),
            format!(
                "seed_command `{seed_command_name}` exited with {exit_label}: {}",
                res.distilled.trim()
            ),
        )));
    }
    Ok(())
}
