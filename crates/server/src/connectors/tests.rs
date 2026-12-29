//! The account directory outlives an installation. Its relay identity must not pass silently
//! to a replacement process or an external registration.

#![allow(clippy::unwrap_used)]

use serde_json::json;
use std::os::unix::fs::PermissionsExt as _;
use tempfile::tempdir;

use super::*;

fn installation(program: &Program) -> Owner {
    let sources = ["alpha", "beta"].map(|id| ConnectorSource {
        id: id.to_string(),
        title: id.to_string(),
        facts: [("project".into(), id.into())].into(),
    });
    let policy = ConnectorPolicy {
        sources: sources.into(),
        routes: [
            ("alpha".into(), ConnectorScope::All),
            ("beta".into(), ConnectorScope::All),
        ]
        .into(),
    };
    let credentials = BTreeMap::new();
    let bindings = program
        .bindings(&Saved::default(), &policy, &credentials)
        .unwrap();
    Owner::Installed(Installation {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        setup: Some(Setup {
            account: "app".into(),
            account_label: None,
            credentials,
            policy,
            bindings,
        }),
    })
}

/// Reached by: `crates/server/src/auth.rs`, `crates/server/src/dispatch/bridges.rs`, `crates/server/src/connectors/runtime.rs`
#[tokio::test]
async fn one_listener_cannot_speak_for_another_or_outlive_its_revision() {
    let data = tempdir().unwrap();
    let all = Connectors::open(data.path()).unwrap();
    let (name, program) = all
        .programs
        .iter()
        .find(|(_, p)| p.manifest.per_source)
        .unwrap();
    let external = AuthContext::remote_principal(name.to_string(), Role::BridgeRelay, None);
    let register = |auth| all.admit(auth, Method::BridgeRegister, &Value::Null);
    register(&external).unwrap();
    let owner = installation(program);
    let saved = program
        .commit(Saved::default().next(owner).unwrap())
        .unwrap();
    let alpha = AuthContext {
        transport: Transport::Connector {
            revision: saved.revision,
            source: Some("alpha".into()),
        },
        ..external.clone()
    };
    register(&alpha).unwrap();
    assert!(register(&external).is_err());
    let submit = |id: &str| {
        let params = json!({"envelope":{"payload":{"facts":{"project":id}}}});
        all.admit(&alpha, Method::IngestionSubmit, &params)
    };
    submit("alpha").unwrap();
    assert!(submit("beta").is_err());
    assert!(all
        .forget(name, |_| panic!(
            "an installed connector keeps its accounts"
        ))
        .is_err());
    let saved = program
        .commit(saved.next(installation(program)).unwrap())
        .unwrap();
    assert!(submit("alpha").is_err());
    all.remove(ConnectorChange {
        name: name.clone(),
        revision: saved.revision,
    })
    .await
    .unwrap();
    assert!(register(&alpha).is_err());
    assert!(register(&external).is_err());
    let reopened = Connectors::open(data.path()).unwrap();
    assert!(reopened.managed(name).unwrap());
    assert!(reopened.forget(name, |_| Err(blocked())).is_err());
    assert!(reopened.managed(name).unwrap());
    reopened
        .forget(name, |reserved| {
            assert!(reserved);
            Ok(())
        })
        .unwrap();
    reopened
        .admit(&external, Method::BridgeRegister, &Value::Null)
        .unwrap();
    assert!(reopened.program(name).unwrap().at(saved.revision).is_err());
}

/// An interrupted uninstall must not pass a queued request to a new installation.
/// Reached by: `crates/server/src/connectors.rs`, `crates/server/src/connectors/storage.rs`
#[tokio::test]
async fn a_reinstall_after_an_interrupted_removal_starts_with_no_pending_requests() {
    let data = tempdir().unwrap();
    let all = Connectors::open(data.path()).unwrap();
    let (name, program) = all.programs.first_key_value().unwrap();
    let current = program
        .commit(Saved::default().next(installation(program)).unwrap())
        .unwrap();
    let queue = program.root.join("readers");
    tokio::fs::create_dir(&queue).await.unwrap();
    tokio::fs::write(queue.join("request"), b"for the previous account")
        .await
        .unwrap();
    let reserved = program
        .commit(current.next(Owner::Reserved).unwrap())
        .unwrap();
    let reopened = Connectors::open(data.path()).unwrap();
    reopened
        .enable(|_, _| Box::pin(async { Ok(()) }), &Default::default())
        .unwrap();
    let change = ConnectorChange {
        name: name.clone(),
        revision: reserved.revision,
    };
    reopened.install(change, false).await.unwrap();
    assert!(!tokio::fs::try_exists(queue).await.unwrap());
}

/// Reached by: `crates/server/src/connectors/storage.rs`, `crates/server/src/dispatch/connectors.rs`
#[tokio::test]
async fn an_unreadable_record_blocks_only_its_connector_and_never_becomes_a_new_install() {
    let data = tempdir().unwrap();
    let all = Connectors::open(data.path()).unwrap();
    let (name, program) = all.programs.first_key_value().unwrap();
    let file = program.root.join("settings.json");
    storage::private_dir(&program.root).unwrap();
    tokio::fs::write(&file, b"{incomplete").await.unwrap();
    tokio::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600))
        .await
        .unwrap();
    let reopened = Connectors::open(data.path()).unwrap();
    let items = reopened.list(true, &BTreeSet::new()).await.unwrap();
    let item = items
        .iter()
        .find(|view| view.description.name == *name)
        .unwrap();
    assert!(matches!(item.state, ConnectorState::Unavailable));
    assert!(item.settings.is_none());
    assert!(items
        .iter()
        .any(|view| matches!(view.state, ConnectorState::Available)));
    let external = AuthContext::remote_principal(name.to_string(), Role::BridgeRelay, None);
    assert!(reopened
        .admit(&external, Method::BridgeRegister, &Value::Null)
        .is_err());
    let change = ConnectorChange {
        name: name.clone(),
        revision: 0,
    };
    assert!(reopened.install(change, false).await.is_err());
    assert_eq!(tokio::fs::read(file).await.unwrap(), b"{incomplete");
}
