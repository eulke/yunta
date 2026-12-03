//! `Bench` — the canonical run harness. It drives the real engine against
//! the mock adapter from a `(workflow, fixture)` pair, so an end-to-end run
//! is one call and every test observes the same production recipe:
//! `build_manifest` → `create_run` → `execute_run`, all derived from the
//! event log.
//!
//! The world a run happens in is stated here; [`driving`] creates the
//! run and wakes it, [`answering`] answers what it is parked on,
//! [`promoting`] creates the successor a promotion asks for, and
//! [`reading`] answers what it left behind.

mod answering;
mod driving;
mod promoting;
mod reading;

pub use driving::no_secrets;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use tempfile::TempDir;
use yunta_adapters::MockDriver;
use yunta_core::port::{ProviderRuntime, RunObserver};
use yunta_core::{Capabilities, Clock, ProviderId, RunAdapter, RunId};
use yunta_engine::BirthArtifact;
use yunta_storage::Storage;
use yunta_testkit_core::{FixedClock, SeqIdSource};

/// The `runners:` config every mock-backed run resolves against — one
/// `planner` and one `executor`, both bound to the mock adapter.
pub const MOCK_CONFIG: &str = "\
runners:
  planner:
    - { provider: mock, model: mock-model }
  executor:
    - { provider: mock, model: mock-model }
";

/// A single run's world: a fresh temp repo, its runs root, and an open
/// event store. Everything a run needs is derived from this.
pub struct Bench {
    /// The tree this bench owns — absent in a bench that shares
    /// another's world, which outlives neither it nor the tree.
    _root: Option<TempDir>,
    /// Where the event store lives, so a second bench in this world
    /// opens the same one.
    db: std::path::PathBuf,
    /// The checkout a run's nodes execute against.
    pub worktree: std::path::PathBuf,
    /// The directory run directories are created under.
    pub runs_root: std::path::PathBuf,
    /// The event store the run appends to.
    pub storage: Storage,
    /// The id of the run this bench creates.
    pub run_id: RunId,
    ids: Arc<dyn yunta_core::IdSource>,
    clock: Arc<dyn Clock>,
    forge: Option<Arc<dyn yunta_core::port::Forge>>,
    /// What stops everything this bench spawns. It exists from the
    /// start — a run always has an owner — and `with_cancel` replaces
    /// it with one the test can trip.
    cancel: tokio_util::sync::CancellationToken,
    mode: yunta_core::ModeName,
    /// The adapter the run is started on (`yunta run --adapter`), which
    /// the run's manifest carries.
    adapter: Option<RunAdapter>,
    /// What the invocation hands the workflow's `inputs:`.
    inputs: HashMap<yunta_core::InputName, String>,
    /// Where a `prompt: { file: … }` resolves from and where a pack's
    /// provenance is read — the worktree unless a test names a pack.
    workflow_dir: Option<std::path::PathBuf>,
    ambient: Option<yunta_core::Env>,
    observer: Option<Arc<dyn RunObserver>>,
    /// What the run is born holding — a document its `inputs:` named,
    /// or what another run hands over.
    birth: Vec<BirthArtifact>,
    /// Whether the run works in a checkout of the project's pool, as a
    /// run `yunta run` starts does, rather than in the bench's worktree.
    pooled: bool,
    /// What the last run left behind. A bench answers about the run it
    /// drove, and wakes it again, without the test carrying any of it:
    /// one reading, taken under one lock, so two answers can never come
    /// from two different runs.
    driven: std::sync::Mutex<Option<Driven>>,
    /// What every mock this bench creates answers with, when a test narrows
    /// it; `None` keeps the mock driver defaults.
    capabilities: Option<Capabilities>,
}

impl Drop for Bench {
    /// A process group a run's registry names when the bench ends is
    /// one the engine could not stop. The run owns it, so the bench that
    /// owns the tree kills it here, and no test leaves a process running.
    fn drop(&mut self) {
        if self._root.is_none() {
            return;
        }
        let Ok(runs) = std::fs::read_dir(&self.runs_root) else {
            return;
        };
        for run in runs.flatten() {
            let yunta_engine::Registry::Read(registry) = yunta_engine::read_registry(&run.path())
            else {
                continue;
            };
            for group in yunta_engine::running_groups(&registry.doc.process_groups) {
                // best-effort: a group that ends between the read and the kill has nothing left to stop
                crate::child::force_kill_process_group(group).ok();
            }
        }
    }
}

/// The run a bench created, as its next wake needs it.
pub(super) struct Driven {
    manifest: yunta_core::Manifest,
    run_dir: std::path::PathBuf,
    /// The checkout the run works in.
    tree: std::path::PathBuf,
    adapters: HashMap<ProviderId, Arc<dyn ProviderRuntime>>,
    /// The adapter the run used, so a test can ask what each session was
    /// actually handed.
    mock: Arc<MockDriver>,
}

impl Default for Bench {
    fn default() -> Self {
        Self::new()
    }
}

impl Bench {
    /// A bench whose run is `run-<pid>-<n>`, an id no other bench holds while it lives,
    /// in this process or another. Where the scratch path is too long for a socket's
    /// address, the engine puts the run's socket at `/tmp/yunta-<uid>/<run id>.sock`, a
    /// directory every process of the user shares, so two test processes that each hand
    /// the engine one fixed id remove and replace each other's socket. The id stays short
    /// so the scratch path still fits under a short temporary directory.
    pub fn new() -> Self {
        static MADE: AtomicU32 = AtomicU32::new(0);
        let n = MADE.fetch_add(1, Ordering::Relaxed);
        Self::with_run_id(&format!("run-{}-{n}", std::process::id()))
    }

    /// Runs `workflow_yaml` with runtimes built from `config_yaml`'s declared
    /// `providers:` via `yunta_adapters::build_runtime`, rather than
    /// substituting mocks.
    pub async fn run_with_providers(
        &self,
        workflow_yaml: &str,
        config_yaml: &str,
    ) -> yunta_engine::RunReport {
        self.create(workflow_yaml, "sessions: []\n", config_yaml)
            .await;
        let config = yunta_core::ConfigLayer::read(config_yaml).expect("parse config");
        let mut adapters = HashMap::new();
        for (id, provider_cfg) in config.providers.unwrap_or_default() {
            let runtime = yunta_adapters::build_runtime(id.clone(), &provider_cfg)
                .expect("build provider runtime");
            adapters.insert(id, runtime);
        }
        {
            let mut driven = self.driven.lock().expect("the bench's own lock");
            let driven = driven.as_mut().expect("a run to wake");
            driven.adapters = adapters;
        }
        self.wake().await
    }

    /// A bench whose run carries a caller-chosen id — for a test that reads
    /// or asserts on the id, or runs several benches side by side. Not for a
    /// test that reads the run's socket: a fixed id shares that socket with
    /// every other process that runs the same test, as [`Bench::new`] says.
    pub fn with_run_id(run_id: &str) -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let worktree = root.path().join("worktree");
        std::fs::create_dir_all(&worktree).expect("create worktree");
        crate::repo::init_repo(&worktree);
        let runs_root = root.path().join("runs");
        let db = root.path().join("yunta.db");
        let storage = Storage::open(&db).expect("open storage");
        Bench {
            _root: Some(root),
            db,
            worktree,
            runs_root,
            storage,
            run_id: RunId::from(run_id),
            ids: Arc::new(SeqIdSource::new("minted")),
            clock: Arc::new(FixedClock),
            forge: None,
            cancel: tokio_util::sync::CancellationToken::new(),
            mode: yunta_core::ModeName::default(),
            adapter: None,
            inputs: HashMap::new(),
            workflow_dir: None,
            ambient: None,
            observer: None,
            birth: Vec::new(),
            pooled: false,
            driven: std::sync::Mutex::new(None),
            capabilities: None,
        }
    }

    /// Where this bench's event store lives: what a project that reads the bench's runs
    /// names as its log.
    pub fn store_path(&self) -> &std::path::Path {
        &self.db
    }

    /// A second run in this bench's world: the same worktree, runs root
    /// and event store, under a run id of its own — what a run that
    /// hands something over to the next one needs, since both sides
    /// have to read one log.
    ///
    /// The tree belongs to the bench it was made from, which has to
    /// outlive this one.
    pub fn beside(&self, run_id: &str) -> Self {
        Bench {
            _root: None,
            db: self.db.clone(),
            worktree: self.worktree.clone(),
            runs_root: self.runs_root.clone(),
            storage: Storage::open(&self.db).expect("open storage"),
            run_id: RunId::from(run_id),
            ids: self.ids.clone(),
            clock: self.clock.clone(),
            forge: self.forge.clone(),
            cancel: self.cancel.clone(),
            mode: self.mode.clone(),
            adapter: self.adapter.clone(),
            inputs: self.inputs.clone(),
            workflow_dir: self.workflow_dir.clone(),
            ambient: self.ambient.clone(),
            observer: self.observer.clone(),
            birth: Vec::new(),
            pooled: self.pooled,
            driven: std::sync::Mutex::new(None),
            capabilities: self.capabilities,
        }
    }

    /// Stamps this bench's run with `clock` instead of the frozen
    /// default — for a test that asserts on the instants its events
    /// carry, or that needs two runs stamped apart.
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Mints the ids of the runs this one gives birth to from any source
    /// of ids — for a test about what a run does when the ids it is
    /// handed collide or run out.
    pub fn with_id_source(mut self, ids: Arc<dyn yunta_core::IdSource>) -> Self {
        self.ids = ids;
        self
    }

    /// Hands the workflow's `inputs:` what the invocation provides —
    /// a `yunta run -i name=value`, as the manifest freezes it.
    pub fn with_inputs(mut self, inputs: &[(&str, &str)]) -> Self {
        self.inputs = inputs
            .iter()
            .map(|(name, value)| ((*name).into(), (*value).to_string()))
            .collect();
        self
    }

    /// Starts the run on `adapter`, as `yunta run --provider` does: the
    /// manifest pins every runner to that adapter's candidates.
    pub fn with_adapter(mut self, adapter: &str) -> Self {
        self.adapter = Some(RunAdapter::Named(ProviderId::from(adapter)));
        self
    }

    /// Runs every fixture's mock as a narrower CLI: it answers with
    /// `capabilities` instead of its default capabilities.
    pub fn with_capabilities(mut self, capabilities: Capabilities) -> Self {
        self.capabilities = Some(capabilities);
        self
    }

    /// Freezes the workflow from `dir` rather than from the worktree —
    /// a pack's root, which is where its `prompt: { file: … }` and its
    /// provenance are read from.
    pub fn with_workflow_dir(mut self, dir: impl Into<std::path::PathBuf>) -> Self {
        self.workflow_dir = Some(dir.into());
        self
    }

    /// Layers `vars` onto every subprocess the run spawns — what puts a
    /// stub on `PATH` for a bash node without mutating this process.
    pub fn with_subprocess_vars(mut self, vars: Vec<(String, String)>) -> Self {
        self.ambient
            .get_or_insert_with(Default::default)
            .subprocess_vars = vars;
        self
    }

    /// Sets the ambient `$HOME` seen by runs created on this bench, without
    /// mutating the test process environment.
    pub fn with_home(mut self, home: impl Into<std::path::PathBuf>) -> Self {
        self.ambient.get_or_insert_with(Default::default).home = Some(home.into());
        self
    }

    /// Cancels the run when `cancel` fires — the token a `yunta cancel`
    /// from another process trips.
    pub fn with_cancel(mut self, cancel: tokio_util::sync::CancellationToken) -> Self {
        self.cancel = cancel;
        self
    }

    /// What the bench spawns outside a run — the git of a birth, the
    /// git a manifest freeze asks — is born under: this bench's token,
    /// its clock and whatever environment it injects.
    pub fn supervision(&self) -> yunta_engine::process::Supervision<'_> {
        yunta_engine::process::Supervision::outside_any_run(&self.cancel, self.clock.as_ref())
            .with_env(
                self.ambient
                    .as_ref()
                    .map(|ambient| ambient.subprocess_vars.as_slice())
                    .unwrap_or(&[]),
            )
    }

    /// Creates the run in `mode` — the subset of the graph a `yunta run
    /// --mode` drives, instead of the whole of it.
    pub fn in_mode(mut self, mode: &str) -> Self {
        self.mode = yunta_core::ModeName::from(mode);
        self
    }

    /// Puts `forge` behind every wake of this run — what an external
    /// gate publishes to and later reads its resolution from.
    ///
    /// The forge belongs to the bench's world rather than to one call
    /// because a gate spans wakes: the wake that publishes and the wake
    /// that finds the answer are separate processes reading one forge.
    pub fn with_forge(mut self, forge: Arc<dyn yunta_core::port::Forge>) -> Self {
        self.forge = Some(forge);
        self
    }

    /// The same world with no forge reachable from this machine: a wake
    /// here cannot publish a gate or poll one that a forge published, so
    /// each external gate falls back to the console.
    pub fn without_forge(mut self) -> Self {
        self.forge = None;
        self
    }

    /// Points the run's user state root at `root`, so a `knowledge:
    /// { layers: [user] }` source resolves `root/knowledge` — injected here
    /// rather than through a mutated `YUNTA_HOME`.
    pub fn with_user_state_root(mut self, root: impl Into<std::path::PathBuf>) -> Self {
        self.ambient = Some(yunta_core::Env {
            yunta_home: Some(root.into()),
            // A bench reads no user and no terminal variable of the machine
            // it runs on: its identity and its surface are the test's own.
            user: None,
            terminal: Default::default(),
            ..Default::default()
        });
        self
    }

    /// Has the run work in a checkout of the project's pool, taken on its
    /// own branch as `yunta run` takes it, and found again on a wake as
    /// `yunta resume` finds it.
    pub fn pooled(mut self) -> Self {
        self.pooled = true;
        self
    }

    /// Gives the run `artifacts` from birth — what a `type: document`
    /// input, a mount or a promotion hands a run before any of its nodes
    /// runs.
    pub fn born_holding(mut self, artifacts: Vec<BirthArtifact>) -> Self {
        self.birth = artifacts;
        self
    }

    /// Commits `yaml` as `.yunta/workflows/<name>.yaml` in the bench's
    /// worktree, which is what a `kind: workflow` node's `use: <name>`
    /// resolves against when it gives birth to its child run.
    pub fn with_workflow(self, name: &str, yaml: &str) -> Self {
        let catalog = self.worktree.join(".yunta").join("workflows");
        std::fs::create_dir_all(&catalog).expect("create workflow catalog");
        std::fs::write(catalog.join(format!("{name}.yaml")), yaml).expect("write child workflow");
        crate::repo::git(&self.worktree, &["add", "."]);
        crate::repo::git(&self.worktree, &["commit", "-q", "-m", "catalog"]);
        self
    }

    /// Feeds every event this bench's run appends — the events of the
    /// `kind: workflow` children it gives birth to included — to
    /// `observer` as the engine writes it. Recording is complete when
    /// the `run*` call returns, since the engine delivers each frame
    /// inline.
    ///
    /// A bench drives one `execute_run` and stops there, so no promotion
    /// successor reports here; the chain that produces those is the
    /// CLI's `drive_promotions`.
    pub fn with_observer(mut self, observer: Arc<dyn RunObserver>) -> Self {
        self.observer = Some(observer);
        self
    }

    /// Reads what the last run left behind.
    pub(super) fn driven<T>(&self, read: impl FnOnce(&Driven) -> T) -> T {
        read(
            self.driven
                .lock()
                .expect("the bench's own lock")
                .as_ref()
                .expect("a run has to happen before the bench can be asked about it"),
        )
    }

    /// What `(workflow, config)` freezes to against this bench's world:
    /// the manifest the run carries, and the documents its `inputs:`
    /// named. A refusal to freeze, an input or a child the run cannot
    /// freeze, answers the error the birth returns; any other failure to
    /// build a manifest is a broken bench, and panics.
    pub(super) async fn freeze(
        &self,
        workflow: &yunta_core::Workflow,
        config: &yunta_core::ConfigLayer,
    ) -> Result<yunta_engine::FrozenRun, yunta_engine::RunError> {
        // The user layer, its knowledge and its packs, is read from the
        // user state root the bench was given, as the CLI reads it from its
        // environment.
        let built = yunta_engine::build_manifest(
            workflow,
            config,
            self.workflow_dir.as_deref().unwrap_or(&self.worktree),
            &self.worktree,
            &self.inputs,
            self.supervision(),
            self.ambient.as_ref(),
        )
        .await;
        match built {
            Ok(frozen) => Ok(frozen.with_adapter(self.adapter.clone())),
            Err(yunta_engine::ManifestError::Frozen(refused)) => {
                Err(yunta_engine::RunError::Frozen(refused))
            }
            Err(other) => panic!("build manifest: {other:?}"),
        }
    }
}

/// The secrets a test chose, instead of whatever the process happens to
/// carry: a test that reached the real environment would assert about a
/// machine rather than about the engine.
#[derive(Default)]
struct KnownSecrets(std::collections::HashMap<String, String>);

impl yunta_core::SecretSource for KnownSecrets {
    fn get(&self, name: &str) -> Option<yunta_core::Secret<String>> {
        self.0.get(name).cloned().map(yunta_core::Secret::from)
    }
}
