//! The installed program and the host exchange real, single-use repository credentials.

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
    // A stale second route must not make the first account appear usable.
    d.connectors
        .update(|book| {
            let stale = book.entries.get_mut(&other.id).unwrap();
            let missing = ConnectorTarget {
                project: "removed".into(),
                workspace: None,
            };
            stale
                .policy
                .routes
                .insert("alpha".into(), ConnectorScope::Projects([missing].into()));
            stale.bump()
        })
        .unwrap();
    assert!(matches!(
        forge.check_publication(),
        Err(ForgeError::AuthRefused(_))
    ));
    let view = default_delivery(&d);
    assert_eq!(view.link, DeliveryLink::Unlinked);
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
    create_entry(&d, FIRST, None).await;
    let root = d.engine().project_root();
    checkout(root, "org/alpha");
    let factory = Factory::attached(&d);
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
    let entry = create_entry(&d, FIRST, None).await;
    let root = d.engine().project_root();
    checkout(root, "org/alpha");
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
    let standalone = factory.build_for_project("shop", root);
    standalone.check_publication().unwrap();
    assert_eq!(standalone.default_branch().unwrap(), "trunk");
    assert_eq!(standalone.organization(), None);

    put_shop_in_north(&d).await;

    // Neither a personal choice nor one in host-wide configuration supplies a
    // program for this organization. The owner's own link can activate it.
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
    let port = factory.build_for_project("default", root);
    port.check_publication().unwrap();
    assert_eq!(port.default_branch().unwrap(), "trunk");
    let choose = |provider| {
        d.write_connectors(|book| {
            book.set_delivery(None, provider);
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

/// An approval can enable a link, but cannot make a person's credentials
/// available to unattended work. A later revocation never erases the decision.
/// Reached by: `crates/server/src/connectors/selection.rs`, `crates/server/src/connectors/records.rs`, `crates/server/src/connectors/lifecycle.rs`
#[tokio::test]
async fn only_approved_unattended_links_can_select_the_provider() {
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
    assert!(view().choices.is_empty());
    modify(|entry| {
        entry.access.users = None;
        entry.review = Review::Pending {
            by: "sam".into(),
            access: None,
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
    assert_eq!(view().source, DeliverySource::Automatic);
    assert_eq!(
        view().link,
        DeliveryLink::Connected {
            account: "Acme".into()
        }
    );
    modify(|entry| entry.status = Status::Revoking);
    let blocked = view();
    assert!(blocked.choices.is_empty());
    assert_eq!(blocked.link, DeliveryLink::Unlinked);
    assert_eq!(blocked.provider, Some(entry.provider));
    assert_eq!(blocked.source, DeliverySource::Automatic);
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
    let team = at(&named);
    assert_eq!(team.forge_port().organization(), Some("north"));
    original.check_forge_publication().unwrap_err();
    team.check_forge_publication().unwrap();
    assert!(Arc::ptr_eq(&personal, &at(root)));

    d.connectors
        .update(|book| {
            book.set_delivery(None, None);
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
    moved.check_forge_publication().unwrap();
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
    d.engine()
        .set_forge_factory(Arc::new(Factory::attached(&d)));
    let entry = create_entry(&d, FIRST, None).await;
    d.write_connectors(|book| {
        let connection = book.entries.get_mut(&entry.id).unwrap();
        for (id, project) in [("alpha", "default"), ("beta", "shop")] {
            let target = ConnectorTarget {
                project: project.into(),
                workspace: None,
            };
            connection
                .policy
                .routes
                .insert(id.into(), ConnectorScope::Projects([target].into()));
        }
        connection.bump()
    })
    .unwrap();

    let at = |path: &Path| d.engine_for_local_root(path).unwrap();
    let poll = |engine: &Engine| {
        engine
            .forge_port()
            .observe_pull_request(5, PullRequestNeeds::default())
    };
    let alpha = at(root);
    let beta = at(&shop);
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
        assert_eq!(default_delivery(&d).link, DeliveryLink::Unlinked);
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
        assert_eq!(default_delivery(&d).link, DeliveryLink::Unlinked);
        assert!(poll(port().as_ref()).is_err());
        assert!(poll(mixed.as_ref()).is_err());
    }
    assert_eq!(fs::read_to_string(&calls).unwrap(), before);
}
