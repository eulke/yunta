//! Git works in the boxes of a project wherever the project keeps its history: in a `.git` folder
//! of its own, or where its `.git` file leads. The box opens that folder to read, and nothing else.
//!
//! The repositories are real and so is every box: the one of this machine, without a network. The
//! only double is the agent, which asks git about its tree and then hands in a plan with a check
//! that asks git too.

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use tempfile::TempDir;
use yunta_domain::event::{Actor, RunStatus, Surface};
use yunta_domain::id::Timestamp;
use yunta_engine::engine::Engine;
use yunta_exec::command::run_confined_command;
use yunta_forge::port::InMemoryForge;
use yunta_protocol::methods::RunRequest;
use yunta_providers::declaration::ProviderKind;
use yunta_providers::port::{BoxFuture, ProviderError, ProviderRuntime, Session, SessionSpec};
use yunta_sandbox::confinement::{Confinement, Network};
use yunta_sandbox::env::SecretRedactor;
use yunta_testkit::agent_double::{ProtocolTestMode, ProtocolTestProvider, TestProviderTrace};
use yunta_workspace::git::HermeticGit;

const CONFIG: &str = "version: 1
agent_profiles:
  builder: { provider: claude, model: sonnet }
commands:
  history: { cmd: git log --oneline -1 }
";

const ASKS_GIT: &str = "git status --short && git diff --exit-code HEAD && git log --oneline -1";

/// Reached only by a broken test.
const PATIENCE: Duration = Duration::from_secs(30);

struct Machine {
    root: TempDir,
    git: HermeticGit,
}

struct Project {
    root: PathBuf,
    git_folder: PathBuf,
    hidden: Vec<PathBuf>,
}

impl Machine {
    fn new() -> Self {
        let root = TempDir::new().unwrap();
        let git = HermeticGit::new(
            root.path().join("scratch"),
            &yunta_testkit::host::path_var(),
        )
        .unwrap();
        Self { root, git }
    }

    fn at(&self, place: &str) -> PathBuf {
        self.root.path().canonicalize().unwrap().join(place)
    }

    fn runs(&self, folder: &Path, args: &[&str]) {
        self.git.run(folder, args).unwrap();
    }

    fn writes(&self, place: &str, text: &str) -> PathBuf {
        let file = self.at(place);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, text).unwrap();
        file
    }

    fn repository(&self, place: &str) -> PathBuf {
        self.writes(&format!("{place}/README.md"), "A shop.\n");
        let repository = self.at(place);
        self.runs(&repository, &["init", "-b", "main"]);
        self.git.commit_all(&repository, "opens the shop").unwrap();
        repository
    }

    fn repository_with_git_at(&self, place: &str) -> Project {
        let root = self.repository("home/code/shop");
        let git = self.at(place);
        std::fs::create_dir_all(git.parent().unwrap()).unwrap();
        let apart = format!("--separate-git-dir={}", git.display());
        self.runs(&root, &["init", &apart]);
        Project {
            root,
            git_folder: git,
            hidden: Vec::new(),
        }
    }

    fn ordinary(&self) -> Project {
        let root = self.repository("home/code/shop");
        Project {
            git_folder: root.join(".git"),
            hidden: Vec::new(),
            root,
        }
    }

    /// The name of a folder can have what a pattern has.
    fn worktree(&self) -> Project {
        let main = self.repository("home/code/[client]/shop");
        self.runs(&main, &["worktree", "add", "-b", "work", "../../shop"]);
        Project {
            root: self.at("home/code/shop"),
            git_folder: main.join(".git"),
            hidden: vec![main.join("README.md")],
        }
    }

    fn worktree_in_a_bare_repository(&self) -> Project {
        let source = self.repository("elsewhere/shop");
        let secrets = self.writes("home/code/shop.git/.env", "KEY=1\n");
        let bare = self.at("home/code/shop.git");
        std::os::unix::fs::symlink("/usr/bin", bare.join("bin")).unwrap();
        self.runs(&bare, &["init", "--bare", "-b", "main"]);
        self.runs(&bare, &["fetch", &source.to_string_lossy(), "main:main"]);
        for name in ["shop", "other"] {
            self.runs(&bare, &["worktree", "add", "-b", name, name, "main"]);
        }
        Project {
            root: bare.join("shop"),
            hidden: vec![secrets, bare.join("other/README.md")],
            git_folder: bare,
        }
    }

    fn submodule(&self) -> Project {
        let source = self.repository("elsewhere/shop");
        let mall = self.repository("home/code/mall");
        let from_disk = "protocol.file.allow=always";
        let source = source.to_string_lossy();
        self.runs(
            &mall,
            &["-c", from_disk, "submodule", "add", &source, "shop"],
        );
        Project {
            root: mall.join("shop"),
            git_folder: mall.join(".git/modules/shop"),
            hidden: vec![mall.join("README.md"), mall.join(".git/HEAD")],
        }
    }

    fn git_folder_apart(&self) -> Project {
        let mut project = self.repository_with_git_at("home/histories/shop");
        let notes = self.writes("home/histories/shop/notes.txt", "A client.\n");
        project.hidden.push(notes);
        project
    }

    fn reads(&self, read: serde_json::Value) {
        let config = json!({ "version": 1, "permissions": { "read": read } });
        self.writes("person/config.yaml", &config.to_string());
    }

    fn daemon(&self, project: &Path) -> Engine {
        Engine::open(
            project.to_path_buf(),
            self.at("person"),
            self.at("data"),
            Arc::new(InMemoryForge::new()),
            Arc::new(|| Timestamp::from_millis(1_750_000_000_000)),
            false,
            yunta_testkit::host::host_paths(self.at("home")),
        )
        .unwrap()
    }

    async fn shows(&self, project: &Path, file: &Path) -> bool {
        assert!(file.is_file(), "{file:?} is not there");
        let cat = format!("cat '{}'", file.display());
        let read = doctor_box(&self.daemon(project), &cat).await;
        read.contains(&std::fs::read_to_string(file).unwrap())
    }
}

async fn doctor_box(daemon: &Engine, command: &str) -> String {
    let command = [command.to_string()];
    let run = daemon.box_run_with_provider(&command, None, true, false);
    let run = run.await.unwrap();
    run.stdout + &run.stderr
}

struct AsksGit {
    works: ProtocolTestProvider,
    heard: Arc<Mutex<Vec<String>>>,
}

impl ProviderRuntime for AsksGit {
    fn kind(&self) -> ProviderKind {
        self.works.kind()
    }

    fn open(&self, spec: SessionSpec) -> BoxFuture<'_, Result<Session, ProviderError>> {
        Box::pin(async move {
            let confinement = Confinement {
                network: Network::None,
                ..spec.launch.confinement.clone()
            };
            let answer = run_confined_command(
                &confinement,
                ASKS_GIT,
                &spec.process_mark,
                PATIENCE,
                usize::MAX,
                &SecretRedactor::default(),
                None,
            )
            .await
            .unwrap();
            self.heard.lock().unwrap().push(answer.full_output());
            self.works.open(spec).await
        })
    }
}

async fn git_works_and_nothing_else_opens(keeps: fn(&Machine) -> Project) {
    let machine = Machine::new();
    let mut project = keeps(&machine);
    let write = |place: &str, text: &str| {
        let file = project.root.join(place);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, text).unwrap();
        file
    };
    let uncommitted = write("uncommitted.txt", "A key.\n");
    write(".yunta/config.yaml", CONFIG);
    project.hidden.push(uncommitted);
    write(".yunta/workflows/look.yaml", &workflow(&project));

    let daemon = machine.daemon(&project.root);
    let heard = Arc::new(Mutex::new(Vec::new()));
    let hears = Arc::clone(&heard);
    let trace = TestProviderTrace::new();
    let traces = Arc::clone(&trace);
    daemon.set_provider_factory(Arc::new(move |kind| {
        Box::new(AsksGit {
            works: ProtocolTestProvider::new(
                kind,
                ProtocolTestMode::AutoFulfillWithPlanGuard {
                    command: ASKS_GIT.into(),
                },
                Arc::clone(&traces),
            ),
            heard: Arc::clone(&hears),
        })
    }));

    let said = doctor_box(&daemon, ASKS_GIT).await;
    assert!(said.contains("opens the shop"), "{said}");
    let run = daemon
        .start_run(
            &RunRequest {
                workflow: "look".into(),
                ..RunRequest::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let events = daemon.events_for_run(&run.id).unwrap();
    assert_eq!(run.status, RunStatus::Finished, "{events:#?}");
    let heard = heard.lock().unwrap().join("\n");
    assert!(heard.contains("opens the shop"), "{heard}");
    let prompts = trace.received_prompts.lock().unwrap().join("\n");
    assert!(prompts.contains("opens the shop"), "{prompts}");
}

fn workflow(project: &Project) -> String {
    let git = project.git_folder.display();
    let hidden = project.hidden.iter().map(|file| {
        assert!(file.is_file(), "{file:?} is not there");
        format!("'{}'", file.display())
    });
    let hidden = hidden.collect::<Vec<_>>().join(" ");
    format!(
        r#"version: 1
defaults: {{role: builder, on_failure: {{"*": ask}}}}
nodes:
  look:
    kind: command
    permissions: edit
    scope: tree
    script: |
      set -e
      {ASKS_GIT}
      own=$(git rev-parse --absolute-git-dir)
      test -s "$own/yunta-run"
      for file in '{git}/hooks/new' '{git}/config' '{git}/refs/heads/new' "$own/yunta-run" "$own/HEAD"; do
        if (echo changed >> "$file") 2> /dev/null; then echo "wrote $file"; exit 1; fi
      done
      for file in {hidden}; do
        if cat "$file" 2> /dev/null; then echo "read $file"; exit 1; fi
      done
  work:
    kind: agent
    after: [look]
    prompt: Work.
    context: [{{command: history}}]
    outputs: {{plan: tasks}}
    permissions: edit
    scope: ["**"]
    criteria:
      - {{cmd: "{ASKS_GIT}", proves: git knows the tree}}
"#
    )
}

#[tokio::test]
async fn in_an_ordinary_checkout() {
    git_works_and_nothing_else_opens(Machine::ordinary).await;
}

/// Reached by: `crates/workspace/src/git_folder.rs`, `crates/sandbox/src/confinement.rs`
#[tokio::test]
async fn in_a_worktree() {
    git_works_and_nothing_else_opens(Machine::worktree).await;
}

/// Reached by: `crates/workspace/src/git_folder.rs`
#[tokio::test]
async fn in_a_worktree_in_a_bare_repository() {
    git_works_and_nothing_else_opens(Machine::worktree_in_a_bare_repository).await;
}

/// Reached by: `crates/workspace/src/git_folder.rs`
#[tokio::test]
async fn in_a_submodule() {
    git_works_and_nothing_else_opens(Machine::submodule).await;
}

/// Reached by: `crates/workspace/src/git_folder.rs`
#[tokio::test]
async fn in_a_checkout_with_its_git_folder_apart() {
    git_works_and_nothing_else_opens(Machine::git_folder_apart).await;
}

/// A project cannot open the data of Yunta, a credential nor what the person closed by keeping
/// its history there.
///
/// Reached by: `crates/sandbox/src/confinement.rs`
#[tokio::test]
async fn what_the_box_hides_for_another_reason_stays_hidden() {
    for place in ["data/shop", "home/.ssh/shop", "home/closed/shop"] {
        let machine = Machine::new();
        machine.reads(json!({ "deny": ["~/closed"] }));
        let project = machine.repository_with_git_at(place);
        let head = project.git_folder.join("HEAD");
        assert!(!machine.shows(&project.root, &head).await, "{place}");
    }
}

#[tokio::test]
async fn a_person_can_show_another_checkout() {
    let other = "~/code/shop.git/other";
    for read in [json!({ "allow": [other] }), json!({ "mode": "open" })] {
        let machine = Machine::new();
        machine.reads(read.clone());
        let project = machine.worktree_in_a_bare_repository();
        let file = project.git_folder.join("other/README.md");
        assert!(machine.shows(&project.root, &file).await, "{read}");
    }
}
