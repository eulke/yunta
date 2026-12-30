//! The project every test here runs in: a small service that retries its webhooks, its engine,
//! its forge, and the agents of [`crate::cast`].

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tempfile::TempDir;
use tokio::task::JoinHandle;
use yunta_domain::config::{HostConfig, KnownCli};
use yunta_domain::event::{Actor, DecisionKind, EventBody, Surface};
use yunta_domain::fold::OpenDecision;
use yunta_domain::id::{DecisionId, NodePath, OptionId, ProviderId, RunId};
use yunta_domain::mark::{Mark, Marked};
use yunta_domain::model::{models, ListedModel, ProviderModels};
use yunta_domain::outline::StepStanding;
use yunta_domain::plan::card::{PlanBlockBody, PlanCard, PlanStanding, StepsView};
use yunta_domain::visits::{VisitTarget, VisitsSign};
use yunta_engine::engine::{Admission, Engine};
use yunta_engine::thread::RunReader;
use yunta_forge::port::{ForgePort, InMemoryForge};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{
    DecisionResolveParams, DecisionSubmission, PartNote, RunRequest, RunStartParams,
    SessionMessageParams,
};
use yunta_protocol::thread::{ChecksState, DecisionState, RunThread, ThreadEntry, ThreadEntryBody};
use yunta_protocol::views::RunView;
use yunta_workspace::git::HermeticGit;

use crate::cast::{Cast, Hands, Script};

/// Reached only by a broken test.
const PATIENCE: Duration = Duration::from_secs(60);

const NAME: &str = "payments-api";

const CONFIG: &str = "version: 1
project: { base: main }
agent_profiles:
  builder: { provider: claude, model: opus }
  reviewer: { provider: claude, model: opus }
  reviewer-alt: { provider: claude, model: sonnet }
commands:
  test: { cmd: \"sh ci/test.sh\" }
permissions: { outside_plan: ask }
";

pub const RETRY: &str = "use crate::attempt::Attempt;

pub fn retry_delay_ms(attempt: Attempt) -> u64 {
    1_000 * attempt.factor()
}
";

pub const ATTEMPT: &str = "/// Which try of a delivery this is, from 0.
#[derive(Clone, Copy)]
pub struct Attempt(pub u32);

impl Attempt {
    /// How many times longer than the first wait this one is.
    pub fn factor(self) -> u64 {
        1 << self.0
    }
}
";

pub const GUIDE: &str = "## Retries

Each retry waits twice as long as the one before.
";

/// The project's tests need a database, which is there when the file named here is.
const TESTS: &str = "#!/bin/sh
echo 'running 214 tests'
if [ ! -f \"DATABASE\" ]; then
  echo 'test store::keeps_deliveries ... FAILED'
  echo \"thread 'store::keeps_deliveries' panicked at tests/store.rs:18:\"
  echo 'could not connect to postgres at 127.0.0.1:5432: connection refused (os error 61)'
  echo 'test result: FAILED. 213 passed; 1 failed'
  exit 101
fi
echo 'test result: ok. 214 passed; 0 failed'
";

pub fn ana() -> Actor {
    Actor::person("ana", Surface::Web)
}

pub struct Project {
    root: TempDir,
    pub engine: Arc<Engine>,
    pub forge: Arc<InMemoryForge>,
    pub cast: Cast,
    pub hands: Hands,
    /// Whether its sessions and commands run in the box of this machine, and not in one that
    /// somebody else keeps.
    is_boxed: bool,
    drive: Option<(RunId, JoinHandle<Result<(), ProtocolError>>)>,
}

impl Project {
    pub fn with(workflows: &[(&str, &str)], script: Script) -> Self {
        let root = TempDir::new().unwrap();
        let repo = root.path().join(NAME);
        let tests = TESTS.replace("DATABASE", &root.path().join("database").to_string_lossy());
        let workflow = |(name, source): &(&str, &str)| {
            (
                format!(".yunta/workflows/{name}.yaml"),
                (*source).to_owned(),
            )
        };
        let files = [
            ("README.md", "# payments-api\n"),
            ("src/retry.rs", RETRY),
            ("src/attempt.rs", ATTEMPT),
            ("docs/webhooks.md", GUIDE),
            ("ci/test.sh", tests.as_str()),
            (".yunta/config.yaml", CONFIG),
        ]
        .map(|(path, text)| (path.to_owned(), text.to_owned()));
        for (path, text) in files.into_iter().chain(workflows.iter().map(workflow)) {
            let file = repo.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        }
        let git =
            HermeticGit::new(root.path().join("git"), &yunta_testkit::host::path_var()).unwrap();
        git.run(&repo, &["init", "-b", "main"]).unwrap();
        git.commit_all(&repo, "Retry webhooks").unwrap();

        let hands = Hands::new();
        let cast = Cast::new(script, hands.clone());
        let forge = Arc::new(InMemoryForge::new());
        let engine = open(&root, &forge, &cast, &hands, false);
        Self {
            root,
            engine,
            forge,
            cast,
            hands,
            is_boxed: false,
            drive: None,
        }
    }

    pub fn root(&self) -> PathBuf {
        self.root.path().to_owned()
    }

    /// The project had this file before any run.
    pub fn has_file(&self, path: &str, text: &str) {
        self.commits(&format!("../{path}"), text);
    }

    pub fn works_in_the_box(&mut self) {
        self.is_boxed = true;
        self.restarts();
    }

    pub fn has_workflow(&self, name: &str, source: &str) {
        self.commits(&format!("workflows/{name}.yaml"), source);
    }

    pub fn limits_visits(&self, visits: u32) {
        let limits = format!("limits: {{ visits: {visits} }}\n");
        self.commits("config.yaml", &(CONFIG.to_owned() + &limits));
    }

    /// What the project says of a file outside a plan, and the organization over it: a line of
    /// each configuration, in the place of what [`CONFIG`] says.
    pub fn says_outside_plan(&mut self, project: &str, organization: Option<&str>) {
        let had = "permissions: { outside_plan: ask }";
        self.commits("config.yaml", &CONFIG.replacen(had, project, 1));
        if let Some(line) = organization {
            let config = self.root.path().join("data/org-config.yaml");
            std::fs::write(config, format!("version: 1\n{line}\n")).unwrap();
        }
        self.restarts();
    }

    /// One run works at a time in this project.
    pub fn runs_one_at_a_time(&mut self) {
        let config = CONFIG.to_owned() + "limits: { parallel_runs: 1 }\n";
        self.commits("config.yaml", &config);
        self.restarts();
    }

    /// The project has `script` pass over whatever a run delivers.
    pub fn guards_its_work(&self, script: &str) {
        let lint = format!("commands:\n  lint: {{ cmd: \"{script}\" }}\n");
        let config = CONFIG.replacen("commands:\n", &lint, 1);
        self.commits("config.yaml", &(config + "guards: [lint]\n"));
    }

    /// `builder` goes on with the model of `reviewer-alt` when its own cannot.
    pub fn builder_falls_back(&self) {
        self.builder_is("{ provider: claude, model: opus, fallback: [reviewer-alt] }");
    }

    pub fn builder_runs_sonnet(&self) {
        self.builder_is("{ provider: claude, model: sonnet }");
    }

    fn builder_is(&self, agent_profile: &str) {
        let had = "builder: { provider: claude, model: opus }";
        let config = CONFIG.replacen(had, &format!("builder: {agent_profile}"), 1);
        self.commits("config.yaml", &config);
    }

    fn commits(&self, file: &str, text: &str) {
        let repo = self.root.path().join(NAME);
        let file = repo.join(".yunta").join(file);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
        self.git()
            .commit_all(&repo, "Change how Yunta works here")
            .unwrap();
    }

    fn git(&self) -> HermeticGit {
        let path = yunta_testkit::host::path_var();
        HermeticGit::new(self.root.path().join("git"), &path).unwrap()
    }

    /// Every file of the project as a commit has it.
    pub fn files_at(&self, commit: &str) -> Vec<String> {
        let listed = self.asks_git(&["ls-tree", "-r", "--name-only", commit]);
        listed.lines().map(str::to_owned).collect()
    }

    /// The text of a file as a commit has it.
    pub fn text_at(&self, commit: &str, file: &str) -> String {
        self.asks_git(&["show", &format!("{commit}:{file}")])
    }

    pub fn parent_of(&self, commit: &str) -> String {
        let parent = self.asks_git(&["rev-parse", &format!("{commit}^")]);
        parent.trim().to_owned()
    }

    /// Whether somebody committed `file`, on the branch of a run or on a tree beside it.
    pub fn has_a_commit_of(&self, file: &str) -> bool {
        let commits = self.asks_git(&["rev-list", "--all", "--reflog", "--", file]);
        !commits.is_empty()
    }

    /// Git keeps `main` alone, as after somebody cleans the project.
    pub fn forgets_its_branches(&self) {
        let trees = self.asks_git(&["worktree", "list", "--porcelain"]);
        let trees = trees
            .lines()
            .filter_map(|line| line.strip_prefix("worktree "));
        for tree in trees.skip(1) {
            self.asks_git(&["worktree", "remove", "--force", tree]);
        }
        let refs = self.asks_git(&["for-each-ref", "--format=%(refname)"]);
        for name in refs.lines().filter(|name| *name != "refs/heads/main") {
            self.asks_git(&["update-ref", "-d", name]);
        }
        self.asks_git(&["reflog", "expire", "--expire=now", "--all"]);
        self.asks_git(&["gc", "--prune=now", "--quiet"]);
    }

    pub fn has_commit(&self, commit: &str) -> bool {
        let repo = self.root.path().join(NAME);
        let asks = ["cat-file", "-e", &format!("{commit}^{{commit}}")];
        self.git().run(&repo, &asks).is_ok()
    }

    fn asks_git(&self, question: &[&str]) -> String {
        let repo = self.root.path().join(NAME);
        self.git().run(&repo, question).unwrap().stdout
    }

    /// Gives the project a check that waits for the test, and hands the test what it waits for.
    ///
    /// `sh ci/lands.sh` passes in a tree that has the second file and not the first, which is where
    /// the step that writes it works. In one that has both it stays until the test says a word.
    pub fn has_a_check_that_waits(&self) -> Word {
        let (pipe, open) = (self.root.path().join("word"), self.root.path().join("open"));
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.unwrap().success());
        let lands = format!(
            "#!/bin/sh
grep -q done src/b.txt || exit 1
[ -f src/a.txt ] || exit 0
[ -f \"{open}\" ] && exit 0
read -r word < \"{pipe}\"
[ \"$word\" = yes ]
",
            open = open.display(),
            pipe = pipe.display()
        );
        self.has_file("ci/lands.sh", &lands);
        Word { pipe, open }
    }

    /// Ana's machine keeps `secret`, which a run may use and nobody may read.
    pub fn keeps_a_secret(&mut self, secret: &str) {
        let person = self.root.path().join("person");
        let file = self.root.path().join("token");
        std::fs::create_dir_all(&person).unwrap();
        std::fs::write(&file, secret).unwrap();
        let config = format!(
            "version: 1\nsecrets: {{ TOKEN: {{ file: \"{}\" }} }}\n",
            file.display()
        );
        std::fs::write(person.join("config.yaml"), config).unwrap();
        self.restarts();
    }

    pub fn starts_the_database(&self) {
        std::fs::write(self.root.path().join("database"), "").unwrap();
    }

    pub async fn starts(&mut self, workflow: &str, request: Option<&str>) -> RunId {
        self.starts_with(RunStartParams {
            follows: None,
            run: asks(workflow, request),
            return_after_commit: false,
        })
        .await
    }

    pub async fn starts_with(&mut self, params: RunStartParams) -> RunId {
        let admitted = self
            .engine
            .admit_run_for_project_scoped(&params, Some(NAME), ana(), true, None, |_| {
                std::future::ready(Ok(()))
            })
            .await
            .unwrap();
        let run = match admitted {
            Admission::Created(run) => run,
            Admission::AlreadyStarted(run) => run.id,
        };
        self.goes_on(&run);
        run
    }

    pub fn goes_on(&mut self, run: &RunId) {
        let (engine, of) = (Arc::clone(&self.engine), run.clone());
        let drive = tokio::spawn(async move { engine.drive_run(&of, ana()).await });
        self.drive = Some((run.clone(), drive));
    }

    /// A run of many steps takes as long as the machine gives it, so the wait is over when its log
    /// stays as it is and not when the run is long.
    pub async fn settles(&mut self) {
        let Some((run, mut drive)) = self.drive.take() else {
            return;
        };
        let mut written = 0;
        loop {
            if let Ok(ended) = tokio::time::timeout(PATIENCE, &mut drive).await {
                return ended.unwrap().unwrap();
            }
            let log = self.engine.events_for_run(&run).unwrap();
            assert!(log.len() > written, "it stopped after {:?}", log.last());
            written = log.len();
        }
    }

    /// The same, or until `else_` happens. The drive is let go of then.
    pub async fn settles_unless(&mut self, else_: impl std::future::Future<Output = ()>) {
        if let Some((_, drive)) = self.drive.take() {
            within(async {
                tokio::select! {
                    // One that died says so by `else_`.
                    ended = drive => drop(ended),
                    () = else_ => {}
                }
            })
            .await;
        }
    }

    /// The daemon goes on with a run that another one left.
    pub fn comes_back(&mut self, run: &RunId) {
        let (engine, of) = (Arc::clone(&self.engine), run.clone());
        let drive =
            tokio::spawn(async move { engine.resume_interrupted_run(&of, Actor::engine()).await });
        self.drive = Some((run.clone(), drive));
    }

    pub async fn runs(&mut self, workflow: &str, request: Option<&str>) -> RunId {
        let run = self.starts(workflow, request).await;
        self.settles().await;
        run
    }

    pub async fn is_there(&self, name: &'static str) {
        within(self.cast.is_there(name)).await;
    }

    /// Runs the workflow whose two agents ask at once, and leaves both questions open. Each
    /// agent is at work before either of them asks, and the first of the two asks first.
    pub async fn two_agents_ask(&mut self) -> RunId {
        self.cast.hold("reader");
        self.cast.hold("limit");
        let run = self
            .starts("table", Some(crate::stories::SMALL_REQUEST))
            .await;
        self.is_there("reader").await;
        self.is_there("limit").await;
        self.cast.let_go("reader");
        self.somebody_asks(&run).await;
        self.cast.let_go("limit");
        self.settles().await;
        run
    }

    pub async fn somebody_asks(&self, run: &RunId) {
        within(async {
            while self.view(run).decisions.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await;
    }

    /// Waits until `task` is on the branch of the run. Two that end at once land in either order.
    pub async fn lands(&self, run: &RunId, task: &str) {
        let has_landed = |body: &EventBody| matches!(body, EventBody::TaskClosed { task: of, .. } if of.as_str() == task);
        within(async {
            while !(self.engine.events_for_run(run).unwrap().iter())
                .any(|event| has_landed(&event.body))
            {
                tokio::task::yield_now().await;
            }
        })
        .await;
    }

    pub fn open(&self, run: &RunId) -> OpenDecision {
        let events = self.engine.events_for_run(run).unwrap();
        let state = events.iter().fold(
            yunta_domain::fold::RunState::default(),
            yunta_domain::fold::fold,
        );
        let mut open: Vec<_> = state.open_decisions.into_values().collect();
        open.sort_by_key(|open| open.opened_at_seq);
        open.into_iter().next().expect("an open decision")
    }

    /// Answers the first open decision after a minute, and leaves the run going.
    pub async fn answers(&mut self, run: &RunId, option: &str) {
        self.answers_with(run, option, |_| {}).await;
    }

    pub async fn answers_with(
        &mut self,
        run: &RunId,
        option: &str,
        and: impl FnOnce(&mut DecisionResolveParams),
    ) {
        self.settles().await;
        self.hands.pass(60);
        self.signs(run, option, and);
        self.goes_on(run);
    }

    /// Answers the first open decision, whatever else goes on in the run.
    pub fn signs(&self, run: &RunId, option: &str, and: impl FnOnce(&mut DecisionResolveParams)) {
        self.signs_as(run, option, ana(), and);
    }

    /// Answers it as somebody else.
    pub fn signs_as(
        &self,
        run: &RunId,
        option: &str,
        actor: Actor,
        and: impl FnOnce(&mut DecisionResolveParams),
    ) {
        self.sends(run, &self.open(run).decision, option, actor, and)
            .unwrap();
    }

    /// Why an answer to the first open decision is refused.
    pub fn is_refused(
        &self,
        run: &RunId,
        option: &str,
        and: impl FnOnce(&mut DecisionResolveParams),
    ) -> ProtocolError {
        self.sends(run, &self.open(run).decision, option, ana(), and)
            .unwrap_err()
    }

    /// Sends an answer to this decision, open or not.
    pub fn sends(
        &self,
        run: &RunId,
        decision: &DecisionId,
        option: &str,
        actor: Actor,
        and: impl FnOnce(&mut DecisionResolveParams),
    ) -> Result<(), ProtocolError> {
        let mut answer = answer_to(run, decision, option);
        and(&mut answer);
        let request = DecisionSubmission::scoped(answer);
        let sent = self.engine.commit_decision(&request, actor, &[], false);
        sent.map(|_| ())
    }

    pub async fn writes(&self, run: &RunId, text: &str, interrupts: bool) {
        let said = SessionMessageParams {
            run_id: run.clone(),
            session_id: None,
            message: Some(text.to_owned()),
            idempotency_key: None,
        };
        self.engine
            .steer_session(&said, interrupts, ana())
            .await
            .unwrap();
    }

    pub fn restarts(&mut self) {
        if let Some((_, drive)) = self.drive.take() {
            drive.abort();
        }
        self.engine = open(
            &self.root,
            &self.forge,
            &self.cast,
            &self.hands,
            self.is_boxed,
        );
    }

    pub fn view(&self, run: &RunId) -> RunView {
        self.engine.get_run(run).unwrap()
    }

    /// The run as Ana reads it, who may do everything in it.
    pub fn thread(&self, run: &RunId) -> RunThread {
        self.read(run, "ana", true)
    }

    /// The run as `name` reads it, who may do everything in it or nothing.
    pub fn read(&self, run: &RunId, name: &str, may: bool) -> RunThread {
        let thread = self.engine.run_thread(run, &reader(name, may)).unwrap();
        let view = self.view(run);
        tell_each_task_alike(&thread, &view);
        count_the_visits_alike(&thread, &view);
        say_alike_what_is_judged(&thread, &view);
        thread
    }
}

/// The thread and `run.get` say the same of each step of the plan in force, in every story told
/// here: a screen paints one of them beside the other.
fn tell_each_task_alike(thread: &RunThread, view: &RunView) {
    let in_force = thread.every_row().rev().find_map(|row| match &row.body {
        ThreadEntryBody::Plan { card, .. } if card.standing != PlanStanding::Replaced => Some(card),
        _ => None,
    });
    for told in in_force.into_iter().flat_map(|card| card.steps()) {
        let seen = view
            .tasks
            .iter()
            .find(|seen| seen.id == told.step.id.as_str());
        if let Some(seen) = seen {
            assert_eq!(told.state, seen.state, "of the step {}", told.step.id);
        }
    }
}

/// The same of the visits to each step, which the record lists, the rail counts and `run.get`
/// numbers.
fn count_the_visits_alike(thread: &RunThread, view: &RunView) {
    for node in &view.route.nodes {
        let visited = thread.visits.iter().find(|visited| match &visited.target {
            VisitTarget::Step { node: at } | VisitTarget::Check { node: at } => *at == node.path,
            VisitTarget::Task { .. } | VisitTarget::Checks { .. } => false,
        });
        let listed = visited.map_or(0, |visited| visited.visits.len());
        assert_eq!(listed, node.visits as usize, "visits to {}", node.path);
        let sign = visited.and_then(|visited| visited.sign.as_ref());
        assert_eq!(sign, node.sign.as_ref(), "of {}", node.path);
        let mut stops = view.route.stops.iter();
        if let Some(stop) = stops.find(|stop| stop.node.as_ref() == Some(&node.path)) {
            assert_eq!(stop.sign, node.sign, "on the rail, of {}", node.path);
        }
    }
}

/// While the checks of a delivery run, each of them that is a stop of the rail runs there, and when
/// they ask, a stop does.
fn say_alike_what_is_judged(thread: &RunThread, view: &RunView) {
    let stands = |node: &NodePath| {
        let mut stops = view.route.stops.iter();
        let stop = stops.find(|stop| stop.node.as_ref() == Some(node));
        stop.map(|stop| stop.standing)
    };
    for row in thread.every_row() {
        match &row.body {
            ThreadEntryBody::Checks {
                state: ChecksState::Running,
                nodes,
                ..
            } => {
                let mut stops = nodes.iter().filter_map(stands);
                let run = stops.all(|standing| standing == StepStanding::Running);
                assert!(run, "{:#?}", view.route.stops);
            }
            ThreadEntryBody::Checks {
                state: ChecksState::Asking,
                ..
            } => {
                let on = DecisionKind::Failure;
                let mut stops = view.route.stops.iter();
                let asks = stops.any(|stop| stop.standing == StepStanding::Waiting { on });
                assert!(asks, "{:#?}", view.route.stops);
            }
            _ => {}
        }
    }
}

/// What the check of [`Project::has_a_check_that_waits`] waits for.
pub struct Word {
    pipe: PathBuf,
    open: PathBuf,
}

impl Word {
    /// Waits until the check asks for its word, and leaves it waiting.
    pub async fn is_asked(&self) -> Asked {
        let (tells, told) = tokio::sync::oneshot::channel();
        let pipe = self.pipe.clone();
        // A pipe opens for whoever writes once somebody reads.
        std::thread::spawn(move || {
            let opened = std::fs::OpenOptions::new().write(true).open(pipe);
            // The test can be over by then.
            let _ = tells.send(opened);
        });
        Asked {
            pipe: within(told).await.unwrap().unwrap(),
            open: self.open.clone(),
        }
    }
}

pub struct Asked {
    pipe: std::fs::File,
    open: PathBuf,
}

impl Asked {
    /// Passes the check, now and from here on.
    pub fn passes(mut self) {
        std::fs::write(&self.open, "").unwrap();
        std::io::Write::write_all(&mut self.pipe, b"yes\n").unwrap();
    }

    /// Fails the check, and lets it pass from here on.
    pub fn fails_this_once(mut self) {
        std::fs::write(&self.open, "").unwrap();
        std::io::Write::write_all(&mut self.pipe, b"no\n").unwrap();
    }
}

/// `name`, who may do everything in a run or nothing.
pub fn reader(name: &str, may: bool) -> RunReader {
    RunReader {
        actor: name.to_owned(),
        names: BTreeSet::from([name.to_owned()]),
        may_answer: may,
        may_message: may,
        may_start: may,
        ..RunReader::default()
    }
}

fn open(
    root: &TempDir,
    forge: &Arc<InMemoryForge>,
    cast: &Cast,
    hands: &Hands,
    is_boxed: bool,
) -> Arc<Engine> {
    let clock = hands.clone();
    let engine = Engine::open(
        root.path().join(NAME),
        root.path().join("person"),
        root.path().join("data"),
        Arc::clone(forge) as Arc<dyn ForgePort>,
        Arc::new(move || clock.now()),
        !is_boxed,
        yunta_testkit::host::host_paths(root.path().join("home")),
    )
    .unwrap();
    engine.set_time_zone(jiff::tz::TimeZone::UTC);
    let agents = cast.clone();
    engine.set_provider_factory(Arc::new(move |_| {
        Box::new(crate::cast::Actor(agents.clone()))
    }));
    lists_its_models(&engine);
    let hears = cast.clone();
    engine.set_voice_sink(Arc::new(move |frame| hears.hears(&frame)));
    Arc::new(engine)
}

pub fn answer_to(run: &RunId, decision: &DecisionId, option: &str) -> DecisionResolveParams {
    DecisionResolveParams {
        run_id: run.clone(),
        decision_id: decision.clone(),
        option: OptionId::parse(option).unwrap(),
        text: None,
        answers: Default::default(),
        notes: Vec::<PartNote>::new(),
        model: None,
        expected_revision: None,
        outside_plan: None,
    }
}

/// Claude Code says which versions it runs, so a run fixes one for each agent profile.
fn lists_its_models(engine: &Engine) {
    let versions = ["claude-opus-5-6", "claude-sonnet-5-6"].map(|id| ListedModel {
        id: id.to_owned(),
        efforts: Some(["low", "medium", "high"].map(str::to_owned).to_vec()),
        default_effort: Some("high".to_owned()),
        ..ListedModel::default()
    });
    let cli = Some(KnownCli::Claude);
    let offered = ProviderModels {
        cli,
        default_model: Some("claude-opus-5-6".to_owned()),
        models: models(cli, versions.to_vec()),
    };
    let claude = ProviderId::parse("claude").unwrap();
    engine.record_models(&HostConfig::default(), &claude, offered);
}

pub fn asks(workflow: &str, request: Option<&str>) -> RunRequest {
    RunRequest {
        workflow: workflow.into(),
        request: request.map(str::to_owned),
        project: Some(NAME.into()),
        ..RunRequest::default()
    }
}

/// Every entry as a person would read it out, which is how a test compares a thread. What a row
/// holds goes under it, with an indent.
pub fn lines(thread: &RunThread) -> Vec<String> {
    let with_inside = |entry| {
        let inside = ThreadEntry::inside(entry).iter();
        let inside = inside.map(|held| format!("  {}", line(held)));
        std::iter::once(line(entry)).chain(inside)
    };
    thread.entries.iter().flat_map(with_inside).collect()
}

pub fn line(entry: &ThreadEntry) -> String {
    match &entry.body {
        ThreadEntryBody::Request { text, by, follows } => {
            let follows = follows.as_ref().map_or("", |_| ", after another run");
            format!("{by} asked: {text}{follows}")
        }
        ThreadEntryBody::Step {
            label,
            by,
            state,
            summary,
            findings,
            sign,
            over,
            ..
        } => {
            let by = by
                .as_ref()
                .map_or_else(String::new, |by| format!(" ({by})"));
            let found: String = findings
                .iter()
                .map(|found| format!(" [{}]", found.summary))
                .collect();
            let visits = visits(sign.as_ref(), *over);
            format!("{label}{by}{visits} {}: {summary}{found}", stands(state))
        }
        ThreadEntryBody::Message {
            to,
            by,
            text,
            interrupts,
            ..
        } => {
            let how = if *interrupts { "stopped" } else { "wrote to" };
            format!("{by} {how} {to}: {text}")
        }
        ThreadEntryBody::Plan { card, .. } => {
            let says = card.says.iter().map(|says| format!(", {says}"));
            let steps = card.steps();
            let steps = steps.map(|line| format!("; {} {}", line.step.id, stands(&line.state)));
            let outcomes = card.blocks.iter().filter_map(|block| match &block.body {
                PlanBlockBody::Outcomes { rows, .. } => Some(rows),
                _ => None,
            });
            let outcomes = outcomes.flatten();
            let checked = outcomes.map(|row| format!("; {}: {}", row.what, row.checked));
            let rest: String = says.chain(steps).chain(checked).collect();
            format!("{}{rest}", card.title)
        }
        ThreadEntryBody::Checks {
            label,
            state,
            passed,
            failed,
            failures,
            sign,
            over,
            ..
        } => {
            let failures: String = failures
                .iter()
                .map(|failed| format!("; {}", failed.name))
                .collect();
            let visits = visits(sign.as_ref(), *over);
            format!(
                "{label}{visits} {}: {passed} passed, {failed} failed{failures}",
                stands(state)
            )
        }
        ThreadEntryBody::Decision {
            decision_kind,
            question,
            detail,
            caution,
            state,
            ..
        } => {
            let look = caution
                .as_ref()
                .map_or_else(String::new, |caution| format!(" Look first: {caution}"));
            let state = match state {
                DecisionState::Open { on, deadline } => {
                    assert_eq!(on, decision_kind);
                    let takes = deadline.as_ref().map(|deadline| deadline.takes.as_ref());
                    match takes {
                        None => "open".to_owned(),
                        Some(Some(takes)) => format!("open, then {takes}"),
                        Some(None) => "open until a time".to_owned(),
                    }
                }
                DecisionState::Closed => "nobody answered".to_owned(),
                DecisionState::Answered {
                    answer,
                    by,
                    text,
                    notes,
                } => {
                    let text = text
                        .as_ref()
                        .map_or_else(String::new, |text| format!(" \"{text}\""));
                    let notes = notes
                        .iter()
                        .map(|note| format!(" [{}: {}]", note.place, note.text));
                    let notes: String = notes.collect();
                    format!("{answer}, {by}{text}{notes}")
                }
            };
            format!("{question} | {detail}{look} | {state}")
        }
        ThreadEntryBody::Changes { files, .. } => {
            let files: Vec<&str> = files.iter().map(|file| file.path.as_str()).collect();
            format!("changed {}", files.join(", "))
        }
        ThreadEntryBody::Fact { text, mark } => match mark {
            Some(mark) => format!("{}: {text}", mark.word()),
            None => text.clone(),
        },
        ThreadEntryBody::Outcome {
            headline,
            decisions_by_reader,
            pull_request,
            ..
        } => {
            let pull_request = pull_request.as_ref().map_or_else(String::new, |known| {
                format!(", pull request #{} {}", known.number, known.state)
            });
            format!("{headline}, {decisions_by_reader} answers of the reader{pull_request}")
        }
        ThreadEntryBody::FollowedBy { run } => format!("followed by {}", run.short_id()),
    }
}

pub fn steps(card: &PlanCard) -> &StepsView {
    let mut blocks = card.blocks.iter();
    let steps = blocks.find_map(|block| match &block.body {
        PlanBlockBody::Steps(steps) => Some(steps),
        _ => None,
    });
    steps.expect("the steps")
}

/// The word of a state, and whether its sign says that a person must answer.
fn stands(state: &impl Marked) -> String {
    match state.mark() {
        Mark::FailedNeedsYou => "failed and asks".to_owned(),
        mark => mark.word().to_owned(),
    }
}

fn visits(sign: Option<&VisitsSign>, is_over: bool) -> String {
    let sign = sign.map(|sign| format!(" [{}]", sign.sentence()));
    let over = is_over.then(|| " (over)".to_owned());
    [sign, over].into_iter().flatten().collect()
}

/// The entries the thread tells the run by, each id once.
pub fn ids(thread: &RunThread) -> Vec<&str> {
    let ids: Vec<&str> = thread.every_row().map(|entry| entry.id.as_str()).collect();
    let once: BTreeSet<&str> = ids.iter().copied().collect();
    assert_eq!(
        once.len(),
        ids.len(),
        "two entries have the same id: {ids:?}"
    );
    ids
}

pub fn takes(thread: &RunThread) -> Vec<String> {
    thread
        .addressees
        .iter()
        .map(|takes| {
            let note = takes
                .note
                .as_ref()
                .map_or_else(String::new, |note| format!(" ({note})"));
            format!("{}: {}{note}", takes.label, takes.prompt)
        })
        .collect()
}

#[track_caller]
pub fn within<T>(
    future: impl std::future::Future<Output = T>,
) -> impl std::future::Future<Output = T> {
    let caller = std::panic::Location::caller();
    async move {
        tokio::time::timeout(PATIENCE, future)
            .await
            .unwrap_or_else(|_| panic!("still waiting at {caller}"))
    }
}
