//! End-to-end contract tests for organizations, teams, workspace projections,
//! delegated administration, contract redaction, and catalog activation.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::{json, Value};
use tempfile::TempDir;
use yunta_domain::{
    event::Surface,
    id::Timestamp,
    knowledge::{KnowledgeMode, KnowledgeSourceKind, KnowledgeSourceSpec},
    policy::OrgPolicy,
};
use yunta_engine::engine::Engine;
use yunta_forge::port::InMemoryForge;
use yunta_protocol::{
    error::{ErrorCode, ProtocolError},
    methods::{PolicySaveParams, Role},
    rpc::{RpcId, RpcRequest},
    views::SubscriptionEvent,
};
use yunta_server::{auth::AuthContext, dispatch::Dispatcher};

fn open(tmp: &TempDir) -> Dispatcher {
    let data = tmp.path().join("data");
    let engine = Engine::open(
        tmp.path().join("shop"),
        tmp.path().join("person"),
        data.clone(),
        Arc::new(InMemoryForge::new()),
        Arc::new(|| Timestamp::from_millis(1_760_000_000_000)),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    Dispatcher::new(Arc::new(engine), data.join("daemon.sock"), "admin".into()).unwrap()
}

fn user(id: &str, role: Role) -> AuthContext {
    AuthContext::remote_principal(id.to_owned(), role, None)
}

fn user_with_groups(id: &str, role: Role, groups: &[&str]) -> AuthContext {
    let mut ctx = user(id, role);
    ctx.groups = groups.iter().map(|g| (*g).to_owned()).collect();
    ctx
}

async fn rpc(
    d: &Dispatcher,
    auth: &AuthContext,
    method: &str,
    p: Value,
) -> Result<Value, ProtocolError> {
    let r = d
        .handle_with_auth(
            RpcRequest::new(RpcId::Number(1), method, p),
            Surface::Web,
            auth,
        )
        .await;
    if let Some(e) = r.error {
        return Err(e.data);
    }
    Ok(r.result.unwrap())
}

async fn admin(d: &Dispatcher, method: &str, p: Value) -> Value {
    rpc(d, &user("admin", Role::Admin), method, p)
        .await
        .map_err(|e| format!("{method} failed: {e:?}"))
        .unwrap()
}

async fn fixture() -> (TempDir, Dispatcher) {
    let tmp = TempDir::new().unwrap();
    std::fs::create_dir_all(tmp.path().join("person")).unwrap();
    for name in ["shop", "mobile", "vault", "billing"] {
        let root = tmp.path().join(name);
        std::fs::create_dir_all(root.join(".yunta/workflows")).unwrap();
        std::fs::write(root.join(".yunta/config.yaml"), "version: 1\n").unwrap();
        std::fs::write(
            root.join(".yunta/workflows/review.yaml"),
            r#"version: 1
inputs: {review: {type: bool, default: false}}
nodes:
  approve:
    kind: gate
    when: inputs.review
    ask: always
    options: [{id: approve, label: Approve}]
"#,
        )
        .unwrap();
        std::fs::write(root.join("README.md"), name).unwrap();
        for args in [
            &["init", "-b", "main"][..],
            &["add", "."][..],
            &[
                "-c",
                "user.email=test@example.com",
                "-c",
                "user.name=Test",
                "commit",
                "-m",
                "init",
            ][..],
        ] {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(status.status.success());
        }
    }
    let d = open(&tmp);
    for name in ["shop", "mobile", "vault", "billing"] {
        admin(
            &d,
            "project.add",
            json!({"name": name, "path": tmp.path().join(name)}),
        )
        .await;
    }
    (tmp, d)
}

/// Enforces organization and team project exclusivity, cross-org isolation,
/// expanded `team:` grants, and immediate revocation across reads and live updates.
/// Reached by: `crates/domain/src/organizations.rs`, `crates/domain/src/workspaces.rs`, `crates/server/src/dispatch/organizations.rs`, `crates/server/src/dispatch/workspaces.rs`, `crates/server/src/dispatch/access.rs`.
#[tokio::test]
async fn organization_team_isolation_effective_grants_and_revocation_revalidation() {
    let (tmp, d) = fixture().await;

    let acme = admin(
        &d,
        "organization.save",
        json!({"organization": {
            "id": "acme",
            "name": "Acme",
            "revision": 0,
            "owners": ["olivia", "group:acme-owners"],
            "projects": ["shop", "mobile"]
        }}),
    )
    .await;
    assert_eq!(acme["revision"], 1);

    let beta = admin(
        &d,
        "organization.save",
        json!({"organization": {
            "id": "beta",
            "name": "Beta",
            "revision": 0,
            "owners": ["bruce"],
            "projects": ["vault"]
        }}),
    )
    .await;
    assert_eq!(beta["revision"], 2);

    let dup_org = rpc(
        &d,
        &user("admin", Role::Admin),
        "organization.save",
        json!({"organization": {
            "id": "gamma",
            "name": "Gamma",
            "revision": 0,
            "owners": [],
            "projects": ["shop"]
        }}),
    )
    .await
    .unwrap_err();
    assert_eq!(dup_org.code, ErrorCode::Invalid);

    let olivia = user("olivia", Role::Viewer);
    let checkout_team = rpc(
        &d,
        &olivia,
        "team.save",
        json!({"team": {
            "id": "checkout",
            "name": "Checkout",
            "revision": 0,
            "organization": "acme",
            "members": ["alice", "group:web-eng"],
            "projects": ["shop"]
        }}),
    )
    .await
    .unwrap();
    assert_eq!(checkout_team["organization"], "acme");

    let cross_team = rpc(
        &d,
        &olivia,
        "team.save",
        json!({"team": {
            "id": "sneaky",
            "name": "Sneaky",
            "revision": 0,
            "organization": "beta",
            "members": ["olivia"],
            "projects": ["vault"]
        }}),
    )
    .await
    .unwrap_err();
    assert_eq!(cross_team.code, ErrorCode::Forbidden);

    let cross_proj = rpc(
        &d,
        &olivia,
        "team.save",
        json!({"team": {
            "id": "acme-bad",
            "name": "Acme Bad",
            "revision": 0,
            "organization": "acme",
            "members": ["alice"],
            "projects": ["vault"]
        }}),
    )
    .await
    .unwrap_err();
    assert_eq!(cross_proj.code, ErrorCode::Invalid);

    let dup_team_owner = rpc(
        &d,
        &olivia,
        "team.save",
        json!({"team": {
            "id": "dup-owner",
            "name": "Dup Owner",
            "revision": 0,
            "organization": "acme",
            "members": ["bob"],
            "projects": ["shop"]
        }}),
    )
    .await
    .unwrap_err();
    assert_eq!(dup_team_owner.code, ErrorCode::Invalid);

    let mut grab = acme.clone();
    grab["projects"] = json!(["shop", "mobile", "billing"]);
    let grab_err = rpc(
        &d,
        &olivia,
        "organization.save",
        json!({"organization": grab}),
    )
    .await
    .unwrap_err();
    assert_eq!(grab_err.code, ErrorCode::Forbidden);
    assert_eq!(grab_err.rule.as_deref(), Some("organization_admin_scope"));

    let rm_org_err = rpc(
        &d,
        &olivia,
        "organization.remove",
        json!({"id": "acme", "revision": acme["revision"]}),
    )
    .await
    .unwrap_err();
    assert_eq!(rm_org_err.code, ErrorCode::Forbidden);

    rpc(
        &d,
        &olivia,
        "team.save",
        json!({"team": {
            "id": "ios",
            "name": "iOS",
            "revision": 0,
            "organization": "acme",
            "members": ["carol"],
            "projects": ["mobile"]
        }}),
    )
    .await
    .unwrap();

    let bruce = user("bruce", Role::Viewer);
    rpc(
        &d,
        &bruce,
        "team.save",
        json!({"team": {
            "id": "treasury",
            "name": "Treasury",
            "revision": 0,
            "organization": "beta",
            "members": ["pay"],
            "projects": ["vault"]
        }}),
    )
    .await
    .unwrap();

    let ws1 = rpc(
        &d,
        &olivia,
        "workspace.save",
        json!({"workspace": {
            "id": "acme-dev",
            "name": "Acme Dev",
            "revision": 0,
            "organization": "acme",
            "projects": ["shop", "mobile"],
            "members": [
                {"subject": "team:checkout", "project": "shop", "access": "run"}
            ]
        }}),
    )
    .await
    .unwrap();
    assert_eq!(ws1["can_manage"], true);
    assert_eq!(ws1["can_configure"], true);
    assert_eq!(ws1["project_access"], json!({}));

    let ws2 = rpc(
        &d,
        &olivia,
        "workspace.save",
        json!({"workspace": {
            "id": "acme-ops",
            "name": "Acme Ops",
            "revision": 0,
            "organization": "acme",
            "projects": ["shop"],
            "members": [
                {"subject": "team:checkout", "project": "shop", "access": "read"}
            ]
        }}),
    )
    .await
    .unwrap();
    assert_eq!(ws2["organization"], "acme");

    let beta_ws = rpc(
        &d,
        &bruce,
        "workspace.save",
        json!({"workspace": {
            "id": "beta-bank",
            "name": "Beta Bank",
            "revision": 0,
            "organization": "beta",
            "projects": ["vault"],
            "members": [
                {"subject": "team:treasury", "project": "vault", "access": "approve"}
            ]
        }}),
    )
    .await
    .unwrap();

    let mut bad_beta = beta_ws.clone();
    bad_beta["operations"] = json!([{
        "name": "reconcile",
        "project": "vault",
        "workflow": "review",
        "consumers": ["acme-dev"]
    }]);
    let cross_op = rpc(&d, &bruce, "workspace.save", json!({"workspace": bad_beta}))
        .await
        .unwrap_err();
    assert_eq!(cross_op.code, ErrorCode::Invalid);

    let mut bad_grant = beta_ws.clone();
    bad_grant["members"] = json!([
        {"subject": "team:checkout", "project": "vault", "access": "read"}
    ]);
    let cross_grant = rpc(
        &d,
        &bruce,
        "workspace.save",
        json!({"workspace": bad_grant}),
    )
    .await
    .unwrap_err();
    assert_eq!(cross_grant.code, ErrorCode::Invalid);

    let mut moved_team = checkout_team.clone();
    moved_team["organization"] = json!("beta");
    moved_team["projects"] = json!([]);
    assert_eq!(
        rpc(
            &d,
            &user("admin", Role::Admin),
            "team.save",
            json!({"team": moved_team})
        )
        .await
        .unwrap_err()
        .code,
        ErrorCode::Invalid
    );
    let mut moved_ws = ws2.clone();
    moved_ws["organization"] = json!("beta");
    moved_ws["projects"] = json!(["vault"]);
    moved_ws["members"] = json!([]);
    assert_eq!(
        rpc(
            &d,
            &user("admin", Role::Admin),
            "workspace.save",
            json!({"workspace": moved_ws})
        )
        .await
        .unwrap_err()
        .code,
        ErrorCode::Invalid
    );

    let alice = user("alice", Role::Runner);
    let alice_orgs = rpc(&d, &alice, "organization.list", json!({}))
        .await
        .unwrap();
    assert_eq!(alice_orgs["can_manage"], false);
    assert_eq!(alice_orgs["can_create"], false);
    assert_eq!(alice_orgs["managed_ids"], json!([]));
    assert_eq!(alice_orgs["items"].as_array().unwrap().len(), 1);
    assert_eq!(alice_orgs["items"][0]["id"], "acme");
    assert_eq!(alice_orgs["items"][0]["owners"], json!([]));
    assert_eq!(alice_orgs["items"][0]["projects"], json!(["shop"]));
    assert!(!alice_orgs.to_string().contains("olivia"));
    assert!(!alice_orgs.to_string().contains("beta"));
    assert!(!alice_orgs.to_string().contains("mobile"));

    let alice_teams = rpc(&d, &alice, "team.list", json!({})).await.unwrap();
    assert_eq!(alice_teams["can_manage"], false);
    assert_eq!(alice_teams["items"].as_array().unwrap().len(), 1);
    assert_eq!(alice_teams["items"][0]["id"], "checkout");
    assert_eq!(alice_teams["items"][0]["members"], json!(["alice"]));
    assert_eq!(alice_teams["items"][0]["projects"], json!(["shop"]));
    assert!(!alice_teams.to_string().contains("carol"));
    assert!(!alice_teams.to_string().contains("ios"));
    assert!(!alice_teams.to_string().contains("treasury"));

    let eve = user_with_groups("eve", Role::Runner, &["web-eng"]);
    let eve_projects = rpc(&d, &eve, "project.list", json!({})).await.unwrap();
    assert_eq!(eve_projects["items"], json!(["shop="]));

    let run = rpc(
        &d,
        &eve,
        "run.start",
        json!({"project": "shop", "workflow": "review", "inputs": {"review": "true"}, "idempotency_key": "eve-1"}),
    )
    .await
    .unwrap();
    let run_id = run["id"].as_str().unwrap().to_string();
    assert_eq!(run["target"]["workspace"], "acme-dev");

    drop(d);
    let d = open(&tmp);
    let persisted_ws = rpc(&d, &olivia, "workspace.list", json!({})).await.unwrap();
    let dev_ws = persisted_ws["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["id"] == "acme-dev")
        .unwrap();
    assert_eq!(
        dev_ws["members"],
        json!([{"subject": "team:checkout", "project": "shop", "access": "run"}])
    );

    assert!(rpc(&d, &eve, "run.get", json!({"run_id": &run_id}))
        .await
        .is_ok());
    assert!(rpc(
        &d,
        &eve,
        "subscribe",
        json!({"topic": format!("run:{run_id}")})
    )
    .await
    .is_ok());
    let notif = SubscriptionEvent::DecisionsChanged {
        topic: format!("run:{run_id}"),
        run_id: yunta_domain::id::RunId::parse(&run_id).unwrap(),
        revision: 1,
        decisions: Vec::new(),
    }
    .into_notification();
    let subs: HashSet<String> = [format!("run:{run_id}")].into_iter().collect();
    assert!(d
        .filter_notification_for_auth(&eve, &subs, notif.clone())
        .is_some());

    let mut updated_team = checkout_team.clone();
    updated_team["members"] = json!(["alice"]);
    rpc(&d, &olivia, "team.save", json!({"team": updated_team}))
        .await
        .unwrap();

    assert_eq!(
        rpc(&d, &eve, "run.get", json!({"run_id": &run_id}))
            .await
            .unwrap_err()
            .code,
        ErrorCode::Forbidden
    );
    assert_eq!(
        rpc(&d, &eve, "run.list", json!({"all": true}))
            .await
            .unwrap()["items"],
        json!([])
    );
    assert_eq!(
        rpc(&d, &eve, "decision.list", json!({})).await.unwrap()["items"],
        json!([])
    );
    assert_eq!(
        rpc(
            &d,
            &eve,
            "subscribe",
            json!({"topic": format!("run:{run_id}")})
        )
        .await
        .unwrap_err()
        .code,
        ErrorCode::Forbidden
    );
    assert!(d.filter_notification_for_auth(&eve, &subs, notif).is_none());

    let team_now = rpc(&d, &olivia, "team.list", json!({"organization": "acme"}))
        .await
        .unwrap();
    let checkout_rev = team_now["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == "checkout")
        .unwrap()["revision"]
        .as_u64()
        .unwrap();
    let rm_team_err = rpc(
        &d,
        &olivia,
        "team.remove",
        json!({"id": "checkout", "revision": checkout_rev}),
    )
    .await
    .unwrap_err();
    assert_eq!(rm_team_err.code, ErrorCode::Refused);
    assert_eq!(rm_team_err.rule.as_deref(), Some("team_in_use"));

    let rm_org_ref = rpc(
        &d,
        &user("admin", Role::Admin),
        "organization.remove",
        json!({"id": "acme", "revision": acme["revision"]}),
    )
    .await
    .unwrap_err();
    assert_eq!(rm_org_ref.code, ErrorCode::Refused);
    assert_eq!(rm_org_ref.rule.as_deref(), Some("organization_in_use"));

    let rm_proj_ref = rpc(
        &d,
        &user("admin", Role::Admin),
        "project.remove",
        json!({"name": "shop"}),
    )
    .await
    .unwrap_err();
    assert_eq!(rm_proj_ref.code, ErrorCode::Refused);
}

/// Delegated workspace administration allows editing the members and the rules that only say where
/// requests go, hides the rules that start work while preserving them on every save, ignores
/// client-supplied derived fields, and blocks any self-grant or elevation.
/// Reached by: `crates/domain/src/workspaces.rs`, `crates/server/src/dispatch/organizations.rs`, `crates/server/src/dispatch/workspaces.rs`.
#[tokio::test]
async fn delegated_workspace_admin_manages_members_and_defaults_without_execution_or_self_elevation(
) {
    let (tmp, d) = fixture().await;

    admin(
        &d,
        "organization.save",
        json!({"organization": {
            "id": "acme",
            "name": "Acme",
            "revision": 0,
            "owners": ["olivia"],
            "projects": ["shop", "mobile"]
        }}),
    )
    .await;
    admin(
        &d,
        "team.save",
        json!({"team": {
            "id": "ops",
            "name": "Ops",
            "revision": 0,
            "organization": "acme",
            "members": ["dana"],
            "projects": []
        }}),
    )
    .await;
    let ws = admin(
        &d,
        "workspace.save",
        json!({"workspace": {
            "id": "storefront",
            "name": "Storefront",
            "revision": 0,
            "organization": "acme",
            "projects": ["shop"],
            "administrators": ["dana"],
            "members": [
                {"subject": "alice", "project": "shop", "access": "read"}
            ],
            "automations": [{
                "id": "checkout-items",
                "source": "tracker",
                "pattern": "checkout",
                "project": "shop",
                "workflow": "review",
                "enabled": true
            }]
        }}),
    )
    .await;
    assert_eq!(ws["can_configure"], true);
    assert_eq!(ws["project_access"], json!({"shop": "approve"}));

    let dana = user_with_groups("dana", Role::Viewer, &["support"]);
    let list = rpc(&d, &dana, "workspace.list", json!({})).await.unwrap();
    assert_eq!(list["can_manage"], false);
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    let dana_ws = &list["items"][0];
    assert_eq!(dana_ws["id"], "storefront");
    assert_eq!(dana_ws["can_manage"], true);
    assert_eq!(dana_ws["can_configure"], false);
    assert_eq!(dana_ws["project_access"], json!({}));
    assert!(dana_ws.get("automations").is_none());

    assert_eq!(
        rpc(&d, &dana, "project.list", json!({})).await.unwrap()["items"],
        json!([])
    );
    assert_eq!(
        rpc(
            &d,
            &dana,
            "run.start",
            json!({"workspace": "storefront", "project": "shop", "workflow": "review"})
        )
        .await
        .unwrap_err()
        .code,
        ErrorCode::Forbidden
    );

    let mut edited = dana_ws.clone();
    edited["members"] = json!([
        {"subject": "alice", "project": "shop", "access": "run"}
    ]);
    let room = json!([{
        "id": "shop-room", "source": "chat", "pattern": "*", "project": "shop", "enabled": true,
        "conditions": {"facts": {"room": "T1/C1"}}
    }]);
    edited["automations"] = room.clone();
    edited["can_configure"] = json!(true);
    edited["project_access"] = json!({"shop": "approve"});
    let saved = rpc(&d, &dana, "workspace.save", json!({"workspace": edited}))
        .await
        .unwrap();
    assert_eq!(saved["automations"], room);
    assert_eq!(saved["can_manage"], true);
    assert_eq!(saved["can_configure"], false);
    assert_eq!(saved["project_access"], json!({}));

    // Derived response fields never enter the persisted catalog record.
    let (_, persisted_catalog) = d
        .engine()
        .store_arc()
        .workspace_head("catalog")
        .unwrap()
        .unwrap();
    for derived_field in [
        "\"can_manage\"",
        "\"can_configure\"",
        "\"project_access\"",
        "\"available_operations\"",
        "\"available_contracts\"",
    ] {
        assert!(
            !persisted_catalog.contains(derived_field),
            "persisted catalog must omit derived field {derived_field}"
        );
    }

    drop(d);
    let d = open(&tmp);
    let admin_after = admin(&d, "workspace.list", json!({})).await;
    let rules_of = |workspace: &Value| -> Vec<String> {
        let rules = workspace["automations"].as_array().unwrap().iter();
        rules
            .map(|rule| rule["id"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(
        rules_of(&admin_after["items"][0]),
        ["checkout-items", "shop-room"]
    );

    for (field, value) in [
        (
            "automations",
            json!([{
                "id": "sneaky-rule",
                "source": "tracker",
                "pattern": "urgent",
                "project": "shop",
                "workflow": "review",
                "enabled": true
            }]),
        ),
        (
            "automations",
            admin_after["items"][0]["automations"].clone(),
        ),
        ("projects", json!(["shop", "mobile"])),
        ("administrators", json!(["dana", "mallory"])),
    ] {
        let mut forbidden_edit = saved.clone();
        forbidden_edit[field] = value;
        let err = rpc(
            &d,
            &dana,
            "workspace.save",
            json!({"workspace": forbidden_edit}),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::Forbidden);
        assert_eq!(err.rule.as_deref(), Some("workspace_admin_scope"));
    }

    let mut of_another_project = saved.clone();
    of_another_project["automations"][0]["project"] = json!("mobile");
    let of_another_project = json!({"workspace": of_another_project});
    let refused = rpc(&d, &dana, "workspace.save", of_another_project).await;
    assert_eq!(refused.unwrap_err().code, ErrorCode::Invalid);

    let mut without_rooms = saved.clone();
    without_rooms["automations"] = json!([]);
    let saved = rpc(
        &d,
        &dana,
        "workspace.save",
        json!({"workspace": without_rooms}),
    )
    .await
    .unwrap();
    assert!(saved.get("automations").is_none());
    let left = admin(&d, "workspace.list", json!({})).await;
    assert_eq!(rules_of(&left["items"][0]), ["checkout-items"]);

    for self_subject in ["dana", "group:support", "team:ops"] {
        let mut attempt = saved.clone();
        attempt["members"] = json!([
            {"subject": "alice", "project": "shop", "access": "run"},
            {"subject": self_subject, "project": "shop", "access": "read"}
        ]);
        let err = rpc(&d, &dana, "workspace.save", json!({"workspace": attempt}))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Forbidden);
        assert_eq!(err.rule.as_deref(), Some("workspace_self_elevation"));
    }

    let rm_err = rpc(
        &d,
        &dana,
        "workspace.remove",
        json!({"id": "storefront", "revision": saved["revision"]}),
    )
    .await
    .unwrap_err();
    assert_eq!(rm_err.code, ErrorCode::Forbidden);

    let mut scoped_dana = dana.clone();
    scoped_dana.project = Some("shop".into());
    let scoped_err = rpc(
        &d,
        &scoped_dana,
        "workspace.save",
        json!({"workspace": saved}),
    )
    .await
    .unwrap_err();
    assert_eq!(scoped_err.code, ErrorCode::Forbidden);
    assert_eq!(scoped_err.rule.as_deref(), Some("project_scope_denied"));

    let stale_err = rpc(&d, &dana, "workspace.save", json!({"workspace": ws}))
        .await
        .unwrap_err();
    assert_eq!(stale_err.code, ErrorCode::Conflict);
}

/// Preserves unmanaged access before catalog activation, supports org-less workspaces,
/// and applies organization policy rate limits to directory RPCs.
/// Reached by: `crates/server/src/dispatch/organizations.rs`, `crates/server/src/dispatch/workspaces.rs`, `crates/server/src/dispatch.rs`.
#[tokio::test]
async fn policy_limits_and_historical_catalog_compatibility_hold_with_organizations() {
    let (_tmp, d) = fixture().await;

    assert_eq!(admin(&d, "workspace.enabled", json!({})).await, false);
    assert_eq!(
        rpc(&d, &user("alice", Role::Viewer), "project.list", json!({}))
            .await
            .unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        5
    );

    let unscoped_ws = admin(
        &d,
        "workspace.save",
        json!({"workspace": {
            "id": "classic",
            "name": "Classic",
            "projects": ["billing"],
            "members": [{"subject": "group:finance", "project": "billing", "access": "run"}]
        }}),
    )
    .await;
    assert_eq!(unscoped_ws.get("organization"), None);
    let fin = user_with_groups("fiona", Role::Runner, &["finance"]);
    assert_eq!(
        rpc(&d, &fin, "project.list", json!({})).await.unwrap()["items"],
        json!(["billing="])
    );

    let conflict_org = rpc(
        &d,
        &user("admin", Role::Admin),
        "organization.save",
        json!({"organization": {
            "id": "acme",
            "name": "Acme",
            "revision": 0,
            "owners": [],
            "projects": ["billing"]
        }}),
    )
    .await
    .unwrap_err();
    assert_eq!(conflict_org.code, ErrorCode::Invalid);

    admin(
        &d,
        "policy.save",
        json!(PolicySaveParams {
            policy: OrgPolicy {
                rate_limit_per_minute: Some(2),
                ..OrgPolicy::default()
            },
            ttl_ms: Some(60_000),
        }),
    )
    .await;
    let viewer = user("rate-test", Role::Viewer);
    rpc(&d, &viewer, "organization.list", json!({}))
        .await
        .unwrap();
    rpc(&d, &viewer, "team.list", json!({})).await.unwrap();
    let limited = rpc(&d, &viewer, "organization.list", json!({}))
        .await
        .unwrap_err();
    assert_eq!(limited.code, ErrorCode::Refused);
    assert_eq!(limited.rule.as_deref(), Some("rate_limited"));
}

/// Server-derived workspace projections report effective role/scope/team-capped
/// `project_access`, distinguish `can_configure` from `can_manage`, and redact
/// published operation contracts to `{name, inputs, outputs}` without leaking owner metadata.
/// Reached by: `crates/domain/src/workspaces.rs`, `crates/server/src/dispatch/organizations.rs`, `crates/server/src/dispatch/workspaces.rs`.
#[tokio::test]
async fn workspace_projections_respect_roles_scoped_tokens_and_redact_operation_contracts() {
    let (tmp, d) = fixture().await;
    std::fs::write(
        tmp.path().join("mobile/.yunta/workflows/review.yaml"),
        r#"version: 1
inputs:
  review: {type: bool, default: false}
  order-id: {type: text, default: ORD-0}
outputs:
  ledger-ref: inputs.order-id
nodes:
  approve:
    kind: gate
    when: inputs.review
    ask: always
    options: [{id: approve, label: Approve}]
"#,
    )
    .unwrap();

    admin(
        &d,
        "organization.save",
        json!({"organization": {
            "id": "acme",
            "name": "Acme",
            "revision": 0,
            "owners": ["olivia"],
            "projects": ["shop", "mobile"]
        }}),
    )
    .await;
    admin(
        &d,
        "organization.save",
        json!({"organization": {
            "id": "beta",
            "name": "Beta",
            "revision": 0,
            "owners": ["bruce"],
            "projects": ["vault"]
        }}),
    )
    .await;
    admin(
        &d,
        "team.save",
        json!({"team": {
            "id": "checkout",
            "name": "Checkout",
            "revision": 0,
            "organization": "acme",
            "members": ["group:web-eng"],
            "projects": ["shop"]
        }}),
    )
    .await;
    admin(
        &d,
        "workspace.save",
        json!({"workspace": {
            "id": "acme-dev",
            "name": "Acme Dev",
            "revision": 0,
            "organization": "acme",
            "projects": ["shop", "mobile"],
            "administrators": ["dana"],
            "members": [
                {"subject": "bob", "project": "shop", "access": "read"},
                {"subject": "alice", "project": "shop", "access": "run"},
                {"subject": "team:checkout", "project": "shop", "access": "approve"},
                {"subject": "olivia", "project": "shop", "access": "approve"},
                {"subject": "olivia", "project": "mobile", "access": "run"}
            ],
            "automations": [{
                "id": "secret-mobile-rule",
                "source": "tracker",
                "pattern": "crash",
                "project": "mobile",
                "workflow": "review",
                "enabled": true
            }]
        }}),
    )
    .await;
    admin(
        &d,
        "workspace.save",
        json!({"workspace": {
            "id": "acme-sibling",
            "name": "Acme Sibling",
            "revision": 0,
            "organization": "acme",
            "projects": ["mobile"]
        }}),
    )
    .await;
    admin(
        &d,
        "workspace.save",
        json!({"workspace": {
            "id": "acme-bank",
            "name": "Acme Bank",
            "revision": 0,
            "organization": "acme",
            "projects": ["mobile"],
            "operations": [{
                "name": "reconcile",
                "project": "mobile",
                "workflow": "review",
                "consumers": ["acme-dev", "acme-sibling"],
                "inputs": ["order-id"],
                "outputs": ["ledger-ref"]
            }]
        }}),
    )
    .await;
    admin(
        &d,
        "workspace.save",
        json!({"workspace": {
            "id": "beta-ws",
            "name": "Beta WS",
            "revision": 0,
            "organization": "beta",
            "projects": ["vault"]
        }}),
    )
    .await;

    let bob = user("bob", Role::Viewer);
    let bob_list = rpc(&d, &bob, "workspace.list", json!({})).await.unwrap();
    assert_eq!(bob_list["can_manage"], false);
    assert_eq!(bob_list["items"].as_array().unwrap().len(), 1);
    let bob_ws = &bob_list["items"][0];
    assert_eq!(bob_ws["id"], "acme-dev");
    assert_eq!(bob_ws["projects"], json!(["shop"]));
    assert_eq!(bob_ws["can_manage"], false);
    assert_eq!(bob_ws["can_configure"], false);
    assert_eq!(bob_ws["project_access"], json!({"shop": "read"}));
    assert_eq!(bob_ws["available_operations"], json!(["reconcile"]));
    assert_eq!(
        bob_ws["available_contracts"],
        json!([{"name": "reconcile", "inputs": ["order-id"], "outputs": ["ledger-ref"]}])
    );
    assert!(bob_ws.get("automations").is_none());
    let bob_raw = bob_list.to_string();
    for forbidden in [
        "acme-bank",
        "acme-sibling",
        "mobile",
        "review",
        "secret-mobile-rule",
        "beta",
    ] {
        assert!(
            !bob_raw.contains(forbidden),
            "leaked `{forbidden}` to reader"
        );
    }

    let alice_viewer = user("alice", Role::Viewer);
    let alice_ws = &rpc(&d, &alice_viewer, "workspace.list", json!({}))
        .await
        .unwrap()["items"][0];
    assert_eq!(alice_ws["project_access"], json!({"shop": "read"}));

    let eve_runner = user_with_groups("eve", Role::Runner, &["web-eng"]);
    let eve_ws = &rpc(&d, &eve_runner, "workspace.list", json!({}))
        .await
        .unwrap()["items"][0];
    assert_eq!(eve_ws["project_access"], json!({"shop": "run"}));

    let admin_list = admin(&d, "workspace.list", json!({})).await;
    let admin_dev = admin_list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["id"] == "acme-dev")
        .unwrap();
    assert_eq!(admin_dev["can_configure"], true);
    assert_eq!(admin_dev["can_manage"], true);
    assert_eq!(
        admin_dev["project_access"],
        json!({"mobile": "approve", "shop": "approve"})
    );
    assert_eq!(admin_dev["automations"].as_array().unwrap().len(), 1);

    let scoped_admin =
        AuthContext::remote_principal("admin".into(), Role::Admin, Some("shop".into()));
    let scoped_admin_ws = rpc(&d, &scoped_admin, "workspace.list", json!({}))
        .await
        .unwrap();
    assert_eq!(scoped_admin_ws["can_manage"], false);
    assert_eq!(scoped_admin_ws["items"], json!([]));
    let scoped_admin_orgs = rpc(&d, &scoped_admin, "organization.list", json!({}))
        .await
        .unwrap();
    assert_eq!(scoped_admin_orgs["can_create"], false);
    assert_eq!(scoped_admin_orgs["can_manage"], false);
    assert_eq!(scoped_admin_orgs["managed_ids"], json!([]));
    assert_eq!(scoped_admin_orgs["items"], json!([]));

    let scoped_olivia =
        AuthContext::remote_principal("olivia".into(), Role::Approver, Some("shop".into()));
    let scoped_ws_list = rpc(&d, &scoped_olivia, "workspace.list", json!({}))
        .await
        .unwrap();
    assert_eq!(scoped_ws_list["can_manage"], false);
    assert_eq!(scoped_ws_list["items"].as_array().unwrap().len(), 1);
    let scoped_ws = &scoped_ws_list["items"][0];
    assert_eq!(scoped_ws["projects"], json!(["shop"]));
    assert_eq!(scoped_ws["can_manage"], false);
    assert_eq!(scoped_ws["can_configure"], false);
    assert_eq!(scoped_ws["project_access"], json!({"shop": "approve"}));
    assert!(scoped_ws.get("automations").is_none());

    let scoped_orgs = rpc(&d, &scoped_olivia, "organization.list", json!({}))
        .await
        .unwrap();
    assert_eq!(scoped_orgs["can_create"], false);
    assert_eq!(scoped_orgs["can_manage"], false);
    assert_eq!(scoped_orgs["managed_ids"], json!([]));
    assert_eq!(scoped_orgs["items"].as_array().unwrap().len(), 1);
    assert_eq!(scoped_orgs["items"][0]["id"], "acme");
    assert_eq!(scoped_orgs["items"][0]["owners"], json!([]));
    assert_eq!(scoped_orgs["items"][0]["projects"], json!(["shop"]));

    let mut scoped_eve = user_with_groups("eve", Role::Runner, &["web-eng"]);
    scoped_eve.project = Some("vault".into());
    assert_eq!(
        rpc(&d, &scoped_eve, "organization.list", json!({}))
            .await
            .unwrap()["items"],
        json!([])
    );
    assert_eq!(
        rpc(&d, &scoped_eve, "team.list", json!({})).await.unwrap()["items"],
        json!([])
    );
}

/// Multi-org owners receive `can_create: false`, only their own sorted `managed_ids`,
/// full configuration only on owned-org workspaces (with empty `project_access` when
/// ungranted), and redacted non-owner views of any other readable organization.
/// Reached by: `crates/domain/src/organizations.rs`, `crates/server/src/dispatch/organizations.rs`, `crates/server/src/dispatch/workspaces.rs`.
#[tokio::test]
async fn multi_org_owner_receives_scoped_managed_ids_and_redacted_non_owner_orgs() {
    let (_tmp, d) = fixture().await;

    for (id, name, owners, projects) in [
        ("acme", "Acme", json!(["olivia"]), json!(["shop", "mobile"])),
        (
            "beta",
            "Beta",
            json!(["group:beta-owners"]),
            json!(["vault"]),
        ),
        ("gamma", "Gamma", json!(["grace"]), json!(["billing"])),
    ] {
        admin(
            &d,
            "organization.save",
            json!({"organization": {
                "id": id,
                "name": name,
                "revision": 0,
                "owners": owners,
                "projects": projects
            }}),
        )
        .await;
    }
    admin(
        &d,
        "workspace.save",
        json!({"workspace": {
            "id": "acme-ws",
            "name": "Acme WS",
            "revision": 0,
            "organization": "acme",
            "projects": ["shop"],
            "automations": [{
                "id": "acme-rule",
                "source": "tracker",
                "pattern": "bug",
                "project": "shop",
                "workflow": "review",
                "enabled": true
            }]
        }}),
    )
    .await;
    admin(
        &d,
        "workspace.save",
        json!({"workspace": {
            "id": "gamma-ws",
            "name": "Gamma WS",
            "revision": 0,
            "organization": "gamma",
            "projects": ["billing"],
            "members": [{"subject": "olivia", "project": "billing", "access": "read"}],
            "automations": [{
                "id": "gamma-rule",
                "source": "tracker",
                "pattern": "invoice",
                "project": "billing",
                "workflow": "review",
                "enabled": true
            }]
        }}),
    )
    .await;

    let admin_orgs = admin(&d, "organization.list", json!({})).await;
    assert_eq!(admin_orgs["can_create"], true);
    assert_eq!(admin_orgs["can_manage"], true);
    assert_eq!(admin_orgs["managed_ids"], json!(["acme", "beta", "gamma"]));

    let olivia = user_with_groups("olivia", Role::Viewer, &["beta-owners"]);
    let olivia_orgs = rpc(&d, &olivia, "organization.list", json!({}))
        .await
        .unwrap();
    assert_eq!(olivia_orgs["can_create"], false);
    assert_eq!(olivia_orgs["can_manage"], true);
    assert_eq!(olivia_orgs["managed_ids"], json!(["acme", "beta"]));
    let org_items = olivia_orgs["items"].as_array().unwrap();
    assert_eq!(org_items.len(), 3);
    assert_eq!(org_items[0]["owners"], json!(["olivia"]));
    assert_eq!(org_items[1]["owners"], json!(["group:beta-owners"]));
    assert_eq!(org_items[2]["id"], "gamma");
    assert_eq!(org_items[2]["owners"], json!([]));
    assert_eq!(org_items[2]["projects"], json!(["billing"]));
    assert!(!olivia_orgs.to_string().contains("grace"));

    let olivia_ws = rpc(&d, &olivia, "workspace.list", json!({})).await.unwrap();
    assert_eq!(olivia_ws["can_manage"], true);
    let acme_ws = olivia_ws["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["id"] == "acme-ws")
        .unwrap();
    assert_eq!(acme_ws["can_configure"], true);
    assert_eq!(acme_ws["can_manage"], true);
    assert_eq!(acme_ws["project_access"], json!({}));
    assert_eq!(acme_ws["automations"].as_array().unwrap().len(), 1);

    let gamma_ws = olivia_ws["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["id"] == "gamma-ws")
        .unwrap();
    assert_eq!(gamma_ws["can_configure"], false);
    assert_eq!(gamma_ws["can_manage"], false);
    assert_eq!(gamma_ws["project_access"], json!({"billing": "read"}));
    assert!(gamma_ws.get("automations").is_none());

    assert_eq!(
        rpc(&d, &olivia, "team.list", json!({"organization": "beta"}))
            .await
            .unwrap()["can_manage"],
        true
    );
    assert_eq!(
        rpc(&d, &olivia, "team.list", json!({"organization": "gamma"}))
            .await
            .unwrap()["can_manage"],
        false
    );
}

/// Creating the first organization activates server-wide catalog checks for unassigned
/// projects even without workspaces, and checks remain sticky after removing the last record.
/// Reached by: `crates/server/src/dispatch/organizations.rs`, `crates/server/src/dispatch/workspaces.rs`, `crates/server/src/dispatch/access.rs`.
#[tokio::test]
async fn first_organization_activates_catalog_checks_and_stays_sticky_after_removal() {
    let (tmp, d) = fixture().await;
    let alice = user("alice", Role::Viewer);

    assert_eq!(admin(&d, "workspace.enabled", json!({})).await, false);
    assert_eq!(
        rpc(&d, &alice, "project.list", json!({})).await.unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        5
    );

    let org = admin(
        &d,
        "organization.save",
        json!({"organization": {
            "id": "acme",
            "name": "Acme",
            "revision": 0,
            "owners": ["olivia"],
            "projects": ["shop"]
        }}),
    )
    .await;
    assert_eq!(admin(&d, "workspace.enabled", json!({})).await, true);
    assert_eq!(
        rpc(&d, &alice, "project.list", json!({})).await.unwrap()["items"],
        json!([])
    );

    admin(
        &d,
        "organization.remove",
        json!({"id": "acme", "revision": org["revision"]}),
    )
    .await;
    assert_eq!(admin(&d, "workspace.enabled", json!({})).await, true);
    assert_eq!(
        rpc(&d, &alice, "project.list", json!({})).await.unwrap()["items"],
        json!([])
    );

    drop(d);
    let d = open(&tmp);
    assert_eq!(admin(&d, "workspace.enabled", json!({})).await, true);
    assert_eq!(
        admin(&d, "organization.list", json!({})).await["items"],
        json!([])
    );
    assert_eq!(
        rpc(&d, &alice, "project.list", json!({})).await.unwrap()["items"],
        json!([])
    );
}

fn register_local_source(
    engine: &Engine,
    source_id: &str,
    rel_dir: &str,
    file_name: &str,
    body: &str,
    allowed_groups: &[&str],
) {
    let dir = engine.project_root().join(rel_dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(file_name), body).unwrap();
    engine
        .knowledge()
        .register_project_source(KnowledgeSourceSpec {
            source_id: source_id.into(),
            kind: KnowledgeSourceKind::Local,
            location: rel_dir.into(),
            git_ref: None,
            precedence: 100,
            mode: KnowledgeMode::Both,
            required: false,
            allowed_projects: Vec::new(),
            allowed_groups: allowed_groups.iter().map(|g| (*g).to_owned()).collect(),
            pinned_sha: None,
        })
        .unwrap();
}

fn source_ids(resp: &Value) -> Vec<String> {
    resp["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["source_id"].as_str().unwrap().to_owned())
        .collect()
}

/// Public `knowledge.sources`, `knowledge.resolve`, `knowledge.search`, and `knowledge.get`
/// RPCs bind to the selected project, filter by `workspace.knowledge` and live team grants,
/// ignore remote client-supplied `actor_groups`, cut access on membership removal, and
/// preserve unmanaged local/no-catalog behavior.
/// Reached by: `crates/server/src/dispatch.rs`, `crates/server/src/dispatch/access.rs`, `crates/server/src/dispatch/workspaces.rs`, `crates/server/src/dispatch/organizations.rs`.
#[tokio::test]
async fn project_knowledge_rpc_binds_selected_project_workspace_attachments_and_live_team_grants() {
    let (tmp, d) = fixture().await;
    let mobile_engine = d.engine_for_local_root(&tmp.path().join("mobile")).unwrap();

    register_local_source(
        d.engine(),
        "shop-attached",
        "kb/attached",
        "guide.md",
        "Shop attached guide: shop-attached-token\n",
        &[],
    );
    register_local_source(
        d.engine(),
        "shop-unattached",
        "kb/unattached",
        "secret.md",
        "Shop unattached secret: shop-unattached-token\n",
        &[],
    );
    register_local_source(
        &mobile_engine,
        "mobile-attached",
        "kb/attached",
        "handbook.md",
        "Mobile attached handbook: mobile-attached-token\n",
        &[],
    );
    register_local_source(
        &mobile_engine,
        "mobile-unattached",
        "kb/unattached",
        "private.md",
        "Mobile unattached private: mobile-unattached-token\n",
        &[],
    );
    register_local_source(
        &mobile_engine,
        "mobile-sec",
        "kb/restricted",
        "ops.md",
        "Mobile group secret: mobile-group-secret-token\n",
        &["sec-ops"],
    );

    // Local/no-catalog behavior before any organization or workspace exists.
    let local_admin = AuthContext::local_admin("admin".into());
    assert_eq!(
        source_ids(
            &rpc(&d, &local_admin, "knowledge.sources", json!({}))
                .await
                .unwrap()
        ),
        vec!["shop-attached", "shop-unattached"]
    );
    let default_get = rpc(
        &d,
        &local_admin,
        "knowledge.get",
        json!({"source_id": "shop-unattached", "path": "secret.md"}),
    )
    .await
    .unwrap();
    assert!(default_get["content"]
        .as_str()
        .unwrap()
        .contains("shop-unattached-token"));

    assert_eq!(
        source_ids(
            &rpc(
                &d,
                &local_admin,
                "knowledge.sources",
                json!({"project_id": "mobile"})
            )
            .await
            .unwrap()
        ),
        vec!["mobile-attached", "mobile-sec", "mobile-unattached"]
    );
    let unmanaged_mobile_resolve = rpc(
        &d,
        &local_admin,
        "knowledge.resolve",
        json!({"project_id": "mobile"}),
    )
    .await
    .unwrap();
    assert_eq!(
        unmanaged_mobile_resolve["compiled"]["injected_docs"],
        json!([
            "mobile-attached:handbook.md",
            "mobile-unattached:private.md"
        ])
    );
    let unmanaged_mobile_search = rpc(
        &d,
        &local_admin,
        "knowledge.search",
        json!({"project_id": "mobile", "query": "mobile-attached-token"}),
    )
    .await
    .unwrap();
    assert_eq!(unmanaged_mobile_search["hits"].as_array().unwrap().len(), 1);
    assert_eq!(
        unmanaged_mobile_search["hits"][0]["source_id"],
        "mobile-attached"
    );
    let unmanaged_mobile_get = rpc(
        &d,
        &local_admin,
        "knowledge.get",
        json!({"project_id": "mobile", "source_id": "mobile-attached", "path": "handbook.md"}),
    )
    .await
    .unwrap();
    assert!(unmanaged_mobile_get["content"]
        .as_str()
        .unwrap()
        .contains("mobile-attached-token"));

    let unmanaged_remote = user("bob", Role::Viewer);
    let spoofed_unmanaged = rpc(
        &d,
        &unmanaged_remote,
        "knowledge.search",
        json!({
            "project_id": "mobile",
            "query": "mobile-group-secret-token",
            "actor_groups": ["sec-ops"]
        }),
    )
    .await
    .unwrap();
    assert_eq!(spoofed_unmanaged["hits"], json!([]));

    // Admin sets up organization, teams, and two project workspaces with explicit knowledge attachments.
    admin(
        &d,
        "organization.save",
        json!({"organization": {
            "id": "acme",
            "name": "Acme",
            "revision": 0,
            "owners": ["olivia"],
            "projects": ["shop", "mobile"]
        }}),
    )
    .await;
    admin(
        &d,
        "team.save",
        json!({"team": {
            "id": "checkout",
            "name": "Checkout",
            "revision": 0,
            "organization": "acme",
            "members": ["alice"],
            "projects": ["shop"]
        }}),
    )
    .await;
    let ios_team = admin(
        &d,
        "team.save",
        json!({"team": {
            "id": "ios",
            "name": "iOS",
            "revision": 0,
            "organization": "acme",
            "members": ["carol", "group:mobile-eng"],
            "projects": ["mobile"]
        }}),
    )
    .await;
    admin(
        &d,
        "workspace.save",
        json!({"workspace": {
            "id": "ws-shop",
            "name": "Shop Workspace",
            "revision": 0,
            "organization": "acme",
            "projects": ["shop"],
            "members": [
                {"subject": "team:checkout", "project": "shop", "access": "read"}
            ],
            "knowledge": ["shop-attached"]
        }}),
    )
    .await;
    let ws_mobile = admin(
        &d,
        "workspace.save",
        json!({"workspace": {
            "id": "ws-mobile",
            "name": "Mobile Workspace",
            "revision": 0,
            "organization": "acme",
            "projects": ["mobile"],
            "members": [
                {"subject": "team:ios", "project": "mobile", "access": "read"}
            ],
            "knowledge": ["mobile-attached", "mobile-sec"]
        }}),
    )
    .await;

    // Admin sees and retrieves selected project knowledge across projects.
    assert_eq!(
        source_ids(&admin(&d, "knowledge.sources", json!({"project_id": "mobile"})).await),
        vec!["mobile-attached", "mobile-sec", "mobile-unattached"]
    );
    let admin_mobile_get = admin(
        &d,
        "knowledge.get",
        json!({"project_id": "mobile", "source_id": "mobile-unattached", "path": "private.md"}),
    )
    .await;
    assert!(admin_mobile_get["content"]
        .as_str()
        .unwrap()
        .contains("mobile-unattached-token"));

    // Member authorized via live team grant sees attached source and excludes unattached sources.
    let eve = user_with_groups("eve", Role::Viewer, &["mobile-eng"]);
    assert_eq!(
        source_ids(
            &rpc(
                &d,
                &eve,
                "knowledge.sources",
                json!({"project_id": "mobile"})
            )
            .await
            .unwrap()
        ),
        vec!["mobile-attached"]
    );
    let eve_resolve = rpc(
        &d,
        &eve,
        "knowledge.resolve",
        json!({"project_id": "mobile"}),
    )
    .await
    .unwrap();
    assert_eq!(
        eve_resolve["compiled"]["injected_docs"],
        json!(["mobile-attached:handbook.md"])
    );
    let eve_md = eve_resolve["compiled"]["markdown"].as_str().unwrap();
    assert!(eve_md.contains("mobile-attached-token"));
    assert!(!eve_md.contains("mobile-unattached-token"));
    assert!(!eve_md.contains("mobile-group-secret-token"));
    assert!(!eve_md.contains("shop-attached-token"));
    assert!(!eve_resolve["pins"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["source_id"] == "mobile-unattached"));

    let eve_search = rpc(
        &d,
        &eve,
        "knowledge.search",
        json!({"project_id": "mobile", "query": "mobile-attached-token"}),
    )
    .await
    .unwrap();
    assert_eq!(eve_search["hits"].as_array().unwrap().len(), 1);
    assert_eq!(eve_search["hits"][0]["source_id"], "mobile-attached");

    let eve_unattached_search = rpc(
        &d,
        &eve,
        "knowledge.search",
        json!({"project_id": "mobile", "query": "mobile-unattached-token"}),
    )
    .await
    .unwrap();
    assert_eq!(eve_unattached_search["hits"], json!([]));

    assert_eq!(
        rpc(
            &d,
            &eve,
            "knowledge.search",
            json!({
                "project_id": "mobile",
                "source_id": "mobile-unattached",
                "query": "mobile-unattached-token"
            }),
        )
        .await
        .unwrap_err()
        .code,
        ErrorCode::Forbidden
    );
    let eve_get = rpc(
        &d,
        &eve,
        "knowledge.get",
        json!({"project_id": "mobile", "source_id": "mobile-attached", "path": "handbook.md"}),
    )
    .await
    .unwrap();
    assert!(eve_get["content"]
        .as_str()
        .unwrap()
        .contains("mobile-attached-token"));
    assert_eq!(
        rpc(
            &d,
            &eve,
            "knowledge.get",
            json!({"project_id": "mobile", "source_id": "mobile-unattached", "path": "private.md"}),
        )
        .await
        .unwrap_err()
        .code,
        ErrorCode::Forbidden
    );

    // Cross-project requests stay denied while shop member sees only shop's attached source.
    for (method, payload) in [
        ("knowledge.sources", json!({"project_id": "shop"})),
        ("knowledge.resolve", json!({"project_id": "shop"})),
        (
            "knowledge.search",
            json!({"project_id": "shop", "query": "shop-attached-token"}),
        ),
        (
            "knowledge.get",
            json!({"project_id": "shop", "source_id": "shop-attached", "path": "guide.md"}),
        ),
    ] {
        assert_eq!(
            rpc(&d, &eve, method, payload).await.unwrap_err().code,
            ErrorCode::Forbidden,
            "eve must not reach shop via {method}"
        );
    }

    let alice = user("alice", Role::Viewer);
    assert_eq!(
        source_ids(
            &rpc(
                &d,
                &alice,
                "knowledge.sources",
                json!({"project_id": "shop"})
            )
            .await
            .unwrap()
        ),
        vec!["shop-attached"]
    );
    let alice_get = rpc(
        &d,
        &alice,
        "knowledge.get",
        json!({"project_id": "shop", "source_id": "shop-attached", "path": "guide.md"}),
    )
    .await
    .unwrap();
    assert!(alice_get["content"]
        .as_str()
        .unwrap()
        .contains("shop-attached-token"));
    assert_eq!(
        rpc(
            &d,
            &alice,
            "knowledge.sources",
            json!({"project_id": "mobile"})
        )
        .await
        .unwrap_err()
        .code,
        ErrorCode::Forbidden
    );

    // Remote client-supplied actor_groups never grant access to restricted sources or teams.
    let spoofed_resolve = rpc(
        &d,
        &eve,
        "knowledge.resolve",
        json!({"project_id": "mobile", "actor_groups": ["sec-ops"]}),
    )
    .await
    .unwrap();
    assert_eq!(
        spoofed_resolve["compiled"]["injected_docs"],
        json!(["mobile-attached:handbook.md"])
    );
    assert!(!spoofed_resolve["compiled"]["markdown"]
        .as_str()
        .unwrap()
        .contains("mobile-group-secret-token"));
    let spoofed_search = rpc(
        &d,
        &eve,
        "knowledge.search",
        json!({
            "project_id": "mobile",
            "query": "mobile-group-secret-token",
            "actor_groups": ["sec-ops"]
        }),
    )
    .await
    .unwrap();
    assert_eq!(spoofed_search["hits"], json!([]));
    assert_eq!(
        rpc(
            &d,
            &eve,
            "knowledge.get",
            json!({
                "project_id": "mobile",
                "source_id": "mobile-sec",
                "path": "ops.md",
                "actor_groups": ["sec-ops"]
            }),
        )
        .await
        .unwrap_err()
        .code,
        ErrorCode::Forbidden
    );

    let mallory = user("mallory", Role::Viewer);
    for (method, payload) in [
        (
            "knowledge.resolve",
            json!({"project_id": "mobile", "actor_groups": ["mobile-eng"]}),
        ),
        (
            "knowledge.search",
            json!({
                "project_id": "mobile",
                "query": "mobile-attached-token",
                "actor_groups": ["mobile-eng"]
            }),
        ),
        (
            "knowledge.get",
            json!({
                "project_id": "mobile",
                "source_id": "mobile-attached",
                "path": "handbook.md",
                "actor_groups": ["mobile-eng"]
            }),
        ),
    ] {
        assert_eq!(
            rpc(&d, &mallory, method, payload).await.unwrap_err().code,
            ErrorCode::Forbidden,
            "spoofed remote actor_groups must not grant team access via {method}"
        );
    }

    let sec_eve = user_with_groups("eve", Role::Viewer, &["mobile-eng", "sec-ops"]);
    assert_eq!(
        source_ids(
            &rpc(
                &d,
                &sec_eve,
                "knowledge.sources",
                json!({"project_id": "mobile"})
            )
            .await
            .unwrap()
        ),
        vec!["mobile-attached", "mobile-sec"]
    );
    let sec_get = rpc(
        &d,
        &sec_eve,
        "knowledge.get",
        json!({"project_id": "mobile", "source_id": "mobile-sec", "path": "ops.md"}),
    )
    .await
    .unwrap();
    assert!(sec_get["content"]
        .as_str()
        .unwrap()
        .contains("mobile-group-secret-token"));

    // Removing team membership cuts access immediately across all knowledge RPCs.
    let mut updated_ios = ios_team.clone();
    updated_ios["members"] = json!(["carol"]);
    admin(&d, "team.save", json!({"team": updated_ios})).await;

    for (method, payload) in [
        ("knowledge.sources", json!({"project_id": "mobile"})),
        ("knowledge.resolve", json!({"project_id": "mobile"})),
        (
            "knowledge.search",
            json!({"project_id": "mobile", "query": "mobile-attached-token"}),
        ),
        (
            "knowledge.get",
            json!({"project_id": "mobile", "source_id": "mobile-attached", "path": "handbook.md"}),
        ),
    ] {
        assert_eq!(
            rpc(&d, &eve, method, payload).await.unwrap_err().code,
            ErrorCode::Forbidden,
            "removed member must lose access via {method}"
        );
    }

    // Remaining team member keeps access until the workspace detaches the source.
    let carol = user("carol", Role::Viewer);
    assert_eq!(
        source_ids(
            &rpc(
                &d,
                &carol,
                "knowledge.sources",
                json!({"project_id": "mobile"})
            )
            .await
            .unwrap()
        ),
        vec!["mobile-attached"]
    );
    let mut detached_ws = ws_mobile.clone();
    detached_ws["knowledge"] = json!([]);
    admin(&d, "workspace.save", json!({"workspace": detached_ws})).await;

    assert_eq!(
        source_ids(
            &rpc(
                &d,
                &carol,
                "knowledge.sources",
                json!({"project_id": "mobile"})
            )
            .await
            .unwrap()
        ),
        Vec::<String>::new()
    );
    assert_eq!(
        rpc(
            &d,
            &carol,
            "knowledge.resolve",
            json!({"project_id": "mobile"})
        )
        .await
        .unwrap()["compiled"]["injected_docs"],
        json!([])
    );
    assert_eq!(
        rpc(
            &d,
            &carol,
            "knowledge.search",
            json!({"project_id": "mobile", "query": "mobile-attached-token"}),
        )
        .await
        .unwrap()["hits"],
        json!([])
    );
    assert_eq!(
        rpc(
            &d,
            &carol,
            "knowledge.get",
            json!({"project_id": "mobile", "source_id": "mobile-attached", "path": "handbook.md"}),
        )
        .await
        .unwrap_err()
        .code,
        ErrorCode::Forbidden
    );
}

fn protected(id: &str, role: Role) -> AuthContext {
    let mut auth = AuthContext::local_admin(id.into());
    auth.role = role;
    auth
}

async fn shared(d: &Dispatcher, auth: &AuthContext, owner: &Value) -> Value {
    rpc(d, auth, "settings.get", json!({"owner": owner}))
        .await
        .unwrap()
}

async fn save_shared(
    d: &Dispatcher,
    auth: &AuthContext,
    current: &Value,
    source: &str,
) -> Result<Value, ProtocolError> {
    rpc(
        d,
        auth,
        "settings.save",
        json!({
            "owner":current["owner"], "expected":current["revision"], "source":source
        }),
    )
    .await
}

/// An owner preference advances the stream without activating workspace restrictions.
/// Reached by: `crates/server/src/dispatch/defaults.rs`, `crates/server/src/dispatch/workspaces.rs`, `crates/server/src/dispatch/organizations.rs`, `crates/store/src/backend.rs`
#[tokio::test]
async fn shared_defaults_survive_restart_without_changing_project_access() {
    let (tmp, d) = fixture().await;
    let manager = protected("operator", Role::Admin);
    let viewer = user("alice", Role::Viewer);
    let visible = rpc(&d, &viewer, "project.list", json!({})).await.unwrap();
    let personal = json!({"kind":"personal"});
    let server = json!({"kind":"server"});
    let current = shared(&d, &manager, &personal).await;
    let draft = rpc(
        &d,
        &manager,
        "settings.edit",
        json!({
            "owner":personal,"source":"","edits":[
                {"op":"set","path":["agent_profiles","auditor"],"value":{"provider":"codex"}},
                {"op":"set","path":["assignments","reviewer"],"value":"auditor"},
                {"op":"set","path":["merge_queue","max_repairs"],"value":5}
            ]
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        draft["catalog"]["assignments"]["reviewer"]["agent_profile"],
        "auditor"
    );
    assert_eq!(shared(&d, &manager, &personal).await["source"], "");
    let source = draft["source"].as_str().unwrap();
    save_shared(&d, &manager, &current, source).await.unwrap();
    assert_eq!(
        save_shared(&d, &manager, &current, "")
            .await
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
    assert_eq!(admin(&d, "workspace.enabled", json!({})).await, false);
    assert_eq!(
        rpc(&d, &viewer, "project.list", json!({})).await.unwrap(),
        visible
    );
    drop(d);

    let d = open(&tmp);
    assert_eq!(shared(&d, &manager, &personal).await["source"], source);
    assert_eq!(admin(&d, "workspace.enabled", json!({})).await, false);
    d.set_remote_mode(true);
    assert_eq!(shared(&d, &manager, &server).await["source"], "");
    assert_eq!(
        rpc(&d, &manager, "settings.get", json!({"owner":personal}))
            .await
            .unwrap_err()
            .code,
        ErrorCode::Forbidden
    );
    let blank = shared(&d, &manager, &server).await;
    save_shared(&d, &manager, &blank, "forge: {poll: 30s}")
        .await
        .unwrap();
    let org = admin(
        &d,
        "organization.save",
        json!({"organization":{
            "id":"acme","name":"Acme","projects":["shop"]
        }}),
    )
    .await;
    assert_eq!(org["revision"], 1);
    assert_eq!(admin(&d, "workspace.enabled", json!({})).await, true);
    assert_eq!(
        shared(&d, &manager, &server).await["source"],
        "forge: {poll: 30s}"
    );
    d.set_remote_mode(false);
    assert_eq!(shared(&d, &manager, &personal).await["source"], source);
}

/// The draft, final review and current membership must describe the same owner.
/// Reached by: `crates/server/src/dispatch/defaults.rs`, `crates/server/src/dispatch/organizations.rs`, `crates/protocol/src/settings.rs`, `crates/domain/src/settings/shared.rs`
#[tokio::test]
async fn shared_settings_are_scoped_to_one_owner_and_review() {
    let (_tmp, d) = fixture().await;
    let org = json!({"id":"north","name":"North","owners":["nora"],"projects":["shop","mobile"]});
    let created = admin(&d, "organization.save", json!({"organization":org})).await;
    admin(
        &d,
        "organization.save",
        json!({"organization":{
            "id":"south","name":"South","owners":["sue"],"projects":["vault"]
        }}),
    )
    .await;
    let north = json!({"kind":"organization","id":"north"});
    let nora = protected("nora", Role::Viewer);
    let directory = rpc(&d, &nora, "settings.list", json!({})).await.unwrap();
    assert_eq!(directory["items"].as_array().unwrap().len(), 1);
    assert_eq!(directory["items"][0]["owner"], north);
    assert_eq!(directory["items"][0]["can_manage"], true);
    let view = shared(&d, &nora, &north).await;
    assert_eq!(view["projects"], json!(["mobile", "shop"]));
    let source = "agent_profiles: {audit: {provider: codex}}\nassignments: {reviewer: audit}\nside_chat: {enabled: true}\n";
    save_shared(&d, &nora, &view, source).await.unwrap();
    let view = shared(&d, &nora, &north).await;
    let mut scoped = protected("nora", Role::Admin);
    scoped.project = Some("shop".into());
    for denied in [
        scoped,
        protected("sue", Role::Viewer),
        user("nora", Role::Admin),
    ] {
        for (method, params) in [
            ("settings.get", json!({"owner":north})),
            (
                "settings.edit",
                json!({"owner":north,"source":"","edits":[]}),
            ),
            (
                "settings.save",
                json!({"owner":north,"source":"","expected":view["revision"]}),
            ),
        ] {
            assert_eq!(
                rpc(&d, &denied, method, params).await.unwrap_err().code,
                ErrorCode::Forbidden
            );
        }
    }
    assert_eq!(
        shared(
            &d,
            &protected("sue", Role::Viewer),
            &json!({"kind":"organization","id":"south"})
        )
        .await["source"],
        ""
    );
    for bad in [
        "providers: {danger: {program: shell}}",
        "forge: {connector: git}",
        "assignments: {reviewer: gone}",
        "side_chat: {tokens_per_day: 2M}",
    ] {
        assert_eq!(
            save_shared(&d, &nora, &view, bad).await.unwrap_err().code,
            ErrorCode::Invalid
        );
    }
    let sue = protected("sue", Role::Viewer);
    let south = json!({"kind":"organization","id":"south"});
    let other = shared(&d, &sue, &south).await;
    save_shared(&d, &sue, &other, "forge: {poll: 45s}")
        .await
        .unwrap();
    assert_eq!(shared(&d, &nora, &north).await, view);
    let mut revised = created;
    revised["projects"] = json!(["shop"]);
    let changed = admin(&d, "organization.save", json!({"organization":revised})).await;
    assert_eq!(
        save_shared(&d, &nora, &view, "").await.unwrap_err().code,
        ErrorCode::Conflict
    );
    let current = shared(&d, &nora, &north).await;
    assert_eq!(current["projects"], json!(["shop"]));
    assert_eq!(current["source"], source);
    admin(
        &d,
        "organization.remove",
        json!({"id":"north","revision":changed["revision"]}),
    )
    .await;
    admin(&d, "organization.save", json!({"organization":org})).await;
    assert_eq!(shared(&d, &nora, &north).await["source"], "");
    assert_eq!(
        save_shared(&d, &nora, &current, source)
            .await
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
}

/// Adding from a stale project list cannot redirect an existing name to a different checkout.
/// Reached by: `crates/server/src/dispatch.rs`, `crates/protocol/src/methods.rs`, `web/src/components/AddProjectForm.tsx`
#[tokio::test]
async fn interactive_project_registration_never_overwrites_another_checkout() {
    let (tmp, d) = fixture().await;
    let manager = protected("operator", Role::Admin);
    let original = admin(&d, "project.list", json!({})).await;
    let rejected =
        |name: &str, path: &std::path::Path| json!({"name":name,"path":path,"create_only":true});
    let err = rpc(
        &d,
        &manager,
        "project.add",
        rejected("shop", &tmp.path().join("mobile")),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);
    assert_eq!(err.rule.as_deref(), Some("project_exists"));
    for (name, path) in [
        ("other", std::path::PathBuf::from(".")),
        ("other", tmp.path().join("absent")),
        ("bad=name", tmp.path().to_path_buf()),
    ] {
        assert_eq!(
            rpc(&d, &manager, "project.add", rejected(name, &path))
                .await
                .unwrap_err()
                .code,
            ErrorCode::Invalid
        );
    }
    assert_eq!(admin(&d, "project.list", json!({})).await, original);
    let personal = json!({"kind":"personal"});
    let before = shared(&d, &manager, &personal).await;
    admin(
        &d,
        "project.add",
        rejected("billing-alias", &tmp.path().join("billing")),
    )
    .await;
    assert_eq!(
        save_shared(&d, &manager, &before, "")
            .await
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
}

/// A local transport alone does not make organization work personal. Names in
/// the chooser must be the ones a start can actually resolve for the project.
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine/config_layers.rs`, `crates/engine/src/workflows.rs`
#[tokio::test]
async fn a_project_workflow_menu_only_offers_its_eligible_layers() {
    let (tmp, d) = fixture().await;
    let manager = protected("operator", Role::Admin);
    let directory = tmp.path().join("person/workflows");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::copy(
        tmp.path().join("shop/.yunta/workflows/review.yaml"),
        directory.join("mine.yaml"),
    )
    .unwrap();
    let offers_mine = |items: &Value| items.to_string().contains("mine");
    let list = |project| rpc(&d, &manager, "workflow.list", json!({"project":project}));
    assert!(offers_mine(&list("shop").await.unwrap()));
    admin(
        &d,
        "organization.save",
        json!({"organization":{"id":"acme","name":"Acme","projects":["shop"]}}),
    )
    .await;
    let shared = list("shop").await.unwrap();
    assert!(shared.to_string().contains("review"));
    assert!(!offers_mine(&shared));
    assert!(offers_mine(&list("mobile").await.unwrap()));
    let check = rpc(
        &d,
        &manager,
        "workflow.check",
        json!({"project":"shop","name":"mine"}),
    )
    .await;
    assert!(check.is_err() || check.unwrap()["ok"] == false);
    d.set_remote_mode(true);
    assert!(!offers_mine(&list("mobile").await.unwrap()));
    for (method, params) in [
        ("config.get", json!({"scope":"person"})),
        ("config.edit", json!({"scope":"person","source":""})),
        (
            "config.check",
            json!({"scope":"person","source":"version: 1"}),
        ),
        (
            "config.save",
            json!({"scope":"person","source":"version: 1","expected":{"kind":"absent"}}),
        ),
    ] {
        assert_eq!(
            rpc(&d, &manager, method, params).await.unwrap_err().code,
            ErrorCode::Forbidden,
            "{method}"
        );
    }
    assert!(!tmp.path().join("person/config.yaml").exists());
}
