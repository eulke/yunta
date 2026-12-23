//! Operational CLI handlers: packs, configuration, schedules, webhooks,
//! organization policy, audit export, doctor health checks, daemon, and tokens.

use std::path::{Path, PathBuf};

use flate2::write::GzEncoder;
use flate2::Compression;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use yunta_protocol::error::ErrorCode;
use yunta_protocol::methods::{DiagnoseBundle, Method};
use yunta_protocol::views::{
    daemon_notices, DaemonStatusView, ExpectedRevision, ProviderStatusView, WorkflowCheckView,
};

use super::config::{handle_field, FieldAction};
use super::{CliOutput, CommandCtx};
use crate::cli::{
    AuditAction, ConfigAction, DaemonAction, PackAction, PolicyAction, ScheduleAction, TokenAction,
    WebhookAction,
};

pub(super) async fn handle_pack(ctx: &CommandCtx<'_>, action: PackAction) -> CliOutput {
    match action {
        PackAction::List { global } => {
            ctx.exec(Method::PackList, json!({ "global": global }))
                .await
        }
        PackAction::Add {
            source,
            global,
            yes,
        } => {
            let resolved = ctx.absolutize_local_path_or_source(&source);
            ctx.exec(
                Method::PackAdd,
                json!({ "source": resolved, "global": global, "yes": yes }),
            )
            .await
        }
        PackAction::Update {
            source,
            from,
            global,
            yes,
        } => {
            let Some(src) = from.or(source) else {
                return CliOutput::err(
                    "yunta pack update: specify `<source>` or `--from <source>`\n".into(),
                    2,
                );
            };
            let resolved = ctx.absolutize_local_path_or_source(&src);
            ctx.exec(
                Method::PackUpdate,
                json!({ "source": resolved, "global": global, "yes": yes }),
            )
            .await
        }
        PackAction::Remove { name, global } => {
            ctx.exec(
                Method::PackRemove,
                json!({ "name": name, "global": global }),
            )
            .await
        }
        PackAction::Audit { global, run } => {
            ctx.exec(
                Method::PackAudit,
                json!({ "global": global, "run_id": run }),
            )
            .await
        }
        PackAction::New { name, global } => {
            ctx.exec(Method::PackNew, json!({ "name": name, "global": global }))
                .await
        }
    }
}

pub(super) async fn handle_config(ctx: &CommandCtx<'_>, action: Option<ConfigAction>) -> CliOutput {
    match action.unwrap_or(ConfigAction::Show) {
        ConfigAction::Show => ctx.exec(Method::ConfigGet, json!({})).await,
        ConfigAction::Get(field) => handle_field(ctx, field, FieldAction::Get).await,
        ConfigAction::Set {
            field,
            value,
            literal,
            dry_run,
        } => {
            let value = if literal {
                Value::String(value)
            } else {
                serde_json::from_str(&value).unwrap_or(Value::String(value))
            };
            handle_field(ctx, field, FieldAction::Set { value, dry_run }).await
        }
        ConfigAction::Unset { field, dry_run } => {
            handle_field(ctx, field, FieldAction::Unset { dry_run }).await
        }
        ConfigAction::Save {
            file,
            scope,
            expected,
            force,
        } => {
            let source = match tokio::fs::read_to_string(&file).await {
                Ok(s) => s,
                Err(err) => {
                    return CliOutput::err(
                        format!(
                            "yunta config save: cannot read `{}`: {err}\n",
                            file.display()
                        ),
                        1,
                    );
                }
            };
            let initial_expected = match expected {
                Some(sha256) => ExpectedRevision::Revision { sha256 },
                None => ExpectedRevision::Absent,
            };
            let first = ctx
                .invoke(
                    Method::ConfigSave,
                    json!({
                        "scope": scope.as_str(),
                        "source": source,
                        "expected": initial_expected,
                    }),
                )
                .await;
            match first {
                Ok(val) => ctx.format_output(Method::ConfigSave, &val, None),
                Err(err) if force && err.code == ErrorCode::Conflict => {
                    let found_rev = err
                        .data
                        .get("found")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let Some(sha256) = found_rev else {
                        return ctx.render_error(&err);
                    };
                    ctx.exec(
                        Method::ConfigSave,
                        json!({
                            "scope": scope.as_str(),
                            "source": source,
                            "expected": ExpectedRevision::Revision { sha256 },
                        }),
                    )
                    .await
                }
                Err(err) => ctx.render_error(&err),
            }
        }
    }
}

pub(super) async fn handle_schedule(ctx: &CommandCtx<'_>, action: ScheduleAction) -> CliOutput {
    match action {
        ScheduleAction::List => ctx.exec(Method::ScheduleList, json!({})).await,
        ScheduleAction::Set {
            name,
            workflow,
            cron,
            overlap,
            catchup,
        } => {
            ctx.exec(
                Method::ScheduleSet,
                json!({
                    "name": name,
                    "workflow": workflow,
                    "cron": cron,
                    "overlap": overlap.as_str(),
                    "catchup": catchup.as_str(),
                }),
            )
            .await
        }
        ScheduleAction::Remove { name } => {
            ctx.exec(Method::ScheduleRemove, json!({ "name": name }))
                .await
        }
        ScheduleAction::Fire { name, fire_at_ms } => {
            ctx.exec(
                Method::ScheduleFire,
                json!({ "name": name, "fire_at_ms": fire_at_ms }),
            )
            .await
        }
    }
}

pub(super) async fn handle_webhook(ctx: &CommandCtx<'_>, action: WebhookAction) -> CliOutput {
    match action {
        WebhookAction::List => ctx.exec(Method::WebhookList, json!({})).await,
        WebhookAction::Set { name, url, secret } => {
            ctx.exec(
                Method::WebhookSet,
                json!({ "name": name, "url": url, "secret": secret }),
            )
            .await
        }
        WebhookAction::Remove { name } => {
            ctx.exec(Method::WebhookRemove, json!({ "name": name }))
                .await
        }
    }
}

pub(super) async fn handle_policy(ctx: &CommandCtx<'_>, action: Option<PolicyAction>) -> CliOutput {
    match action.unwrap_or(PolicyAction::Status) {
        PolicyAction::Status => ctx.exec(Method::PolicyStatus, json!({})).await,
        PolicyAction::Save { file, ttl_ms } => {
            let raw = match tokio::fs::read_to_string(&file).await {
                Ok(s) => s,
                Err(err) => {
                    return CliOutput::err(
                        format!(
                            "yunta policy save: cannot read `{}`: {err}\n",
                            file.display()
                        ),
                        1,
                    );
                }
            };
            let policy: Value = match serde_json::from_str(&raw) {
                Ok(v) => v,
                Err(err) => {
                    return CliOutput::err(
                        format!(
                            "yunta policy save: invalid policy JSON in `{}`: {err}\n",
                            file.display()
                        ),
                        2,
                    );
                }
            };
            ctx.exec(
                Method::PolicySave,
                json!({ "policy": policy, "ttl_ms": ttl_ms }),
            )
            .await
        }
    }
}

pub(super) async fn handle_audit(ctx: &CommandCtx<'_>, action: AuditAction) -> CliOutput {
    match action {
        AuditAction::Export {
            since,
            limit,
            jsonl,
        } => {
            let params = json!({ "since_seq": since, "limit": limit });
            if jsonl {
                return match ctx.invoke(Method::AuditExport, params).await {
                    Ok(val) => CliOutput::ok(
                        val.get("jsonl")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                    ),
                    Err(err) => ctx.render_error(&err),
                };
            }
            ctx.exec(Method::AuditExport, params).await
        }
    }
}

pub(super) async fn handle_doctor(
    ctx: &CommandCtx<'_>,
    rebuild: bool,
    box_mode: bool,
    provider: Option<String>,
    command: Vec<String>,
) -> CliOutput {
    if rebuild {
        return ctx.exec(Method::DaemonRebuild, json!({})).await;
    }
    if box_mode {
        if command.is_empty() {
            return CliOutput::err("yunta doctor --box: missing command after `--`\n".into(), 2);
        }
        let mut params = serde_json::Map::new();
        params.insert("command".to_string(), json!(command));
        if let Some(prov) = provider {
            params.insert("provider".to_string(), json!(prov));
        }
        return ctx
            .exec(Method::BoxRun, serde_json::Value::Object(params))
            .await;
    }
    let mut daemon_val = match ctx.invoke(Method::DaemonStatus, json!({})).await {
        Ok(v) => v,
        Err(err) => return ctx.render_error(&err),
    };
    let mut parsed_daemon = serde_json::from_value::<DaemonStatusView>(daemon_val.clone()).ok();
    let migration_val = match ctx.invoke(Method::MigrationPlan, json!({})).await {
        Ok(v) => Some(v),
        Err(err)
            if err.rule.as_deref() == Some("unknown_method")
                || err.code == yunta_protocol::error::ErrorCode::Invalid =>
        {
            None
        }
        Err(err) => return ctx.render_error(&err),
    };
    let parsed_plan = migration_val.as_ref().and_then(|v| {
        serde_json::from_value::<yunta_protocol::views::MigrationPlanView>(v.clone()).ok()
    });
    let in_maintenance = parsed_daemon
        .as_ref()
        .is_some_and(|d| d.maintenance_reason.is_some())
        || parsed_plan.as_ref().is_some_and(|p| p.maintenance_mode);

    if in_maintenance {
        if ctx.flags.json {
            let combined = json!({
                "daemon": daemon_val,
                "migrations": migration_val,
            });
            let pretty = serde_json::to_string_pretty(&combined).unwrap_or_default();
            return CliOutput {
                stdout: format!("{pretty}\n"),
                stderr: String::new(),
                exit_code: 1,
            };
        }
        if ctx.flags.tsv {
            let mut out = String::new();
            if let Some(daemon) = parsed_daemon {
                out.push_str(&super::tsv_line(&[
                    "daemon".to_string(),
                    daemon.version,
                    daemon.live_runs.to_string(),
                    daemon.waiting_runs.to_string(),
                    daemon.sandbox_backend,
                    daemon.maintenance_reason.unwrap_or_default(),
                ]));
            }
            if let Some(plan) = parsed_plan {
                for item in plan.items {
                    out.push_str(&super::tsv_line(&[
                        "migration".to_string(),
                        item.id,
                        item.summary,
                    ]));
                }
            }
            return CliOutput {
                stdout: out,
                stderr: String::new(),
                exit_code: 1,
            };
        }
        if let Some(daemon) = parsed_daemon {
            let plan = parsed_plan.unwrap_or(yunta_protocol::views::MigrationPlanView {
                ready: false,
                maintenance_mode: true,
                schema_version: 0,
                supported_schema_version: 0,
                projection_version: 0,
                supported_projection_version: 0,
                items: Vec::new(),
            });
            let doc = yunta_render::views::render_doctor_maintenance_report(&daemon, &plan);
            let rendered = ctx.draw(&doc, true);
            return CliOutput::err(rendered, 1);
        }
        return CliOutput::err(
            "daemon is in maintenance mode; run `yunta migrate --apply`\n".into(),
            1,
        );
    }

    let providers_val = match ctx.invoke(Method::ProviderStatus, json!({})).await {
        Ok(v) => v,
        Err(err) => return ctx.render_error(&err),
    };
    let config_val = match ctx.invoke(Method::ConfigCheck, json!({})).await {
        Ok(v) => v,
        Err(err) => return ctx.render_error(&err),
    };

    if ctx.flags.server.is_none()
        && parsed_daemon
            .as_ref()
            .is_some_and(|d| !d.warnings.iter().any(|w| w.contains("upstream_proxy")))
    {
        let shell_proxy = ["HTTPS_PROXY", "HTTP_PROXY", "https_proxy", "http_proxy"]
            .into_iter()
            .find_map(|var| {
                ctx.stream.env_var(var).and_then(|val| {
                    let trimmed = val.trim().to_string();
                    (!trimmed.is_empty()).then_some((var, trimmed))
                })
            });
        if let Some((var, raw)) = shell_proxy {
            let upstream_unset = match ctx.invoke(Method::ConfigGet, json!({})).await {
                Ok(cfg_val) => cfg_val
                    .get("upstream_proxy")
                    .and_then(|v| v.as_str())
                    .is_none_or(|s| s.trim().is_empty()),
                Err(_) => false,
            };
            if upstream_unset {
                let redacted = yunta_domain::config::redact_proxy_credentials(&raw);
                let advisory = format!(
                    "Shell environment sets `{var}={redacted}`, but `network.upstream_proxy` is unset. Confined sessions strip ambient proxy variables and do not forward `NO_PROXY`; set `network.upstream_proxy` in machine, organization, or person config to route confined traffic through your corporate proxy."
                );
                if let Some(ref mut daemon) = parsed_daemon {
                    daemon.warnings.push(advisory.clone());
                    daemon.notices = daemon_notices(&daemon.warnings, &daemon.trust);
                }
                if let Some(obj) = daemon_val.as_object_mut() {
                    let arr = obj
                        .entry("warnings".to_string())
                        .or_insert_with(|| json!([]));
                    if let Some(vec) = arr.as_array_mut() {
                        vec.push(json!(advisory));
                    }
                    if let Some(daemon) = &parsed_daemon {
                        obj.insert("notices".to_string(), json!(daemon.notices));
                    }
                }
            }
        }
    }

    let config_ok = serde_json::from_value::<WorkflowCheckView>(config_val.clone())
        .map(|rep| rep.ok)
        .unwrap_or(false);
    let parsed_providers =
        serde_json::from_value::<Vec<ProviderStatusView>>(providers_val.clone()).ok();
    let available_providers = parsed_providers
        .as_ref()
        .map(|list| list.iter().filter(|p| p.available).count())
        .unwrap_or(0);
    let has_invalid_gateway = parsed_providers.as_ref().is_some_and(|list| {
        list.iter().any(|p| {
            p.gateway.as_ref().is_some_and(|g| {
                matches!(
                    g.state,
                    yunta_protocol::views::GatewayStatusState::Invalid
                        | yunta_protocol::views::GatewayStatusState::PolicyDenied
                )
            })
        })
    });
    let sandbox_available = parsed_daemon
        .as_ref()
        .is_some_and(|d| d.sandbox_backend != "unavailable");
    let doctor_ready = config_ok
        && sandbox_available
        && available_providers > 0
        && !has_invalid_gateway
        && parsed_daemon
            .as_ref()
            .is_none_or(|d| d.maintenance_reason.is_none() && d.trust.missing.is_none());

    if ctx.flags.json {
        let combined = json!({
            "ready": doctor_ready,
            "daemon": daemon_val,
            "migrations": migration_val,
            "providers": providers_val,
            "config": config_val,
        });
        let pretty = serde_json::to_string_pretty(&combined).unwrap_or_default();
        return CliOutput {
            stdout: format!("{pretty}\n"),
            stderr: String::new(),
            exit_code: u8::from(!doctor_ready),
        };
    }

    if ctx.flags.tsv {
        let mut out = String::new();
        if let Some(daemon) = &parsed_daemon {
            out.push_str(&super::tsv_line(&[
                "daemon".to_string(),
                daemon.version.clone(),
                daemon.live_runs.to_string(),
                daemon.waiting_runs.to_string(),
                daemon.sandbox_backend.clone(),
            ]));
            for warning in &daemon.warnings {
                out.push_str(&super::tsv_line(&[
                    "warning".to_string(),
                    "daemon".to_string(),
                    warning.clone(),
                ]));
            }
        }
        if let Some(providers) = &parsed_providers {
            for provider in providers {
                out.push_str(&super::tsv_line(&[
                    "provider".to_string(),
                    provider.id.clone(),
                    if provider.available {
                        "ready"
                    } else {
                        "unavailable"
                    }
                    .to_string(),
                    provider.binary.clone(),
                ]));
                if let Some(ref gw) = provider.gateway {
                    let state = match gw.state {
                        yunta_protocol::views::GatewayStatusState::Configured => "configured",
                        yunta_protocol::views::GatewayStatusState::Dynamic => "dynamic",
                        yunta_protocol::views::GatewayStatusState::Invalid => "invalid",
                        yunta_protocol::views::GatewayStatusState::PolicyDenied => "policy_denied",
                    };
                    let fallback_origin = match gw.state {
                        yunta_protocol::views::GatewayStatusState::Dynamic => "dynamic",
                        yunta_protocol::views::GatewayStatusState::Configured => "managed",
                        _ => "unavailable",
                    };
                    out.push_str(&super::tsv_line(&[
                        "gateway".to_string(),
                        provider.id.clone(),
                        if gw.builtin {
                            "yunta-server"
                        } else {
                            "declared"
                        }
                        .to_string(),
                        state.to_string(),
                        gw.origin
                            .clone()
                            .unwrap_or_else(|| fallback_origin.to_string()),
                    ]));
                }
            }
        }
        if let Some(plan) = parsed_plan {
            for item in plan.items {
                if item.id == "config.project.auto_models" {
                    out.push_str(&super::tsv_line(&["warning".into(), item.id, item.summary]));
                }
            }
        }
        if let Ok(config) = serde_json::from_value::<WorkflowCheckView>(config_val.clone()) {
            out.push_str(&super::tsv_line(&[
                "config".to_string(),
                if config.ok { "ok" } else { "invalid" }.to_string(),
                config.diagnostics.len().to_string(),
            ]));
        }
        return CliOutput {
            stdout: out,
            stderr: String::new(),
            exit_code: u8::from(!doctor_ready),
        };
    }

    if let (Some(daemon), Some(providers), Ok(config)) = (
        parsed_daemon,
        parsed_providers,
        serde_json::from_value::<WorkflowCheckView>(config_val),
    ) {
        let doc = yunta_render::views::render_doctor_report(
            &daemon,
            parsed_plan.as_ref(),
            &providers,
            &config,
        );
        let rendered = ctx.draw(&doc, !doctor_ready);
        return if doctor_ready {
            CliOutput::ok(rendered)
        } else {
            CliOutput::err(rendered, 1)
        };
    }

    ctx.format_output(Method::DaemonStatus, &daemon_val, None)
}

pub(super) async fn handle_diagnose(
    ctx: &CommandCtx<'_>,
    run: Option<String>,
    output: Option<PathBuf>,
) -> CliOutput {
    let val = match ctx
        .invoke(Method::DaemonDiagnose, json!({ "run_id": run }))
        .await
    {
        Ok(v) => v,
        Err(err) => return ctx.render_error(&err),
    };
    let Some(output_path) = output else {
        return ctx.format_output(Method::DaemonDiagnose, &val, None);
    };

    let bundle: DiagnoseBundle = match serde_json::from_value(val.clone()) {
        Ok(b) => b,
        Err(err) => {
            return CliOutput::err(
                format!("yunta diagnose: invalid diagnostic payload from daemon: {err}\n"),
                1,
            );
        }
    };
    if let Err(err) = write_diagnose_archive(&output_path, &bundle) {
        return CliOutput::err(
            format!(
                "yunta diagnose: failed writing archive `{}`: {err}\n",
                output_path.display()
            ),
            1,
        );
    }

    if ctx.flags.json {
        let out = json!({
            "ok": true,
            "output": output_path.display().to_string(),
            "bundle": bundle,
        });
        let pretty = serde_json::to_string_pretty(&out).unwrap_or_default();
        return CliOutput::ok(format!("{pretty}\n"));
    }
    CliOutput::ok(format!(
        "wrote redacted diagnostic archive to {}\n",
        output_path.display()
    ))
}

fn write_diagnose_archive(dest: &Path, bundle: &DiagnoseBundle) -> std::io::Result<()> {
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;

    let mut bundle_bytes = serde_json::to_vec_pretty(bundle).map_err(std::io::Error::other)?;
    bundle_bytes.push(b'\n');
    let config_bytes = bundle.config_redacted.as_bytes();
    let log_text = if bundle.daemon_log_tail.is_empty() {
        String::new()
    } else {
        format!("{}\n", bundle.daemon_log_tail.join("\n"))
    };
    let log_bytes = log_text.as_bytes();

    let payload_files: [(&str, &[u8]); 3] = [
        ("bundle.json", &bundle_bytes),
        ("config.yaml", config_bytes),
        ("daemon.log", log_bytes),
    ];
    let manifest_entries: Vec<Value> = payload_files
        .iter()
        .map(|(name, bytes)| {
            let digest = const_hex::encode(Sha256::digest(bytes));
            json!({
                "path": name,
                "sha256": digest,
                "bytes": bytes.len(),
            })
        })
        .collect();
    let manifest = json!({
        "schema": "yunta.diagnose.manifest",
        "created_at": jiff::Timestamp::now().to_string(),
        "files": manifest_entries,
    });
    let mut manifest_bytes = serde_json::to_vec_pretty(&manifest).map_err(std::io::Error::other)?;
    manifest_bytes.push(b'\n');

    let mut tmp_builder = tempfile::Builder::new();
    tmp_builder.prefix(".yunta-diagnose.tmp.");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp_builder.permissions(std::fs::Permissions::from_mode(0o600));
    }
    let tmp = tmp_builder.tempfile_in(parent)?;
    {
        let file = tmp.as_file().try_clone()?;
        let encoder = GzEncoder::new(file, Compression::default());
        let mut tar_builder = tar::Builder::new(encoder);

        append_bytes_entry(&mut tar_builder, "manifest.json", &manifest_bytes)?;
        for (name, bytes) in payload_files {
            append_bytes_entry(&mut tar_builder, name, bytes)?;
        }

        let encoder = tar_builder.into_inner()?;
        let file = encoder.finish()?;
        file.sync_all()?;
    }
    tmp.persist(dest).map_err(|err| err.error)?;
    Ok(())
}

fn append_bytes_entry<W: std::io::Write>(
    builder: &mut tar::Builder<W>,
    path: &str,
    bytes: &[u8],
) -> std::io::Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_size(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
    header.set_mode(0o600);
    header.set_mtime(0);
    header.set_cksum();
    builder.append_data(&mut header, path, bytes)
}

pub(super) async fn handle_daemon(ctx: &CommandCtx<'_>, action: DaemonAction) -> CliOutput {
    match action {
        DaemonAction::Status => ctx.exec(Method::DaemonStatus, json!({})).await,
        DaemonAction::Stop => ctx.exec(Method::DaemonStop, json!({})).await,
        DaemonAction::Restart => ctx.exec(Method::DaemonRestart, json!({})).await,
        #[cfg(unix)]
        DaemonAction::Start(_) | DaemonAction::Install { .. } => CliOutput::err(
            "daemon start and install run locally via the `yunta` binary\n".into(),
            2,
        ),
    }
}

pub(super) async fn handle_token(ctx: &CommandCtx<'_>, action: TokenAction) -> CliOutput {
    match action {
        TokenAction::List => ctx.exec(Method::TokenList, json!({})).await,
        TokenAction::Create {
            name,
            role,
            project,
            purpose,
            expires,
        } => {
            ctx.exec(
                Method::TokenCreate,
                json!({
                    "name": name,
                    "role": role.as_str(),
                    "project": project,
                    "purpose": purpose.as_str(),
                    "expires_at_ms": expires,
                }),
            )
            .await
        }
        TokenAction::Revoke { id } => ctx.exec(Method::TokenRevoke, json!({ "id": id })).await,
    }
}
