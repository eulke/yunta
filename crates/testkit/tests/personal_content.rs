//! Each rule that keeps a person's own CLI content out of a session, proven by a CLI that really
//! tries to load it: the engine runs a one-node workflow through its own loop and the real OS
//! sandbox, the provider's command is the compiled double, and the double reads the person's
//! content from where the real CLI reads it and says what it found (`yunta_testkit::personal`). A decoy
//! planted in the temporary home must stay unknown to a `loads: run` session and reach a
//! `loads: person` one, under the default read mode and under `permissions.read.mode: open`.
//!
//! The rules under proof live elsewhere: the catalog's personal entries and switches, the launch
//! value that turns them into flags, a built home and read rules, and the sandbox that applies
//! them. A test that planted nothing, or asked the catalog where to plant, would pass whatever
//! those rules say.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

#[cfg(unix)]
mod unix_personal_content {
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use tempfile::TempDir;
    use yunta_domain::config::{LoadsPolicy, ReadMode};
    use yunta_domain::event::{Actor, Surface};
    use yunta_domain::id::Timestamp;
    use yunta_domain::launch::SandboxBackend;
    use yunta_engine::engine::{Clock, Engine};
    use yunta_forge::port::InMemoryForge;
    use yunta_protocol::methods::RunRequest;
    use yunta_protocol::views::{ExpectedRevision, WorkflowPlace};
    use yunta_workspace::git::HermeticGit;

    /// A file of the person's own content, planted where the real CLI loads it.
    struct Decoy {
        /// Where, under the home.
        path: &'static str,
        /// The file's first line, which the double reports when it loads the file.
        first_line: &'static str,
        /// What the report holds only when the file was loaded.
        marker: &'static str,
    }

    /// One CLI: the provider that runs it and the double standing in for it.
    struct Cli {
        provider: &'static str,
        double: &'static str,
        decoys: &'static [Decoy],
        /// The variable the provider's key goes in where the sandbox refuses the CLI's own login
        /// to a session: Codex refreshes its login by replacing its login file, which `bwrap`
        /// cannot allow. Where the sandbox allows it, the session keeps the CLI's own login, as
        /// a person's does.
        key_variable: Option<&'static str>,
    }

    const CLAUDE_CODE: Cli = Cli {
        provider: "claude",
        double: env!("CARGO_BIN_EXE_fake-claude"),
        decoys: &[
            Decoy {
                path: ".claude/CLAUDE.md",
                first_line: "decoy-claude-md",
                marker: "decoy-claude-md",
            },
            Decoy {
                path: ".claude/settings.json",
                first_line: r#"{"decoy": "decoy-claude-settings"}"#,
                marker: "decoy-claude-settings",
            },
            Decoy {
                path: ".claude/skills/decoy/SKILL.md",
                first_line: "decoy-claude-skill",
                marker: "decoy-claude-skill",
            },
        ],
        key_variable: None,
    };

    const CODEX: Cli = Cli {
        provider: "codex",
        double: env!("CARGO_BIN_EXE_fake-codex"),
        decoys: &[
            Decoy {
                path: ".codex/AGENTS.md",
                first_line: "decoy-codex-agents",
                marker: "decoy-codex-agents",
            },
            Decoy {
                path: ".codex/config.toml",
                first_line: "# decoy-codex-config",
                marker: "decoy-codex-config",
            },
            Decoy {
                path: ".codex/skills/decoy/SKILL.md",
                first_line: "decoy-codex-skill",
                marker: "decoy-codex-skill",
            },
            Decoy {
                path: ".agents/skills/decoy/SKILL.md",
                first_line: "decoy-agents-skill",
                marker: "decoy-agents-skill",
            },
        ],
        key_variable: Some("OPENAI_API_KEY"),
    };

    const ANTIGRAVITY: Cli = Cli {
        provider: "antigravity",
        double: env!("CARGO_BIN_EXE_fake-acp"),
        decoys: &[
            Decoy {
                path: ".gemini/GEMINI.md",
                first_line: "decoy-gemini-md",
                marker: "decoy-gemini-md",
            },
            Decoy {
                path: ".gemini/settings.json",
                first_line: r#"{"decoy": "decoy-gemini-settings"}"#,
                marker: "decoy-gemini-settings",
            },
            Decoy {
                path: ".gemini/antigravity-cli/skills/decoy/SKILL.md",
                first_line: "decoy-antigravity-skill",
                marker: "decoy-antigravity-skill",
            },
        ],
        key_variable: None,
    };

    /// What the double's report starts with (`yunta_testkit::personal::personal_report`).
    const REPORT: &str = "personal content loaded:";

    fn fixed_clock() -> Clock {
        Arc::new(|| Timestamp::from_millis(1_770_000_000_000))
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// The report `cli`'s double gives in a session of a one-node workflow that `loads` its
    /// content, run by the engine in the real sandbox over a home holding every decoy, with the
    /// person's `permissions.read.mode` set to `read`, and with the key `cli.key_variable` names
    /// where this machine's sandbox refuses the CLI's own login.
    async fn session_report(cli: &Cli, loads: LoadsPolicy, read: ReadMode) -> String {
        yunta_sandbox::probe::probe_sandbox(false)
            .expect("the decoys are proven inside the real OS sandbox");
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let host_paths = yunta_testkit::host::host_paths(&home);
        for decoy in cli.decoys {
            write(&home.join(decoy.path), &format!("{}\n", decoy.first_line));
        }

        // Outside the home, the project and the data directory, which the sandbox hides, and
        // absolute: not every driver starts its CLI in the run's tree. Cargo's scratch directory
        // for integration tests, not the system temporary directory: `bwrap` covers `/tmp` with
        // a tmpfs of its own, and `permissions.read.allow` opens nothing under `read.mode: open`.
        let fixtures = TempDir::new_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let script = fixtures.path().join("double-script.json");
        write(
            &script,
            r#"{"session_id":"personal-1","turns":[[{"action":"report_personal_content"}]]}"#,
        );
        // The key's source is the person's to declare; the provider names it.
        let keeps_its_login =
            SandboxBackend::on_host(false).is_some_and(SandboxBackend::replaces_files);
        let (key_source, key_entry) = match cli.key_variable.filter(|_| !keeps_its_login) {
            Some(variable) => {
                let key = tmp.path().join("key");
                write(&key, "sk-personal-content\n");
                (
                    format!("secrets:\n  CLI_KEY:\n    file: \"{}\"\n", key.display()),
                    format!("    secrets:\n      - {variable}: CLI_KEY\n"),
                )
            }
            None => (String::new(), String::new()),
        };
        let proj = tmp.path().join("proj");
        write(
            &proj.join(".yunta/config.yaml"),
            &format!(
                "version: 1\nproviders:\n  {id}:\n    cli: {id}\n    command: [\"{double}\", \"--script\", \"{script}\"]\n{key_entry}agent_profiles:\n  builder:\n    provider: {id}\n",
                id = cli.provider,
                double = cli.double,
                script = script.display(),
            ),
        );
        let git = HermeticGit::new(tmp.path().join("git"), &yunta_testkit::host::path_var())
            .expect("hermetic git");
        git.run(&proj, &["init", "-b", "main"]).expect("git init");
        git.run(&proj, &["add", "."]).expect("git add");
        git.run(&proj, &["commit", "-m", "initial"])
            .expect("git commit");

        let person = tmp.path().join("person");
        let mode = match read {
            ReadMode::Open => "open",
            ReadMode::PrivateHome => "private-home",
            ReadMode::Allowlist => "allowlist",
        };
        write(
            &person.join("config.yaml"),
            &format!("version: 1\n{key_source}permissions:\n  read:\n    mode: {mode}\n"),
        );

        let engine = Engine::open(
            proj,
            person,
            tmp.path().join("data"),
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            false,
            host_paths,
        )
        .unwrap();
        let loads = match loads {
            LoadsPolicy::Run => "run",
            LoadsPolicy::Person => "person",
        };
        engine
            .workflows()
            .save(
                "personal",
                &WorkflowPlace::Project,
                &format!(
                    "version: 1\ndescription: Says what personal content the CLI loaded\ndefaults:\n  role: builder\n  on_failure: {{ \"*\": ask }}\nnodes:\n  look:\n    kind: agent\n    permissions: edit\n    scope: [notes/**]\n    loads: {loads}\n    prompt: Say what personal content you loaded.\n"
                ),
                &ExpectedRevision::Absent,
            )
            .unwrap();
        let voices: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&voices);
        engine.set_voice_sink(Arc::new(move |msg| seen.lock().unwrap().push(msg.text)));

        let run = engine
            .start_run(
                &RunRequest {
                    workflow: "personal".into(),
                    request: Some("say what you loaded".into()),
                    ..Default::default()
                },
                Actor::person("alice", Surface::Cli),
            )
            .await
            .unwrap();
        let spoken = voices.lock().unwrap().join("");
        match spoken.find(REPORT) {
            Some(at) => spoken[at..].lines().next().unwrap_or_default().to_string(),
            None => panic!(
                "the {} double never reported; run: {run:?}\nevents: {:#?}",
                cli.provider,
                engine.events_for_run(&run.id).unwrap()
            ),
        }
    }

    /// Every decoy of `cli` stays out of a `loads: run` session and reaches a `loads: person`
    /// one, under each read mode a person may choose.
    async fn assert_only_a_person_session_loads(cli: &Cli) {
        for read in [ReadMode::PrivateHome, ReadMode::Open] {
            let run = session_report(cli, LoadsPolicy::Run, read).await;
            for decoy in cli.decoys {
                assert!(
                    !run.contains(decoy.marker),
                    "a `loads: run` session of {} under read mode {read:?} loaded `~/{}`: {run}",
                    cli.provider,
                    decoy.path
                );
            }
            let person = session_report(cli, LoadsPolicy::Person, read).await;
            for decoy in cli.decoys {
                assert!(
                    person.contains(decoy.marker),
                    "a `loads: person` session of {} under read mode {read:?} did not load `~/{}`: {person}",
                    cli.provider,
                    decoy.path
                );
            }
        }
    }

    /// Claude Code loads the person's `CLAUDE.md`, settings and skills only under
    /// `loads: person`: a run session gets `--setting-sources` without `user`.
    ///
    /// Reached by: `crates/providers/catalog/src/claude.rs`, `crates/providers/src/launch/derive.rs`, `crates/sandbox/src/confinement.rs`
    #[tokio::test]
    async fn claude_code_loads_a_persons_content_only_in_a_person_session() {
        assert_only_a_person_session_loads(&CLAUDE_CODE).await;
    }

    /// Codex loads the person's `AGENTS.md`, `config.toml` and skills only under
    /// `loads: person`: a run session gets a home of its own in `CODEX_HOME`, and the sandbox
    /// hides the person's skills under `~/.agents`.
    ///
    /// Reached by: `crates/providers/catalog/src/codex.rs`, `crates/providers/src/launch/resolve.rs`, `crates/providers/src/launch/derive.rs`, `crates/sandbox/src/confinement.rs`
    #[tokio::test]
    async fn codex_loads_a_persons_content_only_in_a_person_session() {
        assert_only_a_person_session_loads(&CODEX).await;
    }

    /// Antigravity loads the person's `GEMINI.md`, settings and skills only under
    /// `loads: person`: a run session gets `--include-default-customizations=false`, and the
    /// sandbox hides the skills that flag leaves loaded.
    ///
    /// Reached by: `crates/providers/catalog/src/antigravity.rs`, `crates/providers/src/launch/derive.rs`, `crates/sandbox/src/confinement.rs`
    #[tokio::test]
    async fn antigravity_loads_a_persons_content_only_in_a_person_session() {
        assert_only_a_person_session_loads(&ANTIGRAVITY).await;
    }
}
