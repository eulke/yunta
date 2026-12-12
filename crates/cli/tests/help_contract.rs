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
        &["bridge", "github", "--help"][..],
        &["bridge", "jira", "--help"][..],
        &["bridge", "slack", "--help"][..],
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
        std::fs::create_dir_all(&home).unwrap();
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
