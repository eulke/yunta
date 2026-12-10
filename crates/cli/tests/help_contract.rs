//! CLI surface stability contract: verifies `--version`, `--help`, `schema`,
//! and shell completion output stay well-formed across releases.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::process::Command;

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

    let schema = Command::new(bin).arg("schema").output().unwrap();
    assert!(schema.status.success());
    let schema_json: serde_json::Value =
        serde_json::from_slice(&schema.stdout).expect("yunta schema must emit valid JSON");
    assert!(schema_json.get("event.schema.json").is_some());
    assert!(schema_json.get("receipt.schema.json").is_some());
    assert!(schema_json.get("tasks-document.schema.json").is_some());

    for shell in ["bash", "zsh", "fish"] {
        let comp = Command::new(bin)
            .args(["completions", shell])
            .output()
            .unwrap();
        assert!(comp.status.success(), "completions failed for {shell}");
        assert!(
            !comp.stdout.is_empty(),
            "empty completion script for {shell}"
        );
    }
}
