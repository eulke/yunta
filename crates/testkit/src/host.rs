//! The machine a test hands the daemon: a temporary home and the test process's own `PATH`.
//!
//! A test builds its [`HostPaths`] here instead of with [`HostPaths::from_process`], which
//! reads the real home of the account running the tests. [`path_var`] is the one place a test
//! reads `PATH`; a test that must find its own fake binaries puts their directory in front of the
//! `path_var` [`host_paths`] returns. A test that replaces `path_var` instead keeps only the CLIs
//! its directory holds, and a session for any other one fails its visit as not installed.
//!
//! A session resolves its provider's executable on the account's `PATH` and its login before it
//! opens, even when the test runs an in-process provider, so [`host_paths`] plants a stub for
//! every catalog CLI in the home's `.local/bin`, puts that directory first, and leaves a Codex
//! login file holding no token where the person's would be. The stubs exit at once, so no test
//! starts the CLI of whoever runs it, and a question for its models ends with no answer. A test
//! that must reach a real CLI or a protocol double names it with `providers.<id>.command`, one of
//! what a CLI offers plants another in that directory with [`crate::models::plant_cli`], and a
//! test of a missing login removes the file.
//!
//! A test that starts the `yunta` program gives it the same home as `HOME`: a program whose daemon
//! went away starts another, on the store of that home. That daemon reads the person's own
//! configuration there, and asks the network for the public price list unless it says not to, so
//! the test calls [`stay_offline`] first. One that listens for other machines reads none of a
//! person, so its test says the same in the file that `YUNTA_ORG_CONFIG` names.

use std::path::{Path, PathBuf};

use yunta_domain::config::KnownCli;
use yunta_sandbox::host_paths::HostPaths;

/// The account a test runs the daemon as: `home` (created if absent) and the test process's
/// `PATH` behind the home's stub directory.
///
/// # Panics
///
/// When `home`, a stub or the login file cannot be created.
#[must_use]
pub fn host_paths(home: impl Into<PathBuf>) -> HostPaths {
    let home = home.into();
    let bin = home.join(".local/bin");
    let created = std::fs::create_dir_all(&bin);
    assert!(
        created.is_ok(),
        "cannot create test home `{}`: {created:?}",
        home.display()
    );
    for cli in KnownCli::ALL {
        plant_stub(&bin.join(cli.profile().binary));
    }
    if let Some(login) = KnownCli::Codex.profile().login_file {
        plant_login(&home.join(login.target));
    }
    let process_path = path_var();
    let path_var = if process_path.is_empty() {
        bin.to_string_lossy().into_owned()
    } else {
        format!("{}:{process_path}", bin.display())
    };
    HostPaths {
        system_root: home.join("system-root"),
        home,
        path_var,
        administrator_uid: 0,
    }
}

/// Writes the configuration of the account `home` (created if absent), under which the daemon that
/// the `yunta` program starts for a person opens no connection of its own.
///
/// # Panics
///
/// When the account has a configuration, or it cannot be written.
pub fn stay_offline(home: &Path) {
    let config = home.join(".yunta/config.yaml");
    assert!(!config.exists(), "`{}` is written", config.display());
    let written = std::fs::create_dir_all(home.join(".yunta"))
        .and_then(|()| std::fs::write(&config, "version: 1\nprices: { source: off }\n"));
    assert!(
        written.is_ok(),
        "cannot write `{}`: {written:?}",
        config.display()
    );
}

/// The test process's `PATH`, empty when unset.
#[must_use]
pub fn path_var() -> String {
    std::env::var("PATH").unwrap_or_default()
}

/// A login file with no token, standing in for the person's: kept when the test wrote its own.
fn plant_login(path: &Path) {
    if path.exists() {
        return;
    }
    let written = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(path, r#"{"auth_mode":"chatgpt"}"#));
    assert!(
        written.is_ok(),
        "cannot plant `{}`: {written:?}",
        path.display()
    );
}

/// An executable that exits at once, standing in for a CLI the test never launches.
fn plant_stub(path: &Path) {
    plant_program(path, "#!/bin/sh\nexit 0\n");
}

/// Writes `text` at `path` as an executable.
pub(crate) fn plant_program(path: &Path, text: &str) {
    let written = std::fs::write(path, text);
    assert!(
        written.is_ok(),
        "cannot plant `{}`: {written:?}",
        path.display()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let made = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755));
        assert!(made.is_ok(), "cannot mark `{}`: {made:?}", path.display());
    }
}
