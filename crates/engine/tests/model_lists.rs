//! What a person reads when they pick a model: the list each CLI of the machine gives, when a CLI
//! is asked again, and what stays when one does not answer.
//!
//! The CLIs are the small ones `yunta_testkit::models::plant_cli` writes on the account's `PATH`.
//! Most tests run them without a box, where they count their own starts.

#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use tempfile::TempDir;
use yunta_domain::config::KnownCli;
use yunta_domain::id::{ProviderId, Timestamp};
use yunta_domain::policy::OrgPolicy;
use yunta_engine::engine::Engine;
use yunta_forge::port::InMemoryForge;
use yunta_protocol::methods::ModelRefresh::{self, Never, Now, WhenOld};
use yunta_protocol::views::{ModelListSource, ProviderModelsView};
use yunta_sandbox::host_paths::HostPaths;
use yunta_testkit::models::{break_cli, plant_cli, starts, DoubleModel, ACCOUNT};
use yunta_workspace::git::HermeticGit;

const SECOND_MS: i64 = 1_000;
const MINUTE_MS: i64 = 60 * SECOND_MS;
const HOUR_MS: i64 = 60 * MINUTE_MS;

/// A machine with the three CLIs, one project and a clock the test moves.
struct Machine {
    root: TempDir,
    host_paths: HostPaths,
    now: Arc<AtomicI64>,
}

impl Machine {
    fn new() -> Self {
        let root = TempDir::new().unwrap();
        let host_paths = yunta_testkit::host::host_paths(root.path().join("home"));
        let machine = Self {
            host_paths,
            now: Arc::new(AtomicI64::new(1_760_000_000_000)),
            root,
        };
        for dir in ["repo/.yunta", "person", "git"] {
            std::fs::create_dir_all(machine.path(dir)).unwrap();
        }
        machine.configure("repo/.yunta", "");
        machine.configure("person", "");
        let git = HermeticGit::new(machine.path("git"), &yunta_testkit::host::path_var()).unwrap();
        for args in [
            &["init", "-b", "main"][..],
            &["add", "."],
            &["commit", "-m", "initial"],
        ] {
            git.run(&machine.path("repo"), args).unwrap();
        }
        machine
    }

    fn path(&self, part: &str) -> PathBuf {
        self.root.path().join(part)
    }

    /// Writes the configuration of `layer`, `person` or `repo/.yunta`.
    fn configure(&self, layer: &str, yaml: &str) {
        let config = self.path(layer).join("config.yaml");
        std::fs::write(config, format!("version: 1\n{yaml}")).unwrap();
    }

    /// Puts `cli` on the account's `PATH`, offering `models`.
    fn install(&self, cli: KnownCli, models: &[DoubleModel]) -> PathBuf {
        plant_cli(&self.host_paths.home.join(".local/bin"), cli, models)
    }

    fn pass(&self, ms: i64) {
        self.now.fetch_add(ms, Ordering::Relaxed);
    }

    fn time(&self) -> Timestamp {
        Timestamp::from_millis(self.now.load(Ordering::Relaxed))
    }

    /// A daemon on this machine, whose sessions a container already confines.
    fn daemon(&self) -> Engine {
        self.daemon_in(true)
    }

    fn daemon_in(&self, a_container: bool) -> Engine {
        let now = Arc::clone(&self.now);
        Engine::open(
            self.path("repo"),
            self.path("person"),
            self.path("data"),
            Arc::new(InMemoryForge::new()),
            Arc::new(move || Timestamp::from_millis(now.load(Ordering::Relaxed))),
            a_container,
            self.host_paths.clone(),
        )
        .unwrap()
    }

    /// Whether any file of the daemon's data has `text`.
    fn kept(&self, text: &str) -> bool {
        fn files(dir: &Path) -> Vec<PathBuf> {
            let entries = std::fs::read_dir(dir).unwrap().flatten();
            let paths = entries
                .map(|entry| entry.path())
                .filter(|path| !path.is_symlink());
            paths
                .flat_map(|path| {
                    if path.is_dir() {
                        files(&path)
                    } else {
                        vec![path]
                    }
                })
                .collect()
        }
        let mut files = files(&self.path("data")).into_iter();
        files.any(|file| {
            let bytes = std::fs::read(file).unwrap();
            bytes
                .windows(text.len())
                .any(|part| part == text.as_bytes())
        })
    }
}

fn opus() -> DoubleModel {
    DoubleModel::new("claude-opus-5-6", "Opus 5.6", &["low", "high", "max"]).newest()
}

fn older_opus() -> DoubleModel {
    DoubleModel::new("claude-opus-5-5", "Opus 5.5", &["low", "high"])
}

/// The view of one provider, read by a person on this machine or by a remote one.
async fn read(engine: &Engine, provider: &str, refresh: ModelRefresh) -> ProviderModelsView {
    pick(engine.provider_models(refresh, false).await, provider)
}

async fn read_remotely(
    engine: &Engine,
    provider: &str,
    refresh: ModelRefresh,
) -> ProviderModelsView {
    pick(engine.provider_models(refresh, true).await, provider)
}

fn pick(views: Vec<ProviderModelsView>, provider: &str) -> ProviderModelsView {
    let found = views.iter().find(|view| view.provider.as_str() == provider);
    found
        .unwrap_or_else(|| panic!("a view of `{provider}`: {views:?}"))
        .clone()
}

fn names(view: &ProviderModelsView) -> Vec<&str> {
    view.models
        .iter()
        .map(|model| model.name.as_str())
        .collect()
}

/// Each CLI is asked in the box a session gets, and the answer has what a person picks by: the
/// names, the levels and the model a session runs by default. The account each one names in the
/// same answer goes nowhere.
#[tokio::test]
async fn every_cli_of_the_machine_lists_its_models_in_the_box_of_a_session() {
    let machine = Machine::new();
    let gpt = DoubleModel::new("gpt-6.3-astra", "GPT 6.3 Astra", &["low", "xhigh"]);
    let gemini = DoubleModel::new("gemini-4-neon", "Gemini Neon", &["low", "high"]);
    machine.install(
        KnownCli::Claude,
        &[opus(), older_opus().by_default(Some("high"))],
    );
    machine.install(KnownCli::Codex, &[gpt.by_default(Some("low"))]);
    machine.install(KnownCli::Antigravity, &[gemini]);
    let engine = machine.daemon_in(false);

    let views = engine.provider_models(WhenOld, false).await;

    let read = views.iter().map(|view| {
        assert_eq!(view.note, None, "{view:?}");
        assert_eq!(view.source, ModelListSource::Live, "{view:?}");
        assert_eq!(view.checked_at, Some(machine.time()));
        let default = view.default_model.as_deref();
        (view.provider_name.as_str(), names(view), default)
    });
    assert_eq!(
        read.collect::<Vec<_>>(),
        [
            (
                "Claude Code",
                vec!["Opus 5.6", "Opus 5.5"],
                Some("claude-opus-5-5")
            ),
            ("Codex", vec!["GPT 6.3 Astra"], Some("gpt-6.3-astra")),
            ("Antigravity", vec!["Gemini 4 Neon"], None),
        ]
    );
    let levels = |view: usize| views[view].models[0].efforts.as_deref().unwrap();
    assert_eq!(levels(0), ["low", "high", "max"]);
    assert_eq!(levels(2), ["low", "high"]);
    let shown = serde_json::to_string(&views).unwrap();
    assert!(!shown.contains(ACCOUNT), "{shown}");
    assert!(
        !machine.kept(ACCOUNT),
        "the account is in the daemon's data"
    );
    assert!(
        machine.kept("claude-opus-5-6"),
        "the list is not in the daemon's data"
    );
}

#[tokio::test]
async fn a_cli_is_asked_again_when_its_list_is_old_or_it_was_upgraded() {
    let machine = Machine::new();
    let claude = machine.install(KnownCli::Claude, &[older_opus()]);
    let engine = machine.daemon();

    assert_eq!(
        read(&engine, "claude", Never).await.source,
        ModelListSource::Unavailable
    );
    assert_eq!(starts(&claude), 0, "reading the lists starts nothing");
    read(&engine, "claude", WhenOld).await;
    assert_eq!(starts(&claude), 1);
    machine.pass(5 * MINUTE_MS - 1);
    read(&engine, "claude", WhenOld).await;
    assert_eq!(starts(&claude), 1, "a list of the last minutes is not old");
    machine.pass(1);
    read(&engine, "claude", WhenOld).await;
    assert_eq!(starts(&claude), 2);
    read(&engine, "claude", Now).await;
    assert_eq!(starts(&claude), 3, "a person looked for new models");

    machine.install(KnownCli::Claude, &[opus(), older_opus()]);
    let upgraded = read(&engine, "claude", WhenOld).await;
    assert_eq!(starts(&claude), 4);
    assert_eq!(names(&upgraded), ["Opus 5.6", "Opus 5.5"]);
}

/// A version the organization has not allowed is the newest for nobody: the newest it allows
/// takes its place, and gives it back the moment the organization allows the other.
#[tokio::test]
async fn the_newest_version_is_the_newest_the_organization_allows() {
    let machine = Machine::new();
    let newest = opus().by_default(Some("high"));
    machine.install(KnownCli::Claude, &[newest, older_opus()]);
    let engine = machine.daemon();
    let everything = read(&engine, "claude", WhenOld).await;
    let default = |view: &ProviderModelsView| view.default_model.clone();
    let latest = |view: &ProviderModelsView| {
        let latest = view.models.iter().filter(|model| model.latest);
        latest.map(|model| model.name.clone()).collect::<Vec<_>>()
    };
    assert_eq!(latest(&everything), ["Opus 5.6"]);
    assert_eq!(default(&everything).as_deref(), Some("claude-opus-5-6"));

    engine.set_active_policy(Some(OrgPolicy {
        models_allow: vec!["claude/claude-opus-5-5".to_owned()],
        ..OrgPolicy::default()
    }));
    let limited = read(&engine, "claude", Never).await;
    assert_eq!(names(&limited), ["Opus 5.5", "Opus 5.6"]);
    assert_eq!(latest(&limited), ["Opus 5.5"]);
    assert_eq!(default(&limited).as_deref(), Some("claude-opus-5-5"));
    assert_eq!(limited.refused, ["claude-opus-5-6"]);

    engine.set_active_policy(None);
    assert_eq!(read(&engine, "claude", Never).await, everything);
}

/// Who allows the first model of a provider picks it from its list.
#[tokio::test]
async fn a_provider_with_no_model_allowed_still_lists_them() {
    let machine = Machine::new();
    machine.install(KnownCli::Claude, &[opus()]);
    let engine = machine.daemon();
    engine.set_active_policy(Some(OrgPolicy {
        models_allow: vec!["codex/*".to_owned()],
        ..OrgPolicy::default()
    }));
    let listed = read(&engine, "claude", WhenOld).await;
    assert_eq!(
        (listed.source, names(&listed)),
        (ModelListSource::Live, vec!["Opus 5.6"])
    );
    assert_eq!(listed.refused, ["claude-opus-5-6"]);
}

#[tokio::test]
async fn a_cli_that_fails_keeps_its_last_list_and_says_why() {
    let machine = Machine::new();
    let claude = machine.install(KnownCli::Claude, &[opus()]);
    let engine = machine.daemon();
    let listed_at = machine.time();
    read(&engine, "claude", WhenOld).await;

    break_cli(&claude, "no route to host for ada@example.com");
    machine.pass(HOUR_MS);
    let failed = read(&engine, "claude", WhenOld).await;
    assert_eq!(starts(&claude), 2);
    assert_eq!(
        (failed.source, names(&failed)),
        (ModelListSource::Live, vec!["Opus 5.6"])
    );
    assert_eq!(
        failed.checked_at,
        Some(listed_at),
        "its CLI last answered then"
    );
    assert_eq!(
        failed.note.as_deref(),
        Some("Claude Code did not list its models: no route to host for [account].")
    );

    machine.pass(29 * SECOND_MS);
    let waiting = read(&engine, "claude", WhenOld).await;
    assert_eq!(starts(&claude), 2, "it failed a moment ago");
    assert_eq!(waiting.note, failed.note);
    machine.pass(SECOND_MS);
    read(&engine, "claude", WhenOld).await;
    assert_eq!(starts(&claude), 3);

    machine.install(KnownCli::Claude, &[opus()]);
    let works = read(&engine, "claude", WhenOld).await;
    assert_eq!((works.note, works.checked_at), (None, Some(machine.time())));
}

#[tokio::test]
async fn a_cli_that_is_not_installed_says_what_to_do() {
    let machine = Machine::new();
    let claude = machine.install(KnownCli::Claude, &[opus()]);
    std::fs::remove_file(&claude).unwrap();
    let machine = Machine {
        host_paths: HostPaths {
            path_var: claude.parent().unwrap().display().to_string(),
            ..machine.host_paths
        },
        ..machine
    };
    let engine = machine.daemon();

    let missing = read(&engine, "claude", WhenOld).await;
    assert_eq!(missing.source, ModelListSource::Unavailable);
    assert_eq!(
        missing.note.as_deref(),
        Some("Install Claude Code on this machine to list its models.")
    );

    machine.install(KnownCli::Claude, &[opus()]);
    let installed = read(&engine, "claude", WhenOld).await;
    assert_eq!(names(&installed), ["Opus 5.6"], "it was installed just now");
}

#[tokio::test]
async fn callers_at_once_wait_for_one_question() {
    let machine = Machine::new();
    let claude = machine.install(KnownCli::Claude, &[opus()]);
    let codex = machine.install(KnownCli::Codex, &[]);
    let engine = machine.daemon();

    let (one, two, three, four) = tokio::join!(
        read(&engine, "claude", WhenOld),
        read(&engine, "claude", Now),
        read(&engine, "claude", WhenOld),
        read(&engine, "claude", Now),
    );

    for view in [one, two, three, four] {
        assert_eq!(names(&view), ["Opus 5.6"]);
    }
    assert_eq!((starts(&claude), starts(&codex)), (1, 1));
}

/// What a runner writes is not always the name of a list: a profile takes the runners of the CLI
/// it binds, and a CLI answers to the name of its program. A name the configuration gives to
/// another provider is not one of them.
///
/// Reached by: `crates/domain/src/config.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_list_says_the_other_names_of_its_provider() {
    let machine = Machine::new();
    let bound = "providers: {claude-corp: {cli: claude, gateway: 'https://gateway.example.test'}}";
    let custom = "providers: {team: {cli: claude}, antigravity: {acp: [custom]}}";
    for (person, expected) in [
        ("", "claude | codex | antigravity agy"),
        (bound, "codex | antigravity agy | claude-corp claude"),
        (custom, "claude | codex | agy | antigravity | team"),
    ] {
        machine.configure("person", person);
        let views = machine.daemon().provider_models(Never, false).await;
        let names = |view: &ProviderModelsView| {
            let names = std::iter::once(&view.provider).chain(&view.aliases);
            let names: Vec<&str> = names.map(ProviderId::as_str).collect();
            assert!(names.iter().all(|name| view.answers_to(name)));
            names.join(" ")
        };
        let views: Vec<String> = views.iter().map(names).collect();
        assert_eq!(views.join(" | "), expected);
    }
}

/// A project's file can name the program to start, or send the person's credential elsewhere, so
/// opening the project, or starting a run in it, asks nothing.
#[tokio::test]
async fn a_launch_the_project_chose_is_asked_only_when_a_person_here_looks_for_models() {
    let machine = Machine::new();
    let bin = machine.path("wrapper");
    std::fs::create_dir_all(&bin).unwrap();
    let wrapper = plant_cli(&bin, KnownCli::Claude, &[opus()]);
    let codex = machine.install(
        KnownCli::Codex,
        &[DoubleModel::new("gpt-6.3", "GPT 6.3", &[])],
    );
    machine.configure(
        "repo/.yunta",
        &format!(
            "providers:\n  team: {{cli: claude, command: ['{}']}}\n  other: {{cli: codex, env: {{RUST_LOG: debug}}}}\n",
            wrapper.display()
        ),
    );
    let engine = machine.daemon();
    let asked = || starts(&wrapper);
    let both: BTreeSet<ProviderId> = ["team", "other"]
        .map(|id| ProviderId::parse(id).unwrap())
        .into();

    let opened = read(&engine, "team", WhenOld).await;
    let config = engine.load_config_arc();
    engine.ask_for_missing_models(&config, &both, false).await;
    read_remotely(&engine, "team", Now).await;
    assert_eq!(asked(), 0);
    assert_eq!(
        starts(&codex),
        2,
        "the built-in Codex, when the project opened and when a remote reader looked"
    );
    assert_eq!(
        (opened.source, opened.note.as_deref()),
        (
            ModelListSource::Unavailable,
            Some("Look for new models to list what this command offers.")
        )
    );
    let other = read(&engine, "other", Never).await;
    assert_eq!(
        other.note.as_deref(),
        Some("Look for new models to list what Codex (other) offers.")
    );

    let looked = read(&engine, "team", Now).await;
    assert_eq!(
        (asked(), names(&looked), looked.note.as_deref()),
        (1, vec!["Opus 5.6"], None)
    );
    assert_eq!(names(&read(&engine, "other", Never).await), ["GPT 6.3"]);
}

/// A daemon that listens for other machines still has a person at its own: they start the CLI
/// they look for, and read why it gave no list in its own words.
#[tokio::test]
async fn a_person_on_the_machine_of_a_server_is_not_a_remote_reader() {
    let machine = Machine::new();
    let bin = machine.path("wrapper");
    std::fs::create_dir_all(&bin).unwrap();
    let wrapper = plant_cli(&bin, KnownCli::Claude, &[opus()]);
    machine.configure(
        "repo/.yunta",
        &format!(
            "providers:\n  team: {{cli: claude, command: ['{}']}}\n",
            wrapper.display()
        ),
    );
    let engine = machine.daemon();
    engine.set_remote_mode(true);

    let unasked = read(&engine, "team", Never).await;
    let to_list = "Look for new models to list what this command offers.";
    assert_eq!(unasked.note.as_deref(), Some(to_list));
    read_remotely(&engine, "team", Now).await;
    assert_eq!(starts(&wrapper), 0);
    let looked = read(&engine, "team", Now).await;
    assert_eq!(names(&looked), ["Opus 5.6"]);
    assert_eq!(looked.note, None);
    assert_eq!(starts(&wrapper), 1);
}

#[tokio::test]
async fn a_remote_reader_gets_no_words_of_the_machine() {
    let machine = Machine::new();
    let claude = machine.install(KnownCli::Claude, &[opus()]);
    break_cli(&claude, "cannot read /Users/ada/.claude/settings.json");
    let engine = machine.daemon();

    let failed = read_remotely(&engine, "claude", WhenOld).await;
    assert_eq!(
        failed.note.as_deref(),
        Some("Claude Code did not list its models on the machine that runs Yunta.")
    );
    let unasked = read_remotely(&engine, "claude", Never).await;
    assert_eq!(unasked.note, failed.note);
}

/// The list is of the launch, and a remote caller's is the one a person here gets by default.
#[tokio::test]
async fn a_remote_reader_gets_the_list_this_machine_asked_for() {
    let machine = Machine::new();
    let claude = machine.install(KnownCli::Claude, &[opus()]);
    let engine = machine.daemon();
    read(&engine, "claude", WhenOld).await;

    let there = read_remotely(&engine, "claude", Never).await;
    assert_eq!((names(&there), starts(&claude)), (vec!["Opus 5.6"], 1));
}

#[tokio::test]
async fn the_next_daemon_has_the_lists_of_the_last_one() {
    use std::os::unix::fs::PermissionsExt as _;

    let machine = Machine::new();
    let claude = machine.install(KnownCli::Claude, &[opus().by_default(Some("high"))]);
    let listed = read(&machine.daemon(), "claude", WhenOld).await;
    machine.pass(MINUTE_MS);

    let next = machine.daemon();
    assert_eq!(read(&next, "claude", WhenOld).await, listed);
    assert_eq!(starts(&claude), 1);
    let provider = ProviderId::parse("claude").unwrap();
    let config = next.load_config_arc();
    let offered = next.offered_models(&config).of(&config.host, &provider);
    assert_eq!(
        (offered.models, offered.default_model),
        (listed.models, listed.default_model)
    );
    let file = machine.path("data/model-lists.json");
    let mode = std::fs::metadata(&file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "only the account reads it");

    std::fs::write(&file, "{\"half\": ").unwrap();
    let after = machine.daemon();
    assert_eq!(
        read(&after, "claude", Never).await.source,
        ModelListSource::Unavailable
    );
    assert_eq!(names(&read(&after, "claude", WhenOld).await), ["Opus 5.6"]);
}

/// Lists are of a launch: the same provider under another configuration can offer other models.
#[tokio::test]
async fn a_provider_configured_otherwise_is_asked_on_its_own() {
    let machine = Machine::new();
    let claude = machine.install(KnownCli::Claude, &[opus()]);
    let engine = machine.daemon();
    read(&engine, "claude", WhenOld).await;

    machine.configure(
        "person",
        "providers:\n  claude: {cli: claude, env: {REGION: south}}\n",
    );
    let other = read(&engine, "claude", Never).await;
    assert_eq!(other.source, ModelListSource::Unavailable);
    read(&engine, "claude", WhenOld).await;
    assert_eq!(starts(&claude), 2);

    machine.configure("person", "");
    assert_eq!(names(&read(&engine, "claude", Never).await), ["Opus 5.6"]);
}

/// A start pays for a question only when it needs a provider nobody asked for a day.
#[tokio::test]
async fn a_start_asks_only_for_a_list_it_needs_and_lacks() {
    let machine = Machine::new();
    let claude = machine.install(KnownCli::Claude, &[opus()]);
    let codex = machine.install(KnownCli::Codex, &[]);
    let engine = machine.daemon();
    let config = engine.load_config_arc();
    let needed = BTreeSet::from([ProviderId::parse("claude").unwrap()]);

    for (after, asked) in [(0, 1), (24 * HOUR_MS - 1, 1), (1, 2)] {
        machine.pass(after);
        engine.ask_for_missing_models(&config, &needed, false).await;
        assert_eq!((starts(&claude), starts(&codex)), (asked, 0));
    }
    let offered = engine.offered_models(&config);
    let claude = offered.of(&config.host, &ProviderId::parse("claude").unwrap());
    assert_eq!(claude.models[0].name, "Opus 5.6");
}

/// A test that runs its sessions in the process starts no CLI for a list either.
#[tokio::test]
async fn an_engine_with_its_own_sessions_starts_no_cli() {
    let machine = Machine::new();
    let claude = machine.install(KnownCli::Claude, &[opus()]);
    let engine = machine.daemon();
    engine.set_provider_factory(Arc::new(|_| panic!("no session opens")));

    let view = read(&engine, "claude", Now).await;

    assert_eq!(
        (view.source, starts(&claude)),
        (ModelListSource::Unavailable, 0)
    );
}

/// The CLIs of whoever runs it, signed in as they are, in the box of a session. It sends no model
/// turn and prints names, levels and defaults only.
#[tokio::test]
#[ignore = "asks the real CLIs of this machine, over the network"]
async fn the_clis_of_this_machine_list_their_models() {
    let machine = Machine::new();
    let machine = Machine {
        host_paths: HostPaths::from_process(),
        ..machine
    };
    let engine = machine.daemon_in(false);

    for view in engine.provider_models(Now, false).await {
        let default = view.default_model.as_deref().unwrap_or("not said");
        println!("{} (default: {default})", view.provider_name);
        for model in &view.models {
            let efforts = model.efforts.as_deref().unwrap_or_default().join(", ");
            let own = model.default_effort.as_deref().unwrap_or("not said");
            println!("  {}: {efforts} (default: {own})", model.name);
        }
        assert_eq!((view.source, view.note), (ModelListSource::Live, None));
    }
}
