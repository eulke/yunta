//! The installed program and the host exchange real, single-use repository credentials.

use super::delivery_settings::{
    change, change_provider, choose, choose_personal, enable, operator, organization, providers,
    settings,
};
use super::*;
use yunta_forge::port::{ForgeError, ForgeFactory, ForgePort, PullRequestNeeds, UnconfiguredForge};

struct Factory(ForgeRegistry, Weak<Engine>);

impl Factory {
    fn attached(d: &Arc<Dispatcher>) -> Self {
        let registry = ForgeRegistry::default();
        registry.attach(d);
        Self(registry, Arc::downgrade(d.engine()))
    }
}

impl ForgeFactory for Factory {
    fn build_for_project(&self, project: &str, root: &Path) -> Arc<dyn ForgePort> {
        let engine = self.1.upgrade().unwrap();
        let config = engine.read_project_forge_at(root).unwrap();
        let Some(origin) = config.repository_origin(root, &engine.host_paths().path_var) else {
            return Arc::new(UnconfiguredForge::new("No Git remote"));
        };
        self.0.select_for_project(project, root, &config, origin)
    }
}

/// Reached by: `crates/server/src/connectors/forge.rs`, `crates/forge/src/program.rs`, `crates/server/src/connectors/exchange.rs`, `crates/server/src/connectors/selection.rs`
#[tokio::test]
async fn the_installed_forge_rechecks_active_links_and_limits_each_call_to_one_source() {
    let (_tmp, d) = installed(Installation).await;
    let entry = create_entry(&d, FIRST, None).await;
    let root = d.engine().project_root();
    checkout(root, "org/alpha");
    let factory = Factory::attached(&d);
    choose_personal(&d).await;
    enable(&d, "default", FIRST).await;
    let forge = factory.build_for_project("default", root);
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
    forge.check_publication().unwrap();
    d.write_connectors(|book| {
        let granted = book.entries.get_mut(&entry.id).unwrap();
        granted.policy.routes.clear();
        granted.bindings.clear();
        granted.bump()
    })
    .unwrap();
    forge.check_publication().unwrap();
    assert!(d.connectors.routing(&entry.id).is_err());
    assert!(d.connectors.routing(&other.id).is_ok());

    // Another matching account never inherits permission from a suspended one.
    d.write_connectors(|book| {
        let granted = book.entries.get_mut(&entry.id).unwrap();
        granted.status = Status::Suspended;
        granted.bump()
    })
    .unwrap();
    let view = default_delivery(&d);
    assert_eq!(view.link, DeliveryLink::Available);
    assert!(view.project.granted);
    assert_eq!(view.project.accounts.len(), 1);
    assert_eq!(view.project.accounts[0].connection, other.id);
    assert!(matches!(
        forge.check_publication(),
        Err(ForgeError::AuthRefused(_))
    ));
    let admin = operator();
    let stale = settings(&d, &admin, "default").await;
    change(&d, &admin, &stale, json!({"kind":"disable_project"}))
        .await
        .unwrap();
    assert!(!default_delivery(&d).project.granted);
    assert!(d.connectors.routing(&other.id).is_ok());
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
    create_entry(&d, FIRST, None).await;
    let root = d.engine().project_root();
    checkout(root, "org/alpha");
    let factory = Factory::attached(&d);
    choose_personal(&d).await;
    enable(&d, "default", FIRST).await;
    let forge = factory.build_for_project("default", root);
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
    create_entry(&d, FIRST, None).await;
    let root = d.engine().project_root();
    checkout(root, "org/alpha");
    choose_personal(&d).await;
    enable(&d, "default", FIRST).await;
    let entry = d
        .connectors
        .registry()
        .unwrap()
        .get(&name(FIRST))
        .unwrap()
        .clone();
    let factory = Factory::attached(&d);
    let port = factory.build_for_project("default", root);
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
    let switch = |provider| {
        d.write_connectors(|book| {
            book.set_delivery(&SettingsOwner::Personal {}, provider);
            Ok(())
        })
        .unwrap()
    };
    switch(None);
    assert!(!notice.authorized(&d, "default", root, port.as_ref()));
    switch(Some(entry.provider.clone()));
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
    checkout(root, "org/alpha");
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
    let factory = Factory::attached(&d);
    choose_personal(&d).await;
    enable(&d, "shop", FIRST).await;
    let alias = tmp.path().join("checkout");
    symlink(root, &alias).unwrap();
    let port = |project: &str| factory.build_for_project(project, &alias);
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
    checkout(&moved, "org/alpha");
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
    assert!(port("shop").check_publication().is_err());
    let stale = settings(&d, &operator(), "shop").await;
    assert_eq!(stale["connection"]["kind"], "available");
    assert_eq!(stale["editor"]["project"]["granted"], true);
    enable(&d, "shop", FIRST).await;
    port("shop").check_publication().unwrap();
    assert!(matches!(
        shop.default_branch(),
        Err(ForgeError::AuthRefused(_))
    ));
    assert_eq!(fs::read(&path).unwrap(), calls);
}

async fn put_shop_in_north(d: &Dispatcher) {
    let operator = AuthContext::local_admin("owner".into());
    call(
        d,
        &operator,
        "organization.save",
        json!({"organization":{
            "id":"north", "name":"North", "projects":["shop"], "owners":["nora"]
        }}),
    )
    .await
    .unwrap();
    call(
        d,
        &operator,
        "workspace.save",
        json!({"workspace":{
            "id":"checkout", "name":"Checkout", "organization":"north", "projects":["shop"]
        }}),
    )
    .await
    .unwrap();
}

/// The project keeps its name, checkout, provider and repository while its
/// ownership changes. Even a matching source on the new owner cannot save an old port.
/// Reached by: `crates/server/src/connectors/selection.rs`, `crates/server/src/connectors/forge.rs`, `crates/server/src/dispatch/delivery.rs`
#[tokio::test]
async fn a_retained_port_never_follows_a_project_into_another_organization() {
    let (tmp, d) = installed(Installation).await;
    let root = d.engine().project_root();
    checkout(root, "org/alpha");
    d.engine()
        .store_arc()
        .upsert_project("shop", root.to_str().unwrap())
        .unwrap();
    let entry = create_entry(&d, FIRST, None).await;
    let factory = Factory::attached(&d);
    choose_personal(&d).await;
    enable(&d, "shop", FIRST).await;
    let standalone = factory.build_for_project("shop", root);
    standalone.check_publication().unwrap();
    assert_eq!(standalone.default_branch().unwrap(), "trunk");
    assert_eq!(standalone.organization(), None);

    let personal = providers(&d, &operator(), SettingsOwner::Personal {}).await;
    let consent = settings(&d, &operator(), "shop").await;
    put_shop_in_north(&d).await;
    assert_eq!(
        change_provider(&d, &operator(), &personal, json!({"kind":"disable"}))
            .await
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
    assert_eq!(
        change(&d, &operator(), &consent, json!({"kind":"disable_project"}))
            .await
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );

    // Neither a personal choice nor one in host-wide configuration supplies a
    // program for this organization. Its owner chooses an account separately.
    fs::create_dir_all(tmp.path().join("person")).unwrap();
    fs::write(
        tmp.path().join("person/config.yaml"),
        "version: 1\nforge:\n  connector: personal\n",
    )
    .unwrap();
    let config = d.engine().read_project_forge_at(root).unwrap();
    assert!(config.trusted_explicit);
    let current = || factory.build_for_project("shop", root);
    assert!(current().connector().is_none());
    create_entry(&d, SECOND, Some("north")).await;
    assert!(current().connector().is_none());
    choose(&d, &operator(), organization("north"), program(&d).name()).await;
    enable(&d, "shop", SECOND).await;
    let managed = current();
    assert_eq!(managed.organization(), Some("north"));
    assert_eq!(managed.connector(), Some((&entry.provider, "org/alpha")));
    managed.check_publication().unwrap();

    let calls = program(&d).root.join("calls");
    let before = fs::read(&calls).unwrap();
    assert!(matches!(
        standalone.default_branch(),
        Err(ForgeError::AuthRefused(_))
    ));
    assert_eq!(fs::read(&calls).unwrap(), before);
    assert_eq!(managed.default_branch().unwrap(), "trunk");
}

/// The same account, repository and provider can be available to both modes.
/// Reached by: `crates/server/src/dispatch/delivery.rs`, `crates/server/src/connectors/forge.rs`, `crates/server/src/connectors/selection.rs`, `crates/server/src/connectors/lifecycle.rs`
#[tokio::test]
async fn changing_host_mode_never_transfers_a_choice_or_a_project_grant() {
    let (_tmp, d) = installed(Installation).await;
    let root = d.engine().project_root();
    checkout(root, "org/alpha");
    let entry = create_entry(&d, FIRST, None).await;
    let admin = operator();
    let factory = Factory::attached(&d);
    let port = || factory.build_for_project("default", root);
    choose_personal(&d).await;
    enable(&d, "default", FIRST).await;
    let local = port();
    local.check_publication().unwrap();
    let review = settings(&d, &admin, "default").await;

    d.set_remote_mode(true);
    assert_eq!(
        providers(&d, &admin, SettingsOwner::Server {}).await["source"],
        "unset"
    );
    assert!(local.check_publication().is_err());
    choose(&d, &admin, SettingsOwner::Server {}, &entry.provider).await;
    let server = settings(&d, &admin, "default").await;
    assert_eq!(server["connection"]["kind"], "available");
    assert_eq!(server["editor"]["project"]["granted"], false);
    assert!(port().check_publication().is_err());
    assert_eq!(
        change(&d, &admin, &review, json!({"kind":"disable_project"}))
            .await
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
    enable(&d, "default", FIRST).await;
    let hosted = port();
    hosted.check_publication().unwrap();
    assert!(local.check_publication().is_err());
    let current = settings(&d, &admin, "default").await;
    change(&d, &admin, &current, json!({"kind":"disable_project"}))
        .await
        .unwrap();
    assert!(hosted.check_publication().is_err());

    d.set_remote_mode(false);
    local.check_publication().unwrap();
    assert!(hosted.check_publication().is_err());
}

/// Retained ports must lose the power to push before the next publication, even
/// if a fresh checkout of the same project would have a working grant.
/// Reached by: `crates/server/src/connectors/forge.rs`, `crates/server/src/connectors/selection.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn every_operation_rechecks_the_provider_and_repository_without_restarting() {
    let (tmp, d) = installed(Installation).await;
    let root = d.engine().project_root();
    checkout(root, "org/alpha");
    let entry = create_entry(&d, FIRST, None).await;
    let factory = Factory::attached(&d);
    choose_personal(&d).await;
    enable(&d, "default", FIRST).await;
    let port = factory.build_for_project("default", root);
    port.check_publication().unwrap();
    assert_eq!(port.default_branch().unwrap(), "trunk");
    let choose = |provider| {
        d.write_connectors(|book| {
            book.set_delivery(&SettingsOwner::Personal {}, provider);
            Ok(())
        })
        .unwrap();
    };
    let calls = program(&d).root.join("calls");
    let before = fs::read(&calls).unwrap();
    let refused = || {
        assert!(matches!(
            port.check_publication(),
            Err(ForgeError::AuthRefused(_))
        ));
        assert!(matches!(
            port.default_branch(),
            Err(ForgeError::AuthRefused(_))
        ));
        assert_eq!(fs::read(&calls).unwrap(), before);
    };
    choose(None);
    refused();
    choose(Some(name("other")));
    refused();
    choose(Some(entry.provider));
    port.check_publication().unwrap();

    fs::create_dir_all(root.join(".yunta")).unwrap();
    let file = root.join(".yunta/config.yaml");
    for value in ["remote: missing", "connector: null", "remote: ["] {
        fs::write(&file, format!("version: 1\nforge:\n  {value}\n")).unwrap();
        refused();
    }
    fs::remove_file(&file).unwrap();
    let trusted = tmp.path().join("data/org-config.yaml");
    for (setting, source) in [
        ("other", DeliverySource::Trusted),
        ("null", DeliverySource::TrustedDisabled),
    ] {
        fs::write(
            &trusted,
            format!("version: 1\nforge:\n  connector: {setting}\n"),
        )
        .unwrap();
        let view = default_delivery(&d);
        assert_eq!(view.source, source);
        refused();
    }
    fs::remove_file(trusted).unwrap();
    port.check_publication().unwrap();
}

/// Approval of the account and approval of a project are independent. A grant
/// for one person never authorizes unattended work.
/// Reached by: `crates/server/src/connectors/selection.rs`, `crates/server/src/connectors/records.rs`, `crates/server/src/connectors/lifecycle.rs`
#[tokio::test]
async fn both_an_unrestricted_account_and_its_project_need_approval() {
    let (_tmp, d) = installed(Installation).await;
    checkout(d.engine().project_root(), "org/alpha");
    access::policy(
        &d,
        ConnectorLimits {
            require_approval: true,
            ..Default::default()
        },
    );
    let entry = create_entry(&d, FIRST, None).await;
    let view = || default_delivery(&d);
    assert_eq!(view().source, DeliverySource::Unset);
    let modify = |edit: fn(&mut Connection)| {
        d.write_connectors(|book| {
            let link = book.entries.get_mut(&entry.id).unwrap();
            edit(link);
            link.bump()
        })
        .unwrap();
    };
    modify(|entry| {
        entry.review = Review::Approved {
            by: "operator".into(),
        };
        entry.access.users = Some(["sam".into()].into());
    });
    assert_eq!(view().source, DeliverySource::Unset);
    assert_eq!(
        providers(&d, &operator(), SettingsOwner::Personal {}).await["choices"],
        json!([])
    );
    modify(|entry| {
        entry.policy.routes.clear();
        entry.access.users = None;
        entry.review = Review::Pending {
            by: "sam".into(),
            access: None,
            delivery: None,
        };
    });
    assert_eq!(view().source, DeliverySource::Unset);
    call(
        &d,
        &AuthContext::local_admin("operator".into()),
        "connector.control",
        json!({"connection":FIRST,"revision":3,"action":"approve"}),
    )
    .await
    .unwrap();
    assert_eq!(view().source, DeliverySource::Unset);
    choose_personal(&d).await;
    assert_eq!(view().link, DeliveryLink::Available);
    assert!(view().project.requires_approval);
    enable(&d, "default", FIRST).await;
    assert_eq!(view().source, DeliverySource::Selected);
    assert_eq!(view().link, DeliveryLink::PendingApproval);
    assert!(view().project.granted);
    let first = d.connectors.registry().unwrap();
    let pending = first.get(&entry.id).unwrap();
    assert!(pending.projects.is_empty());
    assert!(pending.bindings.is_empty());
    let factory = Factory::attached(&d);
    let port = || factory.build_for_project("default", d.engine().project_root());
    assert!(port().check_publication().is_err());
    let approve = json!({"connection":FIRST,"revision":pending.revision,"action":"approve"});
    assert!(call(&d, &operator(), "connector.control", approve.clone())
        .await
        .is_err());
    let reviewer = AuthContext::local_admin("reviewer".into());
    let proposal = async || {
        let list = call(&d, &reviewer, "connector.list", json!({}))
            .await
            .unwrap();
        let settings = list["items"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|p| p["connections"].as_array().unwrap())
            .find(|c| c["id"] == FIRST)
            .unwrap();
        settings["proposed_delivery"].clone()
    };
    d.set_remote_mode(true);
    assert!(proposal().await.is_null());
    d.set_remote_mode(false);
    assert_eq!(
        proposal().await,
        json!({"project":"default","repository":"org/alpha"})
    );
    call(&d, &reviewer, "connector.control", approve)
        .await
        .unwrap();
    let book = d.connectors.registry().unwrap();
    let (listeners, _) = program(&d).listeners(book.get(&entry.id).unwrap()).await;
    assert_eq!(listeners.len(), 1);
    assert!(listeners[0].running);
    assert_eq!(listeners[0].source.as_deref(), Some("alpha"));
    let approved = port();
    approved.check_publication().unwrap();
    assert_eq!(
        view().link,
        DeliveryLink::Connected {
            account: "Acme".into()
        }
    );
    modify(|entry| entry.status = Status::Revoking);
    assert!(approved.check_publication().is_err());
    let blocked = view();
    assert_eq!(
        providers(&d, &operator(), SettingsOwner::Personal {}).await["choices"],
        json!([])
    );
    assert_eq!(blocked.link, DeliveryLink::Unlinked);
    assert_eq!(blocked.provider, Some(entry.provider));
    assert_eq!(blocked.source, DeliverySource::Selected);
}

/// The daemon starts before the first connection. An owner change can leave
/// both the program and the repository unchanged on a warm peer.
/// Reached by: `crates/server/src/dispatch.rs`, `crates/server/src/connectors/selection.rs`, `crates/engine/src/target.rs`
#[tokio::test]
async fn warm_default_and_named_engines_follow_their_own_delivery_selection() {
    let (tmp, d) = installed(Installation).await;
    let root = d.engine().project_root();
    let named = tmp.path().join("shop");
    checkout(root, "org/alpha");
    let git = checkout(&named, "org/alpha");
    d.engine()
        .store_arc()
        .upsert_project("shop", named.to_str().unwrap())
        .unwrap();
    d.engine()
        .set_forge_factory(Arc::new(Factory::attached(&d)));
    let at = |root: &Path| d.engine_for_local_root(root).unwrap();
    assert!(at(root).forge_port().connector().is_none());
    assert!(at(&named).forge_port().connector().is_none());

    let link = create_entry(&d, FIRST, None).await;
    choose_personal(&d).await;
    enable(&d, "default", FIRST).await;
    let unconfirmed = at(&named);
    assert!(unconfirmed.check_forge_publication().is_err());
    enable(&d, "shop", FIRST).await;
    let personal = at(root);
    let original = at(&named);
    for (path, engine) in [(root, &personal), (named.as_path(), &original)] {
        assert_eq!(
            engine.forge_port().connector(),
            Some((&link.provider, "org/alpha"))
        );
        engine.check_forge_publication().unwrap();
        assert!(Arc::ptr_eq(engine, &at(path)));
    }
    put_shop_in_north(&d).await;
    create_entry(&d, SECOND, Some("north")).await;
    choose(&d, &operator(), organization("north"), program(&d).name()).await;
    enable(&d, "shop", SECOND).await;
    let team = at(&named);
    assert_eq!(team.forge_port().organization(), Some("north"));
    original.check_forge_publication().unwrap_err();
    team.check_forge_publication().unwrap();
    assert!(Arc::ptr_eq(&personal, &at(root)));

    d.connectors
        .update(|book| {
            book.set_delivery(&SettingsOwner::Personal {}, None);
            Ok(())
        })
        .unwrap();
    personal.check_forge_publication().unwrap_err();
    assert!(at(root).forge_port().connector().is_none());
    assert!(Arc::ptr_eq(&team, &at(&named)));
    git.run(
        &named,
        &[
            "remote",
            "set-url",
            "origin",
            "https://example.test/org/beta.git",
        ],
    )
    .unwrap();
    let moved = at(&named);
    assert_eq!(
        moved.forge_port().connector(),
        Some((&link.provider, "org/beta"))
    );
    team.check_forge_publication().unwrap_err();
    moved.check_forge_publication().unwrap_err();
    enable(&d, "shop", SECOND).await;
    at(&named).check_forge_publication().unwrap();
    team.check_forge_publication().unwrap_err();
}

/// One program and PR number can name different requests in two checkouts.
/// A stale port loses its grant before any token exchange, even if the other
/// repository is also available on the same connection.
/// Reached by: `crates/server/src/connectors/forge.rs`, `crates/server/src/connectors/selection.rs`, `crates/server/src/dispatch.rs`, `crates/engine/src/target.rs`
#[tokio::test]
async fn polling_uses_each_projects_own_git_remote_and_only_its_link() {
    let (tmp, d) = installed(Installation).await;
    let root = d.engine().project_root();
    let shop = tmp.path().join("shop");
    let git = checkout(root, "org/alpha");
    checkout(&shop, "org/beta");
    d.engine()
        .store_arc()
        .upsert_project("shop", shop.to_str().unwrap())
        .unwrap();
    call(
        &d,
        &operator(),
        "organization.save",
        json!({
            "organization":{"id":"north","name":"North","owners":["nora"],"projects":[]}
        }),
    )
    .await
    .unwrap();
    assert!(d.connector_catalog(None).unwrap().targets.is_empty());
    d.engine()
        .set_forge_factory(Arc::new(Factory::attached(&d)));
    let entry = create_entry(&d, FIRST, None).await;
    d.write_connectors(|book| {
        let connection = book.entries.get_mut(&entry.id).unwrap();
        connection.policy.routes.clear();
        connection.bindings.clear();
        connection.bump()
    })
    .unwrap();
    choose_personal(&d).await;
    enable(&d, "default", FIRST).await;
    enable(&d, "shop", FIRST).await;
    assert!(d.connectors.active());
    assert!(d.connectors.routing(&entry.id).is_err());

    let at = |path: &Path| d.engine_for_local_root(path).unwrap();
    let poll = |engine: &Engine| {
        engine
            .forge_port()
            .observe_pull_request(5, PullRequestNeeds::default())
    };
    let alpha = at(root);
    let beta = at(&shop);
    let listener = AuthContext {
        transport: Transport::Connector {
            revision: d
                .connectors
                .registry()
                .unwrap()
                .get(&entry.id)
                .unwrap()
                .revision,
            source: Some("alpha".into()),
        },
        ..AuthContext::remote_principal(FIRST.into(), Role::BridgeRelay, None)
    };
    let notice = ForgeListener::from_auth(&listener).unwrap();
    assert!(notice.authorized(&d, "default", root, alpha.forge_port()));
    assert!(!notice.authorized(&d, "shop", &shop, beta.forge_port()));
    assert_eq!(
        alpha.forge_port().connector(),
        Some((&entry.provider, "org/alpha"))
    );
    assert_eq!(
        beta.forge_port().connector(),
        Some((&entry.provider, "org/beta"))
    );
    assert_eq!(
        poll(&alpha).unwrap().record.url,
        "https://example.test/org/alpha/changes/5"
    );
    assert_eq!(
        poll(&beta).unwrap().record.url,
        "https://example.test/org/beta/changes/5"
    );
    let calls = program(&d).root.join("calls");
    let before = fs::read_to_string(&calls).unwrap();
    assert_eq!(before.matches("grant alpha Observe").count(), 1);
    assert_eq!(before.matches("grant beta Observe").count(), 1);

    let denied = || {
        assert!(!notice.authorized(&d, "default", root, alpha.forge_port()));
        assert!(poll(&alpha).is_err());
        let fresh = at(root);
        assert!(!Arc::ptr_eq(&alpha, &fresh));
        assert!(poll(&fresh).is_err());
        assert!(Arc::ptr_eq(&beta, &at(&shop)));
        assert_eq!(fs::read_to_string(&calls).unwrap(), before);
    };
    // Same path at another host, then the other project's repository.
    for url in [
        "https://elsewhere.test/org/alpha.git",
        "https://example.test/org/beta.git",
    ] {
        git.run(root, &["remote", "set-url", "origin", url])
            .unwrap();
        denied();
        assert!(!matches!(
            default_delivery(&d).link,
            DeliveryLink::Connected { .. }
        ));
    }
    git.run(root, &["remote", "remove", "origin"]).unwrap();
    denied();
    assert!(at(root).forge_port().connector().is_none());
    assert_eq!(default_delivery(&d).link, DeliveryLink::NoRepository);

    // An interrupted Git config edit must fail closed and remain retryable.
    git.run(
        root,
        &["remote", "add", "origin", "git@example.test:org/alpha.git"],
    )
    .unwrap();
    let restored = at(root);
    restored.check_forge_publication().unwrap();
    let file = root.join(".git/config");
    let valid = fs::read(&file).unwrap();
    fs::write(&file, "[remote \"origin\"\n").unwrap();
    denied();
    assert!(poll(&restored).is_err());
    assert_eq!(fs::read_to_string(&calls).unwrap(), before);
    fs::write(file, valid).unwrap();
    assert_eq!(
        poll(&at(root)).unwrap().record.url,
        "https://example.test/org/alpha/changes/5"
    );
}

/// The checkout's origin remains exact. Only an explicit connector capability
/// permits a different spelling of the same path on the same host.
/// Reached by: `crates/server/src/connectors/selection.rs`, `crates/server/src/connectors/forge.rs`, `crates/protocol/src/connectors.rs`
#[tokio::test]
async fn mixed_case_paths_require_consent_from_the_linked_source_and_the_same_host() {
    let (_tmp, d) = installed(Installation).await;
    let root = d.engine().project_root();
    let git = checkout(root, "Org/ALPHA");
    let entry = create_entry(&d, FIRST, None).await;
    let factory = Factory::attached(&d);
    let port = || factory.build_for_project("default", root);
    d.write_connectors(|book| {
        book.set_delivery(&SettingsOwner::Personal {}, Some(entry.provider.clone()));
        Ok(())
    })
    .unwrap();
    let mixed = port();
    assert_eq!(mixed.connector(), Some((&entry.provider, "Org/ALPHA")));
    let expected =
        yunta_domain::config::ForgeConfig::repository_id("example.test", "Org/ALPHA").unwrap();
    assert_eq!(mixed.repository_id(), Some(&expected));
    let poll = |port: &dyn ForgePort| port.observe_pull_request(5, PullRequestNeeds::default());
    assert_eq!(default_delivery(&d).link, DeliveryLink::Unlinked);
    assert!(poll(mixed.as_ref()).is_err());

    d.write_connectors(|book| {
        let connection = book.entries.get_mut(&entry.id).unwrap();
        let alpha = connection
            .policy
            .sources
            .iter_mut()
            .find(|source| source.id == "alpha")
            .unwrap();
        alpha.repository_case_insensitive = true;
        connection.bump()
    })
    .unwrap();
    assert_eq!(default_delivery(&d).link, DeliveryLink::Available);
    enable(&d, "default", FIRST).await;
    assert!(poll(mixed.as_ref()).is_err());
    let mixed = port();
    assert!(matches!(
        default_delivery(&d).link,
        DeliveryLink::Connected { .. }
    ));
    // The fixture program accepts only its discovered source spelling.
    assert_eq!(
        poll(mixed.as_ref()).unwrap().record.url,
        "https://example.test/org/alpha/changes/5"
    );
    assert_eq!(mixed.repository_id(), Some(&expected));
    let calls = program(&d).root.join("calls");
    let before = fs::read_to_string(&calls).unwrap();
    assert_eq!(before.matches("grant alpha Observe").count(), 1);

    for remote in [
        "https://other.test/Org/ALPHA.git",
        "https://example.test/Org/BETA.git",
    ] {
        git.run(root, &["remote", "set-url", "origin", remote])
            .unwrap();
        assert!(!matches!(
            default_delivery(&d).link,
            DeliveryLink::Connected { .. }
        ));
        assert!(poll(port().as_ref()).is_err());
        assert!(poll(mixed.as_ref()).is_err());
    }
    assert_eq!(fs::read_to_string(&calls).unwrap(), before);
}

/// A cached port can resume with the same account and source. A different
/// choice needs a fresh port even when both accounts use one program.
/// Reached by: `crates/forge/src/port.rs`, `crates/forge/src/program.rs`, `crates/server/src/connectors/forge.rs`, `crates/server/src/connectors/selection.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn retained_ports_never_switch_accounts_or_fall_back_after_revocation() {
    let (_tmp, d) = installed(Installation).await;
    let root = d.engine().project_root();
    checkout(root, "org/alpha");
    d.engine()
        .set_forge_factory(Arc::new(Factory::attached(&d)));
    let at = || d.engine_for_local_root(root).unwrap();
    let admin = operator();
    let entry = create_entry(&d, FIRST, None).await;
    choose_personal(&d).await;
    let unauthorized = at();
    assert!(unauthorized.check_forge_publication().is_err());
    assert!(unauthorized.forge_port().default_branch().is_err());
    enable(&d, "default", FIRST).await;
    let first = at();
    first.check_forge_publication().unwrap();
    assert!(unauthorized.check_forge_publication().is_err());
    let current = settings(&d, &admin, "default").await;
    change(&d, &admin, &current, json!({"kind":"disable_project"}))
        .await
        .unwrap();
    assert!(first.check_forge_publication().is_err());
    assert!(d.connectors.routing(&entry.id).is_ok());
    enable(&d, "default", FIRST).await;
    first.check_forge_publication().unwrap();
    let other = create_entry(&d, SECOND, None).await;
    assert!(Arc::ptr_eq(&first, &at()));
    enable(&d, "default", SECOND).await;
    let second = at();
    assert!(!Arc::ptr_eq(&first, &second));
    second.check_forge_publication().unwrap();
    assert!(first.check_forge_publication().is_err());
    assert!(first.forge_port().default_branch().is_err());
    let active = d.connectors.registry().unwrap();
    assert!(active.get(&entry.id).unwrap().projects.is_empty());
    let selected = active.get(&other.id).unwrap();
    assert!(selected
        .projects
        .for_owner(&SettingsOwner::Personal {})
        .contains_key("default"));
    call(
        &d,
        &admin,
        "connector.control",
        json!({"connection":SECOND,"revision":selected.revision,"action":"revoke"}),
    )
    .await
    .unwrap();
    assert!(second.check_forge_publication().is_err());
    assert!(at().check_forge_publication().is_err());
    assert_eq!(default_delivery(&d).link, DeliveryLink::Available);
    assert!(d.connectors.routing(&entry.id).is_ok());
}

/// A re-discovered repository with another source id needs its own confirmation.
/// Reached by: `crates/server/src/connectors/forge.rs`, `crates/server/src/connectors/selection.rs`, `crates/server/src/dispatch/delivery.rs`
#[tokio::test]
async fn changed_or_duplicated_sources_never_use_a_previous_confirmation() {
    let (_tmp, d) = installed(Installation).await;
    let root = d.engine().project_root();
    checkout(root, "org/alpha");
    let entry = create_entry(&d, FIRST, None).await;
    choose_personal(&d).await;
    enable(&d, "default", FIRST).await;
    let factory = Factory::attached(&d);
    let port = || factory.build_for_project("default", root);
    let original = port();
    original.check_publication().unwrap();
    let changed = |edit: fn(&mut Vec<ConnectorSource>)| {
        d.write_connectors(|book| {
            let account = book.entries.get_mut(&entry.id).unwrap();
            edit(&mut account.policy.sources);
            account.bump()
        })
        .unwrap();
    };
    changed(|sources| {
        let mut another = sources[0].clone();
        another.id = "another".into();
        sources.push(another);
    });
    let duplicate = default_delivery(&d);
    assert_eq!(duplicate.link, DeliveryLink::Ambiguous);
    assert!(duplicate.project.accounts.is_empty());
    assert!(original.default_branch().is_err());
    assert!(port().check_publication().is_err());
    changed(|sources| {
        sources.remove(0);
    });
    assert_eq!(default_delivery(&d).link, DeliveryLink::Available);
    assert!(port().check_publication().is_err());
    enable(&d, "default", FIRST).await;
    port().check_publication().unwrap();
    assert!(original.check_publication().is_err());
    changed(|sources| sources[0].id = sources[1].id.clone());
    assert_eq!(default_delivery(&d).link, DeliveryLink::Ambiguous);
    assert!(port().check_publication().is_err());
}

/// A saved grant alone cannot bypass current host and account restrictions.
/// Reached by: `crates/server/src/connectors.rs`, `crates/server/src/connectors/forge.rs`, `crates/server/src/connectors/selection.rs`, `crates/server/src/connectors/records.rs`
#[tokio::test]
async fn a_project_grant_survives_restart_and_rechecks_policy_before_token_exchange() {
    let (tmp, d) = installed(Installation).await;
    checkout(d.engine().project_root(), "org/alpha");
    let entry = create_entry(&d, FIRST, None).await;
    call(
        &d,
        &operator(),
        "connector.configure",
        json!({"connection":FIRST,"revision":entry.revision,"routes":{}}),
    )
    .await
    .unwrap();
    choose_personal(&d).await;
    enable(&d, "default", FIRST).await;
    let stored = serde_json::to_string(&d.connectors.registry().unwrap()).unwrap();
    assert!(!stored.contains(d.engine().project_root().to_str().unwrap()));
    drop(d);
    let d = open(tmp.path());
    let root = d.engine().project_root();
    let port = Factory::attached(&d).build_for_project("default", root);
    port.check_publication().unwrap();
    let calls = program(&d).root.join("calls");
    let before = fs::read(&calls).ok();
    let blocked = || {
        let view = default_delivery(&d);
        assert_eq!(view.link, DeliveryLink::Unlinked);
        assert!(view.project.granted);
        assert!(view.project.accounts.is_empty());
        assert!(port.check_publication().is_err());
        assert!(port.default_branch().is_err());
        assert_eq!(fs::read(&calls).ok(), before);
    };
    for limits in [
        ConnectorLimits {
            providers_allow: vec!["another-provider".into()],
            ..Default::default()
        },
        ConnectorLimits {
            stores_allow: vec!["vault".into()],
            ..Default::default()
        },
        ConnectorLimits {
            require_approval: true,
            ..Default::default()
        },
    ] {
        access::policy(&d, limits);
        blocked();
    }
    access::policy(&d, ConnectorLimits::default());
    port.check_publication().unwrap();
    let account = d
        .connectors
        .registry()
        .unwrap()
        .get(&entry.id)
        .unwrap()
        .clone();
    let restrict = |edit: fn(&mut Connection)| {
        d.write_connectors(|book| {
            let current = book.entries.get_mut(&entry.id).unwrap();
            let revision = current.revision;
            *current = account.clone();
            current.revision = revision;
            edit(current);
            current.bump()
        })
        .unwrap();
        blocked();
    };
    restrict(|account| account.access.users = Some(BTreeSet::new()));
    restrict(|account| account.expires_at_ms = 0);
    restrict(|account| account.approval = Some([1; 32]));
    restrict(|account| account.status = Status::Reconnect);
}
