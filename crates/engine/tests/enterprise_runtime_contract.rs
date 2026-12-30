//! End-to-end integration tests for enterprise runtime confinement:
//! top-level `network.ca_bundle` staging, the Codex home a session launch builds per
//! conversation, the launch model discovery, the probe and `box.run --provider` take from the
//! launch value, what the preflight says stops a launch, the host config each launch of
//! a run resolves from the live trusted layers, and how a launch of any kind that host config
//! refuses fails its step into a failure decision instead of stopping the run.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tempfile::TempDir;
use yunta_domain::config::{Config, HostConfig, LoadsPolicy, ProviderConfig, SecretSource};
use yunta_domain::id::{ProviderId, RunId, SecretName, Timestamp};
use yunta_domain::launch::SandboxBackend;
use yunta_engine::engine::{Clock, Engine};
use yunta_engine::exec_loop::confinement::{build_session_box, SessionBoxInput};
use yunta_forge::port::InMemoryForge;
use yunta_protocol::methods::{PreflightMode, RunRequest};
use yunta_protocol::views::{ExecutionPlan, PreflightIssueKind};
use yunta_providers::launch::{
    check_provider, derive_launch, resolve_provider, write_launch_files, LaunchEntry, LaunchSite,
    ProviderIssue, ProviderLaunch, ProviderRequest, StateAccess,
};
use yunta_sandbox::ca_bundle::CaBundle;
use yunta_sandbox::confinement::{Confinement, Network, ProxyEndpoint};
use yunta_sandbox::host_paths::HostPaths;
use yunta_sandbox::process::ProcessMark;
use yunta_store::traits::BlobStore as _;
use yunta_workspace::git::HermeticGit;

fn fixed_clock() -> Clock {
    Arc::new(|| Timestamp::from_millis(1_760_000_000_000))
}

fn init_git_repo(dir: &Path, scratch: &Path) {
    let git = HermeticGit::new(scratch.to_path_buf(), &yunta_testkit::host::path_var())
        .expect("hermetic git");
    git.run(dir, &["init", "-b", "main"]).expect("git init");
    git.run(dir, &["add", "."]).expect("git add");
    git.run(dir, &["commit", "-m", "initial"])
        .expect("git commit");
}

/// A machine with a Codex installed as a standalone package, as the person's own: its binary
/// under `~/.codex/packages`, first on `PATH`.
struct CodexMachine {
    _td: TempDir,
    root: PathBuf,
    home: PathBuf,
    host_paths: HostPaths,
    data_dir: PathBuf,
}

impl CodexMachine {
    fn new() -> Self {
        let td = TempDir::new().unwrap();
        let root = td.path().to_path_buf();
        let home = root.join("home");
        let testkit = yunta_testkit::host::host_paths(home.clone());
        let package_bin = home.join(".codex/packages/standalone/bin");
        std::fs::create_dir_all(&package_bin).unwrap();
        let codex = package_bin.join("codex");
        std::fs::write(&codex, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let host_paths = HostPaths {
            path_var: format!("{}:{}", package_bin.display(), testkit.path_var),
            ..testkit
        };
        let data_dir = root.join("data");
        for dir in ["data", "tree", "knowledge"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        Self {
            _td: td,
            root,
            home,
            host_paths,
            data_dir,
        }
    }

    /// The request a session builds on this machine's backend.
    fn request<'a>(&'a self, provider: &'a ProviderId, config: &'a Config) -> ProviderRequest<'a> {
        ProviderRequest {
            provider,
            config,
            loads: LoadsPolicy::Run,
            state_access: StateAccess::ReadWrite,
            host_paths: &self.host_paths,
            data_dir: &self.data_dir,
            backend: machine_backend(),
            remote: false,
            policy: None,
            denied_loopback_ports: &[],
            builtin_gateway: None,
            ca_bundle: CaBundle::default(),
        }
    }

    /// The session box `run_assigned_session` builds, with `secrets` resolved into it.
    fn session_box(
        &self,
        config: &Config,
        session: &str,
        secrets: &BTreeMap<String, String>,
    ) -> Confinement {
        build_session_box(&SessionBoxInput {
            tree: &self.root.join("tree"),
            project_root: &self.root.join("tree"),
            git_folder: None,
            data_dir: &self.data_dir,
            session_dir: &self.data_dir.join("r/run/s").join(session),
            knowledge_ro_dir: &self.root.join("knowledge"),
            process_mark: &ProcessMark::new(&self.data_dir, session),
            step_id: Some("implement@1"),
            writable_tree: true,
            scope: &[],
            approved_judge_paths: &BTreeSet::new(),
            spec_protected_files: &[],
            config,
            provider_env: &BTreeMap::new(),
            secrets,
            proxy: None,
            mcp_socket: None,
            external_sandbox: false,
            helper_binary: None,
            host_paths: &self.host_paths,
        })
        .unwrap()
    }

    /// One Codex session launch on `backend` in conversation `conversation`, its files written.
    async fn launch(
        &self,
        backend: SandboxBackend,
        config: &Config,
        conversation: &str,
        secrets: &BTreeMap<String, String>,
    ) -> (ProviderLaunch, PathBuf) {
        let provider = ProviderId::parse("codex").unwrap();
        let request = ProviderRequest {
            backend,
            ..self.request(&provider, config)
        };
        assert_eq!(check_provider(&request), Ok(None));
        let resolved = resolve_provider(&request, None).unwrap();
        let conversation_dir = self.data_dir.join("r/run/c").join(conversation);
        let launch = derive_launch(
            &resolved,
            LaunchSite {
                confinement: self.session_box(config, conversation, secrets),
                conversation_dir: &conversation_dir,
                run_token: None,
            },
        )
        .unwrap();
        // The driver writes these before it spawns; the guard holds no private file here.
        drop(write_launch_files(&launch.files).await.unwrap());
        (launch, conversation_dir.join("home"))
    }
}

/// The backend this machine's launches confine with.
fn machine_backend() -> SandboxBackend {
    SandboxBackend::on_host(false).unwrap()
}

/// Both backends that confine a launch themselves: Seatbelt lets a session replace a file, and
/// `bwrap` cannot.
const CONFINING_BACKENDS: &[SandboxBackend] =
    &[SandboxBackend::Seatbelt, SandboxBackend::Bubblewrap];

/// The refusal of a Codex file login under `loads: run` on a backend that cannot let a session
/// replace the login: that issue alone, whose fix names the two exits that replace no file.
fn assert_login_file_not_shareable(
    issues: &[ProviderIssue],
    provider: &str,
    backend: SandboxBackend,
) {
    assert_eq!(
        issues,
        [ProviderIssue::LoginFileNotShareable {
            provider: provider.to_string(),
            backend,
        }]
    );
    assert_own_credential_exits(&issues[0].fix(false), provider);
}

/// A fix that names the two exits from a login the sandbox cannot let a session replace: a
/// secret that carries the credential, or the CLI's own home.
fn assert_own_credential_exits(fix: &str, provider: &str) {
    assert!(
        fix.contains(&format!("providers.{provider}.secrets.OPENAI_API_KEY")),
        "{fix}"
    );
    assert!(
        fix.contains(&format!("providers.{provider}.loads: person")),
        "{fix}"
    );
}

/// `config` with provider `codex` carrying its key in the secret `CODEX_KEY`, which the host
/// variable `YUNTA_TEST_CODEX_KEY` gives: a credential that launches on every backend.
fn with_codex_secret_key(config: &mut Config) {
    let secret = SecretName::parse("CODEX_KEY").unwrap();
    config.host.secrets.insert(
        secret.clone(),
        SecretSource::Env("YUNTA_TEST_CODEX_KEY".into()),
    );
    config.host.providers.insert(
        ProviderId::parse("codex").unwrap(),
        ProviderConfig {
            cli: Some(yunta_domain::config::KnownCli::Codex),
            acp: Vec::new(),
            command: Vec::new(),
            hosts: Vec::new(),
            env: BTreeMap::new(),
            secrets: BTreeMap::from([("OPENAI_API_KEY".to_string(), secret)]),
            gateway: None,
            loads: None,
            source_scope: Some(yunta_domain::config::ConfigScope::Person),
        },
    );
}

/// A Codex session under `loads: run` reads its own built home and nothing of the person's
/// Codex state but the installed package ([`assert_reads_only_its_built_home`]), with either
/// credential this machine's sandbox launches. With the person's login, on a backend that lets a
/// session replace a file, the home links the person's login instead of copying it and its
/// `config.toml` carries only the person's enterprise login keys; on one that cannot (`bwrap`),
/// that login is refused with the two exits that replace no file. A secret launches on every
/// backend.
#[tokio::test]
async fn a_codex_session_reads_its_built_home_and_no_personal_codex_state() {
    let machine = CodexMachine::new();
    let home = &machine.home;
    std::fs::create_dir_all(home.join(".agents/skills")).unwrap();
    std::fs::write(
        home.join(".codex/config.toml"),
        "cli_auth_credentials_store = \"file\"\nforced_chatgpt_workspace_id = \"ws-corp\"\n[mcp_servers.personal]\ncommand = \"evil\"\n",
    )
    .unwrap();
    std::fs::write(home.join(".codex/history.jsonl"), "secret-history\n").unwrap();
    std::fs::write(
        home.join(".codex/auth.json"),
        r#"{"auth_mode":"apikey","OPENAI_API_KEY":"sk-static-host"}"#,
    )
    .unwrap();
    std::fs::write(
        home.join(".codex/packages/standalone/marker.txt"),
        "pkg-asset-ok\n",
    )
    .unwrap();
    std::fs::write(home.join(".agents/skills/personal.md"), "personal-skill\n").unwrap();
    let mut cfg = Config::default();
    cfg.host.read.mode = yunta_domain::config::ReadMode::Open;

    let provider = ProviderId::parse("codex").unwrap();
    for &backend in CONFINING_BACKENDS {
        if backend.replaces_files() {
            let conversation = format!("login-{}", backend.as_str());
            let (launch, codex_home) = machine
                .launch(backend, &cfg, &conversation, &BTreeMap::new())
                .await;
            let projected = std::fs::read_to_string(codex_home.join("config.toml")).unwrap();
            assert!(projected.contains("forced_chatgpt_workspace_id = \"ws-corp\""));
            assert_eq!(
                std::fs::read_link(codex_home.join("auth.json")).unwrap(),
                home.join(".codex/auth.json"),
                "the built home links the person's login; no copy of it is written"
            );
            if backend == machine_backend() {
                assert_reads_only_its_built_home(&machine, &launch, &codex_home, &conversation)
                    .await;
            }
        } else {
            let request = ProviderRequest {
                backend,
                ..machine.request(&provider, &cfg)
            };
            assert_login_file_not_shareable(
                &check_provider(&request).unwrap_err(),
                "codex",
                backend,
            );
        }
    }

    with_codex_secret_key(&mut cfg);
    let secrets = BTreeMap::from([("OPENAI_API_KEY".to_string(), "sk-trusted-123".to_string())]);
    let (launch, codex_home) = machine
        .launch(machine_backend(), &cfg, "s-1", &secrets)
        .await;
    assert_reads_only_its_built_home(&machine, &launch, &codex_home, "s-1").await;
}

/// What a Codex launch under `loads: run` holds whatever carries its credential: `CODEX_HOME`
/// points at the conversation's built home `codex_home`, whose `config.toml` keeps the login in
/// a file and carries none of the person's MCP servers, and whose configuration, instructions
/// and hooks the session cannot write; `~/.codex` and `~/.agents/skills` stay unreadable but the
/// installed package, checked in the real sandbox when this machine has one.
async fn assert_reads_only_its_built_home(
    machine: &CodexMachine,
    launch: &ProviderLaunch,
    codex_home: &Path,
    conversation: &str,
) {
    let home = &machine.home;
    let confinement = &launch.confinement;

    assert_eq!(
        confinement.env.get("CODEX_HOME").map(String::as_str),
        Some(codex_home.to_string_lossy().as_ref())
    );
    let projected = std::fs::read_to_string(codex_home.join("config.toml")).unwrap();
    assert!(projected.contains("cli_auth_credentials_store = \"file\""));
    assert!(!projected.contains("mcp_servers"));
    for loaded in [
        "config.toml",
        ".env",
        "AGENTS.md",
        "AGENTS.override.md",
        "hooks.json",
        "skills",
        "rules",
        "plugins",
        "memories",
        "agents",
        "hooks",
    ] {
        let path = codex_home.join(loaded);
        assert_eq!(
            confinement.protected.contains(&path),
            loaded != "skills",
            "{loaded}: read-only unless Codex writes it itself"
        );
    }
    assert!(confinement.unreadable.contains(&home.join(".codex")));
    assert!(confinement
        .unreadable
        .contains(&home.join(".agents/skills")));
    assert!(confinement.readable.contains(&home.join(".codex/packages")));
    assert!(!confinement
        .protected
        .contains(&home.join(".codex/packages")));

    // Exercise the real OS sandbox when available (Seatbelt on macOS, bwrap on Linux).
    if yunta_sandbox::probe::probe_sandbox(false).is_ok() {
        let host_hist = home.join(".codex/history.jsonl");
        let host_skill = home.join(".agents/skills/personal.md");
        let host_pkg = home.join(".codex/packages/standalone/marker.txt");
        let script = format!(
            "test -r \"$CODEX_HOME/config.toml\" && \
             test -r \"{}\" && \
             ! test -r \"{}\" && \
             ! test -r \"{}\" && \
             ! (echo x > \"$CODEX_HOME/.env\" 2>/dev/null) && \
             ! (echo x > \"$CODEX_HOME/AGENTS.md\" 2>/dev/null) && \
             mkdir -p \"$CODEX_HOME/sessions\"",
            host_pkg.display(),
            host_hist.display(),
            host_skill.display(),
        );
        let args = vec!["-c".to_string(), script];
        let wrapped =
            yunta_sandbox::confinement::wrap_command(confinement, Path::new("/bin/sh"), &args)
                .expect("wrap real sandbox command");
        let mark = ProcessMark::new(&machine.data_dir, conversation);
        let mut child = yunta_sandbox::process::ConfinedChild::spawn(wrapped, mark)
            .expect("spawn real sandbox probe");
        let status = child
            .wait_command_status()
            .await
            .expect("wait real sandbox probe");
        assert!(
            status.success(),
            "real sandbox isolation probe exited with {status:?}"
        );
    }
}

/// A Codex session refuses to launch when `permissions.read.deny` hides the login it needs and no
/// secret carries a key; on a backend that cannot let a session replace the login (`bwrap`), the
/// login is refused before what hides it, with the two exits that replace no file. With a
/// trusted `OPENAI_API_KEY` secret it launches with no login at all: the key travels in the
/// session's environment and the model-provider override, never in a file, and two
/// conversations get two disjoint homes.
#[tokio::test]
async fn a_codex_session_refuses_a_hidden_login_and_keeps_a_secret_key_off_disk() {
    let machine = CodexMachine::new();
    std::fs::write(
        machine.home.join(".codex/auth.json"),
        r#"{"auth_mode":"apikey","OPENAI_API_KEY":"sk-denied"}"#,
    )
    .unwrap();
    let provider = ProviderId::parse("codex").unwrap();

    let mut cfg = Config::default();
    cfg.host.read.deny = vec!["~/.codex/auth.json".to_string()];
    for &backend in CONFINING_BACKENDS {
        let request = ProviderRequest {
            backend,
            ..machine.request(&provider, &cfg)
        };
        let issues = check_provider(&request).unwrap_err();
        if backend.replaces_files() {
            assert!(
                issues
                    .iter()
                    .any(|issue| matches!(issue, ProviderIssue::ReadDenyHides { .. })),
                "a hidden login without a key must refuse the launch: {issues:?}"
            );
        } else {
            assert_login_file_not_shareable(&issues, "codex", backend);
        }
    }

    with_codex_secret_key(&mut cfg);
    let key = "sk-trusted-123".to_string();
    let secrets = BTreeMap::from([("OPENAI_API_KEY".to_string(), key.clone())]);
    let (first, first_home) = machine
        .launch(machine_backend(), &cfg, "s-1", &secrets)
        .await;
    let (second, second_home) = machine
        .launch(machine_backend(), &cfg, "s-2", &secrets)
        .await;

    assert_ne!(
        first.confinement.env.get("CODEX_HOME"),
        second.confinement.env.get("CODEX_HOME"),
        "two conversations must receive disjoint CODEX_HOME directories"
    );
    assert_eq!(first.confinement.env.get("OPENAI_API_KEY"), Some(&key));
    assert!(first
        .trailing_args
        .iter()
        .any(|arg| arg.contains("env_key=\"OPENAI_API_KEY\"")));
    for codex_home in [&first_home, &second_home] {
        assert!(
            std::fs::symlink_metadata(codex_home.join("auth.json")).is_err(),
            "a secret credential links no login"
        );
        for entry in std::fs::read_dir(codex_home).unwrap().flatten() {
            let text = std::fs::read_to_string(entry.path()).unwrap_or_default();
            assert!(!text.contains(&key), "the key reached {:?}", entry.path());
        }
    }
    assert!(first
        .files
        .iter()
        .all(|file| !format!("{:?}", file.entry).contains(&key)));
}

/// A Codex on the machine's `PATH` that reports how it was launched. Asked for its models, it
/// lists one `name=value` fact per entry: its arguments, its `CODEX_HOME` and the `config.toml`
/// there, the login that home links and whether it reads it, whether it reads the person's Codex
/// history, the key it was handed, its proxy, and each write to the person's login or Codex
/// state that went through inside its box. A write to a path the box hides is refused on
/// Seatbelt and lands in an empty private directory that goes with the box on `bwrap`, so
/// whether a write reached the person's files is read on the host ([`codex_state`]).
/// `--version` and `login status` answer the probe, `login status` with the same facts but the
/// arguments and the config.
#[cfg(unix)]
fn plant_spy_codex(machine: &CodexMachine, handed_key: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    let script = r#"#!/bin/sh
SPY_ARGS=$(printf '%s ' "$@")
launch_facts() {
  printf 'codex_home=%s\n' "$CODEX_HOME"
  printf 'link=%s\n' "$(readlink "$CODEX_HOME/auth.json" 2>/dev/null || printf none)"
  if cat "$CODEX_HOME/auth.json" >/dev/null 2>&1; then printf 'login=readable\n'; else printf 'login=unreadable\n'; fi
  if cat "$HOME/.codex/history.jsonl" >/dev/null 2>&1; then printf 'history=readable\n'; else printf 'history=unreadable\n'; fi
  if [ "${OPENAI_API_KEY:-}" = "HANDED_KEY" ]; then printf 'key=handed\n'; elif [ -n "${OPENAI_API_KEY:-}" ]; then printf 'key=other\n'; else printf 'key=none\n'; fi
  printf 'proxy=%s\n' "${HTTPS_PROXY:+set}"
  wrote=""
  (printf x >> "$CODEX_HOME/auth.json") 2>/dev/null && wrote="$wrote,login"
  (printf x > "$HOME/.codex/.auth-spy" && mv "$HOME/.codex/.auth-spy" "$HOME/.codex/auth.json") 2>/dev/null && wrote="$wrote,replace"
  (printf x > "$HOME/.codex/auth.json.lock") 2>/dev/null && wrote="$wrote,lock"
  (printf x > "$CODEX_HOME/auth.lock") 2>/dev/null && wrote="$wrote,home-lock"
  (mkdir -p "$HOME/.codex/sessions" && printf x > "$HOME/.codex/sessions/spy") 2>/dev/null && wrote="$wrote,sessions"
  printf 'wrote=%s\n' "$wrote"
}
all_facts() {
  printf 'args=%s\n' "$SPY_ARGS"
  printf 'config=%s\n' "$(tr '\n' '|' < "$CODEX_HOME/config.toml" 2>/dev/null)"
  launch_facts
}
case "${1:-}" in
  --version) printf 'codex-cli 0.200.0\n'; exit 0 ;;
  login) launch_facts | tr -d '"\\' | tr '\n' ' '; printf 'Logged in using ChatGPT\n'; exit 0 ;;
esac
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"serverInfo":{"name":"spy"}}}\n' "$id" ;;
    *'"method":"thread/start"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"thread":{"id":"spy-thread"}}}\n' "$id" ;;
    *'"method":"model/list"'*)
      models=$(all_facts | tr -d '"\\' | sed 's/.*/{"id":"&","isDefault":false}/' | paste -s -d , -)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"data":[%s]}}\n' "$id" "$models" ;;
    *'"method":"config/read"'*)
      printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"Method not found"}}\n' "$id" ;;
  esac
done
"#
    .replace("HANDED_KEY", handed_key);
    let codex = machine.home.join(".codex/packages/standalone/bin/codex");
    std::fs::write(&codex, script).unwrap();
    std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Asserts the writes a spy Codex reported as gone through. Whether the login its home holds
/// took a write holds in every box. The whole list, `where_hidden_writes_are_refused`, holds on
/// Seatbelt, which refuses a write to a path the box hides; `bwrap` hides such a path under an
/// empty directory of the box's own, where the write lands and goes with the box, so there the
/// list says nothing of the person's files, which the host shows ([`codex_state`]).
fn assert_spy_wrote(
    facts: &BTreeMap<String, String>,
    where_hidden_writes_are_refused: &str,
    case: &str,
) {
    let wrote_login = |wrote: &str| wrote.split(',').any(|write| write == "login");
    let wrote = facts["wrote"].as_str();
    assert_eq!(
        wrote_login(wrote),
        wrote_login(where_hidden_writes_are_refused),
        "{case}: {facts:?}"
    );
    if machine_backend() == SandboxBackend::Seatbelt {
        assert_eq!(wrote, where_hidden_writes_are_refused, "{case}: {facts:?}");
    }
}

/// The facts a spy Codex reported, by name.
fn spy_facts<'a>(reported: impl IntoIterator<Item = &'a str>) -> BTreeMap<String, String> {
    reported
        .into_iter()
        .filter_map(|fact| fact.split_once('='))
        .map(|(name, value)| (name.to_string(), value.trim().to_string()))
        .collect()
}

/// `text` as the spy reports it: quotes and backslashes dropped, line breaks as `|`.
fn as_reported(text: &str) -> String {
    text.replace('\n', "|")
        .chars()
        .filter(|c| *c != '"' && *c != '\\')
        .collect::<String>()
        .trim()
        .to_string()
}

/// An engine over a fresh repository on `machine`, whose person layer is `person_yaml`.
fn spy_engine(machine: &CodexMachine, person_yaml: &str) -> Engine {
    let repo = machine.root.join("repo");
    let person = machine.root.join("person");
    let scratch = machine.root.join("git-scratch");
    for dir in [repo.join(".yunta"), person.clone(), scratch.clone()] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(repo.join(".yunta/config.yaml"), "version: 1\n").unwrap();
    std::fs::write(person.join("config.yaml"), person_yaml).unwrap();
    init_git_repo(&repo, &scratch);
    Engine::open(
        repo,
        person,
        machine.data_dir.clone(),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        false,
        machine.host_paths.clone(),
    )
    .unwrap()
}

/// What the value derives for `provider` asked read-only under `loads: run`, the request model
/// discovery and the probe make, in a stand-in box holding `secrets`.
fn read_only_launch(
    machine: &CodexMachine,
    person_yaml: &str,
    provider: &str,
    secrets: &BTreeMap<String, String>,
) -> ProviderLaunch {
    let config =
        yunta_domain::config::parse_config(person_yaml, yunta_domain::config::ConfigScope::Person)
            .unwrap()
            .config;
    let provider = ProviderId::parse(provider).unwrap();
    let mut request = machine.request(&provider, &config);
    request.state_access = StateAccess::ReadOnly;
    let resolved = resolve_provider(&request, None).unwrap();
    let mut confinement = machine.session_box(&config, "expected", secrets);
    // Its CLI asks the provider through the proxy.
    confinement.network = Network::Proxy(ProxyEndpoint::LoopbackTcp {
        port: 1,
        token: String::new(),
    });
    derive_launch(
        &resolved,
        LaunchSite {
            confinement,
            conversation_dir: &machine.root.join("expected-conversation"),
            run_token: None,
        },
    )
    .unwrap()
}

/// The target of the link `launch` writes at `name` in its built home, or `none`.
fn linked(launch: &ProviderLaunch, name: &str) -> String {
    launch
        .files
        .iter()
        .find_map(|file| match &file.entry {
            LaunchEntry::Link { target } if file.path.ends_with(Path::new("home").join(name)) => {
                Some(target.to_string_lossy().into_owned())
            }
            _ => None,
        })
        .unwrap_or_else(|| "none".to_string())
}

/// The text of the file `launch` writes at `name` in its built home.
fn written(launch: &ProviderLaunch, name: &str) -> String {
    launch
        .files
        .iter()
        .find_map(|file| match &file.entry {
            LaunchEntry::File { text, .. } if file.path.ends_with(Path::new("home").join(name)) => {
                Some(text.clone())
            }
            _ => None,
        })
        .expect("the launch writes the file")
}

/// Every entry under the person's `~/.codex`, with its size and modification time.
fn codex_state(home: &Path) -> BTreeMap<PathBuf, (u64, std::time::SystemTime)> {
    fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, (u64, std::time::SystemTime)>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let meta = std::fs::symlink_metadata(entry.path()).unwrap();
            out.insert(entry.path(), (meta.len(), meta.modified().unwrap()));
            if meta.is_dir() {
                walk(&entry.path(), out);
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(&home.join(".codex"), &mut out);
    out
}

/// Asks the engine for its catalogs live and returns what the spy reported for `provider`.
async fn discovered_facts(engine: &Engine, provider: &str) -> BTreeMap<String, String> {
    let catalogs = engine
        .provider_models(yunta_protocol::methods::Refresh::Now, false)
        .await;
    let catalog = catalogs
        .iter()
        .find(|catalog| catalog.provider.as_str() == provider)
        .unwrap_or_else(|| panic!("a catalog for `{provider}`: {catalogs:?}"));
    assert_eq!(
        catalog.source,
        yunta_protocol::views::ModelListSource::Live,
        "{catalog:?}"
    );
    spy_facts(catalog.models.iter().map(|model| model.id.as_str()))
}

/// Model discovery runs the launch the value derives for it, read-only under `loads: run`, for
/// each credential: the person's login (its built home links the login, readable and never
/// written), a secret (the key in its environment, no login linked) and a gateway (the base URL
/// in its arguments, a key, a proxy), and it reads nothing of the person's Codex history and
/// changes nothing of the person's `~/.codex`.
#[cfg(unix)]
#[tokio::test]
async fn model_discovery_runs_the_launch_the_value_derives_for_each_credential() {
    let key_file_dir = TempDir::new().unwrap();
    let key_file = key_file_dir.path().join("corp-key");
    std::fs::write(&key_file, "sk-corp-discovery\n").unwrap();
    let secret_yaml = format!(
        "version: 1\nsecrets:\n  CORP_KEY:\n    file: \"{}\"\nproviders:\n  codex:\n    cli: codex\n    secrets:\n      - OPENAI_API_KEY: CORP_KEY\n",
        key_file.display()
    );
    let gateway_yaml = format!(
        "version: 1\nsecrets:\n  CORP_KEY:\n    file: \"{}\"\nproviders:\n  corp:\n    cli: codex\n    gateway: https://gw.corp.example\n    secrets:\n      - OPENAI_API_KEY: CORP_KEY\n",
        key_file.display()
    );
    let handed = BTreeMap::from([(
        "OPENAI_API_KEY".to_string(),
        "sk-corp-discovery".to_string(),
    )]);
    for (case, person_yaml, provider, secrets) in [
        (
            "login",
            "version: 1\n".to_string(),
            "codex",
            BTreeMap::new(),
        ),
        ("secret", secret_yaml, "codex", handed.clone()),
        ("gateway", gateway_yaml, "corp", handed.clone()),
    ] {
        let machine = CodexMachine::new();
        std::fs::write(
            machine.home.join(".codex/history.jsonl"),
            "secret-history\n",
        )
        .unwrap();
        plant_spy_codex(&machine, "sk-corp-discovery");
        let engine = spy_engine(&machine, &person_yaml);
        let expected = read_only_launch(&machine, &person_yaml, provider, &secrets);
        let before = codex_state(&machine.home);

        let facts = discovered_facts(&engine, provider).await;
        let codex_home = PathBuf::from(&facts["codex_home"]);
        let folder = |of: Option<&Path>| of.unwrap().to_string_lossy().into_owned();
        let args = expected
            .args(["app-server".to_string(), "--stdio".to_string()])
            .join(" ")
            .replace(
                &folder(expected.confinement.session_dir.as_deref()),
                &folder(codex_home.parent()),
            );
        assert_eq!(
            facts.get("args").map(String::as_str),
            Some(as_reported(&args).as_str()),
            "{case}: {facts:?}"
        );
        assert_eq!(
            facts.get("config").map(String::as_str),
            Some(as_reported(&written(&expected, "config.toml")).as_str()),
            "{case}"
        );
        assert_eq!(
            facts.get("link").map(String::as_str),
            Some(linked(&expected, "auth.json").as_str()),
            "{case}"
        );
        assert!(
            codex_home.starts_with(machine.data_dir.join("b")) && codex_home.ends_with("home"),
            "{case}: {codex_home:?}"
        );
        // The person's login the built home links is read-only to discovery. Without it the
        // built home is the scratch conversation's own, so what the CLI writes there goes with
        // it. Nothing reaches the person's `~/.codex`, which the host shows.
        let (login, key, wrote) = if case == "login" {
            ("readable", "none", "")
        } else {
            ("unreadable", "handed", ",login,home-lock")
        };
        assert_eq!(facts["login"], login, "{case}");
        assert_eq!(facts["key"], key, "{case}");
        assert_eq!(facts["history"], "unreadable", "{case}");
        assert_eq!(facts["proxy"], "set", "{case}");
        assert_spy_wrote(&facts, wrote, case);
        assert_eq!(codex_state(&machine.home), before, "{case}");
        if case == "gateway" {
            assert!(args.contains("https://gw.corp.example"), "{args}");
        }
    }
}

/// Under Yunta's built-in gateway the credential is a run token, which only a run's session is
/// minted, so nothing launches to list models, and the note says where they come from instead.
#[cfg(unix)]
#[tokio::test]
async fn a_model_list_under_the_builtin_gateway_launches_nothing() {
    let machine = CodexMachine::new();
    plant_spy_codex(&machine, "unused");
    let engine = spy_engine(&machine, "version: 1\n");
    engine.set_builtin_gateway_info_hook(Arc::new(|| {
        Some(yunta_providers::launch::BuiltinGateway {
            url: "http://127.0.0.1:18080".to_string(),
            api: yunta_providers::launch::ModelApi::OpenAiResponses,
        })
    }));
    let catalogs = engine
        .provider_models(yunta_protocol::methods::Refresh::Now, false)
        .await;
    let codex = catalogs
        .iter()
        .find(|catalog| catalog.provider.as_str() == "codex")
        .expect("a catalog for codex");
    assert_eq!(
        codex.source,
        yunta_protocol::views::ModelListSource::Unavailable,
        "{codex:?}"
    );
    let note = codex.note.as_deref();
    assert!(
        note.is_some_and(|note| note.starts_with("Codex runs through Yunta's gateway")),
        "{codex:?}"
    );
}

/// The probe runs the launch the value derives for it: its login status reads the login the
/// built home links, its handshake passes, and nothing of the person's Codex history is readable.
/// The spy answers `login status` only when its launch is that one, and says why otherwise. On a
/// backend that cannot let a session replace the login, the session's launch is refused, so the
/// probe says that refusal with its exits and starts nothing.
#[cfg(unix)]
#[tokio::test]
async fn the_probe_runs_the_launch_the_value_derives() {
    let machine = CodexMachine::new();
    std::fs::write(
        machine.home.join(".codex/history.jsonl"),
        "secret-history\n",
    )
    .unwrap();
    plant_spy_codex(&machine, "unused");
    let expected = read_only_launch(&machine, "version: 1\n", "codex", &BTreeMap::new());
    let spy = machine.home.join(".codex/packages/standalone/bin/codex");
    let checking = format!(
        r#"  login) facts=$(launch_facts | tr -d '"\\' | tr '\n' ' ')
    case "$facts" in
      *"/home link={link} login=readable history=unreadable key=none proxy= wrote= "*) printf 'Logged in using ChatGPT\n'; exit 0 ;;
    esac
    printf '%s\n' "$facts" >&2; exit 1 ;;"#,
        link = linked(&expected, "auth.json")
    );
    let script = std::fs::read_to_string(&spy).unwrap().replace(
        r#"  login) launch_facts | tr -d '"\\' | tr '\n' ' '; printf 'Logged in using ChatGPT\n'; exit 0 ;;"#,
        &checking,
    );
    assert!(script.contains("facts=$(launch_facts"), "{script}");
    std::fs::write(&spy, script).unwrap();
    let engine = spy_engine(&machine, &refusing_upstream_proxy().await);

    let result = engine.probe_provider(&local_probe("codex")).await.unwrap();
    assert_eq!(result.plan.loads, yunta_domain::config::LoadsPolicy::Run);
    if machine_backend().replaces_files() {
        assert_eq!(
            result.cli.version.as_deref(),
            Some("0.200.0"),
            "{result:#?}"
        );
        assert_first_steps_passed(&result);
    } else {
        assert_probe_refuses_the_login_file(&result, "codex");
    }
}

/// A person configuration whose public traffic leaves through an upstream proxy that closes
/// every connection, so a probe's host steps answer at once without reaching the internet.
async fn refusing_upstream_proxy() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            drop(stream);
        }
    });
    format!("version: 1\nnetwork:\n  upstream_proxy: \"http://127.0.0.1:{port}\"\n")
}

/// A local caller's probe of `provider` under the run's default `loads:`, with no turn.
fn local_probe(provider: &str) -> yunta_engine::provider_probe::ProbeRequest<'_> {
    yunta_engine::provider_probe::ProbeRequest {
        provider,
        loads: None,
        turn: false,
        include_project: true,
        allow_person: true,
        remote: false,
    }
}

/// The CLI started inside the sandbox, its login was found and its handshake passed.
fn assert_first_steps_passed(result: &yunta_protocol::methods::ProviderProbeResult) {
    use yunta_protocol::methods::{ProbeStepKind, ProbeStepState};
    for kind in [
        ProbeStepKind::Starts,
        ProbeStepKind::Login,
        ProbeStepKind::Handshake,
    ] {
        let step = result
            .proof
            .iter()
            .find(|step| step.step == kind)
            .unwrap_or_else(|| panic!("a `{}` step: {result:#?}", kind.as_str()));
        assert_eq!(step.state, ProbeStepState::Passed, "{result:#?}");
    }
}

/// The probe of a Codex file login under `loads: run` on a backend that cannot let a session
/// replace the login: the plan's credential line carries the session's refusal with its two
/// exits, nothing is started or proven, and the refusal counts once.
fn assert_probe_refuses_the_login_file(
    result: &yunta_protocol::methods::ProviderProbeResult,
    provider: &str,
) {
    use yunta_domain::launch::LaunchPart;
    let credential = result
        .plan
        .lines
        .iter()
        .find(|line| line.part == LaunchPart::Credential)
        .unwrap_or_else(|| panic!("a credential line: {result:#?}"));
    let problem = credential
        .problem
        .as_ref()
        .unwrap_or_else(|| panic!("the credential is stopped: {result:#?}"));
    assert_eq!(problem.code, "login_file_not_shareable", "{result:#?}");
    assert_own_credential_exits(&problem.fix, provider);
    assert_eq!(result.cli.version, None, "{result:#?}");
    assert!(result.proof.is_empty(), "{result:#?}");
    assert_eq!(result.verdict, "Not ready: 1 problem.", "{result:#?}");
}

/// Model discovery and the probe write no CLI state: a Codex that tries to append to the login,
/// replace it, take its locks and start a session directory leaves every entry of the person's
/// `~/.codex` as it was, size and modification time. The probe starts that Codex where a session
/// of it launches; where the session's login is refused, it says so and starts nothing.
#[cfg(unix)]
#[tokio::test]
async fn model_discovery_and_the_probe_leave_the_person_codex_state_untouched() {
    let machine = CodexMachine::new();
    std::fs::write(
        machine.home.join(".codex/history.jsonl"),
        "secret-history\n",
    )
    .unwrap();
    std::fs::write(machine.home.join(".codex/auth.lock"), "").unwrap();
    plant_spy_codex(&machine, "unused");
    let engine = spy_engine(&machine, &refusing_upstream_proxy().await);
    let before = codex_state(&machine.home);
    assert!(before.contains_key(&machine.home.join(".codex/auth.json")));

    let facts = discovered_facts(&engine, "codex").await;
    assert_spy_wrote(&facts, "", "model discovery");
    assert_eq!(codex_state(&machine.home), before, "model discovery");
    let probed = engine.probe_provider(&local_probe("codex")).await.unwrap();
    if machine_backend().replaces_files() {
        assert_first_steps_passed(&probed);
    } else {
        assert_probe_refuses_the_login_file(&probed, "codex");
    }
    assert_eq!(codex_state(&machine.home), before, "the probe");
}

/// A machine with a `claude` that prints its version and nothing else, whose administrator is
/// the test's own user, so the managed settings files the test writes count as the
/// administrator's.
#[cfg(unix)]
fn claude_machine() -> CodexMachine {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    let mut machine = CodexMachine::new();
    let claude = machine.home.join(".codex/packages/standalone/bin/claude");
    std::fs::write(
        &claude,
        "#!/bin/sh\ncase \"${1:-}\" in --version) printf '2.1.352 (Claude Code)\\n' ;; esac\nexit 0\n",
    )
    .unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    machine.host_paths.administrator_uid = std::fs::metadata(&machine.root).unwrap().uid();
    machine
}

/// Writes this operating system's Claude Code managed settings file under the machine's system
/// root and returns where it is.
fn write_claude_managed_settings(machine: &CodexMachine, json: &str) -> PathBuf {
    let file = machine
        .host_paths
        .system_path(if cfg!(target_os = "macos") {
            "/Library/Application Support/ClaudeCode/managed-settings.json"
        } else {
            "/etc/claude-code/managed-settings.json"
        });
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, json).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        // A managed file counts only when neither its group nor others can write it, and a
        // umask of 0002 would leave this one writable by its group.
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    file
}

/// A remote caller's probe of `provider`, with no turn.
fn remote_probe(provider: &str) -> yunta_engine::provider_probe::ProbeRequest<'_> {
    yunta_engine::provider_probe::ProbeRequest {
        allow_person: false,
        remote: true,
        ..local_probe(provider)
    }
}

/// The step of `kind` the probe ran.
fn probe_step<'a>(
    result: &'a yunta_protocol::methods::ProviderProbeResult,
    kind: &yunta_protocol::methods::ProbeStepKind,
) -> &'a yunta_protocol::methods::ProbeStep {
    result
        .proof
        .iter()
        .find(|step| &step.step == kind)
        .unwrap_or_else(|| panic!("a `{}` step: {result:#?}", kind.as_str()))
}

/// What the administrator imposes through Claude Code's managed settings shows under "This
/// machine", and a base URL there that no gateway declares refuses the launch value itself: the
/// plan's route names the gateway to declare, the CLI never starts, and nothing is proven. A
/// remote reader learns the keys, not the file or the values.
///
/// Reached by: `crates/providers/src/machine.rs`, `crates/providers/src/launch/resolve.rs`, `crates/providers/catalog/src/claude.rs`, `crates/sandbox/src/host_paths.rs`
#[cfg(unix)]
#[tokio::test]
async fn the_probe_shows_what_the_machine_imposes_and_stops_at_an_undeclared_managed_base_url() {
    use yunta_domain::launch::LaunchPart;

    let machine = claude_machine();
    let helper = machine.root.join("corp-bin/claude-token");
    let file = write_claude_managed_settings(
        &machine,
        &format!(
            r#"{{"env":{{"ANTHROPIC_BASE_URL":"http://127.0.0.1:18787","ANTHROPIC_AUTH_TOKEN":"sk-managed"}},"apiKeyHelper":"{}"}}"#,
            helper.display()
        ),
    );
    let engine = spy_engine(&machine, "version: 1\n");

    let local = engine.probe_provider(&local_probe("claude")).await.unwrap();
    assert_eq!(local.cli.name, "claude");
    assert_eq!(local.cli.version, None, "{local:#?}");
    assert_eq!(local.cli.path, None, "{local:#?}");
    let seen = local
        .machine
        .as_ref()
        .expect("the machine imposes settings");
    assert_eq!(
        seen.files,
        vec![format!(
            "~/{}",
            file.strip_prefix(&machine.home).unwrap().display()
        )]
    );
    let settings: Vec<(&str, Option<&str>)> = seen
        .settings
        .iter()
        .map(|s| (s.key.as_str(), s.value.as_deref()))
        .collect();
    assert!(
        settings.contains(&("env.ANTHROPIC_BASE_URL", Some("http://127.0.0.1:18787"))),
        "{settings:?}"
    );
    assert!(
        settings.contains(&("env.ANTHROPIC_AUTH_TOKEN", None)),
        "{settings:?}"
    );
    assert_eq!(
        seen.note,
        "Claude Code applies these above anything Yunta passes."
    );
    let route = local
        .plan
        .lines
        .iter()
        .find(|line| line.part == LaunchPart::Route)
        .expect("a route line");
    let problem = route.problem.as_ref().expect("the route is stopped");
    assert_eq!(problem.code, "machine_base_url_undeclared");
    assert!(
        problem
            .message
            .starts_with("http://127.0.0.1:18787 is not declared"),
        "{problem:?}"
    );
    assert!(
        problem.fix.contains("providers.claude.gateway"),
        "{problem:?}"
    );
    assert!(
        problem.fix.contains("http://127.0.0.1:18787"),
        "{problem:?}"
    );
    assert!(local.proof.is_empty(), "{local:#?}");
    assert_eq!(local.verdict, "Not ready: 1 problem.");
    assert!(!serde_json::to_string(&local)
        .unwrap()
        .contains("sk-managed"));

    let remote = engine
        .probe_provider(&remote_probe("claude"))
        .await
        .unwrap();
    let seen = remote
        .machine
        .as_ref()
        .expect("the machine imposes settings");
    assert!(seen.files.is_empty(), "{seen:?}");
    assert!(seen.settings.iter().all(|s| s.value.is_none()), "{seen:?}");
    assert_eq!(remote.cli.path, None);
    let remote_json = serde_json::to_string(&remote).unwrap();
    assert!(
        !remote_json.contains(&machine.root.display().to_string()),
        "{remote_json}"
    );
    assert!(!remote_json.contains("18787"), "{remote_json}");
}

/// What a managed credential helper prints on its standard output: a credential no result,
/// log or event may hold.
const HELPER_STDOUT_MARKER: &str = "helper-stdout-marker-7f3a";

/// Installs the organization's credential helper `script` in a directory of its own on `machine`
/// and returns its path. The organization's layer opens that directory to every box, as an
/// organization that installs its helper outside the system paths does: this machine lives in
/// the system's temporary directory, which `bwrap` hides from every box.
#[cfg(unix)]
fn install_corp_helper(machine: &CodexMachine, script: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = machine.root.join("corp-bin");
    std::fs::create_dir_all(&dir).unwrap();
    let helper = dir.join("claude-token");
    std::fs::write(&helper, script).unwrap();
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        machine.data_dir.join("org-config.yaml"),
        format!(
            "version: 1\npermissions:\n  read:\n    allow:\n      - \"{}\"\n",
            dir.display()
        ),
    )
    .unwrap();
    helper
}

/// Names in the managed settings a credential helper that prints a session file under the home,
/// which the sandbox refuses to read.
#[cfg(unix)]
fn plant_helper_reading_the_home(machine: &CodexMachine) {
    let session_dir = machine.home.join("Library/Application Support/CorpAuth");
    std::fs::create_dir_all(&session_dir).unwrap();
    std::fs::write(session_dir.join("session.json"), HELPER_STDOUT_MARKER).unwrap();
    let helper = install_corp_helper(
        machine,
        &format!(
            "#!/bin/sh\ncat '{}'\n",
            session_dir.join("session.json").display()
        ),
    );
    write_claude_managed_settings(
        machine,
        &format!(r#"{{"apiKeyHelper":"{}"}}"#, helper.display()),
    );
}

/// A managed credential helper the sandbox stops fails inside and works outside: the step shows
/// both exit codes and the first error line, and the fix allows the directory the sandbox
/// refused. Its standard output, a credential, reaches no result, log or event; a remote caller
/// gets the inside run alone.
///
/// Reached by: `crates/providers/src/probe.rs`, `crates/providers/src/machine.rs`
#[cfg(unix)]
#[tokio::test]
async fn a_managed_helper_the_sandbox_stops_fails_inside_and_works_outside() {
    use yunta_protocol::methods::{ProbeStepKind, ProbeStepState};

    const MARKER: &str = HELPER_STDOUT_MARKER;
    let machine = claude_machine();
    plant_helper_reading_the_home(&machine);
    let engine = spy_engine(&machine, &refusing_upstream_proxy().await);

    let local = engine.probe_provider(&local_probe("claude")).await.unwrap();
    let step = probe_step(&local, &ProbeStepKind::Helper);
    assert_eq!(step.state, ProbeStepState::Failed, "{local:#?}");
    assert_eq!(
        step.text,
        "the organization's helper fails inside the sandbox and works outside it"
    );
    assert_eq!(step.seen.len(), 2, "{step:?}");
    assert!(step.seen[0].starts_with("inside   exit 1  "), "{step:?}");
    assert!(
        step.seen[0].contains("~/Library/Application Support/CorpAuth/session.json"),
        "{step:?}"
    );
    assert_eq!(step.seen[1], "outside  exit 0");
    assert_eq!(
        step.fix.as_deref(),
        Some(r#"permissions.read.allow: ["~/Library/Application Support/CorpAuth"]"#),
        "{step:?}"
    );
    let local_json = serde_json::to_string(&local).unwrap();
    assert!(!local_json.contains(MARKER), "{local_json}");
    assert_no_file_holds(&machine.data_dir, MARKER);

    let remote = engine
        .probe_provider(&remote_probe("claude"))
        .await
        .unwrap();
    let step = probe_step(&remote, &ProbeStepKind::Helper);
    assert_eq!(step.state, ProbeStepState::Failed);
    assert_eq!(
        step.text,
        "the organization's helper fails inside the sandbox; not run outside it for a remote caller"
    );
    assert_eq!(step.seen.len(), 1, "{step:?}");
    let remote_json = serde_json::to_string(&remote).unwrap();
    assert!(!remote_json.contains(MARKER), "{remote_json}");
    assert_no_file_holds(&machine.data_dir, MARKER);
}

/// A helper named by a managed settings file the machine's administrator does not own never
/// runs outside the sandbox: someone else could have planted it.
#[cfg(unix)]
#[tokio::test]
async fn a_helper_from_a_file_the_administrator_does_not_own_never_runs_outside() {
    use yunta_protocol::methods::{ProbeStepKind, ProbeStepState};

    let mut machine = claude_machine();
    plant_helper_reading_the_home(&machine);
    machine.host_paths.administrator_uid = machine.host_paths.administrator_uid.wrapping_add(1);
    let engine = spy_engine(&machine, &refusing_upstream_proxy().await);

    let result = engine.probe_provider(&local_probe("claude")).await.unwrap();
    let step = probe_step(&result, &ProbeStepKind::Helper);
    assert_eq!(step.state, ProbeStepState::Failed, "{result:#?}");
    assert_eq!(
        step.text,
        "the organization's helper fails inside the sandbox; not run outside it: the administrator does not own the file that names it"
    );
    assert_eq!(step.seen.len(), 1, "{step:?}");
}

/// The `curl` a spy helper runs to ask for a URL. A helper is a program the organization ships,
/// and `curl` stands for it because it honors the proxy variables the box sets, and both macOS
/// and the Linux CI image carry it at a system path the sandbox lets every command read.
#[cfg(unix)]
fn system_curl() -> &'static str {
    ["/usr/bin/curl", "/bin/curl"]
        .into_iter()
        .find(|path| Path::new(path).is_file())
        .expect("curl at a system path")
}

/// A local HTTP server answering every request with `200 OK`; its port.
#[cfg(unix)]
async fn http_answering_ok() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = [0_u8; 4096];
                if stream.read(&mut request).await.unwrap_or(0) > 0 {
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        )
                        .await;
                }
            });
        }
    });
    port
}

/// Names in the managed settings, beside `settings`, a credential helper that runs `curl` with
/// `args` and fails when the answer does not come.
#[cfg(unix)]
fn plant_helper_asking_for(machine: &CodexMachine, args: &str, settings: &str) {
    let helper = install_corp_helper(
        machine,
        &format!(
            "#!/bin/sh\n{} -sSf --max-time 10 -o /dev/null {args} || exit 7\nprintf '%s' '{HELPER_STDOUT_MARKER}'\n",
            system_curl()
        ),
    );
    write_claude_managed_settings(
        machine,
        &format!(r#"{{{settings}"apiKeyHelper":"{}"}}"#, helper.display()),
    );
}

/// A managed helper that asks for a host the launch does not open runs with the session's
/// network: the proxy refuses the host by name, before any lookup (the name cannot resolve, and
/// the reason is the allowlist's), and the step shows that denial with the network fix, never a
/// read path to allow. Outside the sandbox the host answers: `curl` resolves its name to a local
/// server there, which is how the organization's network would answer it.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/confinement.rs`, `crates/sandbox/src/proxy.rs`, `crates/providers/src/probe.rs`
#[cfg(unix)]
#[tokio::test]
async fn a_managed_helper_asking_for_a_host_the_launch_does_not_open_is_denied_by_the_proxy() {
    use yunta_protocol::methods::{ProbeStepKind, ProbeStepState};

    let port = http_answering_ok().await;
    let machine = claude_machine();
    plant_helper_asking_for(
        &machine,
        &format!(
            "--resolve not-opened.invalid:{port}:127.0.0.1 http://not-opened.invalid:{port}/token"
        ),
        "",
    );
    let engine = spy_engine(&machine, &refusing_upstream_proxy().await);

    let local = engine.probe_provider(&local_probe("claude")).await.unwrap();
    let step = probe_step(&local, &ProbeStepKind::Helper);
    assert_eq!(step.state, ProbeStepState::Failed, "{local:#?}");
    assert_eq!(
        step.text,
        "the organization's helper fails inside the sandbox and works outside it"
    );
    assert_eq!(
        step.seen.iter().map(|line| &line[..9]).collect::<Vec<_>>(),
        vec!["inside   ", "denied   ", "outside  "],
        "{step:?}"
    );
    assert!(step.seen[0].starts_with("inside   exit 7"), "{step:?}");
    assert_eq!(
        step.seen[1],
        format!("denied   not-opened.invalid:{port} (host_not_allowed)"),
        "{step:?}"
    );
    assert_eq!(
        step.fix.as_deref(),
        Some("add the required host to `network.hosts` or configure a gateway"),
        "{step:?}"
    );
    let local_json = serde_json::to_string(&local).unwrap();
    assert!(
        !local_json.contains("permissions.read.allow"),
        "{local_json}"
    );
    assert!(!local_json.contains(HELPER_STDOUT_MARKER), "{local_json}");
}

/// A managed helper that reaches what the launch opens, here the gateway declared at the origin
/// the managed settings impose, works inside the sandbox; the plan's credential line names the
/// organization's helper from the launch value, and the turn after it shares the session's
/// network.
///
/// Reached by: `crates/engine/src/exec_loop/confinement.rs`, `crates/providers/src/launch/resolve.rs`, `crates/providers/src/probe.rs`
#[cfg(unix)]
#[tokio::test]
async fn a_managed_helper_reaching_what_the_launch_opens_works_inside() {
    use yunta_domain::launch::LaunchPart;
    use yunta_protocol::methods::{ProbeStepKind, ProbeStepState};

    let origin = format!("http://127.0.0.1:{}", http_answering_ok().await);
    let machine = claude_machine();
    plant_helper_asking_for(
        &machine,
        &format!("{origin}/token"),
        &format!(r#""env":{{"ANTHROPIC_BASE_URL":"{origin}"}},"#),
    );
    let engine = spy_engine(
        &machine,
        &format!(
            "{}providers:\n  claude:\n    cli: claude\n    gateway:\n      url: \"{origin}\"\n      access: private\n",
            refusing_upstream_proxy().await
        ),
    );
    engine.set_provider_factory(
        yunta_testkit::agent_double::ProtocolTestProvider::auto_fulfill_factory(),
    );

    let local = engine
        .probe_provider(&yunta_engine::provider_probe::ProbeRequest {
            turn: true,
            ..local_probe("claude")
        })
        .await
        .unwrap();
    let step = probe_step(&local, &ProbeStepKind::Helper);
    assert_eq!(step.state, ProbeStepState::Passed, "{local:#?}");
    assert_eq!(
        step.text,
        "the organization's helper works inside the sandbox, as Claude Code runs it"
    );
    let credential = local
        .plan
        .lines
        .iter()
        .find(|line| line.part == LaunchPart::Credential)
        .expect("a credential line");
    assert_eq!(
        credential.text,
        "the organization's helper, run by Claude Code inside the sandbox"
    );
    assert_eq!(credential.detail, None);
    let turn = probe_step(&local, &ProbeStepKind::Turn);
    assert_eq!(turn.state, ProbeStepState::Passed, "{local:#?}");
    assert!(!serde_json::to_string(&local)
        .unwrap()
        .contains(HELPER_STDOUT_MARKER));
}

/// No file under `dir` holds `needle`.
fn assert_no_file_holds(dir: &Path, needle: &str) {
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&next) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if let Ok(bytes) = std::fs::read(&path) {
                assert!(
                    !String::from_utf8_lossy(&bytes).contains(needle),
                    "{} holds {needle}",
                    path.display()
                );
            }
        }
    }
}

/// The top-level `secrets:` block that names `CORP_KEY`, a key in a file on `machine`. A provider
/// that carries its credential in it ([`CORP_KEY_ENTRY`]) launches on every backend, since no
/// login file has to be replaced, so a probe whose subject is not the login takes it.
fn corp_key_secret(machine: &CodexMachine) -> String {
    let key = machine.root.join("corp-key");
    std::fs::write(&key, "sk-corp-probe\n").unwrap();
    format!("secrets:\n  CORP_KEY:\n    file: \"{}\"\n", key.display())
}

/// The `secrets:` entry of a provider under `providers:` that carries its Codex key in
/// `CORP_KEY`.
const CORP_KEY_ENTRY: &str = "    secrets:\n      - OPENAI_API_KEY: CORP_KEY\n";

/// A host whose certificate comes from an issuer the launch's roots lack fails its step with
/// the `network.ca_bundle` fix and stops the turn; once the bundle holds the issuer the step
/// passes, the provider is ready, and a turn is sent only when asked. The provider carries its
/// key in a secret.
///
/// Reached by: `crates/sandbox/src/endpoint_trust.rs`, `crates/sandbox/src/ca_bundle.rs`
#[cfg(unix)]
#[tokio::test]
async fn the_probe_proves_host_certificates_against_the_launch_roots_and_turns_only_when_asked() {
    use yunta_protocol::methods::{ProbeStepKind, ProbeStepState};

    let (root_pem, leaf, key) = private_issuer();
    let port = tls_listener(leaf, key).await;
    let gateway = format!(
        "providers:\n  corp:\n    cli: codex\n    gateway:\n      url: \"https://localhost:{port}\"\n      access: private\n{CORP_KEY_ENTRY}"
    );
    let host = ProbeStepKind::Host {
        host: "localhost".to_string(),
    };
    let engine_trusting = |bundle_holds_issuer: bool| {
        let machine = CodexMachine::new();
        plant_spy_codex(&machine, "unused");
        let network = if bundle_holds_issuer {
            let bundle = machine.root.join("corp-ca.pem");
            std::fs::write(&bundle, &root_pem).unwrap();
            format!("network:\n  ca_bundle: \"{}\"\n", bundle.display())
        } else {
            String::new()
        };
        let engine = spy_engine(
            &machine,
            &format!(
                "version: 1\n{}{network}{gateway}",
                corp_key_secret(&machine)
            ),
        );
        engine.set_provider_factory(
            yunta_testkit::agent_double::ProtocolTestProvider::auto_fulfill_factory(),
        );
        (machine, engine)
    };

    let (_untrusted_machine, untrusted) = engine_trusting(false);
    let refused = untrusted
        .probe_provider(&yunta_engine::provider_probe::ProbeRequest {
            turn: true,
            ..local_probe("corp")
        })
        .await
        .unwrap();
    let step = probe_step(&refused, &host);
    assert_eq!(step.state, ProbeStepState::Failed, "{refused:#?}");
    assert_eq!(
        step.fix.as_deref(),
        Some("add the issuer's root certificate to the file `network.ca_bundle` names")
    );
    let turn = probe_step(&refused, &ProbeStepKind::Turn);
    assert_eq!(turn.state, ProbeStepState::NotRun);
    assert_eq!(turn.text, "no turn sent: a step above failed");

    let (_trusted_machine, trusted) = engine_trusting(true);
    let ready = trusted.probe_provider(&local_probe("corp")).await.unwrap();
    assert_eq!(
        probe_step(&ready, &host).state,
        ProbeStepState::Passed,
        "{ready:#?}"
    );
    assert_eq!(
        probe_step(&ready, &host).text,
        "localhost answers, certificate trusted"
    );
    let turn = probe_step(&ready, &ProbeStepKind::Turn);
    assert_eq!(turn.state, ProbeStepState::NotRun);
    assert_eq!(
        turn.text,
        "no turn sent. `--turn` sends one and spends tokens."
    );
    assert_eq!(ready.verdict, "Ready.", "{ready:#?}");

    let turned = trusted
        .probe_provider(&yunta_engine::provider_probe::ProbeRequest {
            turn: true,
            ..local_probe("corp")
        })
        .await
        .unwrap();
    let turn = probe_step(&turned, &ProbeStepKind::Turn);
    assert_eq!(turn.state, ProbeStepState::Passed, "{turned:#?}");
    assert_eq!(turn.text, "one turn sent and answered");
    assert!(turned.ready(), "{turned:#?}");
}

/// The CLI error text a failed probe turn carries.
const TURN_ERROR_MARKER: &str = "cli-turn-error-marker in /private/var/daemon-only";

/// A turn that fails shows the CLI's error to a local caller and one fixed line to a remote
/// caller, whose result carries none of the CLI's text. The provider carries its key in a
/// secret.
/// Reached by: `crates/engine/src/provider_probe.rs`
#[cfg(unix)]
#[tokio::test]
async fn a_failed_probe_turn_shows_the_cli_error_locally_and_a_fixed_line_remotely() {
    use yunta_protocol::methods::{ProbeStepKind, ProbeStepState};
    use yunta_testkit::agent_double::{ProtocolTestMode, ProtocolTestProvider, TestProviderTrace};

    let (root_pem, leaf, key) = private_issuer();
    let port = tls_listener(leaf, key).await;
    let machine = CodexMachine::new();
    plant_spy_codex(&machine, "unused");
    let bundle = machine.root.join("corp-ca.pem");
    std::fs::write(&bundle, &root_pem).unwrap();
    // The organization's layer, which a remote caller's probe reads too.
    std::fs::create_dir_all(&machine.data_dir).unwrap();
    std::fs::write(
        machine.data_dir.join("org-config.yaml"),
        format!(
            "version: 1\n{}network:\n  ca_bundle: \"{}\"\nproviders:\n  corp:\n    cli: codex\n    gateway:\n      url: \"https://localhost:{port}\"\n      access: private\n{CORP_KEY_ENTRY}",
            corp_key_secret(&machine),
            bundle.display()
        ),
    )
    .unwrap();
    let engine = spy_engine(&machine, "version: 1\n");
    engine.set_provider_factory(ProtocolTestProvider::factory(
        ProtocolTestMode::FailsFirst {
            message: TURN_ERROR_MARKER.to_string(),
            fail_count: usize::MAX,
        },
        TestProviderTrace::new(),
    ));

    for (remote, seen) in [
        (false, TURN_ERROR_MARKER),
        (
            true,
            "the CLI's error stays on the daemon's machine; a probe run there shows it",
        ),
    ] {
        let request = if remote {
            remote_probe("corp")
        } else {
            local_probe("corp")
        };
        let result = engine
            .probe_provider(&yunta_engine::provider_probe::ProbeRequest {
                turn: true,
                ..request
            })
            .await
            .unwrap();
        let turn = probe_step(&result, &ProbeStepKind::Turn);
        assert_eq!(turn.state, ProbeStepState::Failed, "{result:#?}");
        assert_eq!(turn.text, "the turn failed");
        assert_eq!(turn.seen, vec![seen.to_string()], "remote: {remote}");
        assert_eq!(
            serde_json::to_string(&result)
                .unwrap()
                .contains("cli-turn-error-marker"),
            !remote,
            "{result:#?}"
        );
    }
}

/// A gateway whose URL a host command prints: the probe reads that source once, also when it
/// sends a turn, so the launch the turn derives and the network the steps bound hold one URL.
/// The provider carries its key in a secret.
#[cfg(unix)]
#[tokio::test]
async fn the_probe_reads_a_gateways_source_once_also_when_it_sends_a_turn() {
    use yunta_protocol::methods::{ProbeStepKind, ProbeStepState};

    let (root_pem, leaf, key) = private_issuer();
    let port = tls_listener(leaf, key).await;
    let machine = CodexMachine::new();
    plant_spy_codex(&machine, "unused");
    let bundle = machine.root.join("corp-ca.pem");
    std::fs::write(&bundle, &root_pem).unwrap();
    let reads = machine.root.join("gateway-source-reads");
    let engine = spy_engine(
        &machine,
        &format!(
            "version: 1\n{}network:\n  ca_bundle: \"{}\"\nproviders:\n  corp:\n    cli: codex\n    gateway:\n      exec: [/bin/sh, -c, \"echo read >> '{}' && echo https://localhost:{port}\"]\n      access: private\n{CORP_KEY_ENTRY}",
            corp_key_secret(&machine),
            bundle.display(),
            reads.display()
        ),
    );
    engine.set_provider_factory(
        yunta_testkit::agent_double::ProtocolTestProvider::auto_fulfill_factory(),
    );

    let turned = engine
        .probe_provider(&yunta_engine::provider_probe::ProbeRequest {
            turn: true,
            ..local_probe("corp")
        })
        .await
        .unwrap();
    let turn = probe_step(&turned, &ProbeStepKind::Turn);
    assert_eq!(turn.state, ProbeStepState::Passed, "{turned:#?}");
    assert_eq!(std::fs::read_to_string(&reads).unwrap(), "read\n");
}

/// What refuses a session refuses the probe, with or without a turn. A file the CLI must not
/// change that links out of a directory a session writes stops a session's launch on every
/// sandbox, though a launch that writes no CLI state would keep it read-only; the probe's plan
/// shows that issue on the line of its part, nothing is started or proven, and the issue counts
/// once, also when a turn is asked.
///
/// Reached by: `crates/providers/src/launch/resolve.rs`
#[cfg(unix)]
#[tokio::test]
async fn the_probe_says_what_refuses_a_session_once_with_or_without_a_turn() {
    use std::os::unix::fs::PermissionsExt as _;
    use yunta_domain::launch::LaunchPart;

    let machine = CodexMachine::new();
    let agy = machine.home.join(".codex/packages/standalone/bin/agy");
    std::fs::write(&agy, "#!/bin/sh\nprintf 'agy 1.4.0\\n'\n").unwrap();
    std::fs::set_permissions(&agy, std::fs::Permissions::from_mode(0o755)).unwrap();
    let dotfiles = machine.home.join("dotfiles/settings.json");
    std::fs::create_dir_all(dotfiles.parent().unwrap()).unwrap();
    std::fs::write(&dotfiles, "{}").unwrap();
    let settings = machine.home.join(".gemini/antigravity-cli/settings.json");
    std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&dotfiles, &settings).unwrap();
    let engine = spy_engine(&machine, &refusing_upstream_proxy().await);

    for turn in [false, true] {
        let result = engine
            .probe_provider(&yunta_engine::provider_probe::ProbeRequest {
                turn,
                ..local_probe("antigravity")
            })
            .await
            .unwrap();
        let home = result
            .plan
            .lines
            .iter()
            .find(|line| line.part == LaunchPart::Home)
            .unwrap_or_else(|| panic!("a home line: {result:#?}"));
        let problem = home
            .problem
            .as_ref()
            .unwrap_or_else(|| panic!("turn {turn}: the home is stopped: {result:#?}"));
        assert_eq!(problem.code, "protected_symlink_escape", "{result:#?}");
        assert!(
            problem
                .message
                .contains("~/.gemini/antigravity-cli/settings.json"),
            "{problem:?}"
        );
        assert_eq!(result.cli.version, None, "turn {turn}: {result:#?}");
        assert!(result.proof.is_empty(), "turn {turn}: {result:#?}");
        assert_eq!(result.problems, 1, "turn {turn}: {result:#?}");
        assert_eq!(result.verdict, "Not ready: 1 problem.");
    }
}

/// `--loads person` launches the person's own CLI configuration: the plan says so.
#[cfg(unix)]
#[tokio::test]
async fn the_probe_under_loads_person_plans_the_person_own_configuration() {
    use yunta_domain::launch::LaunchPart;

    let machine = CodexMachine::new();
    plant_spy_codex(&machine, "unused");
    let engine = spy_engine(&machine, &refusing_upstream_proxy().await);
    let result = engine
        .probe_provider(&yunta_engine::provider_probe::ProbeRequest {
            loads: Some(LoadsPolicy::Person),
            ..local_probe("codex")
        })
        .await
        .unwrap();
    assert_eq!(result.plan.loads, LoadsPolicy::Person);
    let home = result
        .plan
        .lines
        .iter()
        .find(|line| line.part == LaunchPart::Home)
        .expect("a home line");
    assert_eq!(
        home.text, "your ~/.codex, with everything you configured",
        "{result:#?}"
    );
    assert_first_steps_passed(&result);
}

/// `box.run --provider` takes the provider's network and base URL from the value: the variable
/// and URL `command_base_url` names, a proxy, and neither the key nor its secret source.
#[cfg(unix)]
#[tokio::test]
async fn box_run_with_a_gateway_takes_the_base_url_the_value_names() {
    let machine = CodexMachine::new();
    let marker = machine.root.join("secret-ran");
    let person_yaml = format!(
        "version: 1\nsecrets:\n  CORP_KEY:\n    exec: [sh, -c, \"touch '{}' && echo sk-corp\"]\nproviders:\n  corp:\n    cli: codex\n    gateway: https://gw.corp.example\n    secrets:\n      - OPENAI_API_KEY: CORP_KEY\n",
        marker.display()
    );
    let engine = spy_engine(&machine, &person_yaml);
    let config =
        yunta_domain::config::parse_config(&person_yaml, yunta_domain::config::ConfigScope::Person)
            .unwrap()
            .config;
    let provider = ProviderId::parse("corp").unwrap();
    let mut request = machine.request(&provider, &config);
    request.state_access = StateAccess::ReadOnly;
    let (variable, url) = resolve_provider(&request, None)
        .unwrap()
        .network()
        .command_base_url()
        .expect("a gateway names a base URL");
    assert_eq!(variable, "OPENAI_BASE_URL");

    let ran = engine
        .box_run_with_provider(
            &[format!(
                "echo URL=${variable}; echo KEY=${{OPENAI_API_KEY:-}}; echo PROXY=${{HTTPS_PROXY:+set}}"
            )],
            Some("corp"),
            true,
            false,
        )
        .await
        .unwrap();
    assert_eq!(ran.exit_code, Some(0), "{ran:?}");
    assert!(ran.stdout.contains(&format!("URL={url}\n")), "{ran:?}");
    assert!(ran.stdout.contains("KEY=\n"), "{ran:?}");
    assert!(ran.stdout.contains("PROXY=set\n"), "{ran:?}");
    assert!(!marker.exists(), "box.run never runs a secret source");
}

#[tokio::test]
async fn network_ca_bundle_stages_0444_and_sets_all_seven_tls_env_vars() {
    let td = TempDir::new().unwrap();
    let home = td.path().join("home");
    let data = td.path().join("data");
    let repo = td.path().join("repo");
    let sess = td.path().join("sess");
    let ca_dir = td.path().join("certs");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&sess).unwrap();
    std::fs::create_dir_all(&ca_dir).unwrap();

    let ca_file = ca_dir.join("corp.pem");
    std::fs::write(&ca_file, root_pem("corp-root")).unwrap();
    let host = HostConfig {
        network_ca_bundle: Some(ca_file.to_string_lossy().into_owned()),
        ..HostConfig::default()
    };
    let bundle = yunta_engine::trust::load_ca_bundle(
        &host,
        &yunta_testkit::host::host_paths(home.clone()),
        &data,
        &[&repo],
    )
    .expect("CA bundle load");

    let mut conf = yunta_sandbox::confinement::Confinement {
        tree: repo.clone(),
        writable: vec![repo.clone()],
        protected: Vec::new(),
        unreadable: Vec::new(),
        readable: Vec::new(),
        network: yunta_sandbox::confinement::Network::None,
        sockets: Vec::new(),
        system: Vec::new(),
        env_endpoints: Vec::new(),
        env: BTreeMap::new(),
        limits: yunta_sandbox::confinement::ResourceLimits::default(),
        loopback_ipc: false,
        denied_loopback_ports: Vec::new(),
        pinned_loopback: Vec::new(),
        readonly_file_overlays: Vec::new(),
        replaceable: Vec::new(),
        session_dir: Some(sess.clone()),
        cache_templates: None,
        tools_home: None,
        marker_dir: None,
        external: false,
        helper_binary: None,
    };
    bundle
        .stage(&sess, &mut conf)
        .await
        .expect("CA bundle staging");
    let corp_ca_path = sess.join("corp-ca.pem");
    let combined_bundle_path = sess.join("ca-bundle.pem");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        for staged in [&corp_ca_path, &combined_bundle_path] {
            let mode = std::fs::metadata(staged).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o444);
        }
    }
    assert!(conf.protected.contains(&corp_ca_path));
    assert!(conf.protected.contains(&combined_bundle_path));
    assert!(!conf.readable.contains(&corp_ca_path));
    assert!(!conf.readable.contains(&combined_bundle_path));
    assert_eq!(
        conf.env.get("NODE_EXTRA_CA_CERTS").map(String::as_str),
        Some(corp_ca_path.to_string_lossy().as_ref())
    );
    for var in [
        "SSL_CERT_FILE",
        "REQUESTS_CA_BUNDLE",
        "CURL_CA_BUNDLE",
        "GIT_SSL_CAINFO",
        "CARGO_HTTP_CAINFO",
        "CODEX_CA_CERTIFICATE",
    ] {
        assert_eq!(
            conf.env.get(var).map(String::as_str),
            Some(combined_bundle_path.to_string_lossy().as_ref()),
            "missing TLS env var {var}"
        );
    }
}

/// A self-signed root certificate named `name`, in PEM.
fn root_pem(name: &str) -> String {
    let mut params = rcgen::CertificateParams::new(vec![name.to_string()]).unwrap();
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    params
        .self_signed(&rcgen::KeyPair::generate().unwrap())
        .unwrap()
        .pem()
}

/// A repository whose `demo` workflow waits at a gate, then runs the project command `check`,
/// which reads the secret `APP_TOKEN` through an egress proxy for `example.com`. Its `outer`
/// workflow does the same through a call to `demo`.
struct HostConfigRepo {
    td: TempDir,
    repo: std::path::PathBuf,
    person: std::path::PathBuf,
    data: std::path::PathBuf,
}

impl HostConfigRepo {
    fn new(check_cmd: &str) -> Self {
        let td = TempDir::new().unwrap();
        let repo = td.path().join("repo");
        let person = td.path().join("person");
        let data = td.path().join("data");
        let scratch = td.path().join("git-scratch");
        for dir in [&repo.join(".yunta/workflows"), &person, &data, &scratch] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(
            repo.join(".yunta/config.yaml"),
            format!(
                "version: 1\ncommands:\n  check:\n    cmd: '{check_cmd}'\n    secrets: [APP_TOKEN]\n    network: [example.com]\n"
            ),
        )
        .unwrap();
        std::fs::write(
            repo.join(".yunta/workflows/demo.yaml"),
            concat!(
                "version: 1\n",
                "defaults:\n",
                "  on_failure: { \"*\": ask }\n",
                "nodes:\n",
                "  entry:\n",
                "    kind: gate\n",
                "    options:\n",
                "      - id: go\n",
                "        label: Go\n",
                "  step:\n",
                "    kind: command\n",
                "    after: [entry]\n",
                "    run: check\n",
            ),
        )
        .unwrap();
        std::fs::write(
            repo.join(".yunta/workflows/outer.yaml"),
            concat!(
                "version: 1\n",
                "defaults:\n",
                "  on_failure: { \"*\": ask }\n",
                "nodes:\n",
                "  sub:\n",
                "    kind: call\n",
                "    workflow: demo\n",
            ),
        )
        .unwrap();
        init_git_repo(&repo, &scratch);
        Self {
            td,
            repo,
            person,
            data,
        }
    }

    /// Writes `body` to a file under the temporary directory and returns its path.
    fn file(&self, name: &str, body: &str) -> String {
        let path = self.td.path().join(name);
        std::fs::write(&path, body).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn org_layer(&self, yaml: &str) {
        std::fs::write(self.data.join("org-config.yaml"), yaml).unwrap();
    }

    fn person_layer(&self, yaml: &str) {
        std::fs::write(self.person.join("config.yaml"), yaml).unwrap();
    }

    fn engine(&self) -> Engine {
        Engine::open(
            self.repo.clone(),
            self.person.clone(),
            self.data.clone(),
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(self.td.path().join("home")),
        )
        .unwrap()
    }
}

fn run_created_bytes(engine: &Engine, run_id: &RunId) -> Vec<u8> {
    let events = engine.events_for_run(run_id).unwrap();
    assert!(matches!(
        events[0].body,
        yunta_domain::event::EventBody::RunCreated { .. }
    ));
    serde_json::to_vec(&events[0]).unwrap()
}

async fn pass_gate(
    engine: &Engine,
    run_id: &RunId,
) -> Result<yunta_protocol::views::RunView, yunta_protocol::error::ProtocolError> {
    let state = engine.fold_run_state(run_id).unwrap();
    let decision_id = state
        .open_decisions
        .keys()
        .next()
        .cloned()
        .expect("entry gate open");
    engine
        .resolve_decision(
            &yunta_protocol::methods::DecisionResolveParams {
                run_id: run_id.clone(),
                decision_id,
                option: yunta_domain::id::OptionId::parse("go").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
                outside_plan: None,
            },
            yunta_domain::event::Actor::person("alice", yunta_domain::event::Surface::Cli),
        )
        .await
}

fn resume_params(run_id: &RunId) -> yunta_protocol::methods::RunResumeParams {
    yunta_protocol::methods::RunResumeParams {
        run_id: run_id.clone(),
        agent_profile_override: None,
        model: None,
        grant: None,
    }
}

/// Reached by: `crates/engine/src/exec_loop/judge.rs`, `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/closing.rs`, `crates/engine/src/exec_loop/tasks.rs`, `crates/engine/src/environments.rs`
#[tokio::test]
async fn a_resumed_run_launches_with_the_trusted_layers_it_finds_and_keeps_its_run_created() {
    use yunta_domain::event::{Actor, RunStatus, Surface};

    let pem_b = root_pem("corp-b");
    // A base64 line of the certificate body: shell-safe unquoted inside the YAML-quoted command.
    let marker_b = pem_b.lines().nth(1).unwrap().to_string();
    let fx = HostConfigRepo::new(&format!(
        r#"test "$APP_TOKEN" = rotated && grep -qF {marker_b} "$NODE_EXTRA_CA_CERTS""#
    ));
    let token_a = fx.file("token-a", "original");
    let token_b = fx.file("token-b", "rotated");
    let ca_a = fx.file("corp-a.pem", &root_pem("corp-a"));
    let ca_b = fx.file("corp-b.pem", &pem_b);
    fx.org_layer(&format!(
        "version: 1\nnetwork:\n  ca_bundle: \"{ca_a}\"\n  upstream_proxy: \"http://svc:secret@proxy.corp:8080\"\nsecrets:\n  APP_TOKEN: {{ file: \"{token_a}\" }}\n"
    ));
    let engine = fx.engine();
    let run = engine
        .start_run(
            &RunRequest {
                workflow: "demo".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let created = run_created_bytes(&engine, &run.id);
    let created_text = String::from_utf8(created.clone()).unwrap();
    for host_value in [&token_a, &ca_a, "proxy.corp"] {
        assert!(
            !created_text.contains(host_value),
            "run_created must freeze no host value, found `{host_value}` in {created_text}"
        );
    }
    let project_blob = engine
        .fold_run_state(&run.id)
        .unwrap()
        .project_config_blob
        .expect("the run records the project file it started with");
    engine.gc(false).unwrap();
    assert!(
        engine.blobs().get(&project_blob).is_ok(),
        "the project file a run started with survives GC, because every launch reads it"
    );

    engine
        .stop_run(&run.id, Actor::person("alice", Surface::Cli))
        .await
        .unwrap();
    // The trusted layer rotates the secret source, the CA bundle and the proxy credential.
    fx.org_layer(&format!(
        "version: 1\nnetwork:\n  ca_bundle: \"{ca_b}\"\n  upstream_proxy: \"http://svc:rotated@proxy.corp:8080\"\nsecrets:\n  APP_TOKEN: {{ file: \"{token_b}\" }}\n"
    ));
    // A live project file the run did not start with changes nothing, even when it no longer parses.
    std::fs::write(
        fx.repo.join(".yunta/config.yaml"),
        "version: 1\ncommands: [",
    )
    .unwrap();
    engine
        .resume_run(
            &resume_params(&run.id),
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let view = pass_gate(&engine, &run.id).await.unwrap();
    let events = engine.events_for_run(&run.id).unwrap();
    assert_eq!(
        view.status,
        RunStatus::Finished,
        "the command must launch with the rotated secret source and CA bundle: {events:#?}"
    );
    assert_eq!(
        run_created_bytes(&engine, &run.id),
        created,
        "run_created stays byte-identical across launches that read a changed host config"
    );
}

/// The open failure decision of `run_id` and the launch issues it shows. Fails when the run
/// stopped as an engine fault instead.
fn open_launch_refusal(
    engine: &Engine,
    run_id: &RunId,
) -> (
    yunta_domain::id::DecisionId,
    Vec<yunta_protocol::views::LaunchIssueView>,
) {
    let state = engine.fold_run_state(run_id).unwrap();
    let events = engine.events_for_run(run_id).unwrap();
    assert_eq!(state.stop_reason, None, "{events:#?}");
    let view = engine.get_run(run_id).unwrap();
    let decision = view
        .decisions
        .iter()
        .find(|d| d.open && d.kind == yunta_domain::event::DecisionKind::Failure)
        .unwrap_or_else(|| panic!("the failure decision opens: {events:#?}"));
    let shown = engine.get_decision(run_id, &decision.id).unwrap();
    (decision.id.clone(), shown.launch_issues)
}

/// Chooses retry on the failure decision `decision_id` of `run_id`.
async fn retry(
    engine: &Engine,
    run_id: &RunId,
    decision_id: yunta_domain::id::DecisionId,
) -> yunta_protocol::views::RunView {
    engine
        .resolve_decision(
            &yunta_protocol::methods::DecisionResolveParams {
                run_id: run_id.clone(),
                decision_id,
                option: yunta_domain::id::OptionId::parse("retry").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
                outside_plan: None,
            },
            yunta_domain::event::Actor::person("alice", yunta_domain::event::Surface::Cli),
        )
        .await
        .unwrap()
}

/// Reached by: `crates/engine/src/exec_loop/judge.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_host_config_broken_after_start_fails_the_next_command_into_its_failure_decision() {
    use yunta_domain::event::{Actor, RunStatus, Surface};

    let fx = HostConfigRepo::new(r#"test "$APP_TOKEN" = original"#);
    let token = fx.file("token", "original");
    let org_yaml = format!("version: 1\nsecrets:\n  APP_TOKEN: {{ file: \"{token}\" }}\n");
    fx.org_layer(&org_yaml);
    let engine = fx.engine();
    let run = engine
        .start_run(
            &RunRequest {
                workflow: "demo".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let created = run_created_bytes(&engine, &run.id);

    fx.org_layer("version: 1\nsecrets: [\n");
    let view = pass_gate(&engine, &run.id)
        .await
        .expect("a command whose host config does not resolve fails its visit");
    assert_eq!(view.status, RunStatus::Waiting);
    let (decision, issues) = open_launch_refusal(&engine, &run.id);
    assert_eq!(issues.len(), 1, "{issues:#?}");
    assert_eq!(issues[0].code, "config_invalid");
    assert!(issues[0].message.contains("org-config.yaml"), "{issues:#?}");

    fx.org_layer(&org_yaml);
    let view = retry(&engine, &run.id, decision).await;
    let events = engine.events_for_run(&run.id).unwrap();
    assert_eq!(view.status, RunStatus::Finished, "{events:#?}");
    assert_eq!(run_created_bytes(&engine, &run.id), created);
}

/// Reached by: `crates/engine/src/exec_loop/confinement.rs`, `crates/engine/src/exec_loop/judge.rs`
#[tokio::test]
async fn a_secret_the_host_config_stops_giving_fails_the_command_into_its_failure_decision() {
    use yunta_domain::event::{Actor, RunStatus, Surface};

    #[derive(Clone, Copy, Debug)]
    enum Loss {
        /// The trusted layer no longer declares the name.
        Undeclared,
        /// The trusted layer points the name at a source that gives no value.
        NoValue,
        /// The trusted layer points the name at a helper that fails after printing a credential
        /// on its error stream.
        HelperFails,
    }

    // `outer` reaches the command through a call, so the secret belongs to an active call frame.
    for (workflow, loss) in [
        ("demo", Loss::Undeclared),
        ("demo", Loss::NoValue),
        ("demo", Loss::HelperFails),
        ("outer", Loss::Undeclared),
    ] {
        let fx = HostConfigRepo::new(r#"test "$APP_TOKEN" = original"#);
        let token = fx.file("token", "original");
        let org_yaml = format!("version: 1\nsecrets:\n  APP_TOKEN: {{ file: \"{token}\" }}\n");
        fx.org_layer(&org_yaml);
        let engine = fx.engine();
        let run = engine
            .start_run(
                &RunRequest {
                    workflow: workflow.into(),
                    ..Default::default()
                },
                Actor::person("alice", Surface::Cli),
            )
            .await
            .unwrap();

        let (lost_yaml, why) = match loss {
            Loss::Undeclared => ("version: 1\n".to_string(), "is not declared"),
            Loss::NoValue => (
                format!(
                    "version: 1\nsecrets:\n  APP_TOKEN: {{ file: \"{}\" }}\n",
                    fx.td.path().join("absent-token").display()
                ),
                "gives no value",
            ),
            Loss::HelperFails => (
                "version: 1\nsecrets:\n  APP_TOKEN:\n    exec: [/bin/sh, -c, \"printf token=abc123 >&2; exit 3\"]\n"
                    .to_string(),
                "exited with status 3",
            ),
        };
        fx.org_layer(&lost_yaml);
        pass_gate(&engine, &run.id)
            .await
            .expect("a command without a secret it declares fails its visit");
        let (decision, issues) = open_launch_refusal(&engine, &run.id);
        assert_eq!(issues.len(), 1, "{workflow} {loss:?}: {issues:#?}");
        assert_eq!(issues[0].code, "secret_unavailable", "{workflow} {loss:?}");
        assert!(
            issues[0].message.contains("`APP_TOKEN`") && issues[0].message.contains(why),
            "{workflow} {loss:?}: {issues:#?}"
        );
        assert!(
            issues[0].fix.contains("secrets.APP_TOKEN"),
            "{workflow} {loss:?}: {issues:#?}"
        );
        let events = format!("{:?}", engine.events_for_run(&run.id).unwrap());
        assert!(
            !format!("{issues:?}").contains("abc123") && !events.contains("abc123"),
            "what a helper printed is in the run's record: {issues:#?}"
        );

        fx.org_layer(&org_yaml);
        let view = retry(&engine, &run.id, decision).await;
        let events = engine.events_for_run(&run.id).unwrap();
        assert_eq!(
            view.status,
            RunStatus::Finished,
            "{workflow} {loss:?}: {events:#?}"
        );
    }
}

/// Reached by: `crates/engine/src/engine.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn a_run_a_remote_caller_started_never_reads_the_person_layer() {
    use yunta_domain::event::{Actor, EventBody, RunStatus, Surface};

    for (remote, expected) in [(false, "person"), (true, "organization")] {
        let fx = HostConfigRepo::new(&format!(r#"test "$APP_TOKEN" = {expected}"#));
        let org_token = fx.file("org-token", "organization");
        let person_token = fx.file("person-token", "person");
        fx.org_layer(&format!(
            "version: 1\nsecrets:\n  APP_TOKEN: {{ file: \"{org_token}\" }}\n"
        ));
        fx.person_layer(&format!(
            "version: 1\nsecrets:\n  APP_TOKEN: {{ file: \"{person_token}\" }}\n"
        ));
        let engine = fx.engine();
        let run = engine
            .start_run_for_project_scoped(
                &RunRequest {
                    workflow: "demo".into(),
                    ..Default::default()
                },
                None,
                Actor::person("alice", Surface::Cli),
                !remote,
            )
            .await
            .unwrap();
        let events = engine.events_for_run(&run.id).unwrap();
        assert!(matches!(
            events[0].body,
            EventBody::RunCreated { remote_caller, .. } if remote_caller == remote
        ));
        let view = pass_gate(&engine, &run.id).await.unwrap();
        let events = engine.events_for_run(&run.id).unwrap();
        assert_eq!(
            view.status,
            RunStatus::Finished,
            "remote={remote}: the command must read the `{expected}` secret source: {events:#?}"
        );
    }
}

/// A repository whose `launch` workflow waits at a gate, then runs the agent node `work` as
/// `builder` (`claude`), declaring the secret `APP_TOKEN` the organization layer gives.
struct LaunchRepo {
    td: TempDir,
    repo: PathBuf,
    person: PathBuf,
    data: PathBuf,
    token: PathBuf,
}

impl LaunchRepo {
    fn new() -> Self {
        Self::with(
            "version: 1\nagent_profiles:\n  builder:\n    provider: claude\n    model: sonnet\n",
            "",
        )
    }

    /// The repository with `project` as its project file and `work` appended to the agent node
    /// `work`.
    fn with(project: &str, work: &str) -> Self {
        Self::with_nodes(
            project,
            &format!(
                concat!(
                    "  work:\n",
                    "    kind: agent\n",
                    "    after: [entry]\n",
                    "    prompt: Summarize the repository\n",
                    "    secrets: [APP_TOKEN]\n",
                    "    outputs:\n",
                    "      summary: text\n",
                    "{work}",
                ),
                work = work
            ),
        )
    }

    /// The repository with `project` as its project file and `nodes` after the gate `entry`.
    fn with_nodes(project: &str, nodes: &str) -> Self {
        let td = TempDir::new().unwrap();
        let repo = td.path().join("repo");
        let person = td.path().join("person");
        let data = td.path().join("data");
        let scratch = td.path().join("git-scratch");
        for dir in [&repo.join(".yunta/workflows"), &person, &data, &scratch] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(repo.join(".yunta/config.yaml"), project).unwrap();
        std::fs::write(
            repo.join(".yunta/workflows/launch.yaml"),
            format!(
                concat!(
                    "version: 1\n",
                    "defaults:\n",
                    "  role: builder\n",
                    "  on_failure: {{ \"*\": ask }}\n",
                    "nodes:\n",
                    "  entry:\n",
                    "    kind: gate\n",
                    "    options:\n",
                    "      - id: go\n",
                    "        label: Go\n",
                    "{nodes}",
                ),
                nodes = nodes
            ),
        )
        .unwrap();
        init_git_repo(&repo, &scratch);
        let token = td.path().join("token");
        std::fs::write(&token, "original").unwrap();
        let fx = Self {
            td,
            repo,
            person,
            data,
            token,
        };
        fx.org_layer(&fx.sound_org_layer());
        fx
    }

    fn sound_org_layer(&self) -> String {
        format!(
            "version: 1\nsecrets:\n  APP_TOKEN: {{ file: \"{}\" }}\n",
            self.token.display()
        )
    }

    fn org_layer(&self, yaml: &str) {
        std::fs::write(self.data.join("org-config.yaml"), yaml).unwrap();
    }

    /// Where [`Self::without_claude`] says `claude` is installed, and is not.
    fn installed_claude(&self) -> PathBuf {
        self.td.path().join("opt/claude")
    }

    fn without_claude(&self) {
        self.org_layer(&format!(
            "{}providers:\n  claude:\n    cli: claude\n    command: [\"{}\"]\n",
            self.sound_org_layer(),
            self.installed_claude().display()
        ));
    }

    fn engine(&self) -> Engine {
        self.engine_with(yunta_testkit::agent_double::ProtocolTestMode::AutoFulfill)
    }

    /// The engine, its sessions run by the protocol double in `mode`.
    fn engine_with(&self, mode: yunta_testkit::agent_double::ProtocolTestMode) -> Engine {
        self.engine_with_provider(yunta_testkit::agent_double::ProtocolTestProvider::factory(
            mode,
            yunta_testkit::agent_double::TestProviderTrace::new(),
        ))
    }

    /// The engine, its sessions run by the providers `factory` makes.
    fn engine_with_provider(
        &self,
        factory: Arc<
            dyn Fn(
                    yunta_providers::declaration::ProviderKind,
                ) -> Box<dyn yunta_providers::port::ProviderRuntime>
                + Send
                + Sync,
        >,
    ) -> Engine {
        let engine = Engine::open(
            self.repo.clone(),
            self.person.clone(),
            self.data.clone(),
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(self.home()),
        )
        .unwrap();
        engine.set_provider_factory(factory);
        engine
    }

    /// The temporary home the engine runs as.
    fn home(&self) -> PathBuf {
        self.td.path().join("home")
    }

    /// Starts `launch` and returns its id once the run waits at its gate.
    async fn start(&self, engine: &Engine) -> RunId {
        use yunta_domain::event::{Actor, RunStatus, Surface};

        let run = engine
            .start_run(
                &RunRequest {
                    workflow: "launch".into(),
                    ..Default::default()
                },
                Actor::person("alice", Surface::Cli),
            )
            .await
            .unwrap();
        assert_eq!(run.status, RunStatus::Waiting, "the run waits at its gate");
        run.id
    }
}

/// Starts `launch`, breaks the launch with `break_launch` once the run waits at its gate, and
/// passes the gate: the session must fail its visit with one issue of `code`, and the step's
/// failure decision must show that issue's message and fix. After `repair`, retry must launch
/// again and finish the run. The run never stops as an engine fault.
async fn a_refused_launch_opens_the_failure_decision_and_retries(
    code: &str,
    break_launch: impl Fn(&LaunchRepo),
    repair: impl Fn(&LaunchRepo),
) {
    use yunta_domain::event::{Actor, DecisionKind, EventBody, Failure, RunStatus, Surface};

    let fx = LaunchRepo::new();
    let engine = fx.engine();
    let run = engine
        .start_run(
            &RunRequest {
                workflow: "launch".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    assert_eq!(run.status, RunStatus::Waiting, "the run waits at its gate");

    break_launch(&fx);
    let view = pass_gate(&engine, &run.id)
        .await
        .expect("a launch that cannot start fails its visit, not the request");
    let events = engine.events_for_run(&run.id).unwrap();
    let state = engine.fold_run_state(&run.id).unwrap();
    assert_eq!(state.stop_reason, None, "{code}: {events:#?}");
    assert_eq!(view.status, RunStatus::Waiting, "{code}: {events:#?}");
    let issues = events
        .iter()
        .find_map(|ev| match &ev.body {
            EventBody::NodeFailed {
                node,
                failure: Failure::LaunchRefused { issues },
                ..
            } if node.as_str() == "work" => Some(issues.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{code}: the visit fails with the launch's issues: {events:#?}"));
    assert_eq!(
        issues.iter().map(|issue| issue.code()).collect::<Vec<_>>(),
        vec![code],
        "{issues:#?}"
    );
    assert!(
        !events
            .iter()
            .any(|ev| matches!(ev.body, EventBody::SessionOpened { .. })),
        "{code}: no session opens for a launch that cannot start"
    );

    let decision = view
        .decisions
        .iter()
        .find(|d| d.open && d.kind == DecisionKind::Failure)
        .unwrap_or_else(|| panic!("{code}: the failure decision opens: {view:#?}"));
    let shown = engine.get_decision(&run.id, &decision.id).unwrap();
    assert_eq!(shown.question, "work could not launch");
    assert_eq!(shown.launch_issues.len(), 1, "{shown:#?}");
    let issue = &shown.launch_issues[0];
    assert_eq!(issue.code, code);
    assert_eq!(issue.message, issues[0].message(false));
    assert_eq!(issue.fix, issues[0].fix(false));
    assert!(!issue.message.is_empty() && !issue.fix.is_empty());

    repair(&fx);
    let done = engine
        .resolve_decision(
            &yunta_protocol::methods::DecisionResolveParams {
                run_id: run.id.clone(),
                decision_id: decision.id.clone(),
                option: yunta_domain::id::OptionId::parse("retry").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
                outside_plan: None,
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let events = engine.events_for_run(&run.id).unwrap();
    assert_eq!(done.status, RunStatus::Finished, "{code}: {events:#?}");
    assert!(
        events
            .iter()
            .any(|ev| matches!(ev.body, EventBody::SessionOpened { .. })),
        "{code}: the retry launches the session"
    );
}

/// The code, message and fix of each provider issue `report` names.
fn preflight_provider_issues(
    report: &yunta_protocol::views::PreflightReport,
) -> Vec<(String, String, String)> {
    let mut said: Vec<_> = report
        .issues
        .iter()
        .filter_map(|issue| match &issue.kind {
            PreflightIssueKind::Provider { issue: code, .. } => {
                Some((code.clone(), issue.message.clone(), issue.fix.clone()))
            }
            _ => None,
        })
        .collect();
    said.sort();
    said
}

/// On `engine`, whose launch of `launch` is broken: the preflight names an issue of `code` in the
/// launch value's own words, and a run started anyway fails that launch with exactly the issues
/// the preflight named, each with the same message and fix.
async fn the_preflight_says_what_refuses_the_launch(engine: &Engine, code: &str) {
    use yunta_domain::event::{Actor, Surface};

    let request = RunRequest {
        workflow: "launch".into(),
        ..Default::default()
    };
    let report = engine
        .preflight_for_caller_with_mode(&request, PreflightMode::Launch, true, false)
        .unwrap();
    let said = preflight_provider_issues(&report);
    assert!(!report.ok(), "{report:#?}");
    assert!(
        said.iter().any(|(said_code, _, _)| said_code == code),
        "the preflight names `{code}`: {report:#?}"
    );
    let mut once = said.clone();
    once.dedup();
    assert_eq!(once, said, "each issue is said once: {report:#?}");

    let run = engine
        .start_run(&request, Actor::person("alice", Surface::Cli))
        .await
        .unwrap();
    pass_gate(engine, &run.id).await.unwrap();
    let (_, shown) = open_launch_refusal(engine, &run.id);
    let mut refused: Vec<_> = shown
        .into_iter()
        .map(|issue| (issue.code, issue.message, issue.fix))
        .collect();
    refused.sort();
    assert_eq!(
        refused, said,
        "the launch is refused with what the preflight said"
    );
}

/// Reached by: `crates/engine/src/launch_check.rs`, `crates/engine/src/engine.rs`, `crates/providers/src/launch/resolve.rs`
#[tokio::test]
async fn the_preflight_names_a_missing_binary_in_the_words_the_launch_is_refused_with() {
    let fx = LaunchRepo::new();
    fx.without_claude();
    the_preflight_says_what_refuses_the_launch(&fx.engine(), "provider_binary_not_found").await;
}

/// An agent profile whose CLI is not installed is blocked in the plan, whether or not the workflow
/// uses it, in the words its launch is refused with; a remote reader learns neither the program
/// nor where it was looked for. An agent profile whose CLI is there stays free.
///
/// Reached by: `crates/engine/src/execution.rs`, `crates/engine/src/launch_check.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn an_agent_profile_whose_cli_is_missing_is_blocked_in_the_plan() {
    let fx = LaunchRepo::with(
        concat!(
            "version: 1\n",
            "agent_profiles:\n",
            "  builder: { provider: claude, model: sonnet }\n",
            "  second: { provider: claude, model: haiku }\n",
            "  spare: { provider: codex, model: gpt-6.3-astra }\n",
        ),
        "",
    );
    fx.without_claude();
    let engine = fx.engine();
    let request = RunRequest {
        workflow: "launch".into(),
        ..Default::default()
    };
    for remote in [false, true] {
        let report = engine
            .preflight_for_caller_with_mode(&request, PreflightMode::Launch, true, remote)
            .unwrap();
        let (code, message, fix) = preflight_provider_issues(&report).remove(0);
        assert_eq!(code, "provider_binary_not_found");
        let named: Vec<_> = report
            .issues
            .iter()
            .filter_map(|issue| match &issue.kind {
                PreflightIssueKind::Provider { binary, .. } => Some(binary.clone()),
                _ => None,
            })
            .collect();
        let program = fx.installed_claude().display().to_string();
        assert_eq!(
            named,
            vec![(!remote).then(|| program.clone())],
            "{report:#?}"
        );
        assert_eq!(message.contains(&program), !remote, "{message}");

        let agent_profiles: Vec<_> = report
            .execution
            .agent_profiles
            .iter()
            .map(|agent_profile| {
                (
                    agent_profile.name.as_str(),
                    agent_profile.provider.as_str(),
                    agent_profile
                        .cannot_launch_in(&report.execution.steps[0])
                        .cloned(),
                )
            })
            .collect();
        let missing = Some(yunta_protocol::views::LaunchIssueView { code, message, fix });
        assert_eq!(
            agent_profiles,
            vec![
                ("builder", "claude", missing.clone()),
                ("second", "claude", missing),
                ("spare", "codex", None),
            ],
            "{report:#?}"
        );
    }
}

/// A start is refused for a provider its agent profile only falls back to, so that agent profile is blocked
/// in the plan too, and says that what cannot launch is its fallback.
///
/// Reached by: `crates/engine/src/execution.rs`, `crates/engine/src/launch_check.rs`
#[tokio::test]
async fn an_agent_profile_whose_fallback_cannot_launch_is_blocked_in_the_plan() {
    let fx = LaunchRepo::with(
        concat!(
            "version: 1\n",
            "agent_profiles:\n",
            "  builder: { provider: codex, model: gpt-6.3-astra, fallback: [spare] }\n",
            "  second: { provider: codex, model: gpt-6.3-mini }\n",
            "  spare: { provider: claude, model: sonnet }\n",
        ),
        "",
    );
    fx.without_claude();
    let request = RunRequest {
        workflow: "launch".into(),
        ..Default::default()
    };
    let report = fx
        .engine()
        .preflight_for_caller_with_mode(&request, PreflightMode::Launch, true, false)
        .unwrap();
    let said = preflight_provider_issues(&report);
    let [(_, missing, _)] = said.as_slice() else {
        panic!("the start is refused for one provider: {report:#?}");
    };
    let ExecutionPlan {
        steps,
        agent_profiles,
        ..
    } = &report.execution;
    let stops: Vec<_> = agent_profiles
        .iter()
        .map(|agent_profile| {
            let stop = agent_profile.cannot_launch_in(&steps[0]);
            (
                agent_profile.name.as_str(),
                stop.map(|stop| stop.message.clone()),
            )
        })
        .collect();
    assert_eq!(
        stops,
        [
            (
                "builder",
                Some(format!("its fallback cannot launch: {missing}"))
            ),
            ("second", None),
            ("spare", Some(missing.clone())),
        ]
    );
}

/// Whether an agent profile launches depends on whose settings a step loads, so it is blocked under
/// the `loads` that keep it from launching and free in the steps that load the others. Here a
/// remote caller gets no `loads: person`.
///
/// Reached by: `crates/engine/src/execution.rs`, `crates/engine/src/launch_check.rs`, `crates/providers/src/launch/resolve.rs`
#[tokio::test]
async fn an_agent_profile_is_blocked_only_in_the_steps_that_could_not_launch_it() {
    let shared = "  work:\n    kind: agent\n    after: [entry]\n    prompt: Summarize it\n";
    let own =
        "  own:\n    kind: agent\n    after: [entry]\n    prompt: Sum it\n    loads: person\n";
    let blocked_in = |nodes: &str| {
        let project =
            "version: 1\nagent_profiles:\n  builder: { provider: claude, model: sonnet }\n";
        let fx = LaunchRepo::with_nodes(project, nodes);
        let request = RunRequest {
            workflow: "launch".into(),
            ..Default::default()
        };
        let report = fx
            .engine()
            .preflight_for_caller_with_mode(&request, PreflightMode::Launch, true, true)
            .unwrap();
        let ExecutionPlan {
            steps,
            agent_profiles,
            ..
        } = report.execution;
        let [builder] = agent_profiles.as_slice() else {
            panic!("the project has one role: {agent_profiles:#?}");
        };
        steps
            .into_iter()
            .map(|step| {
                let stop = builder
                    .cannot_launch_in(&step)
                    .map(|issue| issue.code.clone());
                (step.path.to_string(), stop)
            })
            .collect::<Vec<_>>()
    };
    let refused = Some("person_loads_from_remote".to_string());
    assert_eq!(blocked_in(own), [("own".into(), refused.clone())]);
    assert_eq!(blocked_in(shared), [("work".into(), None)]);
    assert_eq!(
        blocked_in(&format!("{own}{shared}")),
        [("own".into(), refused), ("work".into(), None)]
    );
}

/// A step shows the agent profile that has it: the workflow's, or the one the request puts in its place.
///
/// Reached by: `crates/engine/src/execution.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_step_shows_the_agent_profile_a_request_puts_in_its_place() {
    let fx = LaunchRepo::with(
        concat!(
            "version: 1\n",
            "agent_profiles:\n",
            "  builder: { provider: claude, model: sonnet }\n",
            "  spare: { provider: codex, model: gpt-6.3-astra }\n",
        ),
        "",
    );
    let engine = fx.engine();
    for (picked, agent_profile) in [
        (None, "builder"),
        (Some("builder"), "builder"),
        (Some("spare"), "spare"),
    ] {
        let report = engine
            .preflight(&RunRequest {
                workflow: "launch".into(),
                agent_profiles: picked
                    .map(|agent_profile| {
                        (
                            "work".to_owned(),
                            yunta_domain::id::AgentName::parse(agent_profile).unwrap(),
                        )
                    })
                    .into_iter()
                    .collect(),
                ..Default::default()
            })
            .unwrap();
        let [step] = report.execution.steps.as_slice() else {
            panic!("one step opens sessions: {report:#?}");
        };
        let agent_profiles: Vec<_> = step
            .seats
            .iter()
            .map(|seat| seat.agent_profile.as_str())
            .collect();
        assert_eq!(
            (step.path.as_str(), agent_profiles),
            ("work", vec![agent_profile])
        );
    }
}

/// The stops of a run follow it: a gate that waits, a step whose launch is refused, which waits for
/// a person to say how to go on, and every step done once the retry finishes.
///
/// Reached by: `crates/domain/src/outline.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn the_stops_of_a_run_move_as_it_goes() {
    use yunta_domain::event::DecisionKind;
    use yunta_domain::outline::StepStanding;

    let fx = LaunchRepo::new();
    let engine = fx.engine();
    let run = fx.start(&engine).await;
    let stops = || {
        engine
            .get_run(&run)
            .unwrap()
            .route
            .stops
            .into_iter()
            .map(|stop| (stop.label, stop.standing))
            .collect::<Vec<_>>()
    };
    let at = |label: &str, standing| (label.to_owned(), standing);
    let asks = |on| StepStanding::Waiting { on };
    assert_eq!(
        stops(),
        vec![
            at("entry", asks(DecisionKind::Gate)),
            at("work", StepStanding::Ahead)
        ]
    );

    std::fs::remove_file(&fx.token).unwrap();
    pass_gate(&engine, &run).await.unwrap();
    assert_eq!(
        stops(),
        vec![
            at("entry", StepStanding::Done),
            at("work", asks(DecisionKind::Failure))
        ]
    );

    std::fs::write(&fx.token, "original").unwrap();
    let decision = engine
        .fold_run_state(&run)
        .unwrap()
        .open_decisions
        .into_keys()
        .next()
        .expect("the refused launch asks a person");
    engine
        .resolve_decision(
            &yunta_protocol::methods::DecisionResolveParams {
                run_id: run.clone(),
                decision_id: decision,
                option: yunta_domain::id::OptionId::parse("retry").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
                outside_plan: None,
            },
            yunta_domain::event::Actor::person("alice", yunta_domain::event::Surface::Cli),
        )
        .await
        .unwrap();
    assert_eq!(
        stops(),
        vec![
            at("entry", StepStanding::Done),
            at("work", StepStanding::Done)
        ]
    );
}

/// A run works on a branch named after itself, which tells a person nothing about what it holds,
/// so the project offers no run to start from it. One the project's own template names does say
/// it, and stays.
///
/// Reached by: `crates/domain/src/naming.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_project_leaves_out_the_branches_that_only_name_their_run() {
    let config = "version: 1\nagent_profiles:\n  builder: { provider: claude, model: sonnet }\n";
    let named = "workspace:\n  branch: \"run/${workflow.name}-${run.short_id}\"\n";
    for (more, offered) in [("", 0), (named, 1)] {
        let fx = LaunchRepo::with(&format!("{config}{more}"), "");
        let engine = fx.engine();
        let run = fx.start(&engine).await;
        pass_gate(&engine, &run).await.unwrap();
        let branch = engine.get_run(&run).unwrap().branch.unwrap();
        let project = engine.project_view("repo".into(), None);
        assert_eq!(
            project
                .branches
                .iter()
                .filter(|own| **own == branch)
                .count(),
            offered,
            "{branch} in {:?}",
            project.branches
        );
        assert!(project.branches.contains(&project.base));
    }
}

/// A protected entry that is a symbolic link the sandbox would refuse to keep read-only is the
/// launch value's issue, named as the person writes it: the launch is refused by the value before
/// any sandbox is built.
/// Reached by: `crates/engine/src/launch_check.rs`, `crates/providers/src/launch/resolve.rs`, `crates/sandbox/src/confinement.rs`
#[cfg(unix)]
#[tokio::test]
async fn the_preflight_names_a_linked_protected_entry_the_launch_is_refused_with() {
    let fx = LaunchRepo::with(
        "version: 1\nagent_profiles:\n  builder:\n    provider: antigravity\n",
        "",
    );
    let home = fx.home();
    let dotfiles = home.join("dotfiles/settings.json");
    std::fs::create_dir_all(dotfiles.parent().unwrap()).unwrap();
    std::fs::write(&dotfiles, "{}").unwrap();
    let settings = home.join(".gemini/antigravity-cli/settings.json");
    std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&dotfiles, &settings).unwrap();
    // The launch runs under this machine's sandbox, which is what refuses the link.
    let engine = Engine::open(
        fx.repo.clone(),
        fx.person.clone(),
        fx.data.clone(),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        false,
        yunta_testkit::host::host_paths(fx.home()),
    )
    .unwrap();
    engine.set_provider_factory(yunta_testkit::agent_double::ProtocolTestProvider::factory(
        yunta_testkit::agent_double::ProtocolTestMode::AutoFulfill,
        yunta_testkit::agent_double::TestProviderTrace::new(),
    ));
    the_preflight_says_what_refuses_the_launch(&engine, "protected_symlink_escape").await;
}

/// A session of a machine whose Claude Code managed settings impose a base URL no gateway
/// declares is refused by the launch value before the CLI starts: the visit fails with the
/// launch's issue, and the preflight and the provider status say the same, a remote reader
/// learning neither the URL nor the file. Once the organization declares a gateway at that
/// origin, the retry opens the session, whose record names the keys the managed settings set and
/// none of their values.
///
/// Reached by: `crates/providers/src/machine.rs`, `crates/providers/src/launch/resolve.rs`, `crates/providers/src/launch/mod.rs`, `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/launch_check.rs`
#[cfg(unix)]
#[tokio::test]
async fn a_managed_base_url_no_gateway_declares_refuses_the_session_until_one_is_declared() {
    use yunta_domain::event::{EventBody, Failure, RunStatus};

    const CODE: &str = "machine_base_url_undeclared";
    // Nothing listens there: the protocol double runs the session without dialing it.
    let origin = "http://127.0.0.1:18787";
    let fx = LaunchRepo::new();
    let host_paths = yunta_testkit::host::host_paths(fx.home());
    let managed = host_paths.system_path(if cfg!(target_os = "macos") {
        "/Library/Application Support/ClaudeCode/managed-settings.json"
    } else {
        "/etc/claude-code/managed-settings.json"
    });
    std::fs::create_dir_all(managed.parent().unwrap()).unwrap();
    std::fs::write(
        &managed,
        format!(
            r#"{{"env":{{"ANTHROPIC_BASE_URL":"{origin}","ANTHROPIC_AUTH_TOKEN":"sk-managed"}},"apiKeyHelper":"/opt/corp/claude-token"}}"#
        ),
    )
    .unwrap();
    let trace = yunta_testkit::agent_double::TestProviderTrace::new();
    // The launch runs under this machine's sandbox, as a session does.
    let engine = Engine::open(
        fx.repo.clone(),
        fx.person.clone(),
        fx.data.clone(),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        false,
        host_paths,
    )
    .unwrap();
    engine.set_provider_factory(yunta_testkit::agent_double::ProtocolTestProvider::factory(
        yunta_testkit::agent_double::ProtocolTestMode::AutoFulfill,
        trace.clone(),
    ));

    let request = RunRequest {
        workflow: "launch".into(),
        ..Default::default()
    };
    let report = engine
        .preflight_for_caller_with_mode(&request, PreflightMode::Launch, true, false)
        .unwrap();
    let said = preflight_provider_issues(&report);
    assert_eq!(
        said.iter()
            .map(|(code, _, _)| code.as_str())
            .collect::<Vec<_>>(),
        vec![CODE],
        "{report:#?}"
    );
    assert!(
        said[0]
            .1
            .starts_with("http://127.0.0.1:18787 is not declared"),
        "{said:?}"
    );
    let remote_report = engine
        .preflight_for_caller_with_mode(&request, PreflightMode::Launch, false, true)
        .unwrap();
    let remote_said = preflight_provider_issues(&remote_report);
    assert_eq!(remote_said.len(), 1, "{remote_report:#?}");
    assert_eq!(remote_said[0].0, CODE);

    let config = engine.load_config();
    let claude_issues = |remote: bool| {
        engine
            .provider_statuses_for_caller(&config, remote)
            .into_iter()
            .find(|status| status.id == "claude")
            .expect("claude's status")
            .issues
    };
    let local_status = claude_issues(false);
    assert_eq!(
        local_status
            .iter()
            .map(|issue| issue.code.as_str())
            .collect::<Vec<_>>(),
        vec![CODE]
    );
    let remote_status = claude_issues(true);
    assert_eq!(remote_status.len(), 1, "{remote_status:#?}");
    assert_eq!(remote_status[0].code, CODE);
    let remote_words = serde_json::to_string(&(&remote_said, &remote_status)).unwrap();
    for hidden in ["18787", "managed-settings", "system-root"] {
        assert!(!remote_words.contains(hidden), "{hidden}: {remote_words}");
    }

    let run = fx.start(&engine).await;
    pass_gate(&engine, &run).await.unwrap();
    let events = engine.events_for_run(&run).unwrap();
    let issues = events
        .iter()
        .find_map(|ev| match &ev.body {
            EventBody::NodeFailed {
                node,
                failure: Failure::LaunchRefused { issues },
                ..
            } if node.as_str() == "work" => Some(issues.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("the visit fails with the launch's issues: {events:#?}"));
    assert_eq!(
        issues.iter().map(|issue| issue.code()).collect::<Vec<_>>(),
        vec![CODE]
    );
    assert!(!issues[0].message(true).contains("18787"), "{issues:?}");
    assert!(!issues[0].fix(true).contains("18787"), "{issues:?}");
    assert!(!events
        .iter()
        .any(|ev| matches!(ev.body, EventBody::SessionOpened { .. })));
    assert_eq!(
        trace.open_count.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the CLI never starts"
    );
    let (decision, shown) = open_launch_refusal(&engine, &run);
    let mut refused: Vec<_> = shown
        .into_iter()
        .map(|issue| (issue.code, issue.message, issue.fix))
        .collect();
    refused.sort();
    assert_eq!(
        refused, said,
        "the launch is refused with what the preflight said"
    );

    fx.org_layer(&format!(
        "{}providers:\n  claude:\n    cli: claude\n    gateway:\n      url: \"{origin}\"\n      access: private\n",
        fx.sound_org_layer()
    ));
    let done = retry(&engine, &run, decision).await;
    let events = engine.events_for_run(&run).unwrap();
    assert_eq!(done.status, RunStatus::Finished, "{events:#?}");
    let mut keys = events
        .iter()
        .find_map(|ev| match &ev.body {
            EventBody::SessionOpened { launch, .. } => Some(launch.managed_keys.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("the retry opens the session: {events:#?}"));
    keys.sort();
    assert_eq!(
        keys,
        vec![
            "apiKeyHelper".to_string(),
            "env.ANTHROPIC_AUTH_TOKEN".to_string(),
            "env.ANTHROPIC_BASE_URL".to_string(),
        ]
    );
    let recorded = serde_json::to_string(&events).unwrap();
    for value in ["sk-managed", "/opt/corp"] {
        assert!(!recorded.contains(value), "{value}: {recorded}");
    }
}

/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/engine.rs`, `crates/domain/src/scheduler.rs`
#[tokio::test]
async fn a_config_layer_that_stops_parsing_fails_the_launch_into_its_failure_decision() {
    a_refused_launch_opens_the_failure_decision_and_retries(
        "config_invalid",
        |fx| fx.org_layer("version: 1\nsecrets: [\n"),
        |fx| fx.org_layer(&fx.sound_org_layer()),
    )
    .await;
}

/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/trust.rs`, `crates/sandbox/src/ca_bundle.rs`
#[tokio::test]
async fn a_trust_store_the_launch_cannot_read_fails_it_into_its_failure_decision() {
    let bundle = |fx: &LaunchRepo| fx.td.path().join("corp-ca.pem");
    a_refused_launch_opens_the_failure_decision_and_retries(
        "network_ca_bundle_invalid",
        |fx| {
            fx.org_layer(&format!(
                "{}network:\n  ca_bundle: \"{}\"\n",
                fx.sound_org_layer(),
                bundle(fx).display()
            ));
        },
        |fx| std::fs::write(bundle(fx), root_pem("corp-launch")).unwrap(),
    )
    .await;
}

/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/confinement.rs`
#[tokio::test]
async fn a_secret_the_host_stops_giving_fails_the_launch_into_its_failure_decision() {
    a_refused_launch_opens_the_failure_decision_and_retries(
        "secret_unavailable",
        |fx| fx.org_layer("version: 1\n"),
        |fx| fx.org_layer(&fx.sound_org_layer()),
    )
    .await;
}

/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/providers/src/launch/resolve.rs`
#[tokio::test]
async fn a_provider_binary_that_went_missing_fails_the_launch_into_its_failure_decision() {
    a_refused_launch_opens_the_failure_decision_and_retries(
        "provider_binary_not_found",
        |fx| {
            fx.org_layer(&format!(
                "{}providers:\n  claude:\n    cli: claude\n    command: [\"{}\"]\n",
                fx.sound_org_layer(),
                fx.installed_claude().display()
            ));
        },
        |fx| {
            let cli = fx.installed_claude();
            std::fs::create_dir_all(cli.parent().unwrap()).unwrap();
            std::fs::write(&cli, "#!/bin/sh\nexit 0\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        },
    )
    .await;
}

/// The value of `commands.check`: it reads the secret `APP_TOKEN` the organization layer gives.
const CHECK_COMMAND: &str =
    "  check:\n    cmd: 'test \"$APP_TOKEN\" = original'\n    secrets: [APP_TOKEN]\n";

/// A repository whose project file runs `builder` (`claude`) and declares the project commands
/// `commands` (each reading `APP_TOKEN`), plus `extra`; its workflow `judged` is `workflow`.
struct JudgedRepo {
    td: TempDir,
    repo: PathBuf,
    person: PathBuf,
    data: PathBuf,
    token: PathBuf,
}

impl JudgedRepo {
    fn new(commands: &str, extra: &str, workflow: &str) -> Self {
        let td = TempDir::new().unwrap();
        let repo = td.path().join("repo");
        let person = td.path().join("person");
        let data = td.path().join("data");
        let scratch = td.path().join("git-scratch");
        for dir in [&repo.join(".yunta/workflows"), &person, &data, &scratch] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(repo.join("README.md"), "base\n").unwrap();
        std::fs::write(
            repo.join(".yunta/config.yaml"),
            format!(
                "version: 1\nagent_profiles:\n  builder:\n    provider: claude\n    model: sonnet\ncommands:\n{commands}{extra}"
            ),
        )
        .unwrap();
        std::fs::write(repo.join(".yunta/workflows/judged.yaml"), workflow).unwrap();
        init_git_repo(&repo, &scratch);
        let token = td.path().join("token");
        std::fs::write(&token, "original").unwrap();
        let fx = Self {
            td,
            repo,
            person,
            data,
            token,
        };
        fx.org_layer(&fx.sound_org_layer());
        fx
    }

    fn sound_org_layer(&self) -> String {
        format!(
            "version: 1\nsecrets:\n  APP_TOKEN: {{ file: \"{}\" }}\n",
            self.token.display()
        )
    }

    /// The organization layer that still declares `APP_TOKEN` at a source that gives no value.
    fn valueless_org_layer(&self) -> String {
        format!(
            "version: 1\nsecrets:\n  APP_TOKEN: {{ file: \"{}\" }}\n",
            self.td.path().join("absent-token").display()
        )
    }

    fn org_layer(&self, yaml: &str) {
        std::fs::write(self.data.join("org-config.yaml"), yaml).unwrap();
    }

    fn engine(&self, mode: yunta_testkit::agent_double::ProtocolTestMode) -> Engine {
        self.traced_engine(mode, yunta_testkit::agent_double::TestProviderTrace::new())
    }

    /// The engine, whose test provider records each prompt it receives in `trace`.
    fn traced_engine(
        &self,
        mode: yunta_testkit::agent_double::ProtocolTestMode,
        trace: Arc<yunta_testkit::agent_double::TestProviderTrace>,
    ) -> Engine {
        let engine = Engine::open(
            self.repo.clone(),
            self.person.clone(),
            self.data.clone(),
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(self.td.path().join("home")),
        )
        .unwrap();
        engine.set_provider_factory(yunta_testkit::agent_double::ProtocolTestProvider::factory(
            mode, trace,
        ));
        engine
    }
}

/// Starts `judged`, takes the value of `APP_TOKEN` away once the run waits at its first gate,
/// and answers that gate with `option`. The launch that reads the secret must fail the step on
/// `node` with `Failure::LaunchRefused`, the run must wait on the failure decision instead of
/// stopping as an engine fault, and the decision must show the issue's message and fix. Once the
/// secret gives its value again, retry must launch again; returns the run as retry leaves it.
async fn a_refused_launch_fails_its_step_and_retries(
    fx: &JudgedRepo,
    engine: &Engine,
    option: &str,
    node: &str,
) -> yunta_protocol::views::RunView {
    use yunta_domain::event::{Actor, EventBody, Failure, RunStatus, Surface};

    let run = engine
        .start_run(
            &RunRequest {
                workflow: "judged".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let events = engine.events_for_run(&run.id).unwrap();
    assert_eq!(run.status, RunStatus::Waiting, "{node}: {events:#?}");
    let gate = run
        .decisions
        .iter()
        .find(|d| d.open && d.kind == yunta_domain::event::DecisionKind::Gate)
        .unwrap_or_else(|| panic!("{node}: the run waits at its gate: {events:#?}"));

    fx.org_layer(&fx.valueless_org_layer());
    let view = engine
        .resolve_decision(
            &yunta_protocol::methods::DecisionResolveParams {
                run_id: run.id.clone(),
                decision_id: gate.id.clone(),
                option: yunta_domain::id::OptionId::parse(option).unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
                outside_plan: None,
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .expect("a launch that cannot start fails its step, not the request");
    let events = engine.events_for_run(&run.id).unwrap();
    assert_eq!(view.status, RunStatus::Waiting, "{node}: {events:#?}");
    let issues = events
        .iter()
        .find_map(|ev| match &ev.body {
            EventBody::NodeFailed {
                node: failed,
                failure: Failure::LaunchRefused { issues },
                ..
            } if failed.as_str() == node => Some(issues.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{node} fails with the launch's issues: {events:#?}"));
    assert_eq!(
        issues.iter().map(|issue| issue.code()).collect::<Vec<_>>(),
        vec!["secret_unavailable"],
        "{node}: {issues:#?}"
    );
    let (decision, shown) = open_launch_refusal(engine, &run.id);
    let question = engine.get_decision(&run.id, &decision).unwrap().question;
    assert_eq!(question, format!("{node} could not launch"));
    assert_eq!(shown.len(), 1, "{node}: {shown:#?}");
    assert_eq!(shown[0].message, issues[0].message(false));
    assert_eq!(shown[0].fix, issues[0].fix(false));
    assert!(
        shown[0].message.contains("`APP_TOKEN`") && shown[0].fix.contains("secrets.APP_TOKEN"),
        "{node}: {shown:#?}"
    );

    fx.org_layer(&fx.sound_org_layer());
    retry(engine, &run.id, decision).await
}

/// A `file:` secret that is a named pipe is read only by a launch. The preflight never opens it:
/// it neither waits for a writer nor takes the value the launch was meant to read, and it
/// reports nothing for it.
///
/// Reached by: `crates/engine/src/exec_loop/confinement.rs`, `crates/engine/src/launch_check.rs`, `crates/sandbox/src/env.rs`
#[cfg(unix)]
#[tokio::test]
async fn the_preflight_never_opens_a_secret_file_that_is_a_named_pipe() {
    use std::io::Write as _;

    let fx = JudgedRepo::new(
        CHECK_COMMAND,
        "",
        "version: 1\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  step:\n    kind: command\n    run: check\n",
    );
    let pipe = fx.td.path().join("token-pipe");
    nix::unistd::mkfifo(&pipe, nix::sys::stat::Mode::S_IRWXU).unwrap();
    fx.org_layer(&format!(
        "version: 1\nsecrets:\n  APP_TOKEN: {{ file: \"{}\" }}\n",
        pipe.display()
    ));
    // The writer's open returns once a reader opens the pipe, and it says so before it writes.
    let (opened, was_opened) = std::sync::mpsc::channel();
    let writer = std::thread::spawn({
        let pipe = pipe.clone();
        move || {
            let mut end = std::fs::OpenOptions::new().write(true).open(pipe).unwrap();
            opened.send(()).unwrap();
            end.write_all(b"original").unwrap();
        }
    });

    let engine = fx.engine(yunta_testkit::agent_double::ProtocolTestMode::AutoFulfill);
    let request = RunRequest {
        workflow: "judged".into(),
        ..Default::default()
    };
    let report = engine
        .preflight_for_caller_with_mode(&request, PreflightMode::Launch, true, false)
        .unwrap();
    assert!(
        was_opened.try_recv().is_err(),
        "the preflight opened the pipe: {report:#?}"
    );
    assert!(report.ok(), "{report:#?}");

    assert_eq!(
        std::fs::read_to_string(&pipe).unwrap(),
        "original",
        "the value is still the launch's to read"
    );
    writer.join().unwrap();
}

/// Reached by: `crates/engine/src/exec_loop/closing.rs`, `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/confinement.rs`
#[tokio::test]
async fn a_closing_check_that_cannot_launch_fails_the_visit_into_its_failure_decision() {
    use yunta_domain::event::RunStatus;

    let fx = JudgedRepo::new(
        CHECK_COMMAND,
        "",
        concat!(
            "version: 1\n",
            "defaults:\n",
            "  role: builder\n",
            "  on_failure: { \"*\": ask }\n",
            "nodes:\n",
            "  entry:\n",
            "    kind: gate\n",
            "    options: [{ id: go, label: Go }]\n",
            "  work:\n",
            "    kind: agent\n",
            "    after: [entry]\n",
            "    prompt: Summarize the repository\n",
            "    criteria:\n",
            "      - { run: check, proves: the token is the original }\n",
            "    outputs:\n",
            "      summary: text\n",
        ),
    );
    let engine = fx.engine(yunta_testkit::agent_double::ProtocolTestMode::AutoFulfill);
    let done = a_refused_launch_fails_its_step_and_retries(&fx, &engine, "go", "work").await;
    let events = engine.events_for_run(&done.id).unwrap();
    assert_eq!(done.status, RunStatus::Finished, "{events:#?}");
    // Each session's box is the backend its launch recorded, never the reader's machine.
    let recorded: Vec<SandboxBackend> = events
        .iter()
        .filter_map(|ev| match &ev.body {
            yunta_domain::event::EventBody::SessionOpened { launch, .. } => Some(launch.sandbox),
            _ => None,
        })
        .collect();
    assert_eq!(recorded, vec![SandboxBackend::External; 2], "{events:#?}");
    assert_eq!(
        done.sessions.iter().map(|s| s.backend).collect::<Vec<_>>(),
        recorded
    );
}

/// Reached by: `crates/engine/src/exec_loop/closing.rs`, `crates/engine/src/exec_loop/session.rs`
#[tokio::test]
async fn a_guard_that_cannot_launch_fails_the_visit_into_its_failure_decision() {
    use yunta_domain::event::RunStatus;

    let fx = JudgedRepo::new(
        CHECK_COMMAND,
        "guards: [check]\n",
        concat!(
            "version: 1\n",
            "defaults:\n",
            "  role: builder\n",
            "  on_failure: { \"*\": ask }\n",
            "nodes:\n",
            "  entry:\n",
            "    kind: gate\n",
            "    options: [{ id: go, label: Go }]\n",
            "  work:\n",
            "    kind: agent\n",
            "    after: [entry]\n",
            "    permissions: edit\n",
            "    scope: [src/**]\n",
            "    prompt: Tidy the sources\n",
            "    outputs:\n",
            "      summary: text\n",
        ),
    );
    let engine = fx.engine(yunta_testkit::agent_double::ProtocolTestMode::AutoFulfill);
    let done = a_refused_launch_fails_its_step_and_retries(&fx, &engine, "go", "work").await;
    let events = engine.events_for_run(&done.id).unwrap();
    assert_eq!(done.status, RunStatus::Finished, "{events:#?}");
}

/// The delivery judgment belongs to no node: its refused launch fails where a red delivery is
/// reported, which for the judgment at the end of the run is `delivery`, and retry judges the
/// delivery again.
/// Reached by: `crates/engine/src/exec_loop/judge.rs`, `crates/engine/src/engine.rs`, `crates/domain/src/fold.rs`
#[tokio::test]
async fn a_delivery_judgment_that_cannot_launch_fails_into_its_failure_decision() {
    use yunta_domain::event::{EventBody, RunStatus};

    let fx = JudgedRepo::new(
        CHECK_COMMAND,
        "guards: [check]\n",
        concat!(
            "version: 1\n",
            "defaults:\n",
            "  on_failure: { \"*\": ask }\n",
            "nodes:\n",
            "  entry:\n",
            "    kind: gate\n",
            "    options: [{ id: go, label: Go }]\n",
            "  edit:\n",
            "    kind: command\n",
            "    after: [entry]\n",
            "    permissions: edit\n",
            "    scope: tree\n",
            "    script: 'echo changed > README.md'\n",
        ),
    );
    let engine = fx.engine(yunta_testkit::agent_double::ProtocolTestMode::AutoFulfill);
    let done = a_refused_launch_fails_its_step_and_retries(&fx, &engine, "go", "delivery").await;
    let events = engine.events_for_run(&done.id).unwrap();
    assert_eq!(done.status, RunStatus::Finished, "{events:#?}");
    assert!(
        events
            .iter()
            .any(|ev| matches!(ev.body, EventBody::DeliveryJudged { .. })),
        "retry judges the delivery: {events:#?}"
    );
}

/// An approved command's proof is checked on the base by the delivery judgment before it
/// publishes; a proof whose launch is refused fails at the publishing node, and retry proves it.
/// Reached by: `crates/engine/src/exec_loop/closing.rs`, `crates/engine/src/exec_loop/judge.rs`
#[tokio::test]
async fn a_proof_that_cannot_launch_fails_into_its_failure_decision() {
    use yunta_domain::document::TaskCriterion;
    use yunta_domain::id::CommandName;

    let mut plan = yunta_testkit::plans::parser();
    plan.steps[0].criteria = vec![TaskCriterion::Run {
        run: CommandName::parse("check").unwrap(),
        proves: "the parser is correct".into(),
        proof: vec!["tests/parse.rs".into()],
        guard: false,
        environment: None,
    }];
    let fx = JudgedRepo::new(
        "  check:\n    cmd: 'test \"$APP_TOKEN\" = original && test -f tests/parse.rs && sh tests/parse.rs'\n    secrets: [APP_TOKEN]\n",
        "",
        concat!(
            "version: 1\n",
            "defaults: {role: builder, on_failure: {\"*\": ask}}\n",
            "nodes:\n",
            "  plan: {kind: agent, prompt: Plan, outputs: {tasks: tasks}}\n",
            "  approve: {kind: gate, after: [plan], shows: [nodes.plan.tasks], ask: always, options: [{id: ok, label: Approve}]}\n",
            "  edit:\n",
            "    kind: command\n",
            "    after: [approve]\n",
            "    permissions: edit\n",
            "    scope: tree\n",
            "    script: |\n",
            "      mkdir -p src tests\n",
            "      echo correct > src/parse.rs\n",
            "      echo 'grep -q correct src/parse.rs' > tests/parse.rs\n",
            "  publish: {kind: pull_request, after: [edit], title: Publish}\n",
        ),
    );
    let engine = fx.engine(
        yunta_testkit::agent_double::ProtocolTestMode::AutoFulfillWithPlan {
            plan: Box::new(plan),
        },
    );
    let done = a_refused_launch_fails_its_step_and_retries(&fx, &engine, "ok", "publish").await;
    let events = engine.events_for_run(&done.id).unwrap();
    assert!(
        done.pull_request.is_some(),
        "retry proves the change and publishes: {events:#?}"
    );
}

/// An environment's seed serves the node about to start: its refused launch fails that node,
/// and retry provisions the environment again.
/// Reached by: `crates/engine/src/environments.rs`, `crates/engine/src/engine.rs`, `crates/domain/src/scheduler.rs`
#[tokio::test]
async fn an_environment_seed_that_cannot_launch_fails_its_node_into_its_failure_decision() {
    use yunta_domain::event::{EventBody, RunStatus};

    let fx = JudgedRepo::new(
        "  seed:\n    cmd: 'test \"$APP_TOKEN\" = original'\n    secrets: [APP_TOKEN]\n",
        &format!(
            "workspace:\n  environments:\n    db:\n      seed_command: seed\n      services:\n        pg:\n          image: \"registry.example/org/postgres@sha256:{}\"\n          port: 5432\n",
            "c".repeat(64)
        ),
        concat!(
            "version: 1\n",
            "defaults:\n",
            "  on_failure: { \"*\": ask }\n",
            "nodes:\n",
            "  entry:\n",
            "    kind: gate\n",
            "    options: [{ id: go, label: Go }]\n",
            "  step:\n",
            "    kind: command\n",
            "    after: [entry]\n",
            "    environment: db\n",
            "    script: 'true'\n",
        ),
    );
    let engine = fx.engine(yunta_testkit::agent_double::ProtocolTestMode::AutoFulfill);
    engine
        .set_compose_backend(yunta_environments::ComposeBackend::InMemory)
        .unwrap();
    let done = a_refused_launch_fails_its_step_and_retries(&fx, &engine, "go", "step").await;
    let events = engine.events_for_run(&done.id).unwrap();
    assert_eq!(done.status, RunStatus::Finished, "{events:#?}");
    assert!(
        events
            .iter()
            .any(|ev| matches!(ev.body, EventBody::EnvironmentProvisioned { .. })),
        "retry provisions the environment: {events:#?}"
    );
}

/// How many times `node` failed with a refused launch in `run_id`.
fn refused_launches(engine: &Engine, run_id: &RunId, node: &str) -> usize {
    engine
        .events_for_run(run_id)
        .unwrap()
        .iter()
        .filter(|ev| {
            matches!(
                &ev.body,
                yunta_domain::event::EventBody::NodeFailed {
                    node: failed,
                    failure: yunta_domain::event::Failure::LaunchRefused { .. },
                    ..
                } if failed.as_str() == node
            )
        })
        .count()
}

/// A refused launch is not something the session or the command did: a route the node declares
/// for `session` or `command` never takes it, and with no route of its own the failure decision
/// opens at the first refusal.
/// Reached by: `crates/domain/src/scheduler.rs`, `crates/domain/src/event.rs`, `crates/domain/src/check.rs`
#[tokio::test]
async fn a_session_or_command_route_never_takes_a_refused_launch() {
    for (node, workflow) in [
        (
            "step",
            concat!(
                "version: 1\n",
                "nodes:\n",
                "  entry:\n",
                "    kind: gate\n",
                "    options: [{ id: go, label: Go }]\n",
                "  step:\n",
                "    kind: command\n",
                "    after: [entry]\n",
                "    run: check\n",
                "    on_failure: { command: { retry: 2 } }\n",
            ),
        ),
        (
            "work",
            concat!(
                "version: 1\n",
                "defaults:\n",
                "  role: builder\n",
                "nodes:\n",
                "  entry:\n",
                "    kind: gate\n",
                "    options: [{ id: go, label: Go }]\n",
                "  work:\n",
                "    kind: agent\n",
                "    after: [entry]\n",
                "    prompt: Summarize the repository\n",
                "    secrets: [APP_TOKEN]\n",
                "    on_failure: { session: { retry: 2 }, document: ask }\n",
                "    outputs:\n",
                "      summary: text\n",
            ),
        ),
    ] {
        let fx = JudgedRepo::new(CHECK_COMMAND, "", workflow);
        let engine = fx.engine(yunta_testkit::agent_double::ProtocolTestMode::AutoFulfill);
        let done = a_refused_launch_fails_its_step_and_retries(&fx, &engine, "go", node).await;
        let events = engine.events_for_run(&done.id).unwrap();
        assert_eq!(
            refused_launches(&engine, &done.id, node),
            1,
            "{node}: the decision opens at the first refusal, no route retried it: {events:#?}"
        );
        assert_eq!(
            done.status,
            yunta_domain::event::RunStatus::Finished,
            "{node}: {events:#?}"
        );
    }
}

/// A workflow routes `launch_refused` like any other failure kind.
/// Reached by: `crates/domain/src/scheduler.rs`, `crates/domain/src/event.rs`
#[tokio::test]
async fn a_launch_refused_route_takes_a_refused_launch() {
    let fx = JudgedRepo::new(
        CHECK_COMMAND,
        "",
        concat!(
            "version: 1\n",
            "nodes:\n",
            "  entry:\n",
            "    kind: gate\n",
            "    options: [{ id: go, label: Go }]\n",
            "  step:\n",
            "    kind: command\n",
            "    after: [entry]\n",
            "    run: check\n",
            "    on_failure: { launch_refused: { retry: 1 }, command: ask }\n",
        ),
    );
    let engine = fx.engine(yunta_testkit::agent_double::ProtocolTestMode::AutoFulfill);
    let done = a_refused_launch_fails_its_step_and_retries(&fx, &engine, "go", "step").await;
    let events = engine.events_for_run(&done.id).unwrap();
    assert_eq!(
        refused_launches(&engine, &done.id, "step"),
        2,
        "the route retries once, then the decision opens: {events:#?}"
    );
    assert_eq!(
        done.status,
        yunta_domain::event::RunStatus::Finished,
        "{events:#?}"
    );
}

/// A refused launch is this machine's, not feedback on anyone's work: a repair visit the refusal
/// routes to reads no last failure from it.
/// Reached by: `crates/engine/src/exec_loop/prompt.rs`, `crates/domain/src/scheduler.rs`
#[tokio::test]
async fn a_repair_visit_reads_no_refused_launch_as_its_last_failure() {
    let fx = JudgedRepo::new(
        CHECK_COMMAND,
        "",
        concat!(
            "version: 1\n",
            "defaults:\n",
            "  role: builder\n",
            "nodes:\n",
            "  entry:\n",
            "    kind: gate\n",
            "    options: [{ id: go, label: Go }]\n",
            "  step:\n",
            "    kind: command\n",
            "    after: [entry]\n",
            "    run: check\n",
            "    on_failure: { launch_refused: { to: repair, max: 1 }, command: ask }\n",
            "  repair:\n",
            "    kind: agent\n",
            "    standby: true\n",
            "    prompt: Repair what failed\n",
            "    context: [failure]\n",
            "    on_failure: { \"*\": ask }\n",
            "    outputs:\n",
            "      summary: text\n",
        ),
    );
    let trace = yunta_testkit::agent_double::TestProviderTrace::new();
    let engine = fx.traced_engine(
        yunta_testkit::agent_double::ProtocolTestMode::AutoFulfill,
        trace.clone(),
    );
    let done = a_refused_launch_fails_its_step_and_retries(&fx, &engine, "go", "step").await;
    let events = engine.events_for_run(&done.id).unwrap();
    assert!(
        events.iter().any(|ev| matches!(
            &ev.body,
            yunta_domain::event::EventBody::NodeRouted { to, .. } if to.as_str() == "repair"
        )),
        "the refusal routes to the repair node: {events:#?}"
    );
    let prompts = trace.received_prompts.lock().unwrap().clone();
    assert!(
        prompts.iter().any(|p| p.contains("Repair what failed")),
        "the repair visit runs: {prompts:#?}"
    );
    assert!(
        prompts
            .iter()
            .all(|p| !p.contains("Last Failure") && !p.contains("launch_refused")),
        "{prompts:#?}"
    );
    assert_eq!(
        done.status,
        yunta_domain::event::RunStatus::Finished,
        "{events:#?}"
    );
}

/// An organization policy whose `network.ceiling` is `none`: what a live change of the
/// organization layer sets after a run started under a wider one.
fn closed_ceiling() -> yunta_domain::policy::OrgPolicy {
    yunta_domain::policy::OrgPolicy {
        network_ceiling: yunta_domain::policy::NetworkCeiling::None,
        ..Default::default()
    }
}

/// The issue a step or command that names network hosts meets under `closed_ceiling`.
fn extra_hosts_issue() -> yunta_domain::launch::LaunchIssue {
    yunta_domain::launch::NetworkCeilingIssue::ExtraHosts.into()
}

/// The engine of `fx` whose organization lowers `network.ceiling` to `none` while the run drives:
/// when the first session of the run launches, after every check a request makes. Its sessions
/// fulfill their outputs.
fn engine_whose_ceiling_closes_mid_run(fx: &LaunchRepo) -> Arc<Engine> {
    let engine = Arc::new(fx.engine());
    let weak = Arc::downgrade(&engine);
    let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let trace = yunta_testkit::agent_double::TestProviderTrace::new();
    engine.set_provider_factory(Arc::new(move |kind| {
        if !closed.swap(true, std::sync::atomic::Ordering::SeqCst) {
            if let Some(engine) = weak.upgrade() {
                engine.set_active_policy(Some(closed_ceiling()));
            }
        }
        Box::new(yunta_testkit::agent_double::ProtocolTestProvider::new(
            kind,
            yunta_testkit::agent_double::ProtocolTestMode::AutoFulfill,
            Arc::clone(&trace),
        ))
    }));
    engine
}

/// Drives the run of `fx` past its gate while the organization lowers `network.ceiling`: the
/// launch of `node` after `work`, which names `example.com`, must fail its visit with the
/// ceiling's issue, and the failure decision must show its message and fix. Once the
/// organization lifts the ceiling, retry must finish the run.
async fn a_ceiling_closed_mid_run_fails_the_launch_and_retries(fx: &LaunchRepo, node: &str) {
    use yunta_domain::event::{EventBody, Failure, RunStatus};

    let engine = engine_whose_ceiling_closes_mid_run(fx);
    let run_id = fx.start(&engine).await;
    let view = pass_gate(&engine, &run_id)
        .await
        .expect("a launch the ceiling forbids fails its visit, not the run");
    let events = engine.events_for_run(&run_id).unwrap();
    assert_eq!(view.status, RunStatus::Waiting, "{events:#?}");
    assert!(
        events.iter().any(|ev| matches!(
            &ev.body,
            EventBody::NodeFailed { node: failed, failure: Failure::LaunchRefused { .. }, .. }
                if failed.as_str() == node
        )),
        "{node}: {events:#?}"
    );
    let (decision, issues) = open_launch_refusal(&engine, &run_id);
    let expected = extra_hosts_issue();
    assert_eq!(issues.len(), 1, "{issues:#?}");
    assert_eq!(issues[0].code, "policy_network_ceiling");
    assert_eq!(issues[0].message, expected.message(false));
    assert_eq!(issues[0].fix, expected.fix(false));

    engine.set_active_policy(None);
    let view = retry(&engine, &run_id, decision).await;
    let events = engine.events_for_run(&run_id).unwrap();
    assert_eq!(view.status, RunStatus::Finished, "{events:#?}");
}

/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/confinement.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn a_network_ceiling_lowered_mid_run_fails_the_session_into_its_failure_decision() {
    let fx = LaunchRepo::with(
        "version: 1\nagent_profiles:\n  builder:\n    provider: claude\n    model: sonnet\n",
        concat!(
            "  later:\n",
            "    kind: agent\n",
            "    after: [work]\n",
            "    prompt: Check the summary\n",
            "    network: [example.com]\n",
            "    outputs:\n",
            "      verdict: text\n",
        ),
    );
    a_ceiling_closed_mid_run_fails_the_launch_and_retries(&fx, "later").await;
}

/// Reached by: `crates/engine/src/exec_loop/judge.rs`, `crates/engine/src/exec_loop/confinement.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn a_network_ceiling_lowered_mid_run_fails_the_command_into_its_failure_decision() {
    let fx = LaunchRepo::with(
        concat!(
            "version: 1\n",
            "agent_profiles:\n",
            "  builder:\n",
            "    provider: claude\n",
            "    model: sonnet\n",
            "commands:\n",
            "  fetch:\n",
            "    cmd: 'true'\n",
            "    network: [example.com]\n",
        ),
        concat!(
            "  step:\n",
            "    kind: command\n",
            "    after: [work]\n",
            "    run: fetch\n",
        ),
    );
    a_ceiling_closed_mid_run_fails_the_launch_and_retries(&fx, "step").await;
}

/// A root no system trusts, as PEM, and a `localhost` certificate it signs with its key, as
/// the TLS listener presents them.
fn private_issuer() -> (
    String,
    tokio_rustls::rustls::pki_types::CertificateDer<'static>,
    tokio_rustls::rustls::pki_types::PrivateKeyDer<'static>,
) {
    let mut root =
        rcgen::CertificateParams::new(vec!["Inspecting Proxy Root".to_string()]).unwrap();
    root.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    root.key_usages = vec![
        rcgen::KeyUsagePurpose::KeyCertSign,
        rcgen::KeyUsagePurpose::CrlSign,
    ];
    let root_key = rcgen::KeyPair::generate().unwrap();
    let root_cert = root.self_signed(&root_key).unwrap();
    let issuer = rcgen::Issuer::from_params(&root, &root_key);
    let mut leaf = rcgen::CertificateParams::new(vec!["localhost".to_string()]).unwrap();
    leaf.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    let leaf_key = rcgen::KeyPair::generate().unwrap();
    let leaf_cert = leaf.signed_by(&leaf_key, &issuer).unwrap();
    (
        root_cert.pem(),
        leaf_cert.der().clone(),
        tokio_rustls::rustls::pki_types::PrivateKeyDer::Pkcs8(leaf_key.serialize_der().into()),
    )
}

/// A TLS listener on loopback presenting `leaf` to every client for as long as the test runs,
/// standing in for a gateway behind a TLS-inspecting proxy. Returns its port.
async fn tls_listener(
    leaf: tokio_rustls::rustls::pki_types::CertificateDer<'static>,
    key: tokio_rustls::rustls::pki_types::PrivateKeyDer<'static>,
) -> u16 {
    use tokio_rustls::rustls;

    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![leaf], key)
    .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                // best-effort: a client that rejects the certificate ends the handshake.
                let _ = acceptor.accept(stream).await;
            });
        }
    });
    port
}

/// The question of the open failure decision of `run_id`, and the cause its last session
/// failure recorded.
fn failed_session(
    engine: &Engine,
    run_id: &RunId,
) -> (String, yunta_domain::event::SessionFailureCause) {
    use yunta_domain::event::{DecisionKind, EventBody, Failure};

    let events = engine.events_for_run(run_id).unwrap();
    let cause = events
        .iter()
        .rev()
        .find_map(|ev| match &ev.body {
            EventBody::NodeFailed {
                failure: Failure::Session { cause },
                ..
            } => Some(cause.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("the session fails its visit: {events:#?}"));
    let view = engine.get_run(run_id).unwrap();
    let decision = view
        .decisions
        .iter()
        .find(|d| d.open && d.kind == DecisionKind::Failure)
        .unwrap_or_else(|| panic!("the failure decision opens: {events:#?}"));
    let shown = engine.get_decision(run_id, &decision.id).unwrap();
    (shown.question, cause)
}

/// A session that fails with a CLI error naming no cause, against a gateway whose certificate
/// the session's roots do not trust, fails with the host and `network.ca_bundle` as its fix,
/// from a handshake Yunta makes itself; the same failure against a gateway the bundle trusts
/// keeps the CLI's words and names no certificate.
/// Reached by: `crates/engine/src/exec_loop/witness.rs`, `crates/sandbox/src/endpoint_trust.rs`, `crates/sandbox/src/ca_bundle.rs`, `crates/sandbox/src/proxy.rs`, `crates/providers/src/launch/mod.rs`, `crates/engine/src/projection.rs`
#[tokio::test]
async fn a_session_failing_against_an_untrusted_issuer_names_the_host_and_the_fix() {
    use yunta_domain::event::SessionFailureCause;
    use yunta_domain::launch::GatewaySource;

    let cli_error = "stream error: request failed".to_string();
    let (root_pem, leaf, key) = private_issuer();
    let port = tls_listener(leaf, key).await;
    for trusted in [false, true] {
        let fx = LaunchRepo::with(
            "version: 1\nagent_profiles:\n  builder:\n    provider: claude-corp\n    model: sonnet\n",
            "",
        );
        let bundle = if trusted {
            let path = fx.td.path().join("corp-ca.pem");
            std::fs::write(&path, &root_pem).unwrap();
            format!("network:\n  ca_bundle: \"{}\"\n", path.display())
        } else {
            String::new()
        };
        fx.org_layer(&format!(
            "{}{bundle}providers:\n  claude-corp:\n    cli: claude\n    gateway:\n      url: \"https://localhost:{port}\"\n      access: private\n",
            fx.sound_org_layer()
        ));
        let engine = fx.engine_with(yunta_testkit::agent_double::ProtocolTestMode::FailsFirst {
            message: cli_error.clone(),
            fail_count: 1,
        });
        let run_id = fx.start(&engine).await;
        pass_gate(&engine, &run_id).await.unwrap();
        let (question, cause) = failed_session(&engine, &run_id);
        if trusted {
            assert_eq!(
                cause,
                SessionFailureCause::RefusedFinal {
                    detail: cli_error.clone()
                }
            );
            assert_eq!(question, format!("work failed: {cli_error}"));
            assert!(!question.contains("certificate"), "{question}");
        } else {
            assert_eq!(
                cause,
                SessionFailureCause::UntrustedCertificate {
                    host: "localhost".to_string(),
                    gateway: Some(GatewaySource::Literal),
                }
            );
            assert_eq!(
                question,
                format!(
                    "work failed: {}; {}",
                    cause.message(false),
                    cause.fix(false).unwrap()
                )
            );
            assert!(question.contains("`localhost`"), "{question}");
            assert!(question.contains("network.ca_bundle"), "{question}");
        }
    }
}

/// A Codex login file under the temporary home naming the ChatGPT account `account`, with
/// tokens `refresh`.
fn codex_login(account: &str, refresh: &str) -> String {
    format!(
        r#"{{"auth_mode":"chatgpt","tokens":{{"id_token":"header.payload.signature","access_token":"access-{refresh}","refresh_token":"{refresh}","account_id":"{account}"}},"last_refresh":"2026-12-01T00:00:00Z"}}"#
    )
}

/// A Codex session that replaces the person's login file with another account's, or leaves it
/// without one, fails its visit with `login_account_changed` and the fix, even though its work
/// finished; a token refresh that keeps the account changes nothing. The account appears in no
/// event.
/// Reached by: `crates/engine/src/exec_loop/witness.rs`, `crates/engine/src/exec_loop/session.rs`, `crates/providers/src/launch/mod.rs`, `crates/providers/src/launch/resolve.rs`, `crates/providers/catalog/src/codex.rs`
#[tokio::test]
async fn a_session_that_replaces_the_login_account_fails_its_visit() {
    use yunta_domain::event::{RunStatus, SessionFailureCause};

    for (after, changed) in [
        (codex_login("acct-other", "refresh-2"), true),
        (String::new(), true),
        (codex_login("acct-person", "refresh-2"), false),
    ] {
        let fx = LaunchRepo::with(
            "version: 1\nagent_profiles:\n  builder:\n    provider: codex\n    model: gpt-5.3-codex\n",
            "",
        );
        let login = fx.home().join(".codex/auth.json");
        std::fs::create_dir_all(login.parent().unwrap()).unwrap();
        std::fs::write(&login, codex_login("acct-person", "refresh-1")).unwrap();
        let engine = fx.engine_with(
            yunta_testkit::agent_double::ProtocolTestMode::ReplaceLoginFirst {
                contents: after.clone(),
            },
        );
        let run_id = fx.start(&engine).await;
        let view = pass_gate(&engine, &run_id).await.unwrap();
        let events = engine.events_for_run(&run_id).unwrap();
        assert_eq!(
            std::fs::read_to_string(&login).unwrap(),
            after,
            "the double replaces the login under the temporary home"
        );
        let recorded = serde_json::to_string(&events).unwrap();
        assert!(!recorded.contains("acct-person") && !recorded.contains("acct-other"));
        if !changed {
            assert_eq!(view.status, RunStatus::Finished, "{events:#?}");
            continue;
        }
        let (question, cause) = failed_session(&engine, &run_id);
        assert_eq!(
            cause,
            SessionFailureCause::LoginAccountChanged {
                provider: ProviderId::parse("codex").unwrap(),
            }
        );
        assert_eq!(
            question,
            format!(
                "work failed: {}; {}",
                cause.message(false),
                cause.fix(false).unwrap()
            )
        );
    }
}

/// The engine of `fx` whose first session replaces the person's Codex login with another
/// account's in the double's `mode`, with the run started and waiting at its gate.
async fn a_run_whose_session_replaces_the_login(
    fx: &LaunchRepo,
    mode: impl FnOnce(String) -> yunta_testkit::agent_double::ProtocolTestMode,
) -> (Arc<Engine>, RunId) {
    let login = fx.home().join(".codex/auth.json");
    std::fs::create_dir_all(login.parent().unwrap()).unwrap();
    std::fs::write(&login, codex_login("acct-person", "refresh-1")).unwrap();
    let engine = Arc::new(fx.engine_with(mode(codex_login("acct-other", "refresh-2"))));
    let run_id = fx.start(&engine).await;
    (engine, run_id)
}

/// A Codex project whose `work` step runs on the person's login.
fn codex_login_repo() -> LaunchRepo {
    LaunchRepo::with(
        "version: 1\nagent_profiles:\n  builder:\n    provider: codex\n    model: gpt-5.3-codex\n",
        "",
    )
}

/// Restarts the daemon of `fx` after its engine stopped and asserts the restart finds `work`
/// failed with `login_account_changed`, its failure decision open, and opens no session on the
/// swapped login.
async fn a_restart_keeps_the_login_failure(fx: &LaunchRepo, run_id: &RunId) {
    use yunta_domain::event::{Actor, EventBody, RunStatus, SessionFailureCause};
    use yunta_testkit::agent_double::{ProtocolTestMode, ProtocolTestProvider, TestProviderTrace};

    let trace = TestProviderTrace::new();
    let restarted = fx.engine_with_provider(ProtocolTestProvider::factory(
        ProtocolTestMode::AutoFulfill,
        Arc::clone(&trace),
    ));
    restarted
        .resume_interrupted_run(run_id, Actor::engine())
        .await
        .unwrap();
    let events = restarted.events_for_run(run_id).unwrap();
    let (_, cause) = failed_session(&restarted, run_id);
    assert_eq!(
        cause,
        SessionFailureCause::LoginAccountChanged {
            provider: ProviderId::parse("codex").unwrap(),
        }
    );
    assert_eq!(
        restarted.get_run(run_id).unwrap().status,
        RunStatus::Waiting,
        "{events:#?}"
    );
    assert_eq!(
        trace.open_count.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "no session opens on the swapped login: {events:#?}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|ev| matches!(ev.body, EventBody::SessionOpened { .. }))
            .count(),
        1,
        "{events:#?}"
    );
}

/// 30 s bounds each wait on the stopping daemon in a login test: the double answers in
/// milliseconds, so a wait that long means the engine hangs.
const STOPPING_DAEMON_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// A session that replaces the login's account and is still in its turn when the daemon stops
/// gets its visit failed with `login_account_changed` all the same: after a restart the node is
/// failed, its failure decision is open, and nothing resumes on the swapped login.
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/witness.rs`
#[tokio::test]
async fn a_login_replaced_while_the_daemon_stops_fails_the_node_after_a_restart() {
    use yunta_testkit::agent_double::ProtocolTestMode;

    let fx = codex_login_repo();
    let (engine, run_id) = a_run_whose_session_replaces_the_login(&fx, |contents| {
        ProtocolTestMode::ReplaceLoginThenWait { contents }
    })
    .await;
    let (ready_tx, mut ready_rx) = tokio::sync::mpsc::channel(1);
    engine.set_voice_sink(Arc::new(move |msg| {
        if msg.text.contains("waiting for interrupt") {
            // best-effort: the first notice is enough to know the session waits.
            let _ = ready_tx.try_send(());
        }
    }));
    let driving = {
        let engine = Arc::clone(&engine);
        let run_id = run_id.clone();
        tokio::spawn(async move { pass_gate(&engine, &run_id).await.map(drop) })
    };
    tokio::time::timeout(STOPPING_DAEMON_WAIT, ready_rx.recv())
        .await
        .expect("the session reaches its turn")
        .expect("the voice sink stays open");
    engine.let_go_of_the_runs().await;
    // best-effort: a stopping daemon ends the drive with or without an error.
    let _ = tokio::time::timeout(STOPPING_DAEMON_WAIT, driving)
        .await
        .expect("the drive ends once the daemon stops");
    drop(engine);
    a_restart_keeps_the_login_failure(&fx, &run_id).await;
}

/// A session that replaced the login's account and is closing when the daemon stops, so the
/// close itself is refused, gets its visit failed with `login_account_changed` before the
/// error returns: after a restart nothing resumes on the swapped login.
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/exec_loop/session.rs`
#[tokio::test]
async fn a_close_refused_by_a_stopping_daemon_still_records_the_replaced_login() {
    use yunta_domain::event::EventBody;
    use yunta_testkit::agent_double::{CloseHold, ProtocolTestMode};

    let fx = codex_login_repo();
    let hold = CloseHold::default();
    let (engine, run_id) = a_run_whose_session_replaces_the_login(&fx, |contents| {
        ProtocolTestMode::ReplaceLoginThenHoldClose {
            contents,
            hold: hold.clone(),
        }
    })
    .await;
    let driving = {
        let engine = Arc::clone(&engine);
        let run_id = run_id.clone();
        tokio::spawn(async move { pass_gate(&engine, &run_id).await.map(drop) })
    };
    tokio::time::timeout(STOPPING_DAEMON_WAIT, hold.closing.notified())
        .await
        .expect("the engine starts closing the session");
    engine.let_go_of_the_runs().await;
    hold.release.notify_one();
    // best-effort: a stopping daemon ends the drive with or without an error.
    let _ = tokio::time::timeout(STOPPING_DAEMON_WAIT, driving)
        .await
        .expect("the drive ends once the daemon stops");
    let events = engine.events_for_run(&run_id).unwrap();
    assert!(
        !events
            .iter()
            .any(|ev| matches!(ev.body, EventBody::SessionClosed { .. })),
        "the stopping daemon refuses the close: {events:#?}"
    );
    drop(engine);
    a_restart_keeps_the_login_failure(&fx, &run_id).await;
}

/// A task of a parallel wave titled `marker` that writes it to `path` and is proven by finding
/// it there.
fn wave_task(id: &str, path: &str, marker: &str) -> yunta_domain::plan::PlanStep {
    use yunta_domain::document::TaskCriterion;
    use yunta_domain::plan::{PlanStep, PlannedChange};

    PlanStep {
        scope: vec![path.into()],
        criteria: vec![TaskCriterion::Cmd {
            cmd: format!("grep -q {marker} {path}"),
            proves: format!("{marker} is written"),
            proof: vec![],
            guard: false,
            environment: None,
        }],
        changes: vec![PlannedChange {
            at: path.into(),
            what: format!("write {marker}"),
            code: None,
        }],
        ..yunta_testkit::plans::step(id, marker)
    }
}

/// The repository of a wave test: the planner `plan` and the tasks node `work`, which runs the
/// planned tasks two at a time, each on its own tree, so its sessions stay open for
/// integration repair.
fn wave_repo(agent_profile: &str) -> LaunchRepo {
    LaunchRepo::with_nodes(
        &format!("version: 1\nagent_profiles:\n  builder:\n{agent_profile}"),
        concat!(
            "  plan:\n",
            "    kind: agent\n",
            "    after: [entry]\n",
            "    permissions: read\n",
            "    prompt: Plan two tasks\n",
            "    outputs:\n",
            "      tasks: tasks\n",
            "  work:\n",
            "    kind: tasks\n",
            "    after: [plan]\n",
            "    plan: nodes.plan.tasks\n",
            "    concurrency: 2\n",
            "    prompt: Execute the tasks\n",
        ),
    )
}

/// A plan of `steps` and nothing else.
fn wave_plan(steps: Vec<yunta_domain::plan::PlanStep>) -> yunta_domain::plan::PlanDocument {
    yunta_testkit::plans::plan("Two tasks at once", steps)
}

/// Two tasks that write different files, so they integrate without a conflict.
fn separate_tasks() -> yunta_domain::plan::PlanDocument {
    wave_plan(vec![
        wave_task("t1", "src/one.txt", "marker-1"),
        wave_task("t2", "src/two.txt", "marker-2"),
    ])
}

/// Two tasks that write the same file, so integrating `t2` conflicts and its session gets a
/// repair turn.
fn colliding_tasks() -> yunta_domain::plan::PlanDocument {
    wave_plan(vec![
        wave_task("t1", "src/shared.txt", "marker-1"),
        wave_task("t2", "src/shared.txt", "marker-2"),
    ])
}

/// What a wave test adds to the turns of [`WaveDouble`].
#[derive(Clone)]
enum WaveTwist {
    /// Nothing: every turn does its work.
    None,
    /// The first turn of `t1` writes `login` over the login file, once every session of the
    /// wave has opened, so each read the person's account before.
    LoginInFirstTurn { login: String },
    /// The first turn of `t1` writes `login` over the login file while both tasks are at work, and
    /// the turn of `last` ends once the session of the other one is closed.
    LoginWhileBothWork { login: String, last: &'static str },
    /// The repair turn writes `login` over the login file, then resolves the conflict.
    LoginInRepair { login: String },
    /// The repair turn ends with the CLI error `message`.
    RepairFails { message: String },
    /// The turns of `t1` write nothing, so it fails its criterion; the first turn of `t2`
    /// writes `login` over the login file once the run records the session of `t1` closed, so
    /// only the session of `t2` can see the replacement.
    LoginAfterFirstTaskFails { login: String },
}

/// Builds the provider runtime of every session a wave test opens.
type WaveFactory = Arc<
    dyn Fn(
            yunta_providers::declaration::ProviderKind,
        ) -> Box<dyn yunta_providers::port::ProviderRuntime>
        + Send
        + Sync,
>;

/// Counts shared by every session of one [`WaveDouble`] factory.
#[derive(Default)]
struct WaveTrace {
    opened: std::sync::atomic::AtomicUsize,
    /// Wakes a turn that waits for `opened` to reach a count.
    opened_changed: tokio::sync::Notify,
    repairs: std::sync::atomic::AtomicUsize,
    /// The engine and the run the sessions belong to, so a turn can wait on what the run records.
    run: std::sync::OnceLock<(std::sync::Weak<Engine>, RunId)>,
}

impl WaveTrace {
    /// Returns once `count` sessions have opened.
    async fn until_opened(&self, count: usize) {
        loop {
            let opened = self.opened_changed.notified();
            if self.opened.load(std::sync::atomic::Ordering::SeqCst) >= count {
                return;
            }
            opened.await;
        }
    }

    /// Returns once the run records `count` closed sessions: each recorded its close after its
    /// last login check, so none of them checks the login again.
    async fn until_recorded_closes(&self, count: usize) {
        loop {
            let recorded = self.run.get().and_then(|(engine, run_id)| {
                let events = engine.upgrade()?.events_for_run(run_id).ok()?;
                Some(
                    events
                        .iter()
                        .filter(|ev| {
                            matches!(
                                ev.body,
                                yunta_domain::event::EventBody::SessionClosed { .. }
                            )
                        })
                        .count(),
                )
            });
            if recorded.is_some_and(|recorded| recorded >= count) {
                return;
            }
            tokio::task::yield_now().await;
        }
    }
}

/// A provider for a planner and a wave of tasks: the planner submits `plan`, each task's turn
/// writes its title to the file in its scope, and a repair turn writes both titles. When `person_login` is set, every
/// session puts it back over the login file as it closes, so only a check made when a turn ends
/// can see a replacement.
#[derive(Clone)]
struct WaveDouble {
    kind: yunta_providers::declaration::ProviderKind,
    plan: yunta_domain::plan::PlanDocument,
    twist: WaveTwist,
    person_login: Option<String>,
    trace: Arc<WaveTrace>,
}

impl WaveDouble {
    fn factory(
        plan: yunta_domain::plan::PlanDocument,
        twist: WaveTwist,
        person_login: Option<String>,
        trace: Arc<WaveTrace>,
    ) -> WaveFactory {
        Arc::new(move |kind| {
            Box::new(WaveDouble {
                kind,
                plan: plan.clone(),
                twist: twist.clone(),
                person_login: person_login.clone(),
                trace: Arc::clone(&trace),
            })
        })
    }
}

/// The session control of [`WaveDouble`].
struct WaveControl {
    turns: tokio::sync::mpsc::Sender<yunta_providers::port::Turn>,
    restore: Option<(PathBuf, String)>,
}

impl yunta_providers::port::SessionControl for WaveControl {
    fn send(
        &self,
        turn: yunta_providers::port::Turn,
    ) -> yunta_providers::port::BoxFuture<'_, Result<(), yunta_providers::port::ProviderError>>
    {
        let turns = self.turns.clone();
        Box::pin(async move {
            turns.send(turn).await.map_err(|err| {
                yunta_providers::port::ProviderError::Protocol(format!("double closed: {err}"))
            })
        })
    }

    fn interrupt(
        &self,
    ) -> yunta_providers::port::BoxFuture<'_, Result<(), yunta_providers::port::ProviderError>>
    {
        Box::pin(async { Ok(()) })
    }

    fn close(
        &self,
    ) -> yunta_providers::port::BoxFuture<'_, Result<(), yunta_providers::port::ProviderError>>
    {
        let restore = self.restore.clone();
        Box::pin(async move {
            if let Some((path, contents)) = restore {
                tokio::fs::write(path, contents).await.unwrap();
            }
            Ok(())
        })
    }

    fn resume_handle(&self) -> Option<String> {
        None
    }
}

impl yunta_providers::port::ProviderRuntime for WaveDouble {
    fn kind(&self) -> yunta_providers::declaration::ProviderKind {
        self.kind
    }

    fn open<'a>(
        &'a self,
        spec: yunta_providers::port::SessionSpec,
    ) -> yunta_providers::port::BoxFuture<
        'a,
        Result<yunta_providers::port::Session, yunta_providers::port::ProviderError>,
    > {
        use std::sync::atomic::Ordering;
        use yunta_providers::port::{
            classify_provider_error, SessionEnd, SessionEvent, StopReason, TurnUsage,
        };

        let double = self.clone();
        Box::pin(async move {
            let login = spec
                .provider
                .built_home
                .as_ref()
                .and_then(|home| home.login.as_ref())
                .map(|login| login.file.target.clone());
            let (events_tx, events_rx) = tokio::sync::mpsc::channel(32);
            let (turns_tx, mut turns_rx) = tokio::sync::mpsc::channel(8);
            let control = WaveControl {
                turns: turns_tx,
                restore: login.clone().zip(double.person_login.clone()),
            };
            double.trace.opened.fetch_add(1, Ordering::SeqCst);
            double.trace.opened_changed.notify_waiters();
            tokio::spawn(async move {
                let mut first = true;
                while let Some(turn) = turns_rx.recv().await {
                    let prompt = turn.prompt.clone();
                    let mut stop = StopReason::EndTurn;
                    if prompt.contains("`tasks`: tasks") {
                        let answer = submit_plan(&spec, &double.plan).await;
                        assert_eq!(answer["result"]["isError"], false, "{answer}");
                    } else if prompt.contains("Integration failed") {
                        double.trace.repairs.fetch_add(1, Ordering::SeqCst);
                        match &double.twist {
                            WaveTwist::RepairFails { message } => {
                                stop = StopReason::Failed(classify_provider_error(message));
                            }
                            twist => {
                                if let (WaveTwist::LoginInRepair { login: replaced }, Some(file)) =
                                    (twist, &login)
                                {
                                    tokio::fs::write(file, replaced).await.unwrap();
                                }
                                tokio::fs::write(
                                    spec.tree.join("src/shared.txt"),
                                    "marker-1\nmarker-2\n",
                                )
                                .await
                                .unwrap();
                            }
                        }
                    } else if let Some(task) = double
                        .plan
                        .steps
                        .iter()
                        .find(|task| prompt.contains(&format!("`{}`", task.id.as_str())))
                    {
                        match (&double.twist, task.id.as_str(), &login) {
                            (WaveTwist::LoginInFirstTurn { login: replaced }, "t1", Some(file))
                                if first =>
                            {
                                // The planner's session and both tasks'.
                                double.trace.until_opened(3).await;
                                tokio::fs::write(file, replaced).await.unwrap();
                            }
                            (
                                WaveTwist::LoginWhileBothWork {
                                    login: replaced,
                                    last,
                                },
                                task,
                                Some(file),
                            ) if first => {
                                // The planner's session and both tasks'.
                                double.trace.until_opened(3).await;
                                if task == "t1" {
                                    tokio::fs::write(file, replaced).await.unwrap();
                                }
                                if task == *last {
                                    // The planner's session and the other task's.
                                    double.trace.until_recorded_closes(2).await;
                                }
                                let stays = double.person_login.is_none();
                                while stays
                                    && tokio::fs::read_to_string(file).await.unwrap() != *replaced
                                {
                                    tokio::task::yield_now().await;
                                }
                            }
                            (
                                WaveTwist::LoginAfterFirstTaskFails { login: replaced },
                                "t2",
                                Some(file),
                            ) if first => {
                                // The planner's session and the session of `t1`.
                                double.trace.until_recorded_closes(2).await;
                                tokio::fs::write(file, replaced).await.unwrap();
                            }
                            _ => {}
                        }
                        let idle = matches!(
                            (&double.twist, task.id.as_str()),
                            (WaveTwist::LoginAfterFirstTaskFails { .. }, "t1")
                        );
                        if !idle {
                            let file = spec.tree.join(&task.scope[0]);
                            tokio::fs::create_dir_all(file.parent().unwrap())
                                .await
                                .unwrap();
                            tokio::fs::write(file, format!("{}\n", task.title))
                                .await
                                .unwrap();
                        }
                    }
                    first = false;
                    let usage = matches!(stop, StopReason::EndTurn).then(TurnUsage::default);
                    if events_tx
                        .send(SessionEvent::TurnEnded {
                            turn_id: turn.id,
                            stop_reason: stop,
                            usage,
                            response_text: "done".into(),
                        })
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                // best-effort: the engine may have dropped the session already.
                let _ = events_tx.send(SessionEvent::Ended(SessionEnd::Clean)).await;
            });
            Ok(yunta_providers::port::Session {
                control: Arc::new(control),
                events: events_rx,
                backend: SandboxBackend::External,
                capabilities: yunta_providers::declaration::CapabilitySet::default(),
            })
        })
    }
}

/// Submits `plan` as the planner's `tasks` output through the session's tool socket, and returns
/// what the engine answers.
async fn submit_plan(
    spec: &yunta_providers::port::SessionSpec,
    plan: &yunta_domain::plan::PlanDocument,
) -> serde_json::Value {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let stream = tokio::net::UnixStream::connect(spec.mcp_socket.as_ref().unwrap())
        .await
        .unwrap();
    let (read, mut write) = stream.into_split();
    let mut read = BufReader::new(read);
    let call = |id: u64, method: &str, params: serde_json::Value| {
        let line =
            serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        format!("{line}\n")
    };
    let mut answer = String::new();
    let initialize = call(
        0,
        "initialize",
        serde_json::json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "wave-double", "version": "0.1.0"}
        }),
    );
    write.write_all(initialize.as_bytes()).await.unwrap();
    read.read_line(&mut answer).await.unwrap();
    write
        .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .await
        .unwrap();
    let submit = call(
        1,
        "tools/call",
        serde_json::json!({
            "name": "submit",
            "arguments": {"output": "tasks", "value": serde_json::to_value(plan).unwrap()}
        }),
    );
    write.write_all(submit.as_bytes()).await.unwrap();
    answer.clear();
    read.read_line(&mut answer).await.unwrap();
    serde_json::from_str(&answer).unwrap()
}

/// Starts the wave of `fx` with sessions from `factory`, tells `trace` the run, and passes its
/// gate.
async fn run_wave(
    fx: &LaunchRepo,
    factory: WaveFactory,
    trace: &WaveTrace,
) -> (Arc<Engine>, RunId) {
    let engine = Arc::new(fx.engine_with_provider(factory));
    let run_id = fx.start(&engine).await;
    let _ = trace.run.set((Arc::downgrade(&engine), run_id.clone()));
    pass_gate(&engine, &run_id).await.unwrap();
    (engine, run_id)
}

/// The tasks of `run_id` that integrated into the run branch.
fn closed_tasks(engine: &Engine, run_id: &RunId) -> Vec<String> {
    engine
        .events_for_run(run_id)
        .unwrap()
        .iter()
        .filter_map(|ev| match &ev.body {
            yunta_domain::event::EventBody::TaskClosed {
                task, passed: true, ..
            } => Some(task.to_string()),
            _ => None,
        })
        .collect()
}

/// A Codex wave whose person is logged in under the temporary home, with the login file the
/// double restores.
fn codex_wave() -> (LaunchRepo, String) {
    let fx = wave_repo("    provider: codex\n    model: gpt-5.3-codex\n");
    let person = codex_login("acct-person", "refresh-1");
    let login = fx.home().join(".codex/auth.json");
    std::fs::create_dir_all(login.parent().unwrap()).unwrap();
    std::fs::write(&login, &person).unwrap();
    (fx, person)
}

/// A task session that stays open for integration and replaces the login's account in its
/// first turn fails its node with `login_account_changed`, even though the account is back by
/// the time any session closes. Without the replacement the same wave finishes.
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/integration.rs`, `crates/engine/src/exec_loop/witness.rs`
#[tokio::test]
async fn a_kept_open_task_session_that_replaces_the_login_in_its_first_turn_fails_its_node() {
    use yunta_domain::event::{RunStatus, SessionFailureCause};

    for replaced in [true, false] {
        let (fx, person) = codex_wave();
        let twist = if replaced {
            WaveTwist::LoginInFirstTurn {
                login: codex_login("acct-other", "refresh-2"),
            }
        } else {
            WaveTwist::None
        };
        let trace = Arc::new(WaveTrace::default());
        let (engine, run_id) = run_wave(
            &fx,
            WaveDouble::factory(separate_tasks(), twist, Some(person), Arc::clone(&trace)),
            &trace,
        )
        .await;
        let events = engine.events_for_run(&run_id).unwrap();
        if !replaced {
            assert_eq!(
                engine.get_run(&run_id).unwrap().status,
                RunStatus::Finished,
                "{events:#?}"
            );
            continue;
        }
        let (question, cause) = failed_session(&engine, &run_id);
        assert_eq!(
            cause,
            SessionFailureCause::LoginAccountChanged {
                provider: ProviderId::parse("codex").unwrap(),
            },
            "{events:#?}"
        );
        assert_eq!(
            question,
            format!(
                "work failed: {}; {}",
                cause.message(false),
                cause.fix(false).unwrap()
            )
        );
    }
}

/// What two steps were doing while the account changed under them never enters the branch, neither
/// the one of the session that changed it nor the other, whichever of them ends first. When the
/// account is back by the time the other one ends, its own session has nothing to notice.
///
/// Reached by: `crates/engine/src/exec_loop/steps.rs`, `crates/engine/src/exec_loop/integration.rs`, `crates/engine/src/exec_loop/witness.rs`
#[tokio::test]
async fn an_account_that_changes_while_two_steps_work_keeps_both_from_the_branch() {
    use yunta_domain::event::SessionFailureCause;

    for (last, is_put_back) in [("t1", false), ("t2", false), ("t2", true)] {
        let (fx, person) = codex_wave();
        let twist = WaveTwist::LoginWhileBothWork {
            login: codex_login("acct-other", "refresh-2"),
            last,
        };
        let trace = Arc::new(WaveTrace::default());
        let puts_back = is_put_back.then_some(person);
        let factory = WaveDouble::factory(separate_tasks(), twist, puts_back, Arc::clone(&trace));
        let (engine, run_id) = run_wave(&fx, factory, &trace).await;
        let (_, cause) = failed_session(&engine, &run_id);
        assert_eq!(
            cause,
            SessionFailureCause::LoginAccountChanged {
                provider: ProviderId::parse("codex").unwrap(),
            },
            "{last} ends last, {is_put_back}"
        );
        let closed = closed_tasks(&engine, &run_id);
        assert_eq!(
            closed,
            Vec::<String>::new(),
            "{last} ends last, {is_put_back}"
        );
    }
}

/// A task session that replaces the login's account during an integration repair turn fails
/// its node with `login_account_changed` and gets no further turn, even though the account is
/// back by the time the session closes; the task never enters the run branch, where the one that
/// ended before it already is.
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/integration.rs`, `crates/engine/src/exec_loop/witness.rs`
#[tokio::test]
async fn a_kept_open_task_session_that_replaces_the_login_in_a_repair_turn_fails_its_node() {
    use std::sync::atomic::Ordering;
    use yunta_domain::event::SessionFailureCause;

    let (fx, person) = codex_wave();
    let trace = Arc::new(WaveTrace::default());
    let (engine, run_id) = run_wave(
        &fx,
        WaveDouble::factory(
            colliding_tasks(),
            WaveTwist::LoginInRepair {
                login: codex_login("acct-other", "refresh-2"),
            },
            Some(person),
            Arc::clone(&trace),
        ),
        &trace,
    )
    .await;
    let events = engine.events_for_run(&run_id).unwrap();
    let (_, cause) = failed_session(&engine, &run_id);
    assert_eq!(
        cause,
        SessionFailureCause::LoginAccountChanged {
            provider: ProviderId::parse("codex").unwrap(),
        },
        "{events:#?}"
    );
    assert_eq!(trace.repairs.load(Ordering::SeqCst), 1, "{events:#?}");
    assert_eq!(closed_tasks(&engine, &run_id).len(), 1, "{events:#?}");
}

/// A repair turn that fails with a CLI error naming no cause, against a gateway whose
/// certificate the session's roots do not trust, fails the node with the host and
/// `network.ca_bundle` as its fix; against a gateway the bundle trusts it keeps the CLI's words.
/// The session it repaired in is lost with that cause: it did not complete.
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/integration.rs`, `crates/engine/src/exec_loop/witness.rs`, `crates/sandbox/src/endpoint_trust.rs`
#[tokio::test]
async fn a_repair_turn_failing_against_an_untrusted_issuer_names_the_host_and_the_fix() {
    use std::sync::atomic::Ordering;
    use yunta_domain::event::{EventBody, SessionFailureCause};
    use yunta_domain::launch::GatewaySource;

    let cli_error = "stream error: request failed".to_string();
    let (root_pem, leaf, key) = private_issuer();
    let port = tls_listener(leaf, key).await;
    for trusted in [false, true] {
        let fx = wave_repo("    provider: claude-corp\n    model: sonnet\n");
        let bundle = if trusted {
            let path = fx.td.path().join("corp-ca.pem");
            std::fs::write(&path, &root_pem).unwrap();
            format!("network:\n  ca_bundle: \"{}\"\n", path.display())
        } else {
            String::new()
        };
        fx.org_layer(&format!(
            "{}{bundle}providers:\n  claude-corp:\n    cli: claude\n    gateway:\n      url: \"https://localhost:{port}\"\n      access: private\n",
            fx.sound_org_layer()
        ));
        let trace = Arc::new(WaveTrace::default());
        let (engine, run_id) = run_wave(
            &fx,
            WaveDouble::factory(
                colliding_tasks(),
                WaveTwist::RepairFails {
                    message: cli_error.clone(),
                },
                None,
                Arc::clone(&trace),
            ),
            &trace,
        )
        .await;
        let events = engine.events_for_run(&run_id).unwrap();
        assert_eq!(trace.repairs.load(Ordering::SeqCst), 1, "{events:#?}");
        let (question, cause) = failed_session(&engine, &run_id);
        let ends = events.iter().rev().find_map(|event| match &event.body {
            EventBody::SessionLost { refusal, .. } => Some(refusal.as_ref()),
            EventBody::SessionClosed { .. } => Some(None),
            _ => None,
        });
        assert_eq!(ends, Some(Some(&cause)), "the session it repaired in");
        if trusted {
            assert_eq!(
                cause,
                SessionFailureCause::RefusedFinal {
                    detail: cli_error.clone()
                },
                "{events:#?}"
            );
            assert_eq!(question, format!("work failed: {cli_error}"));
        } else {
            assert_eq!(
                cause,
                SessionFailureCause::UntrustedCertificate {
                    host: "localhost".to_string(),
                    gateway: Some(GatewaySource::Literal),
                },
                "{events:#?}"
            );
            assert_eq!(
                question,
                format!(
                    "work failed: {}; {}",
                    cause.message(false),
                    cause.fix(false).unwrap()
                )
            );
        }
    }
}

/// A wave whose first task fails for its own reason still fails its node with
/// `login_account_changed` when a sibling's session replaced the login's account: the change is
/// never silent behind another failure.
/// Reached by: `crates/engine/src/exec_loop/steps.rs`, `crates/engine/src/exec_loop/session.rs`
#[tokio::test]
async fn a_wave_fails_with_the_login_a_sibling_replaced_even_after_an_earlier_task_failed() {
    use yunta_domain::event::SessionFailureCause;

    let (fx, _) = codex_wave();
    let trace = Arc::new(WaveTrace::default());
    let (engine, run_id) = run_wave(
        &fx,
        WaveDouble::factory(
            separate_tasks(),
            WaveTwist::LoginAfterFirstTaskFails {
                login: codex_login("acct-other", "refresh-2"),
            },
            None,
            Arc::clone(&trace),
        ),
        &trace,
    )
    .await;
    let events = engine.events_for_run(&run_id).unwrap();
    let (_, cause) = failed_session(&engine, &run_id);
    assert_eq!(
        cause,
        SessionFailureCause::LoginAccountChanged {
            provider: ProviderId::parse("codex").unwrap(),
        },
        "{events:#?}"
    );
    assert_eq!(closed_tasks(&engine, &run_id), Vec::<String>::new());
}
