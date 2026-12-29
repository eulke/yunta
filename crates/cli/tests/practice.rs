//! Practice runs use the regular daemon and a disposable Git root.

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::ffi::OsString;
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

struct Home(TempDir);

impl Home {
    fn new() -> Self {
        let home = TempDir::new().unwrap();
        yunta_testkit::host::stay_offline(home.path());
        Self(home)
    }

    fn cli(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_yunta"));
        let root = self.0.path();
        command
            .env_clear()
            .env("HOME", root)
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("YUNTA_SOCKET", root.join("daemon.sock"))
            .env("YUNTA_DATA_DIR", root.join("data"))
            .current_dir(root);
        command
    }

    fn run(&self, args: &[&str], code: i32) -> Output {
        let out = self.follows(args, code);
        assert!(out.stderr.is_empty(), "{out:?}");
        out
    }

    /// The same for a command that follows a run, which says on the way how it goes.
    fn follows(&self, args: &[&str], code: i32) -> Output {
        let out = self.cli().args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(code), "{args:?} {out:?}");
        assert!(!out.stdout.contains(&0x1b));
        out
    }

    /// Everything directly in it.
    fn holds(&self) -> Vec<OsString> {
        let found = std::fs::read_dir(self.0.path()).unwrap();
        found.map(|entry| entry.unwrap().file_name()).collect()
    }

    fn json(&self, args: &[&str], code: i32) -> Value {
        let mut args = args.to_vec();
        args.push("--json");
        serde_json::from_slice(&self.run(&args, code).stdout).unwrap()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        if self.0.path().join("daemon.sock").exists() {
            let _ = self.cli().args(["daemon", "stop"]).output();
        }
    }
}

#[test]
fn practice_preview_and_cancellation_leave_home_and_daemon_untouched() {
    let home = Home::new();
    let before = home.holds();
    let preview = home.json(&["practice", "--directory", "sample", "--dry-run"], 0);
    assert_eq!(preview["workflow"], "intro");
    assert!(preview["project_root"]
        .as_str()
        .unwrap()
        .ends_with("/sample"));
    let out = home.run(&["practice", "--directory", "sample"], 0);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.contains("README.md") && text.contains("/sample") && text.contains("--yes"),
        "{text}"
    );
    assert_eq!(home.holds(), before);
    let path = "user's sample";
    let out = home.run(
        &["practice", "--directory", path, "--failure", "--dry-run"],
        0,
    );
    let text = String::from_utf8(out.stdout).unwrap();
    let command = text
        .lines()
        .last()
        .unwrap()
        .strip_prefix("Create and start with ")
        .unwrap();
    let args = shlex::split(command).unwrap();
    assert!(args.contains(&"--failure".to_string()) && args.contains(&"--yes".to_string()));
    assert!(args.iter().any(|s| std::path::Path::new(s).ends_with(path)));
    for args in [
        ["practice", "--yes", "--directory", "."],
        ["practice", "--yes", "--server", "https://example.invalid"],
    ] {
        let failure = home.cli().args(args).arg("--json").output().unwrap();
        assert!(!failure.status.success() && failure.stdout.is_empty());
        let _: Value = serde_json::from_slice(&failure.stderr).unwrap();
    }
    assert_eq!(home.holds(), before);
}

/// Repeating the check opens a fresh decision. Acceptance produces a verifiable receipt.
/// Reached by: `crates/cli/src/commands/runs.rs`, `crates/cli/src/commands/practice.rs`
#[test]
fn practice_repeats_accepts_and_verifies_without_provider_credentials() {
    let home = Home::new();
    let run = home.json(&["practice", "--yes", "--directory", "sample"], 3);
    assert_eq!(run["status"], "waiting");
    let id = run["id"].as_str().unwrap();
    let review = run["decisions"][0]["id"].as_str().unwrap();
    let question = "README.md has content. Accept the project introduction?";
    assert_eq!(home.json(&["decide", id], 0)["question"], question);
    let prompt = String::from_utf8(home.run(&["decide", id, "--no-tui"], 0).stdout).unwrap();
    assert!(prompt.contains(question), "{prompt}");
    let root = home.0.path().join("sample");
    let git = Command::new("git")
        .current_dir(root)
        .args(["status", "--porcelain"])
        .output()
        .unwrap();
    assert!(git.status.success() && git.stdout.is_empty(), "{git:?}");
    let plain = String::from_utf8(home.run(&["status", id], 0).stdout).unwrap();
    assert!(plain.contains(&format!("yunta decide {id}")), "{plain}");
    let tsv = String::from_utf8(home.run(&["status", id, "--tsv"], 0).stdout).unwrap();
    assert!(
        tsv.starts_with(id) && tsv.trim_end_matches('\n').split('\t').count() == 5,
        "{tsv}"
    );
    let repeat = &home.json(&["decide", id, "repeat"], 0)["run"];
    assert_eq!(repeat["status"], "waiting");
    let open = repeat["decisions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["open"] == true)
        .unwrap();
    assert_ne!(open["id"], review);
    let accepted = home.follows(&["decide", id, "accept"], 0);
    let done = String::from_utf8(accepted.stdout).unwrap();
    assert!(done.contains(&format!("yunta verify {id}")), "{done}");
    assert_eq!(home.json(&["verify", id], 0)["ok"], true);
}

/// A command that failed keeps each failure. A committed fix starts a separate, linked run.
/// Reached by: `crates/cli/src/commands/runs.rs`, `crates/cli/src/commands/practice.rs`
#[test]
fn practice_stops_then_verifies_a_correction_without_rewriting_the_failure() {
    let home = Home::new();
    let run = home.json(
        &["practice", "--failure", "--yes", "--directory", "shop"],
        3,
    );
    let id = run["id"].as_str().unwrap();
    let failures = run["failures"].as_array().unwrap();
    assert_eq!(failures.len(), 2);
    assert!(failures.iter().all(|failure| failure["exit_code"] == 7));
    let prompt = String::from_utf8(home.run(&["decide", id, "--no-tui"], 0).stdout).unwrap();
    for detail in ["It has failed twice.", "exit 7", "same commit", "stop"] {
        assert!(prompt.contains(detail), "{prompt}");
    }
    let stopped = &home.json(&["decide", id, "stop"], 0)["run"];
    assert_eq!(stopped["status"], "stopped");
    let repo = home.0.path().join("shop");
    std::fs::write(repo.join("receipt.txt"), "checked\n").unwrap();
    for args in [
        &["add", "receipt.txt"][..],
        &["commit", "-qm", "Add receipt"],
    ] {
        let git = Command::new("git")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", home.0.path())
            .current_dir(&repo)
            .args([
                "-c",
                "user.name=Practice",
                "-c",
                "user.email=local@example.invalid",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(git.status.success(), "{git:?}");
    }
    let out = home
        .cli()
        .current_dir(&repo)
        .args(["run", "check-receipt", "--follows", id, "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let fixed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(fixed["status"], "finished");
    assert_eq!(fixed["follows"]["run"], id);
    assert_ne!(fixed["id"], id);
    assert_ne!(fixed["base_sha"], run["base_sha"]);
    assert_eq!(
        home.json(&["verify", fixed["id"].as_str().unwrap()], 0)["ok"],
        true
    );
    let original = home.json(&["status", id], 0);
    assert_eq!(original["status"], "stopped");
    assert_eq!(original["failures"], run["failures"]);
}
