//! What the terminal's screen does that the script has no step for: its keys, its lists, who may
//! start, and where a person comes from and goes to.

use yunta_domain::config::LoadsPolicy;
use yunta_domain::event::DecisionKind;
use yunta_domain::id::{DecisionId, NodePath, SessionId};
use yunta_domain::launch::SandboxBackend;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{Role, RunIdParams};
use yunta_protocol::thread::{Addressee, AddresseeKind, Outlook, RunThread};
use yunta_protocol::views::{
    DaemonStatusView, DecisionSummaryView, LaunchIssueView, PreflightIssue, PreflightIssueKind,
    ProjectInitView, RemediationAction, RunTargetView, SessionView, WorkflowInputView,
};
use yunta_render::run_window::{Call, Press};

use super::*;
use crate::run_calls::RunCall;
use crate::state::run::laid::Stop;

const TEXT: &str = "Round refunds to the cent";

/// The words of a store that waits for its migrations.
const NEEDS_MIGRATION: &str = "The store is one schema behind.";

fn control(letter: char) -> KeyEvent {
    KeyEvent {
        modifiers: KeyModifiers::CONTROL,
        ..KeyEvent::plain(KeyCode::Char(letter))
    }
}

/// The screen on the script's project, with `workflow` picked.
fn on_screen<'a>(
    script: &'a NewRunScript,
    theme: &'a TuiTheme,
    size: (u16, u16),
    workflow: &str,
) -> Driver<'a> {
    let mut driver = Driver::new(script, size, theme).expect("the driver opens the project");
    driver.press(KeyCode::Char('s'));
    driver.does(Step::PickWorkflow {
        workflow: workflow.to_string(),
    });
    driver
}

fn load() -> NewRunScript {
    NewRunScript::load().expect("the New run script parses")
}

impl Driver<'_> {
    fn does(&mut self, step: Step) {
        if let Err(why) = self.take(&step) {
            let grid = self.paint().rows.join("\n");
            panic!("{step:?}: {why}\n{grid}");
        }
    }

    fn writes(&mut self, text: &str) {
        self.does(Step::Type {
            field: REQUEST_FIELD.to_string(),
            text: text.to_string(),
        });
    }

    /// The text of the run, as the grid shows it.
    fn text(&mut self) -> String {
        self.at(REQUEST_FIELD).expect("the screen has a text").0
    }

    fn shows(&mut self, words: &str) -> bool {
        self.paint().rows.iter().any(|row| row.contains(words))
    }

    /// Opens the list of the projects.
    fn opens_projects(&mut self) {
        self.reach(|seen| {
            seen.on.as_deref().is_some_and(|on| {
                on.starts_with(
                    // The title offers the project first, whatever its name.
                    seen.title
                        .trim_start_matches("New run in ")
                        .split(' ')
                        .next()
                        .unwrap_or_default(),
                ) && !on.is_empty()
            })
        })
        .expect("the title offers the projects");
        self.press(KeyCode::Enter);
    }

    fn picks_project(&mut self, project: &str) {
        self.opens_projects();
        self.take_row(project).expect("the list has the project");
    }

    /// The parameters of the start in flight, which the daemon receives.
    fn start_sent(&mut self) -> RunStartParams {
        let mut sent = std::mem::take(&mut self.sent).into_iter();
        let start = sent.find_map(|request| match request {
            Request::Start(params) => Some(params),
            Request::Preflight(_) => None,
        });
        start.expect("a start was sent")
    }

    /// Opens the window of `run`, which the daemon says can take the words of `takes`.
    fn opens_the_window(&mut self, run: &RunView, takes: Vec<Addressee>) {
        self.go_to_runs().expect("Esc goes back to the runs");
        self.app.runs = vec![run.clone()];
        self.press(KeyCode::Enter);
        assert_eq!(self.app.screen, ScreenId::Run);
        self.reads_the_run(run, takes);
    }

    /// The daemon answers what the window of `run` reads.
    fn reads_the_run(&mut self, run: &RunView, takes: Vec<Addressee>) {
        let this_run = RunIdParams {
            run_id: run.id.clone(),
        };
        let thread = RunThread {
            run: run.id.clone(),
            revision: run.revision,
            outlook: Outlook {
                text: String::new(),
                at: None,
            },
            moment: String::new(),
            entries: Vec::new(),
            addressees: takes,
        };
        for (call, answer) in [
            (Call::ReadRun(this_run.clone()), serde_json::json!(run)),
            (Call::ReadThread(this_run), serde_json::json!(thread)),
        ] {
            self.tell_window(run, call, Ok(answer));
        }
    }

    fn tell_window(
        &mut self,
        run: &RunView,
        call: Call,
        answer: Result<serde_json::Value, ProtocolError>,
    ) {
        self.tell(News::RunAnswered {
            run_id: run.id.clone(),
            call: call.into(),
            answer,
        });
        self.paint();
    }

    /// Presses the button `opens` in the window on screen.
    fn presses(&mut self, button: &Press) {
        for _ in 0..MOST_KEYS {
            let on = self.app.run_screens.shown().and_then(|run| run.on.clone());
            if on == Some(Stop::Button(button.clone())) {
                return self.press(KeyCode::Enter);
            }
            self.press(KeyCode::Tab);
            self.paint();
        }
        panic!(
            "the window has no {button:?}:\n{}",
            self.paint().rows.join("\n")
        );
    }

    /// Starts over from the window of `stopped` with `words`, which the daemon refuses: what the
    /// start lacks is set up in New run.
    fn prepares_correction(&mut self, stopped: &RunView, words: &str) {
        self.opens_the_window(stopped, vec![next_run()]);
        self.press(KeyCode::Char('m'));
        self.write(words);
        self.presses(&Press::StartOver);
        self.paint();
        // What is about to be confirmed is on screen for a moment before Enter takes it.
        let arms = self
            .app
            .next_tick()
            .expect("the window waits for the clock");
        self.app.now = self
            .app
            .now
            .saturating_add_millis(i64::try_from(arms.as_millis()).unwrap_or(1));
        let effects = self.app.tick();
        self.send(effects);
        self.paint();
        let outcome = self.app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
        let start = outcome.effects.into_iter().find_map(|effect| match effect {
            Effect::Run {
                call: RunCall::Window(call),
                ..
            } => matches!(*call, Call::Start(_)).then_some(*call),
            _ => None,
        });
        let start = start.expect("the window starts another run");
        let refused = ProtocolError::new(ErrorCode::Invalid, None, "Say which runner reviews.");
        self.tell_window(stopped, start, Err(refused));
        self.press(KeyCode::Esc);
        self.paint();
        self.goes_on_correcting();
    }

    /// Goes back to New run from the window, whose text waits there.
    fn goes_on_correcting(&mut self) {
        self.presses(&Press::SetUpFollowUp);
        assert_eq!(self.app.screen, ScreenId::NewRun);
    }

    /// Starts the correction on screen, which goes out once the daemon says from which commit.
    fn starts_correcting(&mut self) {
        self.key(control('s'));
        assert!(self.sent_no_start(), "it asks first");
        let last = self.asked.len().checked_sub(1);
        self.answer(last, &Verdict::default())
            .expect("it asked which commit it starts from");
    }

    fn sent_no_start(&self) -> bool {
        let mut sent = self.sent.iter();
        !sent.any(|request| matches!(request, Request::Start(_)))
    }

    /// The run of the start in flight, with `change` made to it.
    fn run_starts(&mut self, change: impl FnOnce(&mut RunView)) -> RunView {
        let (screen, request) = self.starting.take().expect("a start is in flight");
        let mut run = self.started(&request);
        change(&mut run);
        self.tell(News::RunStarted {
            screen,
            run: run.clone(),
        });
        run
    }

    fn in_maintenance(&mut self, reason: Option<&str>) {
        self.tell(News::DaemonStatus(DaemonStatusView {
            version: "1.0.0".into(),
            uptime_secs: 9,
            sandbox_backend: "seatbelt".into(),
            live_runs: 0,
            waiting_runs: 0,
            socket_path: "/tmp/yunta.sock".into(),
            build_id: None,
            exe_path: None,
            exe_fingerprint: None,
            instance_id: None,
            active_clients: 1,
            failed_deliveries: 0,
            maintenance_reason: reason.map(str::to_string),
            warnings: Vec::new(),
            trust: Default::default(),
            notices: Vec::new(),
        }));
    }
}

fn next_run() -> Addressee {
    Addressee {
        to: AddresseeKind::NextRun { includes: None },
        label: "Start over".into(),
        prompt: "What should change?".into(),
        note: None,
    }
}

fn agent_at(step: &str, visit: u32) -> SessionView {
    SessionView {
        accounting: None,
        id: SessionId::from_parts(1_800_000_000_000, visit.into()),
        node: NodePath::parse(step).expect("the step has a path"),
        visit,
        runner: "builder".into(),
        provider: "codex".into(),
        model: "gpt-6.2-sol".into(),
        active: true,
        parked: false,
        backend: SandboxBackend::External,
    }
}

// Coming and going.

#[test]
fn opening_puts_a_person_in_the_text_and_going_back_loses_nothing() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on_screen(&script, &theme, WIDE, "acme/build");
    driver.press(KeyCode::Esc);
    for from in [ScreenId::Inbox, ScreenId::Runs] {
        driver.app.screen = from;
        driver.press(KeyCode::Char('s'));
        assert_eq!(driver.paint().focus, Some(Focused::Text), "from {from:?}");
        driver.writes(TEXT);
        driver.press(KeyCode::Esc);
        assert_eq!(driver.app.screen, from);
        driver.press(KeyCode::Char('s'));
        assert_eq!(driver.text(), TEXT);
        driver.press(KeyCode::Esc);
    }
}

#[test]
fn each_project_keeps_its_own_draft() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on_screen(&script, &theme, WIDE, "acme/build");
    driver.writes(TEXT);
    driver.picks_project(OPENED_PROJECT);
    assert!(driver.paint().title.contains(OPENED_PROJECT));
    assert_eq!(driver.text(), "");
    driver.writes("Another project's text");
    driver.picks_project(&script.project.name);
    assert_eq!(driver.text(), TEXT);
    driver.picks_project(OPENED_PROJECT);
    assert_eq!(driver.text(), "Another project's text");
}

/// The pick of another project leaves a person in its text, ready to write. The pick of the one
/// on screen only closes the list.
#[test]
fn picking_another_project_puts_a_person_in_its_text() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on_screen(&script, &theme, WIDE, "acme/build");
    driver.picks_project(OPENED_PROJECT);
    assert_eq!(driver.paint().focus, Some(Focused::Text));
    driver.sent.clear();
    driver.picks_project(OPENED_PROJECT);
    assert_eq!(driver.paint().on.as_deref(), Some(OPENED_PROJECT));
    driver.does(Step::NothingSent {});
}

/// What a person writes before the agent is there goes to it, and to nobody after it.
#[test]
fn a_started_run_opens_its_window_ready_to_write_to_its_agent() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on_screen(&script, &theme, WIDE, "acme/build");
    driver.writes(TEXT);
    driver.does(Step::Report(Verdict::default()));
    driver.press(KeyCode::Enter);
    assert!(driver.paint().keys.contains("STARTING"));
    let mut run = driver.run_starts(|_| {});
    assert_eq!(driver.app.screen, ScreenId::Run);
    assert!(
        driver.shows(TEXT),
        "the window is there before its thread is"
    );

    let step = NodePath::parse("plan").expect("the step has a path");
    let to = |to, label: &str| Addressee {
        to,
        label: label.into(),
        prompt: "Message reviewer…".into(),
        note: None,
    };
    let waits = to(
        AddresseeKind::NextAgent { node: step },
        "To plan · reviewer",
    );
    driver.reads_the_run(&run, vec![waits]);
    assert!(driver.paint().cursor.is_some(), "the text takes the keys");
    assert!(driver.shows("Message reviewer…"));
    for letter in "Keep the API".chars() {
        driver.press(KeyCode::Char(letter));
    }
    let enter = KeyEvent::plain(KeyCode::Enter);
    let sent = driver.app.handle_key(enter, false).effects;
    assert_eq!(sent, [], "nobody is there to take it");

    run.revision += 1;
    run.sessions = vec![agent_at("plan", 1)];
    let session = run
        .sessions
        .first()
        .expect("the run has an agent")
        .id
        .clone();
    let works = to(
        AddresseeKind::Session {
            session: session.clone(),
        },
        "To plan · reviewer",
    );
    driver.reads_the_run(&run, vec![works]);
    let sent = driver.app.handle_key(enter, false).effects;
    let steer = sent.iter().find_map(|effect| match effect {
        Effect::Run {
            call: RunCall::Window(call),
            ..
        } => match &**call {
            Call::Steer(_, params) => Some(params),
            _ => None,
        },
        _ => None,
    });
    let steer = steer.unwrap_or_else(|| panic!("{sent:?}"));
    assert_eq!(steer.session_id, Some(session));
    assert_eq!(steer.message.as_deref(), Some("Keep the API"));
}

#[test]
fn leaving_while_the_run_starts_stops_nothing_and_brings_nobody_back() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on_screen(&script, &theme, WIDE, "acme/build");
    driver.writes(TEXT);
    driver.press(KeyCode::Enter);
    driver.press(KeyCode::Esc);
    assert_eq!(driver.app.screen, ScreenId::Runs);
    let run = driver.run_starts(|_| {});
    assert_eq!(driver.app.screen, ScreenId::Runs);
    assert!(driver.app.runs.iter().any(|known| known.id == run.id));
    driver.press(KeyCode::Char('s'));
    assert_eq!(driver.text(), "");
}

/// Every way back finds the start as it was: opening the screen again, and the daemon listing the
/// workflows without the one that starts. A daemon that goes away fails the call, which frees the
/// screen with its words.
#[test]
fn a_start_in_flight_holds_on_every_way_back_until_it_fails() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on_screen(&script, &theme, WIDE, "acme/build");
    driver.writes(TEXT);
    driver.press(KeyCode::Enter);
    driver.start_sent();
    let project = Some(script.project.name.clone());
    driver.tell(News::WorkflowsLoaded {
        project,
        workflows: Vec::new(),
    });
    driver.press(KeyCode::Esc);
    driver.press(KeyCode::Char('s'));
    assert!(driver.paint().keys.contains("STARTING"));
    assert!(driver.shows(TEXT));
    driver.key(control('s'));
    assert!(driver.sent_no_start(), "one start is one run");

    let (screen, _) = driver.starting.take().expect("a start is in flight");
    let error = ProtocolError::new(ErrorCode::Unavailable, None, "Start the daemon again.");
    driver.tell(News::StartRunFailed { screen, error });
    assert!(driver.shows("Start the daemon again."));
    assert_eq!(driver.text(), TEXT);
    driver.key(control('s'));
    assert_eq!(driver.start_sent().run.request.as_deref(), Some(TEXT));
}

/// A run whose first agent works only once a person decides, or that has none, has its question in
/// the box the window opens on.
#[test]
fn a_run_that_asks_before_any_agent_works_opens_on_what_it_asks() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    for workflow in ["check", "acme/build"] {
        let mut driver = on_screen(&script, &theme, WIDE, workflow);
        driver.key(control('s'));
        if driver.sent_no_start() {
            driver.writes(TEXT);
            driver.key(control('s'));
        }
        let decision = DecisionId::from_parts(1_800_000_000_000, 9);
        let run = driver.run_starts(|run| {
            run.status = RunStatus::Waiting;
            run.decisions = vec![DecisionSummaryView {
                can_resolve: None,
                id: decision.clone(),
                kind: DecisionKind::Gate,
                node: NodePath::parse("review").expect("the gate has a path"),
                open: true,
                note_count: 0,
                resolved_option: None,
                expires_at: None,
            }];
        });
        let asks = Addressee {
            to: AddresseeKind::Decision { decision },
            label: "Answer review".into(),
            prompt: "What should change?".into(),
            note: None,
        };
        driver.reads_the_run(&run, vec![asks]);
        assert!(driver.shows("What should change?"), "{workflow}");
        assert!(driver.shows("review"), "{workflow}");
    }
}

/// A start waits for no check, so the run says who its first agent is before a check does.
#[test]
fn a_run_started_before_its_check_answers_opens_the_same() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on_screen(&script, &theme, WIDE, "tidy");
    driver.writes(TEXT);
    assert!(driver.app.new_runs.current().run.report().is_none());
    driver.press(KeyCode::Enter);
    let run = driver.run_starts(|_| {});
    assert_eq!(driver.app.screen, ScreenId::Run);
    assert!(driver.shows(TEXT));
    driver.press(KeyCode::Esc);
    assert!(driver.app.runs.iter().any(|listed| listed.id == run.id));
}

// A correction.

#[test]
fn a_correction_is_its_own_draft_and_every_try_of_it_is_one_run() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on_screen(&script, &theme, WIDE, "acme/build");
    driver.writes("The project's own draft");
    driver.press(KeyCode::Esc);
    let mut stopped = driver.started(&RunRequest {
        workflow: "acme/build".into(),
        request: Some(TEXT.into()),
        project: Some("api".into()),
        ..RunRequest::default()
    });
    stopped.status = RunStatus::Stopped;
    stopped.base_sha = "fed9876".into();
    stopped.target = Some(RunTargetView {
        project_id: "api".into(),
        repository_id: yunta_domain::id::ProjectId::example(),
        repository: None,
        workspace: Some("billing".into()),
        work_item: Some("PAY-42".into()),
        read_mode: None,
        read_paths: Vec::new(),
        knowledge_sources: Vec::new(),
        writable_paths: vec!["src/**".into()],
        dynamic_scope: false,
        protected_paths: Vec::new(),
        delivery_conditions: Vec::new(),
        changed_paths: Vec::new(),
        rejected_paths: Vec::new(),
    });
    driver.prepares_correction(&stopped, "Round them up");
    assert_eq!(driver.text(), "Round them up");
    driver.writes("Round them down");

    // Its workflow is the stopped run's.
    for _ in 0..MOST_KEYS {
        driver.press(KeyCode::Tab);
        let pills = driver.paint().pills;
        let workflow = pills.first().expect("the screen names the workflow");
        assert_eq!(workflow.label, "acme/build");
        assert!(!workflow.on, "the workflow is not to pick");
    }

    // Going back is to the run it corrects, and another draft holds nothing of it.
    driver.press(KeyCode::Esc);
    assert_eq!(driver.app.screen, ScreenId::Run);
    driver.press(KeyCode::Esc);
    driver.press(KeyCode::Char('s'));
    assert_eq!(driver.text(), "The project's own draft");

    driver.opens_the_window(&stopped, vec![next_run()]);
    driver.goes_on_correcting();
    assert_eq!(driver.text(), "Round them down");
    driver.starts_correcting();
    let first = driver.start_sent();
    assert_eq!(first.follows.as_ref(), Some(&stopped.id));
    assert_eq!(first.run.project.as_deref(), Some("api"));
    assert_eq!(first.run.workspace.as_deref(), Some("billing"));
    assert_eq!(first.run.work_item, None, "the engine links it");
    assert_eq!(first.run.request.as_deref(), Some("Round them down"));
    let key = first
        .run
        .idempotency_key
        .clone()
        .expect("a correction has a key");

    let (screen, _) = driver.starting.take().expect("a start is in flight");
    driver.tell(News::StartRunFailed {
        screen,
        error: ProtocolError::new(ErrorCode::Unavailable, None, "Try again."),
    });
    driver.starts_correcting();
    assert_eq!(driver.start_sent().run.idempotency_key.as_ref(), Some(&key));
    driver.run_starts(|_| {});

    driver.opens_the_window(&stopped, vec![next_run()]);
    driver.goes_on_correcting();
    let over = "a correction that started is over";
    assert_eq!(driver.text(), "Round them up", "{over}");
    driver.starts_correcting();
    assert_ne!(driver.start_sent().run.idempotency_key, Some(key));
}

/// A correction starts on the daemon's answer. What keeps it from starting then is said where the
/// person is: beside its way out while they wait there, and under the stopped run once they left,
/// since leaving goes back to it.
#[test]
fn a_correction_that_does_not_start_says_why_where_the_person_is() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on_screen(&script, &theme, WIDE, "tidy");
    let mut stopped = driver.started(&RunRequest {
        workflow: "tidy".into(),
        request: Some(TEXT.into()),
        ..RunRequest::default()
    });
    stopped.status = RunStatus::Stopped;
    let failure = |fix: &str| ProtocolError::new(ErrorCode::Unavailable, None, fix);

    driver.prepares_correction(&stopped, TEXT);
    driver.starts_correcting();
    assert!(driver.sent_no_start(), "its commit is the one that failed");
    let repeat = Focused::WayOut("Repeat on the same commit".into());
    assert_eq!(driver.paint().focus, Some(repeat));

    driver.key(control('s'));
    driver.press(KeyCode::Esc);
    let (screen, question, _) = driver.asked.last().cloned().expect("it asks again");
    driver.tell(News::PreflightFailed {
        screen,
        question,
        error: failure("Start the daemon again."),
    });
    assert_eq!(driver.app.screen, ScreenId::Run);
    assert!(driver.shows("Start the daemon again."));

    driver.goes_on_correcting();
    let ways_out = driver.paint().ways_out;
    assert_eq!(ways_out.first().map(String::as_str), Some("Try again"));
    driver.starts_correcting();
    driver.press(KeyCode::Enter);
    driver.press(KeyCode::Esc);
    let (screen, _) = driver.starting.take().expect("the person repeated it");
    driver.tell(News::StartRunFailed {
        screen,
        error: failure("Close the other terminal."),
    });
    assert!(driver.shows("Close the other terminal."));
}

// Who may start.

#[test]
fn a_viewer_reads_the_screen_and_why_it_starts_nothing() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on_screen(&script, &theme, WIDE, "acme/build");
    driver.writes(TEXT);
    driver.app.connected_role = Some(Role::Viewer);
    driver.press(KeyCode::Enter);
    driver.key(control('s'));
    assert!(driver.sent_no_start());
    let seen = driver.paint();
    let why = "Read-only session; runner role required to start a run.";
    assert_eq!(seen.notice.as_deref(), Some(why));
    assert_eq!(driver.text(), TEXT);
}

/// `Try again` is a start like any other: who may not start a run starts none with it.
#[test]
fn a_way_out_that_starts_the_run_is_withheld_with_the_start() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on_screen(&script, &theme, WIDE, "acme/build");
    driver.writes(TEXT);
    driver.press(KeyCode::Enter);
    driver.start_sent();
    let (screen, _) = driver.starting.take().expect("a start is in flight");
    let error = ProtocolError::new(ErrorCode::Unavailable, None, "Start the daemon again.");
    driver.tell(News::StartRunFailed { screen, error });
    let again = Focused::WayOut("Try again".into());
    assert_eq!(driver.paint().focus, Some(again));
    driver.app.connected_role = Some(Role::Viewer);
    driver.press(KeyCode::Enter);
    assert!(driver.sent_no_start());
}

#[test]
fn a_store_that_waits_for_migrations_shows_the_way_to_them_and_back() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on_screen(&script, &theme, WIDE, "acme/build");
    driver.writes(TEXT);
    driver.in_maintenance(Some(NEEDS_MIGRATION));
    assert_eq!(driver.app.screen, ScreenId::NewRun, "nobody asked to leave");
    let notice = driver.paint().notice.expect("the screen says why");
    assert!(
        notice.starts_with("Daemon is in Maintenance Mode."),
        "{notice}"
    );
    assert!(notice.contains(NEEDS_MIGRATION), "{notice}");

    driver.press(KeyCode::Enter);
    assert!(driver.sent_no_start());
    assert!(matches!(driver.paint().focus, Some(Focused::WayOut(_))));
    driver.press(KeyCode::Enter);
    assert_eq!(driver.app.screen, ScreenId::Migrations);
    driver.in_maintenance(None);
    driver.press(KeyCode::Esc);
    assert_eq!(driver.app.screen, ScreenId::NewRun);
    assert_eq!(driver.text(), TEXT);
    assert_eq!(driver.paint().notice, None);
}

#[test]
fn a_daemon_that_is_away_says_so_beside_what_is_written() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on_screen(&script, &theme, WIDE, "acme/build");
    driver.writes(TEXT);
    driver.app.connection.connected = false;
    let notice = driver.paint().notice;
    assert_eq!(notice.as_deref(), Some("Offline · showing last update"));
    assert_eq!(driver.text(), TEXT);
}

// The ways out to another place.

/// What stops every request, with `remediation` as the way out.
fn stopped_by(remediation: RemediationAction) -> Verdict {
    Verdict {
        issues: vec![PreflightIssue {
            kind: PreflightIssueKind::ProjectNotInitialized,
            message: "something is missing".into(),
            fix: "add it".into(),
            remediation: Some(remediation),
        }],
        ..Verdict::default()
    }
}

fn starter(dry_run: bool) -> ProjectInitView {
    let runners: String = (0..40).map(|at| format!("  runner-{at}: {{}}\n")).collect();
    ProjectInitView {
        ok: true,
        dry_run,
        wrote_config: !dry_run,
        project_root: "/work/payments-api".into(),
        primary_provider: "codex".into(),
        secondary_provider: None,
        detected_providers: vec!["codex".into()],
        test_command: "make test".into(),
        read_allow: Vec::new(),
        config_yaml: format!("version: 1\nrunners:\n{runners}"),
        starter_pack: None,
        detail: None,
    }
}

#[test]
fn setting_up_a_project_shows_the_file_first_and_then_asks_again() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on_screen(&script, &theme, SMALL, "acme/build");
    let project = Some(script.project.name.clone());
    let label = "Initialize project config";
    let (screen, question, run) = driver.asked.pop().expect("the screen asked");
    let report = script.report(
        &run,
        PreflightMode::Readiness,
        stopped_by(RemediationAction::InitProject),
    );
    let effects = driver.app.apply_news(News::PreflightLoaded {
        screen,
        question,
        report,
    });
    let previews = |effect: &Effect| matches!(effect, Effect::PreviewProjectInit { project: of } if *of == project);
    assert!(effects.iter().any(previews), "{effects:?}");
    driver.tell(News::ProjectInitPreviewed {
        project: project.clone(),
        view: starter(true),
    });

    driver.does(Step::TakeWayOut {
        label: label.into(),
    });
    assert!(driver.shows("Initialize project config"));
    assert!(driver.shows("version: 1"), "the file is there to read");
    assert!(!driver.shows("runner-30"));
    for _ in 0..MOST_KEYS {
        driver.press(KeyCode::Down);
    }
    assert!(driver.shows("runner-39"), "down to its last line");
    driver.sent.clear();

    // Esc changes nothing, and Enter sends the one change.
    driver.press(KeyCode::Esc);
    assert!(driver.app.lifecycle_confirm.is_none());
    driver.does(Step::TakeWayOut {
        label: label.into(),
    });
    let confirmed = driver
        .app
        .handle_key(KeyEvent::plain(KeyCode::Enter), false);
    assert!(
        matches!(
            confirmed.effects.as_slice(),
            [Effect::InitProject { project: of }] if *of == project
        ),
        "{:?}",
        confirmed.effects
    );
    driver.tell(News::ProjectInitialized {
        project,
        view: starter(false),
    });
    assert_eq!(driver.app.screen, ScreenId::NewRun);
    let again = matches!(driver.sent.pop_front(), Some(Request::Preflight(_)));
    assert!(
        again,
        "the screen asks again for the project that is set up"
    );
}

/// No check says it, since a check names a workflow and this project has none.
#[test]
fn a_repository_with_no_workflow_and_no_configuration_offers_to_set_it_up() {
    let (mut script, theme) = (load(), TuiTheme::plain_unicode());
    script.workflows.clear();
    script.project.has_config = false;
    let project = Some(script.project.name.clone());
    let mut driver = Driver::new(&script, WIDE, &theme).expect("the driver opens the project");
    driver.press(KeyCode::Char('s'));
    assert_eq!(
        driver.paint().notice.as_deref(),
        Some("Repository is not initialized (missing .yunta/config.yaml and no starter workflows installed).")
    );
    // The project can be read before its workflows or after them.
    assert!(driver.app.init_previews.remove(&project).is_some());
    driver.tell(News::ProjectLoaded {
        project: project.clone(),
        view: script.project.clone(),
    });
    let previewed = driver.app.init_previews.contains_key(&project);
    assert!(previewed, "what it writes is on its way");

    driver.does(Step::TakeWayOut {
        label: "Initialize project config".into(),
    });
    let confirmed = driver
        .app
        .handle_key(KeyEvent::plain(KeyCode::Enter), false);
    let set_up =
        |effect: &Effect| matches!(effect, Effect::InitProject { project: of } if *of == project);
    assert!(confirmed.effects.iter().any(set_up), "{confirmed:?}");
    let read_again = driver.app.apply_news(News::ProjectInitialized {
        project: project.clone(),
        view: starter(false),
    });
    let reads =
        |effect: &Effect| matches!(effect, Effect::GetProject { project: of } if *of == project);
    assert!(read_again.iter().any(reads), "{read_again:?}");
}

#[test]
fn only_an_admin_sets_up_a_project() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on_screen(&script, &theme, WIDE, "acme/build");
    driver.app.connected_role = Some(Role::Runner);
    driver.does(Step::Report(stopped_by(RemediationAction::InitProject)));
    assert!(driver.app.init_previews.is_empty(), "nothing to preview");
    let label = "Initialize project config";
    driver.does(Step::TakeWayOut {
        label: label.into(),
    });
    assert!(driver.app.lifecycle_confirm.is_none());
    assert_eq!(driver.app.screen, ScreenId::NewRun);
}

#[test]
fn a_place_that_settles_the_problem_comes_back_to_the_screen_as_it_was() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let person = RemediationAction::EditConfig {
        scope: "person".into(),
    };
    let packs = RemediationAction::InspectWorkflow {
        workflow: String::new(),
    };
    for (way_out, label, place) in [
        (
            RemediationAction::CheckProviders,
            "Open Providers",
            ScreenId::Providers,
        ),
        (person, "Open Person Settings", ScreenId::Settings),
        (packs, "Open Packs", ScreenId::Packs),
    ] {
        let mut driver = on_screen(&script, &theme, WIDE, "acme/build");
        driver.writes(TEXT);
        driver.does(Step::Report(stopped_by(way_out)));
        driver.does(Step::TakeWayOut {
            label: label.into(),
        });
        assert_eq!(driver.app.screen, place);
        driver.sent.clear();
        driver.press(KeyCode::Esc);
        assert_eq!(driver.app.screen, ScreenId::NewRun, "{label}");
        assert_eq!(driver.text(), TEXT, "{label}");
        let again = matches!(driver.sent.pop_front(), Some(Request::Preflight(_)));
        assert!(again, "{label}: something may have changed there");
    }
}

/// The terminal edits the files of the project it was opened in, and says so for another.
#[test]
fn the_files_of_another_project_are_not_the_terminals_to_edit() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let settings = RemediationAction::EditConfig {
        scope: "project".into(),
    };
    let workflow = RemediationAction::InspectWorkflow {
        workflow: "acme/build".into(),
    };
    for (way_out, label) in [
        (settings, "Open Project Settings"),
        (workflow, "Edit acme/build.yaml"),
    ] {
        let mut driver = on_screen(&script, &theme, WIDE, "acme/build");
        driver.does(Step::Report(stopped_by(way_out)));
        driver.does(Step::TakeWayOut {
            label: label.into(),
        });
        assert_eq!(driver.app.screen, ScreenId::NewRun);
        let words = format!("Open Yunta in {} to edit its", script.project.name);
        assert!(driver.shows(&words), "{label}");
        driver.press(KeyCode::Tab);
        assert!(!driver.shows(&words), "read, and the person moved on");
    }

    // The palette edits the workflow on screen, which is another project's all the same.
    let mut driver = on_screen(&script, &theme, WIDE, "acme/build");
    driver.press(KeyCode::Tab);
    driver.key(control('k'));
    for letter in "workflow YAML".chars() {
        driver.press(KeyCode::Char(letter));
    }
    driver.press(KeyCode::Enter);
    assert!(driver.shows(&format!(
        "Open Yunta in {} to edit its",
        script.project.name
    )));
}

// Writing, and the lists.

#[test]
fn what_arrives_while_a_person_writes_changes_neither_the_text_nor_the_focus() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on_screen(&script, &theme, WIDE, "acme/build");
    driver.writes(TEXT);
    driver.press(KeyCode::Left);
    let project = Some(script.project.name.clone());
    let cursor = driver.paint().cursor;
    let mut workflows = script.summaries();
    workflows.reverse();
    let arrives = [
        News::WorkflowsLoaded {
            project: project.clone(),
            workflows,
        },
        News::ProjectLoaded {
            project,
            view: script.project.clone(),
        },
        News::ProjectsLoaded(
            ["another", &script.project.name]
                .map(ListedProject::parse)
                .into(),
        ),
        News::RunsLoaded(Vec::new()),
    ];
    driver.sent.clear();
    for news in arrives {
        driver.tell(news);
        assert_eq!(driver.text(), TEXT);
        assert_eq!(driver.paint().cursor, cursor);
        assert!(driver.sent.is_empty(), "the question is the same");
    }
    driver.does(Step::Report(stopped_by(RemediationAction::CheckProviders)));
    assert_eq!(driver.text(), TEXT);
    assert_eq!(driver.paint().focus, Some(Focused::Text));
    driver.press(KeyCode::Char('!'));
    assert_eq!(driver.text(), "Round refunds to the cen!t");
}

/// Until the workflows arrive there is none to start: the key bar offers no start, and no key
/// sends one. The same keys start with what was written once they are here.
#[test]
fn no_key_starts_before_the_workflows_arrive() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on_screen(&script, &theme, WIDE, "tidy");
    driver.tell(News::ProjectsLoaded(vec![ListedProject::parse("docs")]));
    driver.opens_projects();
    driver.reach_row("docs").expect("the list has the project");
    // Nobody answers what this pick asks.
    let _ = (driver.app).handle_key(KeyEvent::plain(KeyCode::Enter), false);
    driver.sent.clear();
    driver.writes(TEXT);
    assert!(driver.shows("Loading workflows…"));
    let offers = |words: &str| Step::StartSays {
        words: words.to_string(),
    };
    driver.does(offers(""));
    driver.press(KeyCode::Enter);
    driver.key(control('s'));
    driver.does(Step::NothingSent {});
    driver.tell(News::WorkflowsLoaded {
        project: Some("docs".into()),
        workflows: script.summaries(),
    });
    driver.does(offers("Start run"));
    driver.press(KeyCode::Enter);
    assert_eq!(driver.start_sent().run.request.as_deref(), Some(TEXT));
}

#[test]
fn the_text_takes_lines_and_scrolls_past_its_rows() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on_screen(&script, &theme, SMALL, "acme/build");
    driver.writes("line 1");
    driver.key(control('n'));
    let pasted = (2..=TEXT_ROWS).map(|at| format!("line {at}"));
    driver.app.handle_paste(&pasted.collect::<Vec<_>>().join(
        "
",
    ));
    assert!(driver.shows("line 1") && driver.shows(&format!("line {TEXT_ROWS}")));
    driver.key(control('n'));
    for letter in "the last one".chars() {
        driver.press(KeyCode::Char(letter));
    }
    let seen = driver.paint();
    assert!(!driver.shows("line 1 "), "the first line scrolled away");
    assert!(driver.shows("the last one"));
    assert!(seen.cursor.is_some());
    assert_eq!(
        seen.pills.first().map(|pill| pill.label.as_str()),
        Some("acme/build")
    );
    for _ in 0..TEXT_ROWS {
        driver.press(KeyCode::Up);
    }
    assert!(driver.shows("line 1 "), "and the cursor brings it back");
    driver.press(KeyCode::Enter);
    let sent = driver.start_sent().run.request.expect("the run has a text");
    assert_eq!(sent.lines().count(), TEXT_ROWS + 1);
}

#[test]
fn the_workflow_list_finds_by_name_and_says_when_nothing_matches() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on_screen(&script, &theme, WIDE, "acme/build");
    driver.press(KeyCode::Char('/'));
    let rows = |driver: &mut Driver<'_>| {
        let list = driver.paint().list.expect("the list is open");
        // The first row is where the search is written.
        let rows = list.rows.into_iter().skip(1).filter(|row| row.takes);
        rows.map(|row| row.label).collect::<Vec<_>>()
    };
    assert_eq!(rows(&mut driver).len(), script.workflows.len());
    for letter in "tid".chars() {
        driver.press(KeyCode::Char(letter));
    }
    assert_eq!(rows(&mut driver), ["tidy"]);
    driver.press(KeyCode::Char('?'));
    assert!(rows(&mut driver).is_empty());
    assert!(driver.shows("No workflow matches."));
    driver.press(KeyCode::Enter);
    assert!(driver.paint().list.is_some(), "there is nothing to take");
    driver.press(KeyCode::Backspace);
    driver.press(KeyCode::Enter);
    let seen = driver.paint();
    assert_eq!(seen.list, None);
    assert_eq!(seen.focus, Some(Focused::Text), "back to write");
    assert_eq!(
        seen.pills.first().map(|pill| pill.label.as_str()),
        Some("tidy")
    );

    // With something written, a slash is a letter.
    driver.writes("src/lib.rs");
    assert_eq!(driver.text(), "src/lib.rs");
}

#[test]
fn a_model_that_cannot_launch_is_read_and_never_picked() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on_screen(&script, &theme, WIDE, "ship");
    let issue = LaunchIssueView {
        code: "binary_missing".into(),
        message: "its program is not on PATH".into(),
        fix: "Install it.".into(),
    };
    driver.does(Step::Report(Verdict {
        cannot_launch: [("reviewer".to_string(), [(LoadsPolicy::Run, issue)].into())].into(),
        ..Verdict::default()
    }));
    driver
        .open_pill(PillKind::Model)
        .expect("the model is a pill");
    let blocked = driver.model_words("reviewer").expect("the script has it");
    let list = driver.paint().list.expect("the list is open");
    let row = list.rows.iter().find(|row| row.label == blocked);
    assert_eq!(row.map(|row| row.takes), Some(false), "{:?}", list.rows);
    assert!(driver.shows("Its program is not on PATH."));
    let mut reached = Vec::new();
    for _ in 0..list.rows.len() {
        driver.press(KeyCode::Down);
        let list = driver.paint().list.expect("the list stays open");
        reached.extend(list.row_on().map(|row| row.label.clone()));
    }
    assert!(
        reached.len() > 1 && !reached.contains(&blocked),
        "{reached:?}"
    );
}

#[test]
fn a_step_says_what_takes_over_from_its_model() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on_screen(&script, &theme, WIDE, "release");
    driver.does(Step::Report(Verdict::default()));
    driver.does(Step::PickModel {
        path: Some("notes".into()),
        runner: Some("reviewer-alt".into()),
    });
    driver.close_lists();
    driver
        .open_pill(PillKind::Model)
        .expect("the model is a pill");
    let list = driver.paint().list.expect("the list is open");
    let mut rows = list.rows.iter().skip_while(|row| row.label != "notes");
    let after = rows.nth(1).map(|row| row.label.as_str());
    let words = "Falls back to opus · high, then gpt-6.2-sol · medium";
    assert_eq!(after, Some(words), "{:?}", list.rows);
}

/// The word at the end of the row does not say it all, and no provider's answer stops a pick.
#[test]
fn a_model_whose_provider_ran_out_says_why_in_the_list() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on_screen(&script, &theme, WIDE, "tidy");
    driver.does(Step::Report(Verdict {
        ran_out: [("builder".to_string(), "Codex ran out of quota.".to_string())].into(),
        ..Verdict::default()
    }));
    driver
        .open_pill(PillKind::Model)
        .expect("the model is a pill");
    let model = driver.model_words("builder").expect("the script has it");
    let list = driver.paint().list.expect("the list is open");
    let mut rows = list.rows.iter().skip_while(|row| row.label != model);
    let row = rows.next().map(|row| (row.value.as_str(), row.takes));
    assert_eq!(row, Some(("Quota warning", true)), "{:?}", list.rows);
    let under = rows.take_while(|row| !row.takes).filter(|row| row.warns);
    let under: Vec<&str> = under.map(|row| row.label.as_str()).collect();
    assert_eq!(under, ["Codex ran out of quota."], "{:?}", list.rows);
}

// The smallest terminal.

/// Its keys say the first things a person needs, each one whole.
#[test]
fn the_key_bar_leaves_out_what_does_not_fit_and_cuts_nothing() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on_screen(&script, &theme, WIDE, "acme/build");
    let wide = "NEW RUN   Enter start  Ctrl+N new line  Tab options  / workflows  Esc back";
    assert_eq!(driver.paint().keys.trim(), wide);
    let mut driver = on_screen(&script, &theme, SMALL, "acme/build");
    let small = "NEW RUN   Enter start  Ctrl+N new line  Tab options";
    assert_eq!(driver.paint().keys.trim(), small);
}

/// A person starts the run without what they would have to look for, so what goes first under a
/// box that leaves little room is what the run does and what to know before it.
#[test]
fn a_warning_shows_under_a_full_box_on_the_smallest_terminal() {
    let (mut script, theme) = (load(), TuiTheme::plain_unicode());
    let mut workflows = script.workflows.iter_mut();
    let build = workflows.find(|offered| offered.listed.name == "acme/build");
    let inputs = &mut build.expect("the script has the workflow").listed.inputs;
    let request = inputs[0].clone();
    inputs.extend((1..=4).map(|at| WorkflowInputView {
        name: format!("field {at}"),
        is_request: false,
        ..request.clone()
    }));
    let mut driver = on_screen(&script, &theme, SMALL, "acme/build");
    driver.reach_field(REQUEST_FIELD).expect("it has a request");
    let lines: Vec<String> = (1..=TEXT_ROWS).map(|at| format!("line {at}")).collect();
    driver.app.handle_paste(&lines.join("\n"));
    driver.does(Step::Report(Verdict {
        ran_out: [(
            "reviewer".to_string(),
            "Claude Code ran out of quota.".into(),
        )]
        .into(),
        ..Verdict::default()
    }));
    let seen = driver.paint();
    println!("{}", seen.rows.join("\n"));
    assert_eq!(
        seen.warnings,
        ["Claude Code ran out of quota."],
        "{}",
        seen.rows.join("\n")
    );
}

#[test]
fn every_place_of_a_long_screen_shows_with_its_keys_on_the_smallest_terminal() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on_screen(&script, &theme, SMALL, "ship");
    driver.does(Step::Report(stopped_by(RemediationAction::CheckProviders)));
    driver.key(control('s'));
    let first = driver.paint().on;
    let mut places = Vec::new();
    for _ in 0..MOST_KEYS {
        let seen = driver.paint();
        let grid = seen.rows.join(
            "
",
        );
        assert!(
            seen.focus.is_some(),
            "after {places:?}:
{grid}"
        );
        assert!(seen.keys.trim_start().starts_with("NEW RUN"), "{grid}");
        places.push(seen.on);
        driver.press(KeyCode::Tab);
        if driver.paint().on == first {
            return;
        }
    }
    panic!("the focus never comes round: {places:?}");
}
