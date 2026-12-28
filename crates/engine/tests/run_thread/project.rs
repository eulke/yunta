//! The project every test here runs in: a small service that retries its webhooks, its engine,
//! its forge, and the agents of [`crate::cast`].

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tempfile::TempDir;
use tokio::task::JoinHandle;
use yunta_domain::config::{HostConfig, KnownCli};
use yunta_domain::event::{Actor, CriterionPhase, EventBody, Surface};
use yunta_domain::fold::OpenDecision;
use yunta_domain::id::{OptionId, ProviderId, RunId};
use yunta_domain::model::{models, ListedModel, ProviderModels};
use yunta_domain::plan::card::{PlanBlockBody, PlanCard, StepRow, StepsView};
use yunta_engine::engine::{Admission, Engine};
use yunta_engine::thread::RunReader;
use yunta_forge::port::{ForgePort, InMemoryForge};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{
    DecisionResolveParams, PartNote, RunRequest, RunStartParams, SessionMessageParams,
};
use yunta_protocol::thread::{DecisionState, RunThread, ThreadEntry, ThreadEntryBody};
use yunta_protocol::views::RunView;
use yunta_workspace::git::HermeticGit;

use crate::cast::{Cast, Hands, Script};

/// Reached only by a broken test.
const PATIENCE: Duration = Duration::from_secs(60);

const NAME: &str = "payments-api";

const CONFIG: &str = "version: 1
project: { base: main }
runners:
  builder: { provider: claude, model: opus }
  reviewer: { provider: claude, model: opus }
  reviewer-alt: { provider: claude, model: sonnet }
commands:
  test: { cmd: \"sh ci/test.sh\" }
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
    drive: Option<JoinHandle<Result<(), ProtocolError>>>,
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
        let engine = open(&root, &forge, &cast, &hands);
        Self {
            root,
            engine,
            forge,
            cast,
            hands,
            drive: None,
        }
    }

    pub fn root(&self) -> PathBuf {
        self.root.path().to_owned()
    }

    pub fn has_workflow(&self, name: &str, source: &str) {
        self.commits(&format!("workflows/{name}.yaml"), source);
    }

    pub fn limits_visits(&self, visits: u32) {
        let limits = format!("limits: {{ visits: {visits} }}\n");
        self.commits("config.yaml", &(CONFIG.to_owned() + &limits));
    }

    /// `builder` goes on with the model of `reviewer-alt` when its own cannot.
    pub fn builder_falls_back(&self) {
        self.builder_is("{ provider: claude, model: opus, fallback: [reviewer-alt] }");
    }

    pub fn builder_runs_sonnet(&self) {
        self.builder_is("{ provider: claude, model: sonnet }");
    }

    fn builder_is(&self, runner: &str) {
        let had = "builder: { provider: claude, model: opus }";
        let config = CONFIG.replacen(had, &format!("builder: {runner}"), 1);
        self.commits("config.yaml", &config);
    }

    fn commits(&self, file: &str, text: &str) {
        let repo = self.root.path().join(NAME);
        std::fs::write(repo.join(".yunta").join(file), text).unwrap();
        let path = yunta_testkit::host::path_var();
        let git = HermeticGit::new(self.root.path().join("git"), &path).unwrap();
        git.commit_all(&repo, "Change how Yunta works here")
            .unwrap();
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
        let (engine, run) = (Arc::clone(&self.engine), run.clone());
        self.drive = Some(tokio::spawn(
            async move { engine.drive_run(&run, ana()).await },
        ));
    }

    pub async fn settles(&mut self) {
        if let Some(drive) = self.drive.take() {
            within(drive).await.unwrap().unwrap();
        }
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

    /// Waits until the engine ran the checks of `task` over the work of its agent, which is the
    /// last thing it does with a task while others of the plan are still at work.
    pub async fn is_checked(&self, run: &RunId, task: &str) {
        let is_checked = |body: &EventBody| match body {
            EventBody::CriteriaJudged {
                task: Some(of),
                results,
                ..
            } => {
                let mut phases = results.iter().map(|result| result.phase);
                of.as_str() == task && phases.any(|phase| phase == CriterionPhase::Head)
            }
            _ => false,
        };
        within(async {
            while !(self.engine.events_for_run(run).unwrap().iter())
                .any(|event| is_checked(&event.body))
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
        let mut answer = DecisionResolveParams {
            run_id: run.clone(),
            decision_id: self.open(run).decision,
            option: OptionId::parse(option).unwrap(),
            text: None,
            answers: Default::default(),
            notes: Vec::<PartNote>::new(),
            model: None,
            delegated_actor: None,
            expected_revision: None,
        };
        and(&mut answer);
        let request = yunta_protocol::methods::DecisionSubmission::scoped(answer);
        self.engine
            .commit_decision(&request, actor, &[], None, false)
            .unwrap();
    }

    pub async fn writes(&self, run: &RunId, text: &str, interrupts: bool) {
        let said = SessionMessageParams {
            run_id: run.clone(),
            session_id: None,
            message: Some(text.to_owned()),
            idempotency_key: None,
            delegated_actor: None,
        };
        self.engine
            .steer_session(&said, interrupts, ana())
            .await
            .unwrap();
    }

    pub fn restarts(&mut self) {
        if let Some(drive) = self.drive.take() {
            drive.abort();
        }
        self.engine = open(&self.root, &self.forge, &self.cast, &self.hands);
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
        self.engine.run_thread(run, &reader(name, may)).unwrap()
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

fn open(root: &TempDir, forge: &Arc<InMemoryForge>, cast: &Cast, hands: &Hands) -> Arc<Engine> {
    let clock = hands.clone();
    let engine = Engine::open(
        root.path().join(NAME),
        root.path().join("person"),
        root.path().join("data"),
        Arc::clone(forge) as Arc<dyn ForgePort>,
        Arc::new(move || clock.now()),
        true,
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

/// Claude Code says which versions it runs, so a run fixes one for each runner.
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

/// Every entry as a person would read it out, which is how a test compares a thread.
pub fn lines(thread: &RunThread) -> Vec<String> {
    thread.entries.iter().map(line).collect()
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
            ..
        } => {
            let by = by
                .as_ref()
                .map_or_else(String::new, |by| format!(" ({by})"));
            let found: String = findings
                .iter()
                .map(|found| format!(" [{}]", found.summary))
                .collect();
            format!("{label}{by} {}: {summary}{found}", word(state))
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
            let steps = steps(card).rows.iter().filter_map(|row| match row {
                StepRow::Step(line) => Some(format!("; {} {}", line.step.id, word(&line.state))),
                _ => None,
            });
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
            attempt,
            failures,
            ..
        } => {
            let failures: String = failures
                .iter()
                .map(|failed| format!("; {}", failed.name))
                .collect();
            format!(
                "{label} {}, try {attempt}: {passed} passed, {failed} failed{failures}",
                word(state)
            )
        }
        ThreadEntryBody::Decision {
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
                DecisionState::Open { deadline: None } => "open".to_owned(),
                DecisionState::Open {
                    deadline: Some(deadline),
                } => match &deadline.takes {
                    Some(takes) => format!("open, then {takes}"),
                    None => "open until a time".to_owned(),
                },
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
        ThreadEntryBody::Fact { text, tone } => format!("{}: {text}", word(tone)),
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

fn word(state: &impl serde::Serialize) -> String {
    serde_json::to_value(state)
        .unwrap()
        .as_str()
        .unwrap()
        .to_owned()
}

/// The entries the thread tells the run by, each id once.
pub fn ids(thread: &RunThread) -> Vec<&str> {
    let ids: Vec<&str> = thread
        .entries
        .iter()
        .map(|entry| entry.id.as_str())
        .collect();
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
