//! Two organizations share the same installed program. Each action passes through the
//! dispatcher so the tests exercise role caps, live directory membership and policy.

use super::*;
use yunta_domain::policy::OrgPolicy;

fn person(id: &str) -> AuthContext {
    AuthContext {
        transport: Transport::Protected,
        ..AuthContext::remote_principal(id.into(), Role::Viewer, None)
    }
}

async fn owners(d: &Dispatcher) {
    for (id, owner) in [("north", "nora"), ("south", "sam")] {
        call(
            d,
            &AuthContext::local_admin("operator".into()),
            "organization.save",
            json!({"organization":{"id":id,"name":id,"revision":0,"owners":[owner],"projects":[]}}),
        )
        .await
        .unwrap();
    }
}

pub(super) fn policy(d: &Dispatcher, connectors: ConnectorLimits) {
    d.policy()
        .save_policy(
            OrgPolicy {
                connectors,
                ..Default::default()
            },
            jiff::Timestamp::now().as_millisecond(),
            None,
            false,
        )
        .unwrap();
}

fn action(id: &str, revision: u64, action: &str) -> Value {
    json!({"connection":id,"revision":revision,"action":action})
}

fn access(revision: u64) -> Value {
    json!({"connection":FIRST,"revision":revision,"access":{
        "editors":["editor"],"approvers":["reviewer"],"rotators":["rotator"],"managers":["manager"], "users":[]
    }})
}

/// Reached by: `crates/server/src/dispatch/connector_access.rs`, `crates/server/src/dispatch/organizations.rs`
#[tokio::test]
async fn an_organization_controls_its_own_connections_without_installing_host_programs() {
    let (_tmp, d) = installed(ServiceAccount).await;
    owners(&d).await;
    let provider = program(&d).name();
    let available = d
        .connectors
        .programs
        .keys()
        .find(|name| *name != provider)
        .unwrap();
    create_entry(&d, FIRST, Some("north")).await;
    create_entry(&d, SECOND, Some("south")).await;
    let nora = person("nora");
    let other = person("sam");
    let admin = AuthContext::local_admin("operator".into());
    let selected = call(&d, &nora, "connector.list", json!({})).await.unwrap();
    assert_eq!(selected["organization"], "north");
    assert_eq!(selected["can_manage"], true);
    assert_eq!(selected["can_install"], false);
    assert!(selected.to_string().contains(FIRST));
    assert!(!selected.to_string().contains(SECOND));
    assert!(
        call(&d, &nora, "connector.list", json!({"organization":"south"}))
            .await
            .is_err()
    );
    assert!(
        call(&d, &nora, "connector.control", action(SECOND, 1, "suspend"))
            .await
            .is_err()
    );
    assert!(call(&d, &other, "connector.access", access(1))
        .await
        .is_err());
    assert!(call(
        &d,
        &nora,
        "connector.install",
        json!({"name":available,"revision":0})
    )
    .await
    .is_err());
    assert!(call(
        &d,
        &admin,
        "organization.remove",
        json!({"id":"north","revision":1})
    )
    .await
    .is_err());
    let mut unknown_team = access(1);
    unknown_team["access"]["editors"] = json!(["team:missing"]);
    assert!(call(&d, &nora, "connector.access", unknown_team)
        .await
        .is_err());
    call(&d, &nora, "connector.access", access(1))
        .await
        .unwrap();
    let editor = person("editor");
    let list = call(&d, &editor, "connector.list", json!({}))
        .await
        .unwrap();
    let account = &list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["description"]["name"] == provider.as_str())
        .unwrap()["connections"][0];
    assert_eq!(account["permissions"]["edit_routes"], true);
    assert!(account.get("access").is_none());
    assert!(!list.to_string().contains("synthetic-secret"));
    assert!(
        call(&d, &editor, "connector.control", action(FIRST, 2, "revoke"))
            .await
            .is_err()
    );
    assert!(call(&d, &editor, "connector.access", access(2))
        .await
        .is_err());
    assert!(call(
        &d,
        &person("rotator"),
        "connector.control",
        action(FIRST, 2, "suspend")
    )
    .await
    .is_err());
    let preferences = json!({"connection":FIRST,"revision":2,"options":{}});
    let links = json!({"connection":FIRST,"revision":2,"routes":{}});
    let manager = person("manager");
    assert!(
        call(&d, &editor, "connector.configure", preferences.clone())
            .await
            .is_err()
    );
    assert!(call(&d, &manager, "connector.configure", links.clone())
        .await
        .is_err());
    call(&d, &manager, "connector.configure", preferences)
        .await
        .unwrap();
    call(&d, &editor, "connector.configure", links)
        .await
        .unwrap();
    assert!(
        call(&d, &nora, "connector.control", action(FIRST, 2, "suspend"))
            .await
            .is_err()
    );
    call(
        &d,
        &person("manager"),
        "connector.control",
        action(FIRST, 3, "suspend"),
    )
    .await
    .unwrap();
    call(
        &d,
        &other,
        "connector.control",
        action(SECOND, 1, "suspend"),
    )
    .await
    .unwrap();
}

/// Reached by: `crates/server/src/connectors/authorization.rs`, `crates/server/src/dispatch/connector_access.rs`, `crates/server/src/dispatch/organizations.rs`
#[tokio::test]
async fn a_shared_registration_stays_with_its_organization_and_checks_the_owner_again_at_consent() {
    let (_tmp, d) = installed(AuthorizationCode).await;
    owners(&d).await;
    d.set_public_base_url("https://team.invalid".into());
    let registered = create_entry(&d, FIRST, Some("north")).await;
    let request = |organization: &str| {
        json!({
            "name": registered.provider,
            "organization": organization,
            "registration": registered.id,
            "revision": 1,
            "credentials": {}
        })
    };
    let denied = call(&d, &person("sam"), "connector.authorize", request("south"))
        .await
        .unwrap_err();
    assert_eq!(denied.rule.as_deref(), Some("workspace_access"));
    let owner = person("nora");
    let consent = call(&d, &owner, "connector.authorize", request("north"))
        .await
        .unwrap();
    let (complete, state) = rotation::pending(&program(&d).manifest, consent);
    assert!(d.connectors.consent_callback(&rotation::callback(&state)));
    let change = json!({"organization":{
        "id":"north","name":"north","revision":1,"owners":["new-owner"],"projects":[]
    }});
    call(
        &d,
        &AuthContext::local_admin("operator".into()),
        "organization.save",
        change,
    )
    .await
    .unwrap();
    let denied = call(&d, &owner, "connector.complete", complete)
        .await
        .unwrap_err();
    assert_eq!(denied.rule.as_deref(), Some("workspace_access"));
    assert!(!program(&d).root.join("calls").exists());
}

/// New access takes effect only after an existing reviewer signs off.
/// Reached by: `crates/server/src/dispatch/connectors.rs`, `crates/domain/src/policy.rs`
#[tokio::test]
async fn a_proposed_reviewer_cannot_approve_their_own_elevation() {
    let (_tmp, d) = installed(ServiceAccount).await;
    let owner = AuthContext::local_admin("owner".into());
    let other = AuthContext::local_admin("other".into());
    create_entry(&d, FIRST, None).await;
    policy(
        &d,
        ConnectorLimits {
            require_approval: true,
            ..Default::default()
        },
    );
    assert!(d.connectors.routing(&name(FIRST)).is_err());
    call(&d, &owner, "connector.access", access(1))
        .await
        .unwrap();
    let approve = action(FIRST, 2, "approve");
    assert!(call(&d, &owner, "connector.control", approve.clone())
        .await
        .is_err());
    assert!(call(
        &d,
        &person("reviewer"),
        "connector.control",
        approve.clone()
    )
    .await
    .is_err());
    assert!(call(
        &d,
        &person("manager"),
        "connector.control",
        action(FIRST, 2, "revoke")
    )
    .await
    .is_err());
    call(&d, &other, "connector.control", approve)
        .await
        .unwrap();
    assert_eq!(
        d.connectors.routing(&name(FIRST)).unwrap().unwrap().users,
        Some(BTreeSet::new())
    );
    call(
        &d,
        &person("editor"),
        "connector.configure",
        json!({"connection":FIRST,"revision":3,"routes":{}}),
    )
    .await
    .unwrap();
    assert!(d.connectors.routing(&name(FIRST)).is_err());
    call(
        &d,
        &person("reviewer"),
        "connector.control",
        action(FIRST, 4, "reject"),
    )
    .await
    .unwrap();
    let book = d.connectors.registry().unwrap();
    assert!(book.get(&name(FIRST)).unwrap().status == Status::Suspended);
}

/// Reached by: `crates/server/src/connectors/records.rs`, `crates/server/src/connectors/lifecycle.rs`
#[tokio::test]
async fn a_new_approval_rule_pauses_existing_connections_until_a_second_person_approves() {
    let (_tmp, d) = installed(ServiceAccount).await;
    let owner = AuthContext::local_admin("owner".into());
    let other = AuthContext::local_admin("other".into());
    create_entry(&d, FIRST, None).await;
    assert!(d.connectors.routing(&name(FIRST)).is_ok());
    policy(
        &d,
        ConnectorLimits {
            require_approval: true,
            ..Default::default()
        },
    );
    assert!(d.connectors.routing(&name(FIRST)).is_err());
    call(&d, &owner, "connector.control", action(FIRST, 1, "resume"))
        .await
        .unwrap();
    assert!(
        call(&d, &owner, "connector.control", action(FIRST, 2, "approve"))
            .await
            .is_err()
    );
    call(&d, &other, "connector.control", action(FIRST, 2, "approve"))
        .await
        .unwrap();
    assert!(d.connectors.routing(&name(FIRST)).is_ok());
    policy(
        &d,
        ConnectorLimits {
            forbid_all_projects: true,
            ..Default::default()
        },
    );
    assert!(d.connectors.routing(&name(FIRST)).is_err());
    policy(
        &d,
        ConnectorLimits {
            providers_allow: vec!["another-provider".into()],
            ..Default::default()
        },
    );
    assert!(d.connectors.routing(&name(FIRST)).is_err());
    policy(
        &d,
        ConnectorLimits {
            stores_allow: vec!["vault".into()],
            ..Default::default()
        },
    );
    assert!(d.connectors.routing(&name(FIRST)).is_err());
    policy(
        &d,
        ConnectorLimits {
            stores_allow: vec!["secret_service".into()],
            ..Default::default()
        },
    );
    assert!(d.connectors.routing(&name(FIRST)).is_ok());
    policy(
        &d,
        ConnectorLimits {
            max_credential_age_days: Some(0),
            ..Default::default()
        },
    );
    assert!(d.connectors.routing(&name(FIRST)).is_err());
}
