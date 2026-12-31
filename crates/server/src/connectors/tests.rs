//! Connector tests use the real dispatcher and private temporary stores. No
//! provider account or desktop keychain participates.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod access;
mod delivery_provider;
mod delivery_settings;
mod fixture;
mod forge;
mod project_sources;
mod rotation;
mod selection;

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt as _};

use serde_json::json;
use tempfile::{tempdir, TempDir};
use yunta_domain::event::Surface;
use yunta_domain::id::Timestamp;
use yunta_domain::settings::SettingsOwner;
use yunta_engine::engine::Engine;
use yunta_forge::port::InMemoryForge;
use yunta_protocol::connectors::exchange::Grant;
use yunta_protocol::connectors::ConnectorAuthentication::{
    AuthorizationCode, Installation, ServiceAccount,
};
use yunta_protocol::rpc::{RpcId, RpcRequest};
use yunta_workspace::git::HermeticGit;

use super::records::Intent;
use super::storage::Owner;
use super::*;

const VENDOR: &str = r#"#!/bin/sh
set -eu
umask 077
for id do :; done
dir="${0%/*}"
key="$dir/$id"
case "$1" in
  store)
    test ! -f "$dir/refuse-store" || exit 2
    cat > "$key"
    if test -f "$dir/lose-receipt"; then mv "$dir/lose-receipt" "$key-pending"; fi ;;
  lookup)
    test -f "$key" || exit 1
    if test -f "$key-pending" && test -f "$dir/data/connector-secrets/$id"; then
      rm "$key-pending"
      exit 2
    fi
    cat "$key" ;;
  clear)
    test ! -f "$dir/hold-retirement" || exit 2
    rm -f "$key" ;;
  *) exit 2 ;;
esac
"#;

fn write(path: impl AsRef<Path>, bytes: impl AsRef<[u8]>, mode: u32) {
    fs::write(&path, bytes).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
}

fn name(id: &str) -> BridgeName {
    BridgeName::parse(id).unwrap()
}

fn checkout(root: &Path, repository: &str) -> HermeticGit {
    let git = HermeticGit::new(
        root.with_extension("git-control"),
        &yunta_testkit::host::path_var(),
    )
    .unwrap();
    fs::create_dir_all(root).unwrap();
    git.run(root, &["init", "-b", "main"]).unwrap();
    let url = format!("https://example.test/{repository}.git");
    git.run(root, &["remote", "add", "origin", &url]).unwrap();
    git
}

fn default_delivery(d: &Dispatcher) -> DeliverySelection {
    let root = d.engine().project_root();
    let config = d.engine().read_project_forge_at(root).unwrap();
    let origin = config
        .repository_origin(root, &d.engine().host_paths().path_var)
        .map(|origin| ProjectRepository::new(&root.canonicalize().unwrap(), origin));
    d.delivery_selection(
        &d.connectors.registry().unwrap(),
        "default",
        &d.delivery_owner("default").unwrap(),
        &config,
        origin.as_ref(),
    )
}

fn stores(root: &Path) -> PathBuf {
    let tool = root.join("keys");
    write(&tool, VENDOR, 0o700);
    let settings = root.join("stores.json");
    let backend = json!({"kind":"secret_service","executable":tool});
    let configuration = json!({"deployment":"fixture", "standalone":backend,
        "organizations":{"north":backend,"south":backend}});
    write(&settings, configuration.to_string(), 0o600);
    settings
}

fn open(root: &Path) -> Arc<Dispatcher> {
    open_with(root, |_| {})
}

fn without_installer(root: &Path) -> Dispatcher {
    let data = root.join("data");
    let engine = Engine::open(
        root.join("app"),
        root.join("person"),
        data.clone(),
        Arc::new(InMemoryForge::new()),
        Arc::new(|| Timestamp::from_millis(1_760_000_000_000)),
        true,
        yunta_testkit::host::host_paths(root.join("home")),
    )
    .unwrap();
    Dispatcher::new(Arc::new(engine), data.join("d.sock"), "owner".into()).unwrap()
}

fn open_with(root: &Path, setup: impl FnOnce(&mut Connectors)) -> Arc<Dispatcher> {
    let data = root.join("data");
    let mut d = without_installer(root);
    setup(&mut d.connectors);
    d.connectors.vault = vault::Vault::configured(&data, Some(&stores(root)));
    let d = Arc::new(d);
    d.attach_self(&d);
    d.connectors
        .enable(
            |root, name, _| {
                Box::pin(async move {
                    use sha2::{Digest, Sha256};
                    let bin = root.join("bridges");
                    if !bin.join("fixture").exists() {
                        symlink(std::env::current_exe().unwrap(), bin.join("fixture")).unwrap();
                    }
                    write(
                        bin.join(format!("yunta-bridge-{name}")),
                        fixture::PROGRAM,
                        0o700,
                    );
                    Ok(Sha256::digest(fixture::PROGRAM.as_bytes()).into())
                })
            },
            &Default::default(),
            &d,
        )
        .unwrap();
    d
}

async fn installed(authentication: ConnectorAuthentication) -> (TempDir, Arc<Dispatcher>) {
    let tmp = tempdir().unwrap();
    let d = open(tmp.path());
    let provider = d
        .connectors
        .programs
        .values()
        .find(|p| p.manifest.description.authentication == authentication)
        .unwrap();
    d.connectors
        .install(
            ConnectorChange {
                name: provider.name().clone(),
                revision: 0,
            },
            false,
        )
        .await
        .unwrap();
    (tmp, d)
}

fn program(d: &Dispatcher) -> &Program {
    d.connectors
        .programs
        .values()
        .find(|p| p.installed())
        .unwrap()
}

async fn call(
    d: &Dispatcher,
    auth: &AuthContext,
    method: &str,
    params: Value,
) -> Result<Value, ProtocolError> {
    let reply = d
        .handle_with_auth(
            RpcRequest::new(RpcId::Number(1), method, params),
            Surface::Web,
            auth,
        )
        .await;
    match reply.error {
        Some(err) => Err(err.data),
        None => Ok(reply.result.unwrap()),
    }
}

async fn create_entry(d: &Dispatcher, id: &str, org: Option<&str>) -> Connection {
    let all = &d.connectors;
    let program = program(d);
    let stage = all
        .stage(&name(id), program.name(), org, None, Intent::Authorize)
        .unwrap();
    let grant = fixture::synthetic(&program.manifest);
    all.protect(&stage, &grant).await.unwrap();
    let found = program.discover(&grant).await.unwrap();
    let mut entry = Connection {
        approval: stage.secret.approval,
        options: Default::default(),
        id: name(id),
        provider: program.name().clone(),
        organization: org.map(str::to_owned),
        revision: 1,
        account: found.account,
        account_label: found.account_label,
        authentication: program.manifest.description.authentication,
        identity: grant.identity.clone(),
        application: grant.application.clone(),
        hook: random_id().unwrap(),
        authorized_at_ms: now_ms(),
        expires_at_ms: grant.expires_at_ms,
        credential: stage.secret.reference,
        policy: ConnectorPolicy {
            sources: found.sources,
            routes: [
                ("alpha".into(), ConnectorScope::All),
                ("beta".into(), ConnectorScope::All),
            ]
            .into(),
        },
        access: ConnectorAccess::default(),
        projects: Default::default(),
        bindings: BTreeMap::new(),
        status: Status::Active,
        review: Review::default(),
    };
    entry.bindings = program.bindings(&entry, true).unwrap();
    all.update(|book| book.publish(entry.clone())).unwrap();
    entry
}

const FIRST: &str = "yc-0123456789abcdef0123456789abcdef";
const SECOND: &str = "yc-abcdef0123456789abcdef0123456789";

#[test]
fn a_server_never_inherits_a_desktop_keyring() {
    let tmp = tempdir().unwrap();
    let local = vault::Vault::configured(tmp.path(), None);
    assert!(local.for_host(false).is_ok());
    assert!(local.for_host(true).is_err());
    let configured = vault::Vault::configured(tmp.path(), Some(&stores(tmp.path())));
    assert!(configured
        .for_host(true)
        .unwrap()
        .permits(Some("north"), &[]));
    assert!(!configured
        .for_host(true)
        .unwrap()
        .permits(Some("missing"), &[]));
}

/// Reached by: `crates/server/src/connectors/runtime.rs`, `crates/server/src/connectors.rs`
#[tokio::test]
async fn one_listener_cannot_speak_for_another_or_outlive_its_revision() {
    let (data, d) = installed(Installation).await;
    let all = &d.connectors;
    let entry = create_entry(&d, FIRST, None).await;
    let provider = entry.provider.clone();
    all.changed(&entry.id).await.unwrap();
    let program = program(&d);
    let (listeners, _) = program.listeners(&entry).await;
    assert_eq!(listeners.len(), 2);
    assert!(listeners.iter().all(|listener| listener.running));
    let external = AuthContext::remote_principal(FIRST.into(), Role::BridgeRelay, None);
    let alpha = AuthContext {
        transport: Transport::Connector {
            revision: entry.revision,
            source: Some("alpha".into()),
        },
        ..external.clone()
    };
    let register = |auth| all.admit(auth, Method::BridgeRegister, &Value::Null);
    register(&alpha).unwrap();
    assert!(register(&external).is_err());
    let fact = &program.manifest.binding.as_ref().unwrap().fact;
    let submit = |id: &str| {
        all.admit(
            &alpha,
            Method::IngestionSubmit,
            &json!({"envelope":{"payload":{"facts":{(fact):id}}}}),
        )
    };
    submit("org/alpha").unwrap();
    assert!(submit("org/beta").is_err());
    for method in [
        Method::WorkSubmit,
        Method::ConnectorChoices,
        Method::WorkspaceWorkflows,
        Method::WorkDiagnose,
    ] {
        let request = |source: &str| all.admit(&alpha, method, &json!({"facts":{(fact):source}}));
        request("org/alpha").unwrap();
        assert!(request("org/beta").is_err());
    }
    assert!(all
        .forget(&entry.id, |_| panic!("connection is active"))
        .is_err());
    let change = ConnectorChange {
        name: provider.clone(),
        revision: 1,
    };
    assert!(all.remove(change.clone()).await.is_err());
    let owner = AuthContext::local_admin("owner".into());
    call(
        &d,
        &owner,
        "connector.control",
        json!({"connection":FIRST,"revision":1,"action":"suspend"}),
    )
    .await
    .unwrap();
    assert!(submit("org/alpha").is_err());
    for id in ["alpha", "beta"] {
        assert!(program.root.join(format!("released-{id}")).is_file());
    }
    call(
        &d,
        &owner,
        "connector.control",
        json!({"connection":FIRST,"revision":2,"action":"revoke"}),
    )
    .await
    .unwrap();
    assert!(register(&alpha).is_err());
    assert_eq!(
        fs::read_to_string(program.root.join("calls")).unwrap(),
        "revoke\n"
    );
    all.remove(change).await.unwrap();
    drop(d);
    let reopened = open(data.path());
    let all = &reopened.connectors;
    assert!(all.managed(&provider).unwrap());
    assert!(all.forget(&provider, |_| Err(blocked())).is_err());
    assert!(all.managed(&provider).unwrap());
    all.forget(&provider, |reserved| {
        assert!(reserved);
        Ok(())
    })
    .unwrap();
    assert!(!all.managed(&provider).unwrap());
    assert!(all
        .admit(&external, Method::BridgeRegister, &Value::Null)
        .is_err());
    assert!(all.program(&provider).unwrap().at(1).is_err());
}

/// Reached by: `crates/server/src/connectors/program.rs`, `crates/server/src/connectors/storage.rs`
#[tokio::test]
async fn a_reinstall_after_an_interrupted_removal_starts_with_no_pending_requests() {
    let (data, d) = installed(Installation).await;
    let program = program(&d);
    let provider = program.name().clone();
    let queue = program.root.join("readers");
    fs::create_dir(&queue).unwrap();
    fs::write(queue.join("request"), b"for the previous account").unwrap();
    let current = program.snapshot().unwrap();
    program
        .commit(current.next(Owner::Reserved).unwrap())
        .unwrap();
    drop(d);
    let reopened = open(data.path());
    reopened
        .connectors
        .install(
            ConnectorChange {
                name: provider,
                revision: 2,
            },
            false,
        )
        .await
        .unwrap();
    assert!(!queue.exists());
}

/// Reached by: `crates/server/src/connectors/storage.rs`, `crates/server/src/dispatch/connectors.rs`
#[tokio::test]
async fn an_unreadable_record_blocks_only_its_connector_and_never_becomes_a_new_install() {
    let data = tempdir().unwrap();
    let d = open(data.path());
    let (provider, program) = d.connectors.programs.first_key_value().unwrap();
    let provider = provider.clone();
    let root = program.root.clone();
    drop(d);
    storage::private_dir(&root).unwrap();
    let file = root.join("settings.json");
    write(&file, b"{incomplete", 0o600);
    let d = open(data.path());
    let all = &d.connectors;
    let items = all.programs(&Registry::default(), &BTreeSet::new(), None, true);
    let item = items
        .iter()
        .find(|v| v.description.name == provider)
        .unwrap();
    assert!(matches!(item.state, ConnectorState::Unavailable));
    assert!(item.connections.is_empty());
    assert!(items
        .iter()
        .any(|v| matches!(v.state, ConnectorState::Available)));
    let external = AuthContext::remote_principal(provider.to_string(), Role::BridgeRelay, None);
    assert!(all
        .admit(&external, Method::BridgeRegister, &Value::Null)
        .is_err());
    assert!(all
        .install(
            ConnectorChange {
                name: provider,
                revision: 0
            },
            false
        )
        .await
        .is_err());
    assert_eq!(fs::read(file).unwrap(), b"{incomplete");
}

#[tokio::test]
async fn a_substituted_executable_never_gets_the_grant_and_offers_repair() {
    let (_tmp, d) = installed(AuthorizationCode).await;
    let existing = create_entry(&d, FIRST, None).await;
    let program = program(&d);
    let marker = program.root.join("ran");
    write(program.executable(), "#!/bin/sh\ntouch ran\n", 0o700);
    let err = program
        .discover(&fixture::synthetic(&program.manifest))
        .await
        .unwrap_err();
    assert_eq!(err.rule.as_deref(), Some("connector_integrity"));
    assert!(!marker.exists());
    let items = d.connectors.programs(
        &d.connectors.registry().unwrap(),
        &BTreeSet::new(),
        None,
        true,
    );
    let item = items
        .iter()
        .find(|v| &v.description.name == program.name())
        .unwrap();
    assert!(matches!(item.state, ConnectorState::NeedsUpdate));
    assert!(!item.can_remove);
    d.connectors
        .install(
            ConnectorChange {
                name: program.name().clone(),
                revision: item.revision,
            },
            false,
        )
        .await
        .unwrap();
    assert!(program.installed());
    let book = d.connectors.registry().unwrap();
    let retained = book.get(&existing.id).unwrap();
    assert!(retained.credential == existing.credential);
    assert_eq!(retained.policy.routes, existing.policy.routes);
    let grant = d.connectors.read_grant(&retained.secret()).await.unwrap();
    let discovered = program.discover(&grant).await.unwrap();
    assert_eq!(discovered.account, existing.account);
}
