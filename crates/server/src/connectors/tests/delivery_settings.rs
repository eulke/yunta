//! The active project determines the authority for both rendering and saving.
//! Exercise the public methods, including the transport and directory checks.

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

async fn settings(d: &Dispatcher, user: &AuthContext, project: &str) -> Value {
    call(d, user, "connector.delivery", json!({"project":project}))
        .await
        .unwrap()
}

async fn change(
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

/// Reached by: `crates/server/src/dispatch/delivery.rs`, `crates/server/src/connectors/selection.rs`, `crates/protocol/src/methods.rs`
#[tokio::test]
async fn first_link_activates_once_and_off_survives_a_second_link() {
    let (_tmp, d) = installed(Installation).await;
    checkout(d.engine().project_root(), "org/alpha");
    let admin = operator();
    let initial = settings(&d, &admin, "default").await;
    assert_eq!(initial["source"], "unset");
    let entry = create_entry(&d, FIRST, None).await;
    let linked = settings(&d, &admin, "default").await;
    assert_eq!(linked["source"], "automatic");
    assert_eq!(linked["provider"]["name"], entry.provider.as_str());
    let description = &program(&d).manifest.description;
    assert_eq!(linked["provider"]["title"], description.title);
    assert_eq!(linked["provider"]["icon_png"], json!(description.icon_png));
    assert_eq!(
        linked["editor"]["choices"][0]["provider"],
        linked["provider"]
    );
    assert_eq!(linked["repository"], "org/alpha");
    assert_eq!(linked["connection"]["kind"], "connected");
    assert!(linked["connection"]["account"].is_string());
    assert_eq!(linked["editor"]["projects"], json!(["default"]));
    let disable = json!({"kind":"disable"});
    assert!(change(&d, &admin, &initial, disable.clone()).await.is_err());
    assert!(change(
        &d,
        &admin,
        &linked,
        json!({"kind":"use","provider":"other"})
    )
    .await
    .is_err());
    change(&d, &admin, &linked, disable).await.unwrap();
    create_entry(&d, SECOND, None).await;
    let off = settings(&d, &admin, "default").await;
    assert_eq!(off["source"], "disabled");
    assert!(off.get("provider").is_none());
    change(
        &d,
        &admin,
        &off,
        json!({"kind":"use","provider":entry.provider}),
    )
    .await
    .unwrap();
    let restored = settings(&d, &admin, "default").await;
    assert_eq!(restored["source"], "selected");
    assert_eq!(restored["connection"]["kind"], "ambiguous");
}

/// Reached by: `crates/server/src/dispatch/delivery.rs`, `crates/protocol/src/connectors.rs`
#[tokio::test]
async fn members_can_see_the_provider_but_not_accounts_or_other_choices() {
    let (_tmp, d) = installed(Installation).await;
    checkout(d.engine().project_root(), "org/alpha");
    create_entry(&d, FIRST, None).await;
    let admin = operator();
    let full = settings(&d, &admin, "default").await;
    let viewer = person("reader");
    let limited = settings(&d, &viewer, "default").await;
    assert_eq!(limited["provider"], full["provider"]);
    assert_eq!(limited["connection"], json!({"kind":"connected"}));
    assert!(limited.get("editor").is_none());
    assert!(change(&d, &viewer, &full, json!({"kind":"disable"}))
        .await
        .is_err());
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
    assert!(change(&d, &scoped, &full, json!({"kind":"disable"}))
        .await
        .is_err());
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
    let entry = create_entry(&d, FIRST, None).await;
    let admin = operator();
    let view = settings(&d, &admin, "default").await;
    assert_eq!(view["source"], "project_disabled");
    assert!(change(
        &d,
        &admin,
        &view,
        json!({"kind":"use","provider":entry.provider})
    )
    .await
    .is_err());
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
    let north = settings(&d, &nora, "shop").await;
    let south = settings(&d, &sam, "store").await;
    assert_eq!(
        north["owner"],
        json!({"kind":"organization","name":"north"})
    );
    assert_eq!(north["editor"]["projects"], json!(["shop"]));
    assert_eq!(south["editor"]["projects"], json!(["store"]));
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
    assert!(change(&d, &sam, &north, off.clone()).await.is_err());
    assert!(change(&d, &person("reader"), &north, off.clone())
        .await
        .is_err());
    assert!(call(&d, &nora, "connector.set_delivery", json!({
        "project":"shop", "organization":"south", "choice":off, "expected":north["editor"]["revision"]
    })).await.is_err());
    change(&d, &nora, &north, off).await.unwrap();
    assert_eq!(settings(&d, &nora, "shop").await["source"], "disabled");
    assert_eq!(settings(&d, &sam, "store").await["source"], "automatic");
}

/// Reached by: `crates/server/src/dispatch/organizations.rs`, `crates/server/src/connectors/selection.rs`
#[tokio::test]
async fn a_reused_organization_name_has_no_previous_delivery_choice() {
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
    let organization = json!({"organization":{"id":"shop","name":"Shop","projects":["shop"]}});
    let created = call(&d, &admin, "organization.save", organization.clone())
        .await
        .unwrap();
    let old = settings(&d, &admin, "shop").await;
    change(&d, &admin, &old, json!({"kind":"disable"}))
        .await
        .unwrap();
    assert_eq!(settings(&d, &admin, "shop").await["source"], "disabled");
    call(
        &d,
        &admin,
        "organization.remove",
        json!({"id":"shop","revision":created["revision"]}),
    )
    .await
    .unwrap();
    call(&d, &admin, "organization.save", organization)
        .await
        .unwrap();
    assert_eq!(settings(&d, &admin, "shop").await["source"], "unset");
    assert!(change(&d, &admin, &old, json!({"kind":"disable"}))
        .await
        .is_err());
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
    assert!(change(&d, &admin, &local, json!({"kind":"disable"}))
        .await
        .is_err());
    managed_project(&d, &tmp.path().join("shop"), "north", "nora", "shop").await;
    let managed = settings(&d, &person("nora"), "shop").await;
    assert_eq!(managed["source"], "unset");
    assert!(managed.get("provider").is_none());
    d.set_remote_mode(true);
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
    assert_eq!(upstream["connection"]["kind"], "connected");
    assert!(change(&d, &admin, &initial, json!({"kind":"disable"}))
        .await
        .is_err());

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
    assert!(change(&d, &admin, &first, json!({"kind":"disable"}))
        .await
        .is_err());
}
