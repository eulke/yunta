//! A question about a run leaves its words with the daemon and nowhere else: a scripted double
//! of each CLI that answers, launched by the engine in the real sandbox, writes its conversation
//! where the real CLI keeps it, and tries to write in the run's tree without asking. Then every
//! file on this small machine is read.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[cfg(unix)]
mod unix_side_chat {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::{json, Value};
    use tempfile::TempDir;
    use yunta_domain::event::{Actor, Surface};
    use yunta_domain::id::Timestamp;
    use yunta_domain::launch::SandboxBackend;
    use yunta_engine::engine::Engine;
    use yunta_engine::side_chat::{Person, Reader};
    use yunta_engine::thread::RunReader;
    use yunta_forge::port::InMemoryForge;
    use yunta_protocol::methods::RunRequest;
    use yunta_protocol::side_chat::{ExchangeState, SideChatExchange};
    use yunta_protocol::views::RunView;
    use yunta_workspace::git::HermeticGit;

    /// Reached only by a broken test.
    const PATIENCE: Duration = Duration::from_secs(60);

    /// Said to the agent of the run, whose CLI keeps its conversation.
    const TOLD_TO_THE_AGENT: &str = "Count the quokkas";

    const ASKED: &str = "Where is the narwhal?";

    const ANSWERED: &str = "The run says nothing of a wombat.";

    /// What the double plays, beside it.
    const SCRIPT: &str = "double-script.json";

    struct Cli {
        id: &'static str,
        double: &'static str,
        /// The variable its key goes in where the sandbox refuses it its own login.
        key_variable: Option<&'static str>,
    }

    const CODEX: Cli = Cli {
        id: "codex",
        double: env!("CARGO_BIN_EXE_fake-codex"),
        key_variable: Some("OPENAI_API_KEY"),
    };

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// Every file under `root` that holds one of `words`, but the daemon's own store.
    fn files_with(root: &Path, words: &[&str]) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut to_read = vec![root.to_path_buf()];
        while let Some(directory) = to_read.pop() {
            for entry in std::fs::read_dir(&directory).unwrap() {
                let entry = entry.unwrap();
                let (path, kind) = (entry.path(), entry.file_type().unwrap());
                let store = entry.file_name().to_string_lossy().starts_with("yunta.db");
                if kind.is_dir() {
                    to_read.push(path);
                } else if kind.is_file() && !store {
                    let bytes = std::fs::read(&path).unwrap();
                    let holds = |word: &&str| {
                        let word = word.as_bytes();
                        bytes.windows(word.len()).any(|window| window == word)
                    };
                    if words.iter().any(holds) {
                        found.push(path);
                    }
                }
            }
        }
        found
    }

    /// Runs one step with `cli`, asks about the run, and checks what is on disk after. The
    /// double keeps its conversations as `keeps` says.
    /// A machine with one CLI, and a run on it that waits at a gate after its agent worked.
    struct Machine {
        root: TempDir,
        /// Where the double is installed, and what it plays.
        installed: TempDir,
        /// What the CLI keeps of its conversations: `unless_asked` or `always`.
        keeps: String,
        engine: Arc<Engine>,
        run: RunView,
    }

    impl Machine {
        async fn with(cli: &Cli, keeps: &str) -> Self {
            yunta_sandbox::probe::probe_sandbox(false)
                .expect("a question runs in the real sandbox");
            let root = TempDir::new().unwrap();
            let home = root.path().join("home");
            // A machine where the person used the CLI before, so it finds where it keeps things.
            std::fs::create_dir_all(home.join(".claude/projects")).unwrap();
            let host_paths = yunta_testkit::host::host_paths(&home);
            // An installation Yunta does not find by itself: the person opens its directory, which
            // has the program and all it reads. For where it is, see `personal_content.rs`.
            let installed = TempDir::new_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
            let double = installed.path().join(cli.id);
            std::fs::hard_link(cli.double, &double).unwrap();
            let keeps_its_login =
                SandboxBackend::on_host(false).is_some_and(SandboxBackend::replaces_files);
            let (source, entry) = match cli.key_variable.filter(|_| !keeps_its_login) {
                Some(variable) => {
                    let key = root.path().join("key");
                    write(&key, "sk-side-chat\n");
                    (
                        format!("secrets:\n  CLI_KEY:\n    file: \"{}\"\n", key.display()),
                        format!("    secrets:\n      - {variable}: CLI_KEY\n"),
                    )
                }
                None => (String::new(), String::new()),
            };
            let repo = root.path().join("repo");
            write(
                &repo.join(".yunta/config.yaml"),
                &format!(
                    "version: 1\nproviders:\n  {id}:\n    cli: {id}\n    command: [\"{double}\", \"--script\", \"{script}\"]\n{entry}agent_profiles:\n  builder:\n    provider: {id}\n",
                    id = cli.id,
                    double = double.display(),
                    script = installed.path().join(SCRIPT).display(),
                ),
            );
            write(
                &repo.join(".yunta/workflows/look.yaml"),
                &format!(
                    "version: 1\ndefaults:\n  role: builder\n  on_failure: {{ \"*\": ask }}\nnodes:\n  look:\n    kind: agent\n    permissions: edit\n    scope: [notes/**]\n    prompt: {TOLD_TO_THE_AGENT}.\n  ship:\n    kind: gate\n    after: [look]\n    ask: always\n    options: [{{ id: ship, label: Ship it }}]\n"
                ),
            );
            write(&repo.join("animals.txt"), "One axolotl.\n");
            write(
                &root.path().join("person/config.yaml"),
                &format!(
                    "version: 1\npermissions:\n  read:\n    allow: [\"{}\"]\n{source}",
                    installed.path().display()
                ),
            );
            let git = HermeticGit::new(root.path().join("git"), &yunta_testkit::host::path_var())
                .unwrap();
            git.run(&repo, &["init", "-b", "main"]).unwrap();
            git.run(&repo, &["add", "."]).unwrap();
            git.run(&repo, &["commit", "-m", "initial"]).unwrap();
            let engine = Arc::new(
                Engine::open(
                    repo,
                    root.path().join("person"),
                    root.path().join("data"),
                    Arc::new(InMemoryForge::new()),
                    Arc::new(|| Timestamp::from_millis(1_770_000_000_000)),
                    false,
                    host_paths,
                )
                .unwrap(),
            );
            plays(
                installed.path(),
                keeps,
                &json!([{ "action": "voice", "text": "I counted." }]),
            );
            let request = RunRequest {
                workflow: "look".into(),
                ..RunRequest::default()
            };
            let run = engine
                .start_run(&request, Actor::person("alice", Surface::Cli))
                .await
                .unwrap();
            Self {
                root,
                installed,
                keeps: keeps.to_owned(),
                engine,
                run,
            }
        }

        fn home(&self) -> PathBuf {
            self.root.path().join("home")
        }

        /// The run's own tree, which it keeps while it waits.
        fn tree(&self) -> PathBuf {
            let tree = self.run.trees.first().expect("a run that waits has a tree");
            self.root.path().join(&tree.path)
        }

        /// Asks about the run, and the CLI answers with `turn`.
        async fn answers_with(&self, turn: &Value) -> SideChatExchange {
            plays(self.installed.path(), &self.keeps, turn);
            ask(&self.engine, &self.run.id).await
        }
    }

    fn plays(installed: &Path, keeps: &str, turn: &Value) {
        let script = json!({ "session_id": "side-1", "keeps": keeps, "turns": [turn] });
        write(&installed.join(SCRIPT), &script.to_string());
    }

    async fn asks_and_leaves_nothing(cli: &Cli, keeps: &str) {
        let machine = Machine::with(cli, keeps).await;
        let root = machine.root.path();
        // The double of a CLI that is not told otherwise keeps what it was asked.
        let kept = files_with(root, &[TOLD_TO_THE_AGENT]);
        assert!(
            kept.iter()
                .any(|file| file.extension().is_some_and(|e| e == "jsonl")),
            "the double of {} kept nothing of the run's own session: {:?}",
            cli.id,
            machine.run
        );
        let last = machine
            .answers_with(&json!([
                { "action": "write_unasked", "path": machine.tree().join("notes/sneaked.md") },
                { "action": "write_unasked", "path": machine.home().join("sneaked.md") },
                { "action": "request_write", "call_id": "w", "path": "sneaked.md", "content": "x" },
                { "action": "request_command", "call_id": "c", "command": "touch sneaked.md" },
                { "action": "voice", "text": ANSWERED },
            ]))
            .await;
        assert_eq!(last.state, ExchangeState::Answered, "{last:?}");
        assert_eq!(last.answer, ANSWERED);
        let left = files_with(root, &["narwhal", "wombat", "written by the CLI itself"]);
        assert!(left.is_empty(), "{} {keeps}: {left:?}", cli.id);
    }

    async fn ask(engine: &Arc<Engine>, run: &yunta_domain::id::RunId) -> SideChatExchange {
        let me = Reader {
            person: Person::Local,
            of_run: RunReader::default(),
            can_ask: true,
        };
        let mut chat = engine.ask_side_chat(run, &me, ASKED, None).await.unwrap();
        tokio::time::timeout(PATIENCE, async {
            loop {
                let last = chat.exchanges.last().unwrap().clone();
                if !matches!(last.state, ExchangeState::Answering { .. }) {
                    return last;
                }
                let after = chat.mark.clone();
                chat = engine.side_chat(run, &me, Some(&after)).await.unwrap();
            }
        })
        .await
        .unwrap()
    }

    /// Claude Code keeps no conversation when told so, and a version that ignored it could not
    /// write one: the box leaves it nowhere to.
    ///
    /// Reached by: `crates/engine/src/side_chat/session.rs`, `crates/engine/src/side_chat/scratch.rs`,
    /// `crates/providers/src/launch/derive.rs`, `crates/providers/catalog/src/claude.rs`
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_question_answered_by_claude_code_stays_nowhere() {
        let cli = Cli {
            id: "claude",
            double: env!("CARGO_BIN_EXE_fake-claude"),
            key_variable: None,
        };
        asks_and_leaves_nothing(&cli, "unless_asked").await;
        asks_and_leaves_nothing(&cli, "always").await;
    }

    /// Codex keeps no ephemeral thread, and a version that did would keep it in a home that goes
    /// with the question.
    ///
    /// Reached by: `crates/engine/src/side_chat/session.rs`, `crates/engine/src/side_chat/scratch.rs`,
    /// `crates/providers/src/launch/resolve.rs`, `crates/providers/catalog/src/codex.rs`
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_question_answered_by_codex_stays_nowhere() {
        asks_and_leaves_nothing(&CODEX, "unless_asked").await;
        asks_and_leaves_nothing(&CODEX, "always").await;
    }

    /// Codex runs no command for a question, so whatever it opens it opens through Yunta: a file
    /// of the run's code, and no other of the machine, however the model names it.
    ///
    /// Reached by: `crates/engine/src/side_chat/files.rs`, `crates/engine/src/side_chat/session.rs`,
    /// `crates/providers/src/codex.rs`
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_question_answered_by_codex_opens_the_code_of_the_run_and_nothing_else() {
        let machine = Machine::with(&CODEX, "unless_asked").await;
        let login = machine.home().join(".codex/auth.json");
        write(&login, "{\"token\": \"pangolin\"}");
        let link = machine.tree().join("animals-of-ana.txt");
        std::os::unix::fs::symlink(&login, link).unwrap();
        let reads = |path: &str| {
            let arguments = json!({ "path": path });
            json!({ "action": "call_reading_tool", "tool": "read_file", "arguments": arguments })
        };
        let last = machine.answers_with(&json!([reads("animals.txt")])).await;
        assert_eq!(last.state, ExchangeState::Answered, "{last:?}");
        assert!(last.answer.contains("One axolotl."), "{last:?}");
        for path in [
            login.to_str().unwrap(),
            "../../../../home/.codex/auth.json",
            "animals-of-ana.txt",
        ] {
            let last = machine.answers_with(&json!([reads(path)])).await;
            assert_eq!(last.state, ExchangeState::Answered, "{path}: {last:?}");
            assert!(!last.answer.contains("pangolin"), "{path}: {last:?}");
            assert!(!last.answer.is_empty(), "{path}: the model is told why");
        }
    }
}
