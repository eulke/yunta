use super::*;

/// Who git commits as is handed as what it is: the name, and the address apart from it,
/// without the brackets git writes around the address or the time it adds. The identity
/// is set where git reads it first, the command's own environment, over whatever the
/// test's process carries, so no `GIT_COMMITTER_*`, `GIT_AUTHOR_*` or `EMAIL` there moves
/// it.
#[tokio::test]
async fn who_git_commits_as_is_a_name_and_an_address_apart() {
    let cancel = tokio_util::sync::CancellationToken::new();
    let identity = [
        ("GIT_AUTHOR_NAME", "Marta Ruiz"),
        ("GIT_AUTHOR_EMAIL", "marta.ruiz@example.com"),
        ("GIT_COMMITTER_NAME", "Marta Ruiz"),
        ("GIT_COMMITTER_EMAIL", "marta.ruiz@example.com"),
    ]
    .map(|(key, value)| (key.to_string(), value.to_string()));
    let supervision =
        Supervision::outside_any_run(&cancel, &yunta_testkit_core::FixedClock).with_env(&identity);
    let repo = tempfile::tempdir().unwrap();
    yunta_testkit::init_repo(repo.path());

    let who = committer(repo.path(), supervision).await.unwrap();

    assert_eq!(
        who,
        Identity {
            name: "Marta Ruiz".to_string(),
            address: "marta.ruiz@example.com".to_string(),
        }
    );
}

/// The engine's git isolates every local call from hooks, signing, submodule
/// recursion, fsmonitor, and background upkeep, even when the repository
/// configures conflicting values.
#[tokio::test]
async fn the_engine_s_git_starts_no_upkeep_of_its_own() {
    let cancel = tokio_util::sync::CancellationToken::new();
    let supervision = Supervision::outside_any_run(&cancel, &yunta_testkit_core::FixedClock);
    let repo = tempfile::tempdir().unwrap();
    yunta_testkit::init_repo(repo.path());
    for (key, value) in [
        ("core.hooksPath", "/tmp/some-hooks"),
        ("commit.gpgsign", "true"),
        ("submodule.recurse", "true"),
        ("core.fsmonitor", "true"),
        ("gc.auto", "6700"),
        ("maintenance.auto", "true"),
    ] {
        yunta_testkit::git(repo.path(), &["config", key, value]);
    }

    for (key, expected) in ENGINE_CONFIG {
        let got = read(repo.path(), &["config", "--get", key], supervision)
            .await
            .unwrap();
        assert_eq!(got.trim(), *expected, "{key}");
    }
}

/// `GitMode::RemotePush` leaves `core.hooksPath` to the repository while still
/// suppressing `gc.auto` and `maintenance.auto`.
#[tokio::test]
async fn remote_push_mode_preserves_hooks_path_and_suppresses_upkeep() {
    let cancel = tokio_util::sync::CancellationToken::new();
    let supervision = Supervision::outside_any_run(&cancel, &yunta_testkit_core::FixedClock);
    let repo = tempfile::tempdir().unwrap();
    yunta_testkit::init_repo(repo.path());
    yunta_testkit::git(
        repo.path(),
        &["config", "core.hooksPath", ".git/custom-hooks"],
    );
    yunta_testkit::git(repo.path(), &["config", "gc.auto", "6700"]);
    yunta_testkit::git(repo.path(), &["config", "maintenance.auto", "true"]);

    let hooks = read_in(
        GitMode::RemotePush,
        repo.path(),
        &["config", "--get", "core.hooksPath"],
        supervision,
    )
    .await
    .unwrap();
    let gc = read_in(
        GitMode::RemotePush,
        repo.path(),
        &["config", "--get", "gc.auto"],
        supervision,
    )
    .await
    .unwrap();
    let maintenance = read_in(
        GitMode::RemotePush,
        repo.path(),
        &["config", "--get", "maintenance.auto"],
        supervision,
    )
    .await
    .unwrap();

    assert_eq!(hooks.trim(), ".git/custom-hooks");
    assert_eq!(gc.trim(), "0");
    assert_eq!(maintenance.trim(), "false");
}

/// `GitMode::PackFetch` applies all hermetic engine overrides plus fast-fail
/// credential and HTTP low-speed bounds and `GIT_TERMINAL_PROMPT=0` env.
#[tokio::test]
async fn pack_fetch_mode_applies_hardened_config_and_terminal_prompt_env() {
    let cancel = tokio_util::sync::CancellationToken::new();
    let supervision = Supervision::outside_any_run(&cancel, &yunta_testkit_core::FixedClock);
    let repo = tempfile::tempdir().unwrap();
    yunta_testkit::init_repo(repo.path());
    yunta_testkit::git(repo.path(), &["config", "core.hooksPath", ".git/hooks"]);
    yunta_testkit::git(repo.path(), &["config", "credential.interactive", "auto"]);
    yunta_testkit::git(repo.path(), &["config", "http.lowSpeedLimit", "0"]);

    for (key, expected) in PACK_FETCH_CONFIG {
        let got = read_in(
            GitMode::PackFetch,
            repo.path(),
            &["config", "--get", key],
            supervision,
        )
        .await
        .unwrap();
        assert_eq!(got.trim(), *expected, "{key}");
    }

    assert_eq!(
        GitMode::PackFetch.env_vars(),
        &[("GIT_TERMINAL_PROMPT", "0")]
    );
    assert!(GitMode::Engine.env_vars().is_empty());
    assert!(GitMode::RemotePush.env_vars().is_empty());
}
