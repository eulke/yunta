//! CLI surface stability contract: verifies `--version`, `--help`,
//! subcommand help, `schema` (human + `--json`), and shell completion output
//! stay well-formed across releases.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::process::Command;

#[cfg(unix)]
struct DaemonGuard {
    bin: &'static str,
    home: std::path::PathBuf,
    sock: std::path::PathBuf,
}

#[cfg(unix)]
impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = Command::new(self.bin)
            .env("HOME", &self.home)
            .args(["--socket", &self.sock.to_string_lossy(), "daemon", "stop"])
            .output();
    }
}

#[test]
fn cli_help_version_schema_and_completions_stay_stable() {
    let bin = env!("CARGO_BIN_EXE_yunta");

    let ver = Command::new(bin).arg("--version").output().unwrap();
    assert!(ver.status.success());
    let ver_str = String::from_utf8(ver.stdout).unwrap();
    assert!(
        ver_str.trim().starts_with("yunta "),
        "unexpected --version output: {ver_str}"
    );

    let help = Command::new(bin).arg("--help").output().unwrap();
    assert!(help.status.success());
    let help_str = String::from_utf8(help.stdout).unwrap();
    for required in [
        "Usage: yunta",
        "--json",
        "--verbose",
        "--socket",
        "--server",
        "init",
        "check",
        "run",
        "status",
        "decide",
        "receipt",
        "verify",
        "daemon",
        "settings",
        "schema",
        "mcp",
        "tui",
        "completions",
    ] {
        assert!(
            help_str.contains(required),
            "CLI --help missing stable surface token `{required}`:\n{help_str}"
        );
    }

    for sub_args in [
        &["run", "--help"][..],
        &["pack", "--help"][..],
        &["pack", "add", "--help"][..],
        &["settings", "show", "--help"][..],
        &["settings", "set", "--help"][..],
    ] {
        let sub = Command::new(bin).args(sub_args).output().unwrap();
        assert!(sub.status.success(), "subcommand help failed: {sub_args:?}");
        let sub_str = String::from_utf8(sub.stdout).unwrap();
        assert!(
            sub_str.contains("Usage: yunta"),
            "subcommand help missing usage line for {sub_args:?}:\n{sub_str}"
        );
    }

    #[cfg(unix)]
    for sub_args in [
        &["bridge", "--help"][..],
        &["bridge", "install", "--help"][..],
        &["bridge", "remove", "--help"][..],
        &["bridge", "forget", "--help"][..],
    ] {
        let sub = Command::new(bin).args(sub_args).output().unwrap();
        assert!(sub.status.success(), "bridge help failed: {sub_args:?}");
        let sub_str = String::from_utf8(sub.stdout).unwrap();
        assert!(
            sub_str.contains("Usage: yunta bridge"),
            "bridge help missing usage line for {sub_args:?}:\n{sub_str}"
        );
    }

    let unknown = Command::new(bin)
        .args(["list", "--not-a-real-flag"])
        .output()
        .unwrap();
    assert_eq!(unknown.status.code(), Some(2));

    #[cfg(unix)]
    {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        yunta_testkit::host::stay_offline(&home);
        let sock = tmp.path().join("contract.sock");
        let sock_str = sock.to_str().unwrap();
        let _guard = DaemonGuard {
            bin,
            home: home.clone(),
            sock: sock.clone(),
        };

        let schema_human = Command::new(bin)
            .env("HOME", &home)
            .args(["--socket", sock_str, "schema"])
            .output()
            .unwrap();
        assert!(
            schema_human.status.success(),
            "yunta schema failed: {}",
            String::from_utf8_lossy(&schema_human.stderr)
        );
        let schema_text = String::from_utf8(schema_human.stdout).unwrap();
        assert!(
            !schema_text.trim_start().starts_with('{'),
            "human `yunta schema` should render Surco output, not raw JSON:\n{schema_text}"
        );
        assert!(schema_text.contains("event.schema.json"));
        assert!(schema_text.contains("receipt.schema.json"));
        assert!(schema_text.contains("tasks-document.schema.json"));

        let schema_json_out = Command::new(bin)
            .env("HOME", &home)
            .args(["--socket", sock_str, "--json", "schema"])
            .output()
            .unwrap();
        assert!(schema_json_out.status.success());
        let schema_json: serde_json::Value = serde_json::from_slice(&schema_json_out.stdout)
            .expect("yunta schema --json must emit valid JSON");
        assert!(schema_json.get("event.schema.json").is_some());
        assert!(schema_json.get("receipt.schema.json").is_some());
        assert!(schema_json.get("tasks-document.schema.json").is_some());
    }

    for shell in ["bash", "zsh", "fish"] {
        let comp = Command::new(bin)
            .args(["completions", shell])
            .output()
            .unwrap();
        assert!(comp.status.success(), "completions failed for {shell}");
        let script = String::from_utf8(comp.stdout).unwrap();
        assert!(!script.is_empty(), "empty completion script for {shell}");
        for expected in [
            "workspace",
            "knowledge",
            "merge-queue",
            "initiative",
            "login",
        ] {
            assert!(
                script.contains(expected),
                "{shell} completions missing `{expected}`"
            );
        }
    }
}

#[test]
fn evolution_protocol_methods_and_views_have_full_cross_surface_schema_and_sdk_parity() {
    use std::path::PathBuf;
    use yunta_domain::id::Timestamp;
    use yunta_protocol::methods::{Method, Role};
    use yunta_protocol::views::{
        AppliedMigrationView, MigrationApplyResult, MigrationDomain, MigrationPlanView,
        MigrationRisk, MigrationSeverity, PendingMigrationView, PreflightIssue, PreflightIssueKind,
        PreflightReport, ProjectInitView, RemediationAction,
    };

    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();

    // 1. `Method::ALL` & RBAC roles match the evolution and readiness contract.
    let expected_methods = [
        (Method::MigrationPlan, "migration.plan", Role::Viewer),
        (Method::MigrationApply, "migration.apply", Role::Admin),
        (Method::ProjectInit, "project.init", Role::Admin),
        (Method::ProviderModels, "provider.models", Role::Viewer),
        (Method::RunPreflight, "run.preflight", Role::Runner),
        (Method::ConfigCheck, "config.check", Role::Viewer),
        (Method::ConfigEdit, "config.edit", Role::Viewer),
        (Method::ConfigSave, "config.save", Role::Admin),
        (Method::SettingsList, "settings.list", Role::Viewer),
        (Method::SettingsGet, "settings.get", Role::Viewer),
        (Method::SettingsEdit, "settings.edit", Role::Viewer),
        (Method::SettingsSave, "settings.save", Role::Viewer),
    ];
    for (method, name, role) in expected_methods {
        assert!(Method::ALL.contains(&method), "Method::ALL missing {name}");
        assert_eq!(method.name(), name);
        assert_eq!(method.min_role(), role, "unexpected min_role for {name}");
    }

    // 2. `crates/protocol/schemas/methods.json` covers every `Method::ALL` entry and
    //    exports the exact evolution/readiness schemas.
    let methods_raw =
        std::fs::read_to_string(repo_root.join("crates/protocol/schemas/methods.json")).unwrap();
    let methods_json: serde_json::Value = serde_json::from_str(&methods_raw).unwrap();
    let method_entries = methods_json["methods"]
        .as_array()
        .expect("methods.json must contain a `methods` array");
    for &method in Method::ALL {
        assert!(
            method_entries
                .iter()
                .any(|m| m["method"].as_str() == Some(method.name())),
            "methods.json missing `{}`",
            method.name()
        );
    }
    for token in [
        "\"migration.plan\"",
        "\"migration.apply\"",
        "\"ProjectInitParams\"",
        "\"ProjectInitView\"",
        "\"ProviderModelsView\"",
        "\"ModelPick\"",
        "\"PreflightIssue\"",
        "\"PreflightIssueKind\"",
        "\"RemediationAction\"",
        "\"RunPreflightParams\"",
        "\"PreflightMode\"",
        "\"WorkflowInputView\"",
        "\"WorkflowInputKind\"",
    ] {
        assert!(
            methods_raw.contains(token),
            "crates/protocol/schemas/methods.json missing expected token {token}"
        );
    }

    // 3. `schemas/` event schema records `spend_project` and `session_model_resolved`.
    let event_schema =
        std::fs::read_to_string(repo_root.join("schemas/event.schema.json")).unwrap();
    assert!(event_schema.contains("\"spend_project\""));
    assert!(event_schema.contains("\"session_model_resolved\""));

    // 4. CLI `--help` surfaces every evolution/readiness command and flag cleanly.
    let bin = env!("CARGO_BIN_EXE_yunta");
    let bin_label = if cfg!(windows) { "yunta.exe" } else { "yunta" };
    let provider_usage = format!("Usage: {bin_label} provider");
    let provider_models_usage = format!("Usage: {bin_label} provider models");
    let doctor_usage = format!("Usage: {bin_label} doctor");
    #[cfg(unix)]
    let restore_usage = format!("Usage: {bin_label} restore");
    let help_cases: Vec<(&[&str], Vec<&str>)> = vec![
        (
            &["migrate", "--help"],
            vec![
                "--check",
                "--apply",
                "--include-advisory",
                "--offline",
                "--postgres-url",
            ],
        ),
        (&["init", "--help"], vec!["--dry-run", "--force"]),
        (
            &["provider", "--help"],
            vec![provider_usage.as_str(), "models", "prices", "plans"],
        ),
        (
            &["provider", "models", "--help"],
            vec![provider_models_usage.as_str(), "--refresh"],
        ),
        (&["provider", "prices", "--help"], vec!["--refresh"]),
        (
            &["workflow", "usage", "--help"],
            vec!["<WORKFLOW>", "--project"],
        ),
        (
            &["run", "--help"],
            vec![
                "--agent-profile <PATH=PROFILE>",
                "default=PROFILE",
                "--model",
                "opus:high",
                "@builder=opus",
                "--max-cost",
                "`'$25'`",
                "--max-tokens",
                "`40M`",
                "`none`",
            ],
        ),
        (
            &["grant", "--help"],
            vec!["--preview", "`$7`", "`10M`", "session_cost"],
        ),
        (&["status", "--help"], vec!["--full", "--follow"]),
        (
            &["resume", "--help"],
            vec![
                "--agent-profile <PROFILE>",
                "--model",
                "codex/gpt-6.3-astra",
            ],
        ),
        (&["decide", "--help"], vec!["--model", "retry"]),
        (&["doctor", "--help"], vec![doctor_usage.as_str()]),
        #[cfg(unix)]
        (&["restore", "--help"], vec![restore_usage.as_str()]),
    ];

    for (args, expected_tokens) in help_cases {
        let out = Command::new(bin).args(args).output().unwrap();
        assert!(out.status.success(), "help failed for {args:?}");
        let txt = String::from_utf8(out.stdout).unwrap();
        for tok in expected_tokens {
            assert!(
                txt.contains(tok),
                "`yunta {}` missing expected token `{tok}`:\n{txt}",
                args.join(" ")
            );
        }
    }

    // 5. MCP tool catalog exposes 1:1 round-trip tools for every non-streaming evolution method.
    let mcp_tools = yunta_mcp::mcp_tools();
    for (method, name, _) in expected_methods {
        let tname = yunta_mcp::tool_name(method);
        assert_eq!(
            yunta_mcp::method_for_tool(&tname),
            Some(method),
            "MCP round-trip failed for {name} -> {tname}"
        );
        assert!(
            mcp_tools.iter().any(|t| t.name.as_ref() == tname.as_str()),
            "yunta_mcp::mcp_tools() missing `{tname}` for `{name}`"
        );
    }

    // 6. `yunta-render` formats every evolution/readiness view cleanly into Surco Documents.
    let plan_val = serde_json::to_value(MigrationPlanView {
        ready: false,
        maintenance_mode: true,
        schema_version: 6,
        supported_schema_version: 8,
        projection_version: 0,
        supported_projection_version: 1,
        items: vec![PendingMigrationView {
            id: "store.sqlite.schema".into(),
            domain: MigrationDomain::StoreSchema,
            severity: MigrationSeverity::Blocking,
            risk: MigrationRisk::SchemaRepair,
            target: "yunta.db".into(),
            summary: "Adds missing columns safely".into(),
            preview: "ALTER TABLE ...".into(),
            backup_path: Some("yunta.pre-migrate-6.db".into()),
            reversible: false,
            expected_revision: None,
        }],
    })
    .unwrap();
    let apply_val = serde_json::to_value(MigrationApplyResult {
        ok: true,
        applied: vec![AppliedMigrationView {
            id: "store.sqlite.schema".into(),
            domain: MigrationDomain::StoreSchema,
            backup_path: Some("yunta.pre-migrate-6.db".into()),
            detail: "Upgraded to schema 8".into(),
        }],
        remaining: Vec::new(),
        maintenance_cleared: true,
    })
    .unwrap();
    let init_val = serde_json::to_value(ProjectInitView {
        ok: true,
        dry_run: true,
        wrote_config: false,
        project_root: "/workspace/demo".into(),
        primary_provider: "claude".into(),
        secondary_provider: None,
        detected_providers: vec!["claude".into()],
        test_command: "cargo test".into(),
        read_allow: Vec::new(),
        config_yaml: "version: 1\n".into(),
        starter_pack: None,
        detail: None,
    })
    .unwrap();
    let models_val = serde_json::json!([{
        "provider": "claude",
        "provider_name": "Claude Code",
        "cli": "claude",
        "source": "live",
        "default_model": "claude-opus-5-6",
        "models": [{
            "id": "claude-opus-5-6",
            "name": "Opus 5.6",
            "family": { "id": "opus", "name": "Opus" },
            "latest": true,
            "efforts": ["low", "high"],
        }],
    }]);
    let preflight_val = serde_json::to_value(PreflightReport {
        outline: Default::default(),
        execution: Default::default(),
        target: None,
        mode: yunta_protocol::methods::PreflightMode::Launch,
        workflow: "demo".into(),
        base_sha: None,
        follows: None,
        warnings: Vec::new(),
        issues: vec![PreflightIssue {
            kind: PreflightIssueKind::ProjectNotInitialized,
            message: "Project config missing".into(),
            fix: "Run yunta init".into(),
            remediation: Some(RemediationAction::InitProject),
        }],
        project_initialized: false,
        inputs: Vec::new(),
    })
    .unwrap();

    let term = surco_cli::Terminal::new(
        100,
        surco_tokens::Theme::dark(),
        surco_cli::ColorDepth::Plain,
        surco_cli::GlyphSet::Unicode,
        false,
    );
    for (method, val) in [
        (Method::MigrationPlan, &plan_val),
        (Method::MigrationApply, &apply_val),
        (Method::ProjectInit, &init_val),
        (Method::ProviderModels, &models_val),
        (Method::RunPreflight, &preflight_val),
    ] {
        let doc = yunta_render::method_views::render_method_typed(
            method,
            val,
            yunta_render::plan::card::Reading::at(Timestamp::example()),
        )
        .unwrap_or_else(|| panic!("yunta-render missing typed renderer for {}", method.name()));
        let rendered = term.draw(&doc);
        assert!(
            !rendered.trim().is_empty() && !rendered.trim_start().starts_with('{'),
            "yunta-render output for {} must be human Surco text, got:\n{rendered}",
            method.name()
        );
    }

    // 7. `web/src/protocol/generated.ts` exports every evolution/readiness type and method mapping.
    let ts = std::fs::read_to_string(repo_root.join("web/src/protocol/generated.ts")).unwrap();
    for ts_token in [
        "export type PreflightIssue =",
        "export type PreflightIssueKind =",
        "export type RunPreflightParams =",
        "export type PreflightMode =",
        "export type WorkflowInputView =",
        "export type WorkflowInputKind =",
        "export type ProjectInitParams =",
        "export type ProjectInitView =",
        "export type ProviderModelsView =",
        "export type ModelPick =",
        "export type MigrationPlanView =",
        "export type MigrationApplyParams =",
        "export type MigrationApplyResult =",
        "\"migration.plan\":",
        "\"migration.apply\":",
        "\"project.init\":",
        "\"provider.models\":",
        "\"run.preflight\":",
    ] {
        assert!(
            ts.contains(ts_token),
            "web/src/protocol/generated.ts missing expected export/method `{ts_token}`"
        );
    }
}
