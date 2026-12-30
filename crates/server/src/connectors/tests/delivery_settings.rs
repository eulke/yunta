//! Exercise both public decisions, including transport and live directory checks.

use super::*;

pub(super) fn operator() -> AuthContext {
    AuthContext::local_admin("operator".into())
}

pub(super) fn person(id: &str) -> AuthContext {
    AuthContext {
        transport: Transport::Protected,
        ..AuthContext::remote_principal(id.into(), Role::Viewer, None)
    }
}

pub(super) fn organization(id: &str) -> SettingsOwner {
    SettingsOwner::Organization { id: id.to_owned() }
}

pub(super) async fn providers(d: &Dispatcher, user: &AuthContext, owner: SettingsOwner) -> Value {
    call(
        d,
        user,
        "connector.delivery_provider",
        json!({"owner":owner}),
    )
    .await
    .unwrap()
}

pub(super) async fn change_provider(
    d: &Dispatcher,
    user: &AuthContext,
    view: &Value,
    choice: Value,
) -> Result<Value, ProtocolError> {
    call(
        d,
        user,
        "connector.set_delivery_provider",
        json!({"owner":view["owner"], "expected":view["revision"], "choice":choice}),
    )
    .await
}

pub(super) async fn choose(
    d: &Dispatcher,
    user: &AuthContext,
    owner: SettingsOwner,
    provider: &BridgeName,
) {
    let view = providers(d, user, owner).await;
    change_provider(d, user, &view, json!({"kind":"use","provider":provider}))
        .await
        .unwrap();
}

pub(super) async fn choose_personal(d: &Dispatcher) {
    choose(
        d,
        &operator(),
        SettingsOwner::Personal {},
        program(d).name(),
    )
    .await;
}

pub(super) async fn settings(d: &Dispatcher, user: &AuthContext, project: &str) -> Value {
    call(d, user, "connector.delivery", json!({"project":project}))
        .await
        .unwrap()
}

pub(super) async fn change(
    d: &Dispatcher,
    user: &AuthContext,
    view: &Value,
    choice: Value,
) -> Result<Value, ProtocolError> {
    call(
        d,
        user,
        "connector.set_delivery",
        json!({
            "project":view["project"], "expected":view["editor"]["revision"], "choice":choice
        }),
    )
    .await
}

pub(super) async fn enable(d: &Dispatcher, project: &str, id: &str) {
    let admin = operator();
    let view = settings(d, &admin, project).await;
    change(
        d,
        &admin,
        &view,
        json!({"kind":"enable_project","connection":id}),
    )
    .await
    .unwrap();
}

/// Reached by: `crates/server/src/dispatch/delivery.rs`, `crates/server/src/connectors/selection.rs`, `crates/protocol/src/connectors.rs`, `crates/protocol/src/methods.rs`
#[tokio::test]
async fn incoming_links_only_suggest_a_provider_and_disabling_it_survives_another_link() {
    let (_tmp, d) = installed(Installation).await;
    checkout(d.engine().project_root(), "org/alpha");
    let admin = operator();
    let initial = providers(&d, &admin, SettingsOwner::Personal {}).await;
    assert_eq!(initial["source"], "unset");
    assert_eq!(
        settings(&d, &admin, "default").await["editor"]["needs_connection"],
        true
    );
    let entry = create_entry(&d, FIRST, None).await;
    call(
        &d,
        &admin,
        "connector.configure",
        json!({"connection":FIRST,"revision":entry.revision,"routes":{}}),
    )
    .await
    .unwrap();
    call(
        &d, &admin, "connector.set_project_sources",
        json!({"connection":FIRST,"revision":entry.revision + 1,"target":{"project":"default"},"sources":["alpha"]}),
    ).await.unwrap();
    let linked = providers(&d, &admin, SettingsOwner::Personal {}).await;
    assert_eq!(linked["source"], "unset");
    assert_eq!(
        settings(&d, &admin, "default").await["editor"]["needs_connection"],
        false
    );
    assert!(linked.get("provider").is_none());
    let description = &program(&d).manifest.description;
    let choice = &linked["choices"][0];
    assert_eq!(choice["name"], entry.provider.as_str());
    assert_eq!(choice["title"], description.title);
    assert_eq!(choice["icon_png"], json!(description.icon_png));
    assert!(!linked.to_string().contains(FIRST));
    assert!(!linked.to_string().contains("Acme"));
    let project = settings(&d, &admin, "default").await;
    assert_eq!(project["repository"], "org/alpha");
    assert!(project["editor"].get("choices").is_none());
    assert_eq!(project["editor"]["project"]["accounts"], json!([]));
    assert_eq!(project["editor"]["project"]["granted"], false);
    let disable = json!({"kind":"disable"});
    let consent = json!({"kind":"enable_project","connection":FIRST});
    assert_eq!(
        change(&d, &admin, &project, consent.clone())
            .await
            .unwrap_err()
            .code,
        ErrorCode::Forbidden
    );
    for choice in [
        disable.clone(),
        json!({"kind":"use","provider":entry.provider}),
        json!({"kind":"disable_project","provider":entry.provider}),
    ] {
        assert_eq!(
            change(&d, &admin, &project, choice).await.unwrap_err().code,
            ErrorCode::Invalid
        );
    }
    for choice in [
        consent.clone(),
        json!({"kind":"disable","connection":FIRST}),
    ] {
        assert_eq!(
            change_provider(&d, &admin, &linked, choice)
                .await
                .unwrap_err()
                .code,
            ErrorCode::Invalid
        );
    }
    assert_eq!(
        change_provider(&d, &admin, &initial, disable.clone())
            .await
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
    assert_eq!(
        change_provider(
            &d,
            &admin,
            &linked,
            json!({"kind":"use","provider":"other"})
        )
        .await
        .unwrap_err()
        .code,
        ErrorCode::Refused
    );
    change_provider(&d, &admin, &linked, disable).await.unwrap();
    create_entry(&d, SECOND, None).await;
    let off = settings(&d, &admin, "default").await;
    assert_eq!(off["source"], "disabled");
    assert!(off.get("provider").is_none());
    assert!(change(&d, &admin, &off, consent.clone()).await.is_err());
    let shared = providers(&d, &admin, SettingsOwner::Personal {}).await;
    assert_eq!(shared["choices"].as_array().unwrap().len(), 1);
    change_provider(
        &d,
        &admin,
        &shared,
        json!({"kind":"use","provider":entry.provider}),
    )
    .await
    .unwrap();
    let restored = settings(&d, &admin, "default").await;
    assert_eq!(restored["source"], "selected");
    assert_eq!(restored["connection"]["kind"], "ambiguous");
    assert_eq!(
        restored["editor"]["project"]["accounts"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    change(&d, &admin, &restored, consent.clone())
        .await
        .unwrap();
    assert!(change(&d, &admin, &restored, consent).await.is_err());
    let confirmed = settings(&d, &admin, "default").await;
    assert_eq!(
        confirmed["connection"],
        json!({"kind":"connected","account":"Acme"})
    );
    assert_eq!(confirmed["editor"]["project"]["granted"], true);
}

/// Reached by: `crates/server/src/dispatch/delivery.rs`, `crates/server/src/connectors/selection.rs`, `crates/server/src/connectors/forge.rs`
#[tokio::test]
async fn choosing_a_provider_does_not_grant_project_access() {
    let (tmp, d) = installed(Installation).await;
    let admin = operator();
    call(&d, &admin, "project.remove", json!({"name":"default"}))
        .await
        .unwrap();
    let entry = create_entry(&d, FIRST, None).await;
    let initial = providers(&d, &admin, SettingsOwner::Personal {}).await;
    assert_eq!(initial["projects"], json!([]));
    assert_eq!(initial["open_runs"], json!([]));
    assert_eq!(initial["choices"][0]["name"], entry.provider.as_str());
    let choose = json!({"kind":"use","provider":entry.provider});
    change_provider(&d, &admin, &initial, choose.clone())
        .await
        .unwrap();
    assert_eq!(
        change_provider(&d, &admin, &initial, choose)
            .await
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
    let selected = providers(&d, &admin, SettingsOwner::Personal {}).await;
    assert_eq!(selected["source"], "selected");
    fs::create_dir_all(d.engine().project_root()).unwrap();
    assert_eq!(
        settings(&d, &admin, "default").await["connection"]["kind"],
        "no_repository"
    );
    for name in ["first", "second"] {
        let root = tmp.path().join(name);
        checkout(&root, "org/alpha");
        call(&d, &admin, "project.add", json!({"name":name,"path":root}))
            .await
            .unwrap();
        let view = settings(&d, &admin, name).await;
        assert_eq!(view["provider"], selected["provider"]);
        assert_eq!(view["connection"]["kind"], "available");
        assert_eq!(view["editor"]["project"]["granted"], false);
    }
    assert_eq!(
        change_provider(&d, &admin, &selected, json!({"kind":"disable"}))
            .await
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
    enable(&d, "first", FIRST).await;
    assert_eq!(
        settings(&d, &admin, "first").await["connection"]["kind"],
        "connected"
    );
    assert_eq!(
        settings(&d, &admin, "second").await["connection"]["kind"],
        "available"
    );
    let shared = providers(&d, &admin, SettingsOwner::Personal {}).await;
    assert_eq!(shared["projects"], json!(["first", "second"]));
}

/// Reached by: `crates/server/src/dispatch/delivery.rs`, `crates/protocol/src/connectors.rs`
#[tokio::test]
async fn members_can_see_the_provider_but_not_accounts_or_other_choices() {
    let (_tmp, d) = installed(Installation).await;
    checkout(d.engine().project_root(), "org/alpha");
    create_entry(&d, FIRST, None).await;
    let admin = operator();
    choose_personal(&d).await;
    enable(&d, "default", FIRST).await;
    let full = settings(&d, &admin, "default").await;
    let viewer = person("reader");
    let limited = settings(&d, &viewer, "default").await;
    assert_eq!(limited["provider"], full["provider"]);
    assert_eq!(limited["connection"], json!({"kind":"connected"}));
    assert!(limited.get("editor").is_none());
    assert!(!limited.to_string().contains("Acme"));
    assert!(!limited.to_string().contains(FIRST));
    assert!(!full
        .to_string()
        .contains(d.engine().project_root().to_str().unwrap()));
    assert!(
        change(&d, &viewer, &full, json!({"kind":"disable_project"}))
            .await
            .is_err()
    );
    let provider = providers(&d, &admin, SettingsOwner::Personal {}).await;
    let relayed = admin.for_person(
        "operator".into(),
        Role::Admin,
        crate::auth::Relayed {
            bridge: name("tracker"),
            account: "operator".into(),
            delivery: None,
        },
    );
    let mut scoped = admin;
    scoped.project = Some("default".into());
    assert!(settings(&d, &scoped, "default")
        .await
        .get("editor")
        .is_none());
    assert!(call(
        &d,
        &scoped,
        "connector.delivery",
        json!({"project":"another"})
    )
    .await
    .is_err());
    for user in [
        viewer,
        scoped,
        relayed,
        AuthContext::remote_principal("operator".into(), Role::Admin, None),
        AuthContext {
            role: Role::Worker,
            ..operator()
        },
        AuthContext {
            role: Role::BridgeRelay,
            ..operator()
        },
    ] {
        assert!(call(
            &d,
            &user,
            "connector.delivery_provider",
            json!({"owner":provider["owner"]})
        )
        .await
        .is_err());
        assert!(
            change_provider(&d, &user, &provider, json!({"kind":"disable"}))
                .await
                .is_err()
        );
    }
}

/// Reached by: `crates/engine/src/engine.rs`, `crates/server/src/dispatch/delivery.rs`
#[tokio::test]
async fn project_opt_out_cannot_be_overridden_by_the_picker() {
    let (_tmp, d) = installed(Installation).await;
    let root = d.engine().project_root();
    checkout(root, "org/alpha");
    fs::create_dir_all(root.join(".yunta")).unwrap();
    fs::write(
        root.join(".yunta/config.yaml"),
        "version: 1\nforge:\n  connector: null\n",
    )
    .unwrap();
    create_entry(&d, FIRST, None).await;
    choose_personal(&d).await;
    let admin = operator();
    let view = settings(&d, &admin, "default").await;
    assert_eq!(view["source"], "project_disabled");
    assert!(change(
        &d,
        &admin,
        &view,
        json!({"kind":"enable_project","connection":FIRST})
    )
    .await
    .is_err());
    assert_eq!(
        providers(&d, &admin, SettingsOwner::Personal {}).await["source"],
        "selected"
    );
}

pub(super) async fn managed_project(
    d: &Dispatcher,
    path: &Path,
    org: &str,
    owner: &str,
    project: &str,
) {
    checkout(path, "org/alpha");
    let admin = operator();
    call(
        d,
        &admin,
        "project.add",
        json!({"name":project,"path":path}),
    )
    .await
    .unwrap();
    call(
        d,
        &admin,
        "organization.save",
        json!({"organization":{
            "id":org,"name":org,"revision":0,"owners":[owner],"projects":[project]
        }}),
    )
    .await
    .unwrap();
    call(
        d,
        &admin,
        "workspace.save",
        json!({"workspace":{
            "id":org,"name":org,"organization":org,"projects":[project],
            "members":[{"subject":owner,"project":project,"access":"read"},
                       {"subject":"reader","project":project,"access":"read"}]
        }}),
    )
    .await
    .unwrap();
}

/// Two organizations can publish the same repository with different accounts.
/// Reached by: `crates/server/src/dispatch/connector_routes.rs`, `crates/server/src/dispatch/delivery.rs`, `crates/server/src/connectors/selection.rs`
#[tokio::test]
async fn organization_owners_control_only_their_own_projects() {
    let (tmp, d) = installed(Installation).await;
    managed_project(&d, &tmp.path().join("shop"), "north", "nora", "shop").await;
    managed_project(&d, &tmp.path().join("store"), "south", "sam", "store").await;
    create_entry(&d, FIRST, Some("north")).await;
    create_entry(&d, SECOND, Some("south")).await;
    let nora = person("nora");
    let sam = person("sam");
    let provider = program(&d).name();
    choose(&d, &nora, organization("north"), provider).await;
    choose(&d, &sam, organization("south"), provider).await;
    let north = settings(&d, &nora, "shop").await;
    assert!(!north.to_string().contains(SECOND));
    let wrong = json!({"kind":"enable_project","connection":SECOND});
    assert!(change(&d, &nora, &north, wrong.clone()).await.is_err());
    change(
        &d,
        &nora,
        &north,
        json!({"kind":"enable_project","connection":FIRST}),
    )
    .await
    .unwrap();
    let south = settings(&d, &sam, "store").await;
    change(&d, &sam, &south, wrong).await.unwrap();
    let north = settings(&d, &nora, "shop").await;
    let south = settings(&d, &sam, "store").await;
    assert_eq!(
        north["owner"],
        json!({"kind":"organization","name":"north"})
    );
    let shared = providers(&d, &nora, organization("north")).await;
    assert_eq!(shared["projects"], json!(["shop"]));
    assert_eq!(
        providers(&d, &sam, organization("south")).await["projects"],
        json!(["store"])
    );
    assert!(
        providers(&d, &operator(), SettingsOwner::Personal {}).await["choices"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(north["connection"]["kind"], "connected");
    assert_eq!(south["connection"]["kind"], "connected");
    assert!(settings(&d, &person("reader"), "shop")
        .await
        .get("editor")
        .is_none());
    assert!(
        call(&d, &sam, "connector.delivery", json!({"project":"shop"}))
            .await
            .is_err()
    );
    let off = json!({"kind":"disable"});
    for owner in [organization("north"), SettingsOwner::Personal {}] {
        assert!(call(
            &d,
            &sam,
            "connector.delivery_provider",
            json!({"owner":owner})
        )
        .await
        .is_err());
    }
    assert!(change_provider(&d, &sam, &shared, off.clone())
        .await
        .is_err());
    assert!(change_provider(&d, &person("reader"), &shared, off.clone())
        .await
        .is_err());
    assert!(call(&d, &nora, "connector.set_delivery", json!({
        "project":"shop", "organization":"south", "choice":off, "expected":north["editor"]["revision"]
    })).await.is_err());
    change_provider(&d, &nora, &shared, off).await.unwrap();
    assert_eq!(settings(&d, &nora, "shop").await["source"], "disabled");
    assert_eq!(settings(&d, &sam, "store").await["source"], "selected");
}

/// Reached by: `crates/server/src/dispatch/organizations.rs`, `crates/server/src/dispatch/delivery.rs`, `crates/server/src/connectors/selection.rs`
#[tokio::test]
async fn a_reused_organization_id_has_no_previous_delivery_choice() {
    let (tmp, d) = installed(Installation).await;
    let path = tmp.path().join("shop");
    checkout(&path, "org/alpha");
    let admin = operator();
    call(
        &d,
        &admin,
        "project.add",
        json!({"name":"shop","path":path}),
    )
    .await
    .unwrap();
    let directory = json!({"organization":{"id":"shop","name":"Shop","projects":["shop"]}});
    let created = call(&d, &admin, "organization.save", directory.clone())
        .await
        .unwrap();
    let initial = providers(&d, &admin, organization("shop")).await;
    change_provider(&d, &admin, &initial, json!({"kind":"disable"}))
        .await
        .unwrap();
    let old = providers(&d, &admin, organization("shop")).await;
    assert_eq!(old["source"], "disabled");
    assert_eq!(settings(&d, &admin, "shop").await["source"], "disabled");
    call(
        &d,
        &admin,
        "organization.remove",
        json!({"id":"shop","revision":created["revision"]}),
    )
    .await
    .unwrap();
    assert_eq!(
        change_provider(&d, &admin, &old, json!({"kind":"disable"}))
            .await
            .unwrap_err()
            .code,
        ErrorCode::Forbidden
    );
    drop(d);
    let offline = without_installer(tmp.path());
    assert_eq!(
        call(&offline, &admin, "organization.save", directory.clone())
            .await
            .unwrap_err()
            .code,
        ErrorCode::Unavailable
    );
    drop(offline);
    let d = open(tmp.path());
    call(&d, &admin, "organization.save", directory)
        .await
        .unwrap();
    assert_eq!(settings(&d, &admin, "shop").await["source"], "unset");
    assert_eq!(
        providers(&d, &admin, organization("shop")).await["source"],
        "unset"
    );
    assert_eq!(
        change_provider(&d, &admin, &old, json!({"kind":"disable"}))
            .await
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
}

/// Reached by: `crates/engine/src/engine.rs`, `crates/server/src/connectors/selection.rs`, `crates/server/src/dispatch/delivery.rs`
#[tokio::test]
async fn a_personal_file_controls_only_a_local_standalone_provider() {
    let (tmp, d) = installed(Installation).await;
    checkout(d.engine().project_root(), "org/alpha");
    fs::create_dir_all(tmp.path().join("person")).unwrap();
    fs::write(
        tmp.path().join("person/config.yaml"),
        "version: 1\nforge:\n  connector: personal\n",
    )
    .unwrap();
    let admin = operator();
    let local = settings(&d, &admin, "default").await;
    assert_eq!(local["owner"]["kind"], "personal");
    assert_eq!(local["source"], "trusted");
    assert_eq!(local["provider"]["name"], "personal");
    assert_eq!(
        local["provider"],
        json!({"name":"personal","title":"personal"})
    );
    let shared = providers(&d, &admin, SettingsOwner::Personal {}).await;
    assert_eq!(shared["source"], "trusted");
    assert_eq!(shared["provider"], local["provider"]);
    assert_eq!(
        change_provider(&d, &admin, &shared, json!({"kind":"disable"}))
            .await
            .unwrap_err()
            .code,
        ErrorCode::Refused
    );
    managed_project(&d, &tmp.path().join("shop"), "north", "nora", "shop").await;
    let managed = settings(&d, &person("nora"), "shop").await;
    assert_eq!(managed["source"], "unset");
    assert!(managed.get("provider").is_none());
    d.set_remote_mode(true);
    assert!(call(
        &d,
        &admin,
        "connector.delivery_provider",
        json!({"owner":SettingsOwner::Personal {}})
    )
    .await
    .is_err());
    assert!(
        change_provider(&d, &admin, &shared, json!({"kind":"disable"}))
            .await
            .is_err()
    );
    assert_eq!(
        providers(&d, &admin, SettingsOwner::Server {}).await["source"],
        "unset"
    );
    let hosted = settings(&d, &admin, "default").await;
    assert_eq!(hosted["owner"]["kind"], "server");
    assert_eq!(hosted["source"], "unset");
    assert!(hosted.get("provider").is_none());
}

/// The same repository path on a different host cannot reuse a connection
/// or an outstanding confirmation, even when the displayed path is unchanged.
/// Reached by: `crates/server/src/dispatch/delivery.rs`, `crates/server/src/connectors/selection.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn delivery_follows_the_git_alias_and_confirms_the_exact_repository() {
    let (_tmp, d) = installed(Installation).await;
    let root = d.engine().project_root();
    let git = checkout(root, "org/alpha");
    create_entry(&d, FIRST, None).await;
    let admin = operator();
    choose_personal(&d).await;
    let initial = settings(&d, &admin, "default").await;
    assert_eq!(initial["repository"], "org/alpha");

    git.run(
        root,
        &["remote", "add", "upstream", "git@example.test:org/beta.git"],
    )
    .unwrap();
    fs::create_dir_all(root.join(".yunta")).unwrap();
    fs::write(
        root.join(".yunta/config.yaml"),
        "version: 1\nforge:\n  remote: upstream\n",
    )
    .unwrap();
    let upstream = settings(&d, &admin, "default").await;
    assert_eq!(upstream["repository"], "org/beta");
    assert_eq!(upstream["connection"]["kind"], "available");
    assert!(change(
        &d,
        &admin,
        &initial,
        json!({"kind":"enable_project","connection":FIRST})
    )
    .await
    .is_err());
    assert!(
        change(&d, &admin, &initial, json!({"kind":"disable_project"}))
            .await
            .is_err()
    );

    let move_to = |host: &str| {
        git.run(
            root,
            &[
                "remote",
                "set-url",
                "upstream",
                &format!("https://{host}/org/beta.git"),
            ],
        )
        .unwrap();
    };
    move_to("first.test");
    let first = settings(&d, &admin, "default").await;
    assert_eq!(first["connection"]["kind"], "unlinked");
    move_to("second.test");
    let second = settings(&d, &admin, "default").await;
    assert_eq!(first["repository"], second["repository"]);
    assert_eq!(first["connection"], second["connection"]);
    assert_ne!(first["editor"]["revision"], second["editor"]["revision"]);
    assert!(
        change(&d, &admin, &first, json!({"kind":"disable_project"}))
            .await
            .is_err()
    );
}

/// Withdrawing a proposal must not approve other changes or revive a rejected grant.
/// Reached by: `crates/server/src/connectors/lifecycle.rs`, `crates/server/src/connectors/records.rs`, `crates/server/src/dispatch/delivery.rs`
#[tokio::test]
async fn only_a_current_project_proposal_can_receive_approval() {
    let (_tmp, d) = installed(Installation).await;
    checkout(d.engine().project_root(), "org/alpha");
    let entry = create_entry(&d, FIRST, None).await;
    access::policy(
        &d,
        ConnectorLimits {
            require_approval: true,
            ..Default::default()
        },
    );
    let admin = operator();
    let reviewer = AuthContext::local_admin("reviewer".into());
    let current = || {
        d.connectors
            .registry()
            .unwrap()
            .get(&entry.id)
            .unwrap()
            .clone()
    };
    let act = async |actor: &AuthContext, action: &str| {
        call(
            &d,
            actor,
            "connector.control",
            json!({"connection":FIRST,"revision":current().revision,"action":action}),
        )
        .await
        .unwrap();
    };
    act(&admin, "resume").await;
    act(&reviewer, "approve").await;
    let approved = current().revision;
    choose_personal(&d).await;
    assert_eq!(current().revision, approved);
    assert!(current().requester().is_none());
    assert!(!default_delivery(&d).project.granted);
    for action in ["reject", "suspend"] {
        enable(&d, "default", FIRST).await;
        assert_eq!(default_delivery(&d).link, DeliveryLink::PendingApproval);
        act(&reviewer, action).await;
        act(&admin, "resume").await;
        act(&reviewer, "approve").await;
        assert!(!default_delivery(&d).project.granted);
        assert_eq!(default_delivery(&d).link, DeliveryLink::Available);
        assert!(current().projects.is_empty());
    }
    let withdraw = async || {
        let view = settings(&d, &admin, "default").await;
        change(&d, &admin, &view, json!({"kind":"disable_project"}))
            .await
            .unwrap();
    };
    enable(&d, "default", FIRST).await;
    let pending = current();
    d.set_remote_mode(true);
    assert!(!default_delivery(&d).project.granted);
    assert!(call(
        &d,
        &reviewer,
        "connector.control",
        json!({"connection":FIRST,"revision":pending.revision,"action":"approve"})
    )
    .await
    .is_err());
    d.set_remote_mode(false);
    withdraw().await;
    assert!(d.connectors.routing(&entry.id).is_ok());
    assert!(call(
        &d,
        &reviewer,
        "connector.control",
        json!({"connection":FIRST,"revision":pending.revision,"action":"approve"})
    )
    .await
    .is_err());
    enable(&d, "default", FIRST).await;
    call(
        &d,
        &admin,
        "connector.configure",
        json!({"connection":FIRST,"revision":current().revision,"routes":{}}),
    )
    .await
    .unwrap();
    withdraw().await;
    assert!(current().requester().is_some());
    act(&reviewer, "approve").await;
    assert!(!default_delivery(&d).project.granted);
    assert!(current().policy.routes.is_empty());
    program(&d).stop_all().await;
}

/// A host can select or disable a provider but cannot grant consent to an account.
/// Reached by: `crates/server/src/dispatch/delivery.rs`, `crates/server/src/connectors/selection.rs`
#[tokio::test]
async fn trusted_selection_still_needs_project_consent_and_allows_withdrawal() {
    let (tmp, d) = installed(Installation).await;
    let root = d.engine().project_root();
    let git = checkout(root, "org/alpha");
    let entry = create_entry(&d, FIRST, None).await;
    let trusted = tmp.path().join("data/org-config.yaml");
    fs::write(
        &trusted,
        format!("version: 1\nforge:\n  connector: {}\n", entry.provider),
    )
    .unwrap();
    assert_eq!(default_delivery(&d).source, DeliverySource::Trusted);
    assert_eq!(default_delivery(&d).link, DeliveryLink::Available);
    enable(&d, "default", FIRST).await;
    assert!(matches!(
        default_delivery(&d).link,
        DeliveryLink::Connected { .. }
    ));
    fs::remove_file(&trusted).unwrap();
    let dormant = default_delivery(&d);
    assert_eq!(dormant.source, DeliverySource::Unset);
    assert!(dormant.project.granted);
    assert_eq!(dormant.link, DeliveryLink::Unlinked);
    assert!(dormant.project.accounts.is_empty());
    fs::write(&trusted, "version: 1\nforge:\n  connector: null\n").unwrap();
    let admin = operator();
    let off = settings(&d, &admin, "default").await;
    assert_eq!(off["source"], "trusted_disabled");
    let shared = providers(&d, &admin, SettingsOwner::Personal {}).await;
    assert_eq!(shared["source"], "trusted_disabled");
    assert_eq!(
        change_provider(
            &d,
            &admin,
            &shared,
            json!({"kind":"use","provider":entry.provider})
        )
        .await
        .unwrap_err()
        .code,
        ErrorCode::Refused
    );
    assert!(change(
        &d,
        &admin,
        &off,
        json!({"kind":"enable_project","connection":FIRST})
    )
    .await
    .is_err());
    git.run(root, &["remote", "remove", "origin"]).unwrap();
    let missing = settings(&d, &admin, "default").await;
    assert_eq!(missing["connection"]["kind"], "no_repository");
    assert_eq!(missing["editor"]["project"]["granted"], true);
    change(&d, &admin, &missing, json!({"kind":"disable_project"}))
        .await
        .unwrap();
    fs::remove_file(trusted).unwrap();
    let view = default_delivery(&d);
    assert_eq!(view.source, DeliverySource::Unset);
    assert!(!view.project.granted);
    assert!(d.connectors.routing(&entry.id).is_ok());
}

/// A dormant grant can outlive the package in the connector catalog.
/// Reached by: `crates/server/src/dispatch/delivery.rs`, `crates/server/src/connectors/lifecycle.rs`
#[tokio::test]
async fn withdrawing_a_project_does_not_need_the_provider_to_be_available() {
    let (_tmp, d) = installed(Installation).await;
    checkout(d.engine().project_root(), "org/alpha");
    let entry = create_entry(&d, FIRST, None).await;
    choose_personal(&d).await;
    enable(&d, "default", FIRST).await;
    program(&d).stop_all().await;
    d.write_connectors(|book| {
        let account = book.entries.get_mut(&entry.id).unwrap();
        account.provider = name("absent");
        account.policy.routes.remove("alpha");
        Ok(())
    })
    .unwrap();
    let admin = operator();
    let view = settings(&d, &admin, "default").await;
    assert_eq!(view["editor"]["project"]["granted"], true);
    change(&d, &admin, &view, json!({"kind":"disable_project"}))
        .await
        .unwrap();
    let book = d.connectors.registry().unwrap();
    let account = book.get(&entry.id).unwrap();
    assert!(account.projects.is_empty());
    assert!(!account.bindings.contains_key("alpha"));
    assert!(account.bindings.contains_key("beta"));
}

/// A project decision changes the account revision. A running listener has to
/// present that revision as soon as the manager can send it another request.
/// Reached by: `crates/server/src/dispatch.rs`, `crates/server/src/dispatch/delivery.rs`, `crates/server/src/connectors/lifecycle.rs`, `crates/server/src/connectors/runtime.rs`
#[tokio::test]
async fn changing_project_consent_keeps_incoming_listeners_current() {
    let (_tmp, d) = installed(Installation).await;
    checkout(d.engine().project_root(), "org/alpha");
    let entry = create_entry(&d, FIRST, None).await;
    d.connectors.changed(&entry.id).await.unwrap();
    let live = async || {
        let book = d.connectors.registry().unwrap();
        let current = book.get(&entry.id).unwrap();
        assert_eq!(current.policy, entry.policy);
        let (listeners, _) = program(&d).listeners(current).await;
        assert_eq!(listeners.len(), 2);
        assert!(listeners.iter().all(|listener| listener.running));
    };
    live().await;
    choose_personal(&d).await;
    enable(&d, "default", FIRST).await;
    live().await;
    let admin = operator();
    let view = settings(&d, &admin, "default").await;
    change(&d, &admin, &view, json!({"kind":"disable_project"}))
        .await
        .unwrap();
    live().await;
    program(&d).stop_all().await;
}

/// Each source has one callback. Consent changes its authority even if the port stays put.
/// Reached by: `crates/server/src/connectors.rs`, `crates/server/src/connectors/program.rs`, `crates/server/src/connectors/lifecycle.rs`, `crates/server/src/connectors/runtime.rs`, `crates/server/src/dispatch/connectors.rs`
#[tokio::test]
async fn a_pull_request_grant_without_routes_neither_reads_runs_nor_receives_work() {
    let (_tmp, d) = installed(Installation).await;
    checkout(d.engine().project_root(), "org/alpha");
    let initial = create_entry(&d, FIRST, None).await;
    let service = &d.connectors;
    let current = || {
        service
            .registry()
            .unwrap()
            .get(&initial.id)
            .unwrap()
            .clone()
    };
    let admin = operator();
    let configure = async |sources: Vec<&str>| {
        call(
            &d, &admin, "connector.set_project_sources",
            json!({"connection":FIRST, "revision":current().revision, "target":{"project":"default"}, "sources":sources}),
        ).await.unwrap();
    };
    call(
        &d,
        &admin,
        "connector.configure",
        json!({"connection":FIRST,"revision":initial.revision,"routes":{}}),
    )
    .await
    .unwrap();
    let paused = current();
    assert!(paused.bindings.is_empty());
    let provider = program(&d);
    choose_personal(&d).await;
    enable(&d, "default", FIRST).await;
    let entry = current();
    assert!(entry.policy.routes.is_empty());
    assert!(service.routing(&entry.id).is_err());
    // A supervisor can finish an earlier pass just after the project enables pull requests.
    provider.reconcile(&d, &paused).await;
    let (listeners, _) = provider.listeners(&entry).await;
    assert_eq!(listeners.len(), 1);
    assert_eq!(listeners[0].source.as_deref(), Some("alpha"));
    assert!(listeners[0].running);
    assert!(!provider.root.join("calls").exists());
    let port = listeners[0].port;
    let auth = |source: &str| AuthContext {
        transport: Transport::Connector {
            revision: current().revision,
            source: Some(source.into()),
        },
        ..AuthContext::remote_principal(FIRST.into(), Role::BridgeRelay, None)
    };
    let check_notices_only = |actor: &AuthContext| {
        let facts = json!({"repository":"org/alpha"});
        let params = json!({"facts":facts,"envelope":{"payload":{"facts":facts}}});
        for &method in Method::ALL {
            let allowed = matches!(
                method,
                Method::Initialize | Method::BridgeRegister | Method::ConnectorPullRequestChanged
            );
            assert_eq!(
                service.admit(actor, method, &params).is_ok(),
                allowed,
                "{method:?}"
            );
        }
    };
    let original = auth("alpha");
    check_notices_only(&original);
    configure(vec!["beta"]).await;
    assert!(service
        .admit(&original, Method::ConnectorPullRequestChanged, &Value::Null)
        .is_err());
    check_notices_only(&auth("alpha"));
    assert!(service
        .admit(&auth("beta"), Method::RunList, &Value::Null)
        .is_ok());
    assert!(service
        .admit(
            &auth("beta"),
            Method::ConnectorPullRequestChanged,
            &Value::Null
        )
        .is_err());
    configure(vec!["alpha"]).await;
    let both = current();
    assert_eq!(both.bindings.len(), 1);
    assert_eq!(both.bindings["alpha"].port, port);
    for method in [Method::RunList, Method::ConnectorPullRequestChanged] {
        service.admit(&auth("alpha"), method, &Value::Null).unwrap();
    }
    configure(vec![]).await;
    assert!(provider.root.join("released-alpha").is_file());
    check_notices_only(&auth("alpha"));
    assert_eq!(current().bindings["alpha"].port, port);
    let view = settings(&d, &admin, "default").await;
    change(&d, &admin, &view, json!({"kind":"disable_project"}))
        .await
        .unwrap();
    assert!(current().bindings.is_empty());
    assert!(!provider.children.lock().await.contains_key(&entry.id));
    assert!(service
        .admit(
            &auth("alpha"),
            Method::ConnectorPullRequestChanged,
            &Value::Null
        )
        .is_err());
}
