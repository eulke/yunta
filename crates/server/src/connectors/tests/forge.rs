//! The installed program and the host exchange real, single-use repository credentials.

use super::*;
use yunta_forge::port::{ForgeError, PullRequestNeeds};

/// Reached by: `crates/server/src/connectors/forge.rs`, `crates/forge/src/program.rs`, `crates/server/src/connectors/exchange.rs`
#[tokio::test]
async fn the_installed_forge_rechecks_active_links_and_limits_each_call_to_one_source() {
    let (_tmp, d) = installed(Installation).await;
    let entry = create_entry(&d, FIRST, None).await;
    let root = d.engine().project_root();
    fs::create_dir_all(root).unwrap();
    let registry = super::super::ForgeRegistry::default();
    registry.attach(&d);
    let forge = registry.for_project(
        entry.provider.clone(),
        "default".into(),
        root,
        "alpha".into(),
    );
    let check = forge.clone();
    let result = tokio::task::spawn_blocking(move || {
        check.check_publication().unwrap();
        assert_eq!(check.default_branch().unwrap(), "trunk");
        check.observe_pull_request(
            5,
            PullRequestNeeds {
                threads: true,
                ..Default::default()
            },
        )
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result.facts.unresolved_threads, Some(2));
    let calls = fs::read_to_string(program(&d).root.join("calls")).unwrap();
    assert!(calls.contains("grant alpha Read"));
    assert!(calls.contains("grant alpha Observe"));
    assert!(!calls.contains("grant beta"));
    fixture::redacted(calls.as_bytes());
    let other = create_entry(&d, SECOND, None).await;
    assert!(matches!(
        forge.check_publication(),
        Err(ForgeError::AuthRefused(_))
    ));
    let ambiguous = forge.clone();
    assert!(
        tokio::task::spawn_blocking(move || ambiguous.default_branch())
            .await
            .unwrap()
            .is_err()
    );
    d.connectors
        .update(|book| {
            book.entries.remove(&other.id);
            let mut disabled = entry.clone();
            disabled.policy.routes.remove("alpha");
            disabled.bump()?;
            book.entries.insert(disabled.id.clone(), disabled);
            Ok(())
        })
        .unwrap();
    assert!(matches!(
        forge.check_publication(),
        Err(ForgeError::AuthRefused(_))
    ));
    let denied = tokio::task::spawn_blocking(move || forge.default_branch())
        .await
        .unwrap();
    assert!(matches!(denied, Err(ForgeError::AuthRefused(_))));
    assert_eq!(
        fs::read_to_string(program(&d).root.join("calls")).unwrap(),
        calls
    );
}

/// Reached by: `crates/server/src/connectors/forge.rs`, `crates/protocol/src/connectors/exchange.rs`
#[tokio::test]
async fn ci_comparisons_and_discussion_survive_independent_permission_gaps() {
    let (_tmp, d) = installed(Installation).await;
    let entry = create_entry(&d, FIRST, None).await;
    let root = d.engine().project_root();
    fs::create_dir_all(root).unwrap();
    let registry = super::super::ForgeRegistry::default();
    registry.attach(&d);
    let forge = registry.for_project(entry.provider, "default".into(), root, "alpha".into());
    let provider = program(&d);
    fs::write(provider.root.join("refuse-checks"), []).unwrap();
    let needs = PullRequestNeeds {
        ci: true,
        threads: true,
        ..Default::default()
    };
    let observed = forge.observe_pull_request(5, needs).unwrap();
    assert_eq!(observed.facts.unresolved_threads, Some(2));
    assert!(observed.facts.ci.is_none());
    assert!(observed.facts.mergeable.is_none());
    assert!(provider.root.join("released-alpha").is_file());
    let calls = fs::read_to_string(provider.root.join("calls")).unwrap();
    assert_eq!(calls.matches("grant alpha Observe").count(), 2);
    fixture::redacted(calls.as_bytes());
    let both = PullRequestNeeds {
        mergeability: true,
        ..needs
    };
    let observed = forge.observe_pull_request(5, both).unwrap();
    assert_eq!(observed.facts.mergeable, Some(true));
    assert!(observed.facts.ci.is_none());
    fs::remove_file(provider.root.join("refuse-checks")).unwrap();
    fs::write(provider.root.join("refuse-comparison"), []).unwrap();
    let observed = forge.observe_pull_request(5, both).unwrap();
    assert_eq!(observed.facts.mergeable, None);
    assert!(observed
        .facts
        .matches(yunta_domain::pull_request::PullRequestSignal::CiPassed));
    write(provider.executable(), "#!/bin/sh\nexit 1\n", 0o700);
    assert!(matches!(
        forge.default_branch(),
        Err(ForgeError::AuthRefused(_))
    ));
}

/// A notice can cause a fresh read, never disclose a run or supply its answer.
/// Reached by: `crates/server/src/connectors.rs`, `crates/server/src/connectors/forge.rs`, `crates/server/src/dispatch/forge_notices.rs`, `crates/protocol/src/bridges.rs`
#[tokio::test]
async fn a_notice_needs_the_live_listener_of_the_selected_repository() {
    let (_dir, d) = installed(Installation).await;
    let entry = create_entry(&d, FIRST, None).await;
    let root = d.engine().project_root();
    fs::create_dir_all(root).unwrap();
    let registry = ForgeRegistry::default();
    registry.attach(&d);
    let port = registry.for_project(
        entry.provider.clone(),
        "default".into(),
        root,
        "alpha".into(),
    );
    let bridge = AuthContext::remote_principal(FIRST.into(), Role::BridgeRelay, None);
    let listener = |source: &str| AuthContext {
        transport: Transport::Connector {
            revision: entry.revision,
            source: Some(source.into()),
        },
        ..bridge.clone()
    };
    let alpha = listener("alpha");
    let notice = ForgeListener::from_auth(&alpha).unwrap();
    assert!(notice.authorized(&d, "default", root, port.as_ref()));
    assert!(!notice.authorized(&d, "default", root, &InMemoryForge::new()));
    assert!(!ForgeListener::from_auth(&listener("beta"))
        .unwrap()
        .authorized(&d, "default", root, port.as_ref()));
    let method = "connector.pull_request_changed";
    let params = json!({"pull_requests":{"https://forge.example/app/pull/5":5}});
    for auth in [
        &bridge,
        &AuthContext::local_admin("owner".into()),
        &listener("absent"),
    ] {
        assert!(call(&d, auth, method, params.clone()).await.is_err());
    }
    assert_eq!(
        call(&d, &alpha, method, params.clone()).await.unwrap(),
        json!({"ok":true})
    );
    for extra in [
        json!({"decision":"approve"}),
        json!({"run_id":"any"}),
        json!({"ci":"passed"}),
    ] {
        let mut forged = extra;
        forged["pull_requests"] = params["pull_requests"].clone();
        assert!(call(&d, &alpha, method, forged).await.is_err());
    }
    let mut replacement = entry.clone();
    replacement.bump().unwrap();
    d.connectors
        .update(|book| {
            book.entries.insert(entry.id.clone(), replacement);
            Ok(())
        })
        .unwrap();
    assert!(!notice.authorized(&d, "default", root, port.as_ref()));
    assert!(call(&d, &alpha, method, params).await.is_err());
}

/// Project links stay with the selected name when several names share the same folder.
/// A cached port also loses access as soon as its project moves to another folder.
///
/// Reached by: `crates/server/src/connectors/forge.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn a_repository_link_never_authorizes_another_name_of_the_folder() {
    use yunta_protocol::connectors::{ConnectorScope, ConnectorTarget};

    let (tmp, d) = installed(Installation).await;
    let mut entry = create_entry(&d, FIRST, None).await;
    let root = d.engine().project_root();
    fs::create_dir_all(root).unwrap();
    let store = d.engine().store_arc();
    for name in ["shop", "billing"] {
        store.upsert_project(name, root.to_str().unwrap()).unwrap();
    }
    let target = ConnectorTarget {
        project: "shop".into(),
        workspace: None,
    };
    entry
        .policy
        .routes
        .insert("alpha".into(), ConnectorScope::Projects([target].into()));
    entry.bump().unwrap();
    d.connectors
        .update(|book| {
            book.entries.insert(entry.id.clone(), entry.clone());
            Ok(())
        })
        .unwrap();
    let registry = ForgeRegistry::default();
    registry.attach(&d);
    let alias = tmp.path().join("checkout");
    symlink(root, &alias).unwrap();
    let port = |project: &str| {
        registry.for_project(
            entry.provider.clone(),
            project.into(),
            &alias,
            "alpha".into(),
        )
    };
    let shop = port("shop");
    assert_eq!(shop.default_branch().unwrap(), "trunk");
    let path = program(&d).root.join("calls");
    let calls = fs::read(&path).unwrap();
    for project in ["billing", "default", "unknown"] {
        assert!(matches!(
            port(project).default_branch(),
            Err(ForgeError::AuthRefused(_))
        ));
    }
    let moved = tmp.path().join("elsewhere");
    fs::create_dir_all(&moved).unwrap();
    store
        .upsert_project("shop", moved.to_str().unwrap())
        .unwrap();
    assert!(matches!(
        shop.default_branch(),
        Err(ForgeError::AuthRefused(_))
    ));
    // Even if both paths point to the new folder, this port belongs to the old checkout.
    fs::remove_file(&alias).unwrap();
    symlink(&moved, &alias).unwrap();
    assert!(matches!(
        shop.default_branch(),
        Err(ForgeError::AuthRefused(_))
    ));
    assert_eq!(fs::read(&path).unwrap(), calls);
}
