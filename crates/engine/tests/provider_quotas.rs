//! What is left of the plans a person has: who says it, when a CLI is asked again, what a run is
//! warned of before it starts, and who pays for each of its turns.
//!
//! The CLIs that are asked are the small ones `yunta_testkit::models::plant_cli_on_a_plan` writes
//! on the account's `PATH`. The sessions of a run are played, and say what each test gives them.

#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use tempfile::TempDir;
use yunta_domain::config::KnownCli;
use yunta_domain::event::{Actor, EventBody, RunStatus, Surface};
use yunta_domain::id::Timestamp;
use yunta_domain::quota::{QuotaReading, QuotaWindow};
use yunta_domain::spend::Billing;
use yunta_engine::engine::Engine;
use yunta_forge::port::InMemoryForge;
use yunta_protocol::methods::Refresh::{self, Never, Now, WhenOld};
use yunta_protocol::methods::RunRequest;
use yunta_protocol::usage::{ProviderQuotaView, ProviderQuotasView};
use yunta_providers::port::SessionEvent;
use yunta_sandbox::host_paths::HostPaths;
use yunta_testkit::agent_double::{
    ProtocolTestMode, ProtocolTestProvider, SaidInTurn, TestProviderTrace,
};
use yunta_testkit::models::{break_cli, plant_cli_on_a_plan, starts, ACCOUNT};
use yunta_testkit::quota::{DoubleWindow, Lasts, RESETS_AT};
use yunta_workspace::git::HermeticGit;

const MINUTE_MS: i64 = 60 * 1_000;

/// A run of one session.
const WORKFLOW: &str = r#"version: 1
defaults: { role: builder, on_failure: { "*": ask } }
nodes:
  build:
    kind: agent
    permissions: read
    prompt: Read
    criteria: [{ expect: 'open("major") == 0', proves: nothing is wrong }]
"#;

/// A machine with a plan at each provider, one project and a clock the test moves.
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
        for dir in ["repo/.yunta/workflows", "person", "git"] {
            std::fs::create_dir_all(machine.path(dir)).unwrap();
        }
        std::fs::write(machine.path("repo/.yunta/workflows/work.yaml"), WORKFLOW).unwrap();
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

    /// Puts `cli` on the account's `PATH`, signed in to a plan with `windows`.
    fn install(&self, cli: KnownCli, windows: &[DoubleWindow]) -> PathBuf {
        plant_cli_on_a_plan(&self.host_paths.home.join(".local/bin"), cli, windows)
    }

    fn pass(&self, ms: i64) {
        self.now.fetch_add(ms, Ordering::Relaxed);
    }

    fn time(&self) -> Timestamp {
        Timestamp::from_millis(self.now.load(Ordering::Relaxed))
    }

    fn in_minutes(&self, minutes: i64) -> Timestamp {
        self.time().saturating_add_millis(minutes * MINUTE_MS)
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
}

/// Whether any file under `dir` has `text`.
fn has(dir: &Path, text: &str) -> bool {
    let entries = std::fs::read_dir(dir).unwrap().flatten();
    let mut paths = entries
        .map(|entry| entry.path())
        .filter(|path| !path.is_symlink());
    paths.any(|path| {
        if path.is_dir() {
            return has(&path, text);
        }
        let bytes = std::fs::read(path).unwrap();
        let mut parts = bytes.windows(text.len());
        parts.any(|part| part == text.as_bytes())
    })
}

fn week(used_percent: u8) -> DoubleWindow {
    DoubleWindow::new(Lasts::Week, used_percent)
}

/// One that limits `models`, by family, or every model when there are none.
fn window(name: &str, models: &[&str], used_percent: u8, resets_at: Timestamp) -> QuotaWindow {
    QuotaWindow {
        id: name.to_lowercase().replace(", ", "_"),
        name: name.to_owned(),
        models: models.iter().map(ToString::to_string).collect(),
        used_percent,
        resets_at: Some(resets_at),
    }
}

/// What a session says of some windows of its plan.
fn says(windows: &[QuotaWindow]) -> SessionEvent {
    SessionEvent::Quota(QuotaReading {
        windows: windows.to_vec(),
        complete: false,
    })
}

async fn read(engine: &Engine, provider: &str, refresh: Refresh) -> ProviderQuotaView {
    of(&engine.provider_quotas(refresh, false).await, provider)
}

fn of(quotas: &ProviderQuotasView, provider: &str) -> ProviderQuotaView {
    let mut providers = quotas.providers.iter();
    let found = providers.find(|quota| quota.provider.as_str() == provider);
    found
        .unwrap_or_else(|| panic!("a view of `{provider}`: {quotas:?}"))
        .clone()
}

fn used(quota: &ProviderQuotaView) -> Vec<(&str, u8)> {
    let windows = quota.windows.iter();
    windows
        .map(|window| (window.name.as_str(), window.used_percent))
        .collect()
}

/// Runs the workflow with a `cli` that says `said` before it works, and answers who its turn was
/// billed to.
async fn runs(engine: &Engine, cli: &str, said: Vec<SessionEvent>) -> Option<Billing> {
    let mode = ProtocolTestMode::Saying {
        provider: cli.to_owned(),
        turns: vec![SaidInTurn {
            before_its_work: said,
            ..SaidInTurn::default()
        }],
    };
    let trace = TestProviderTrace::new();
    engine.set_provider_factory(Arc::new(move |kind| {
        Box::new(ProtocolTestProvider::new(kind, mode.clone(), trace.clone()))
    }));
    let request = RunRequest {
        workflow: "work".into(),
        ..RunRequest::default()
    };
    let run = engine
        .start_run(&request, Actor::person("alice", Surface::Cli))
        .await
        .unwrap();
    assert_eq!(run.status, RunStatus::Finished, "{run:?}");
    let events = engine.events_for_run(&run.id).unwrap();
    let mut billed = events.iter().filter_map(|event| match &event.body {
        EventBody::TurnFinished { metrics, .. } => Some(metrics.as_ref()?.billing),
        _ => None,
    });
    let first = billed.next().unwrap();
    assert!(billed.next().is_none(), "one turn");
    first
}

/// Each CLI is asked in the box a session gets, and says how much of each window is used and when
/// it starts again. The account each one names in the same answer goes nowhere, and the next
/// daemon has the reading.
///
/// Reached by: `crates/providers/src/quota/**`, `crates/providers/src/question/**`
#[tokio::test]
async fn every_cli_of_the_machine_says_what_is_left_of_its_plan() {
    let machine = Machine::new();
    let plan = [week(84), DoubleWindow::new(Lasts::FiveHours, 12)];
    for &cli in KnownCli::ALL {
        machine.install(cli, &plan);
    }
    let engine = machine.daemon_in(false);

    let quotas = engine.provider_quotas(WhenOld, false).await;

    let resets_at = Some(Timestamp::from_millis(RESETS_AT.0 * 1_000));
    let read = quotas.providers.iter().map(|quota| {
        assert_eq!(quota.billing, Some(Billing::Plan), "{quota:?}");
        assert_eq!(quota.read_at, Some(machine.time()), "{quota:?}");
        assert!(quota.windows.iter().all(|it| it.resets_at == resets_at));
        (quota.provider_name.as_str(), used(quota))
    });
    assert_eq!(
        read.collect::<Vec<_>>(),
        [
            ("Claude Code", vec![("5 hours", 12), ("Week", 84)]),
            ("Codex", vec![("5 hours", 12), ("Week", 84)]),
            (
                "Antigravity",
                vec![("5 hours, Gemini", 12), ("Week, Gemini", 84)]
            ),
        ]
    );
    let shown = serde_json::to_string(&quotas).unwrap();
    assert!(!shown.contains(ACCOUNT), "{shown}");
    let data = machine.path("data");
    assert!(!has(&data, ACCOUNT), "the account is in the daemon's data");

    let next = machine.daemon().provider_quotas(Never, false).await;
    assert_eq!(next, quotas);
}

#[tokio::test]
async fn a_cli_is_asked_again_when_its_reading_is_old_and_never_for_somebody_away() {
    let machine = Machine::new();
    let claude = machine.install(KnownCli::Claude, &[week(50)]);
    let engine = machine.daemon();

    let unasked = read(&engine, "claude", Never).await;
    assert_eq!((unasked.read_at, unasked.billing), (None, None));
    for refresh in [WhenOld, Now] {
        let away = engine.provider_quotas(refresh, true).await;
        assert_eq!(of(&away, "claude"), unasked);
    }
    assert_eq!(starts(&claude), 0);

    read(&engine, "claude", WhenOld).await;
    assert_eq!(starts(&claude), 1);
    machine.pass(5 * MINUTE_MS - 1);
    let kept = read(&engine, "claude", WhenOld).await;
    assert_eq!(
        starts(&claude),
        1,
        "a reading of the last minutes is not old"
    );
    let away = engine.provider_quotas(Now, true).await;
    assert_eq!(of(&away, "claude"), kept, "they read what the daemon has");
    machine.pass(1);
    read(&engine, "claude", WhenOld).await;
    assert_eq!(starts(&claude), 2);
    read(&engine, "claude", Now).await;
    assert_eq!(starts(&claude), 3, "a person asked for news");

    break_cli(&claude, "no route to host");
    machine.pass(5 * MINUTE_MS);
    let failed = read(&engine, "claude", WhenOld).await;
    assert_eq!(starts(&claude), 4);
    assert_eq!(used(&failed), [("Week", 50)], "what is kept stays");
    read(&engine, "claude", WhenOld).await;
    assert_eq!(starts(&claude), 4, "it failed a moment ago");
}

/// Who asked and got no new reading learns why, until its CLI says something. Somebody away
/// learns that it failed and nothing in the words of this machine.
///
/// Reached by: `crates/engine/src/cli_answers/kept.rs`, `crates/providers/src/question/mod.rs`
#[tokio::test]
async fn a_cli_that_does_not_answer_says_why() {
    let machine = Machine::new();
    let claude = machine.install(KnownCli::Claude, &[week(50)]);
    break_cli(&claude, "Not logged in.");
    let note = read(&machine.daemon(), "claude", Now).await.note;
    let why = "Claude Code did not say what is left of the plan: Not logged in.";
    assert_eq!(note.as_deref(), Some(why));

    let machine = Machine::new();
    machine.configure(
        "person",
        "agent_profiles: { builder: { provider: claude, model: claude-haiku-5-5 } }\n",
    );
    let claude = machine.install(KnownCli::Claude, &[week(50)]);
    let engine = machine.daemon();
    let asked = read(&engine, "claude", Now).await;
    assert_eq!(asked.note, None);

    break_cli(&claude, "Not logged in.");
    machine.pass(MINUTE_MS);
    let kept = read(&engine, "claude", Now).await;
    assert_eq!(used(&kept), [("Week", 50)]);
    assert_eq!(kept.note, Some(format!("{why} This is its last answer.")));
    let away = of(&engine.provider_quotas(Never, true).await, "claude").note;
    let why = "Claude Code did not say what is left of the plan on the machine that runs Yunta. \
               This is its last answer.";
    assert_eq!(away.as_deref(), Some(why));

    machine.pass(MINUTE_MS);
    let said = window("Week", &[], 52, machine.in_minutes(60));
    runs(&engine, "claude", vec![says(&[said])]).await;
    let kept = read(&engine, "claude", Never).await;
    assert_eq!(kept.note, None, "a session of it spoke since");
}

/// Nobody can ask a CLI that is not there, and a person who asked for news of its plan learns it.
#[tokio::test]
async fn a_cli_that_is_not_installed_is_not_one_that_nobody_asked() {
    let machine = Machine::new();
    let codex = machine.install(KnownCli::Codex, &[week(50)]);
    std::fs::remove_file(&codex).unwrap();
    let path_var = codex.parent().unwrap().display().to_string();
    let machine = Machine {
        host_paths: HostPaths {
            path_var,
            ..machine.host_paths
        },
        ..machine
    };
    let engine = machine.daemon();

    let missing = read(&engine, "codex", Now).await;
    assert_eq!((missing.not_installed, missing.read_at), (true, None));
    assert_eq!((missing.billing, missing.note), (None, None));
    let unasked = read(&engine, "claude", Never).await;
    assert_eq!((unasked.not_installed, unasked.read_at), (false, None));

    machine.install(KnownCli::Codex, &[week(50)]);
    let installed = read(&engine, "codex", WhenOld).await;
    assert!(!installed.not_installed, "it was installed just now");
    assert_eq!(used(&installed), [("Week", 50)]);
}

/// Two providers can be two accounts of one CLI. What a session of one says is not told of the
/// other, and each is asked on its own.
///
/// Reached by: `crates/engine/src/cli_answers.rs`
#[tokio::test]
async fn two_accounts_of_one_cli_have_a_plan_each() {
    let machine = Machine::new();
    let claude = machine.install(KnownCli::Claude, &[week(12)]);
    let providers = "providers:
  claude: { cli: claude }
  work: { cli: claude, env: { ACCOUNT_OF: work } }
agent_profiles: { builder: { provider: work, model: claude-haiku-5-5 } }
";
    machine.configure("person", providers);
    let engine = machine.daemon();
    let said = window("Week", &[], 84, machine.in_minutes(60));
    runs(&engine, "claude", vec![says(&[said])]).await;

    let one = async |provider| {
        let quota = read(&engine, provider, Never).await;
        let mut windows = quota.windows.iter().map(|window| window.used_percent);
        windows.next()
    };
    assert_eq!((one("claude").await, one("work").await), (None, Some(84)));

    let next = machine.daemon();
    let asked = read(&next, "claude", WhenOld).await;
    assert_eq!(used(&asked), [("Week", 12)]);
    assert_eq!(starts(&claude), 2, "once for each account");
}

/// Codex names in a session only the window that moved. The other one stays as the CLI said it
/// when it was asked, and a session does not make that reading any newer.
///
/// Reached by: `crates/domain/src/quota.rs`, `crates/providers/src/quota/codex.rs`
#[tokio::test]
async fn a_session_that_names_one_window_leaves_the_others() {
    let machine = Machine::new();
    machine.configure(
        "person",
        "agent_profiles: { builder: { provider: codex, model: gpt-6.2-sol } }\n",
    );
    let codex = machine.install(
        KnownCli::Codex,
        &[DoubleWindow::new(Lasts::FiveHours, 12), week(84)],
    );
    let asked = read(&machine.daemon(), "codex", WhenOld).await;
    assert_eq!(used(&asked), [("5 hours", 12), ("Week", 84)]);

    machine.pass(4 * MINUTE_MS);
    let moved = QuotaWindow {
        used_percent: 15,
        ..asked.windows[0].clone()
    };
    let engine = machine.daemon();
    let billed = runs(&engine, "codex", vec![says(&[moved])]).await;
    assert_eq!(billed, Some(Billing::Plan));
    let kept = read(&engine, "codex", Never).await;
    assert_eq!(used(&kept), [("5 hours", 15), ("Week", 84)]);
    assert_eq!(kept.read_at, Some(machine.time()));

    let next = machine.daemon();
    assert_eq!(read(&next, "codex", WhenOld).await, kept);
    assert_eq!(starts(&codex), 1);
    machine.pass(MINUTE_MS);
    let asked = read(&next, "codex", WhenOld).await;
    assert_eq!(starts(&codex), 2, "nobody named the week for five minutes");
    assert_eq!(used(&asked), [("5 hours", 12), ("Week", 84)]);
}

/// A window at 84% of the plan warns whoever is about to run a model it limits, and nobody else.
/// It stops no start, and says nothing once it started again.
///
/// Reached by: `crates/protocol/src/usage.rs`, `crates/domain/src/quota.rs`
#[tokio::test]
async fn a_window_that_is_nearly_used_warns_for_the_models_it_limits() {
    let machine = Machine::new();
    let on = |model: &str| {
        let agent_profile =
            format!("agent_profiles: {{ builder: {{ provider: claude, model: {model} }} }}\n");
        machine.configure("person", &agent_profile);
    };
    let engine = machine.daemon();
    on("claude-haiku-5-5");
    let windows = [
        window("Week", &[], 79, machine.in_minutes(60)),
        window("Week, Fable", &["fable"], 84, machine.in_minutes(60)),
    ];
    runs(&engine, "claude", vec![says(&windows)]).await;

    let warned = || {
        let request = RunRequest {
            workflow: "work".into(),
            ..RunRequest::default()
        };
        let report = engine.preflight(&request).unwrap();
        assert!(report.issues.is_empty(), "{:?}", report.issues);
        let low = report.execution.low_quotas.into_iter();
        low.map(|low| (low.provider_name, low.window.name, low.window.used_percent))
            .collect::<Vec<_>>()
    };
    assert_eq!(warned(), []);
    on("claude-fable-5-2");
    let fable = ("Claude Code".to_owned(), "Week, Fable".to_owned(), 84);
    assert_eq!(warned(), [fable]);
    runs(&engine, "claude", Vec::new()).await;

    machine.pass(60 * MINUTE_MS);
    assert_eq!(warned(), []);
    assert_eq!(used(&read(&engine, "claude", Never).await), []);
}

/// Whoever is asked while the window of its plan has started again asks its CLI, though it said
/// everything a moment ago.
#[tokio::test]
async fn a_window_that_started_again_is_dropped_and_asked_for() {
    let machine = Machine::new();
    let claude = machine.install(KnownCli::Claude, &[week(84)]);
    let engine = machine.daemon();
    machine.pass(RESETS_AT.0 * 1_000 - machine.time().as_millis() - MINUTE_MS);
    let asked = read(&engine, "claude", WhenOld).await;
    assert_eq!(used(&asked), [("Week", 84)]);

    machine.pass(MINUTE_MS);
    let passed = read(&engine, "claude", Never).await;
    assert_eq!(used(&passed), []);
    assert_eq!(passed.billing, None);
    read(&engine, "claude", WhenOld).await;
    assert_eq!(starts(&claude), 2);
}

/// A key pays for a turn whatever windows its CLI names, by what the launch brings or by what the
/// CLI says. A plan pays when its CLI named a window, in the session or before it. Otherwise
/// nobody knows.
///
/// Reached by: `crates/providers/src/quota/mod.rs`, `crates/providers/catalog/src/lib.rs`
#[tokio::test]
async fn a_key_wins_over_a_plan() {
    const PLAN: Option<Billing> = Some(Billing::Plan);
    const KEY: Option<Billing> = Some(Billing::ApiKey);
    let login = String::new();
    let secret = |variable: &str| format!(", secrets: {{ {variable}: STORED }}");
    let gateway = ", gateway: { url: 'https://gateway.example.com' }".to_owned();
    let key = || secret("ANTHROPIC_API_KEY");
    let of_a_plan = secret("CLAUDE_CODE_OAUTH_TOKEN");
    let week = |machine: &Machine| says(&[window("Week", &[], 84, machine.in_minutes(60))]);
    // Who pays for a session that says this, and for a silent one after it.
    for (case, launch, names_a_window, says_a_key, billed, then) in [
        ("a login", &login, true, false, PLAN, PLAN),
        ("a silent login", &login, false, false, None, None),
        ("a login that is on a key", &login, true, true, KEY, None),
        ("a key", &key(), true, false, KEY, KEY),
        ("a silent key", &key(), false, false, KEY, KEY),
        ("the token of a plan", &of_a_plan, true, false, PLAN, PLAN),
        ("a gateway", &gateway, true, false, KEY, KEY),
    ] {
        let machine = Machine::new();
        let config = format!(
            "secrets: {{ STORED: {{ exec: [echo, a-secret] }} }}
providers: {{ mine: {{ cli: claude{launch} }} }}
agent_profiles: {{ builder: {{ provider: mine, model: claude-haiku-5-5 }} }}
"
        );
        machine.configure("person", &config);
        let engine = machine.daemon();

        let key = says_a_key.then_some(SessionEvent::PaysWithAKey);
        let named = names_a_window.then(|| week(&machine));
        let said = key.into_iter().chain(named).collect();
        assert_eq!(runs(&engine, "claude", said).await, billed, "{case}");
        let kept = read(&engine, "mine", Never).await;
        assert_eq!(kept.windows.is_empty(), billed != PLAN, "{case}");
        assert_eq!(kept.billing, then, "{case}");
        assert_eq!(runs(&engine, "claude", Vec::new()).await, then, "{case}");
    }
}
