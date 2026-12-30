//! Some hosts start with authorized repositories and no delivery choice.
//! Construct that persisted state directly, before the leader loads it.

use super::delivery_settings::{
    change, choose, choose_personal, enable, operator, providers, settings,
};
use super::*;

fn existing_links(d: &Dispatcher, registry: &Registry) {
    let mut body = serde_json::to_value(registry).unwrap();
    body.as_object_mut().unwrap().remove("delivery");
    for entry in body["entries"].as_object_mut().unwrap().values_mut() {
        let fields = entry.as_object_mut().unwrap();
        fields.remove("projects");
        fields.remove("personal_projects");
        fields.remove("server_projects");
    }
    persist(d, registry, body);
}

fn persist(d: &Dispatcher, registry: &Registry, body: Value) {
    let leader = d.cluster_status();
    assert!(d
        .connectors
        .store
        .append_leader_workspace_event(
            records::STREAM,
            registry.revision() + 1,
            &body.to_string(),
            &leader.leader_id,
            leader.leader_term.unwrap(),
        )
        .unwrap());
}

/// A leader cannot infer permission from existing incoming links.
/// Reached by: `crates/server/src/connectors/records.rs`, `crates/server/src/connectors/supervision.rs`, `crates/server/src/connectors/selection.rs`
#[tokio::test]
async fn startup_never_selects_a_provider_from_an_existing_link() {
    let (_tmp, d) = installed(Installation).await;
    checkout(d.engine().project_root(), "org/alpha");
    create_entry(&d, FIRST, None).await;
    existing_links(&d, &d.connectors.registry().unwrap());
    assert_eq!(default_delivery(&d).source, DeliverySource::Unset);
    let revision = d.connectors.registry().unwrap().revision();
    d.connectors.reconcile_all(&d, now_ms()).await.unwrap();
    let selected = default_delivery(&d);
    assert_eq!(selected.source, DeliverySource::Unset);
    assert!(selected.provider.is_none());
    assert_eq!(d.connectors.registry().unwrap().revision(), revision);
    program(&d).stop_all().await;
}

/// A host cannot tell whether a choice and grant without an owner belong to
/// the server or the local operator. Each must explicitly confirm both decisions.
/// Reached by: `crates/server/src/connectors/records.rs`, `crates/server/src/connectors/selection.rs`, `crates/server/src/dispatch/delivery.rs`
#[tokio::test]
async fn unscoped_stored_consent_never_belongs_to_either_host_mode() {
    let (_tmp, d) = installed(Installation).await;
    checkout(d.engine().project_root(), "org/alpha");
    let account = create_entry(&d, FIRST, None).await;
    choose_personal(&d).await;
    enable(&d, "default", FIRST).await;
    let registry = d.connectors.registry().unwrap();
    let mut body = serde_json::to_value(&registry).unwrap();
    let choice = body["delivery"]["personal"].take();
    body["delivery"] = json!({"standalone":choice,"organizations":{}});
    let entry = body["entries"][FIRST].as_object_mut().unwrap();
    let grant = entry.remove("personal_projects").unwrap();
    entry.insert("projects".into(), grant);
    persist(&d, &registry, body);
    for remote in [false, true] {
        d.set_remote_mode(remote);
        let owner = SettingsOwner::standalone(remote);
        assert_eq!(
            providers(&d, &operator(), owner.clone()).await["source"],
            "unset"
        );
        choose(&d, &operator(), owner, &account.provider).await;
        let delivery = settings(&d, &operator(), "default").await;
        assert_eq!(delivery["connection"]["kind"], "available");
        assert_eq!(delivery["editor"]["project"]["granted"], false);
    }
}

/// The owner must choose between matching providers before naming an account.
/// Reached by: `crates/server/src/connectors/selection.rs`, `crates/server/src/connectors/records.rs`
#[tokio::test]
async fn a_second_matching_provider_requires_a_separate_owner_choice() {
    let (tmp, d) = installed(Installation).await;
    checkout(d.engine().project_root(), "org/alpha");
    let first = create_entry(&d, FIRST, None).await;
    let other = d
        .connectors
        .programs
        .keys()
        .find(|id| **id != first.provider)
        .unwrap()
        .clone();
    drop(d);
    // Give a second fixture program the same repository capability.
    let d = open_with(tmp.path(), |service| {
        let original = &service.program(&first.provider).unwrap().manifest;
        let mut copy: Manifest =
            serde_json::from_value(serde_json::to_value(original).unwrap()).unwrap();
        copy.description.name = other.clone();
        copy.description.title = "Another provider".into();
        service.programs.get_mut(&other).unwrap().manifest = copy;
    });
    d.connectors
        .install(
            ConnectorChange {
                name: other.clone(),
                revision: 0,
            },
            false,
        )
        .await
        .unwrap();
    let mut second = first.clone();
    second.provider = other.clone();
    second.id = name(SECOND);
    second.policy.routes.remove("alpha");
    let mut book = d.connectors.registry().unwrap();
    book.entries.insert(second.id.clone(), second);
    existing_links(&d, &book);
    let admin = operator();
    let undecided = providers(&d, &admin, SettingsOwner::Personal {}).await;
    assert_eq!(undecided["choices"].as_array().unwrap().len(), 2);
    for expected in [&other, &first.provider] {
        assert!(undecided["choices"]
            .as_array()
            .unwrap()
            .iter()
            .any(|choice| choice["name"] == expected.as_str()));
    }
    let view = settings(&d, &admin, "default").await;
    assert!(view["editor"]["project"].get("provider").is_none());
    assert!(view["editor"]["project"]["accounts"]
        .as_array()
        .unwrap()
        .is_empty());
    assert!(change(
        &d,
        &admin,
        &view,
        json!({"kind":"enable_project","connection":FIRST})
    )
    .await
    .is_err());
    let select = async |provider: &BridgeName| {
        choose(&d, &admin, SettingsOwner::Personal {}, provider).await;
    };
    select(&first.provider).await;
    let selected = settings(&d, &admin, "default").await;
    assert_eq!(
        selected["editor"]["project"]["accounts"],
        json!([{"connection":FIRST,"account":"Acme"}])
    );
    assert_eq!(
        change(
            &d,
            &admin,
            &selected,
            json!({"kind":"enable_project","connection":SECOND})
        )
        .await
        .unwrap_err()
        .code,
        ErrorCode::Forbidden
    );
    enable(&d, "default", FIRST).await;
    let before_switch = settings(&d, &admin, "default").await;
    select(&other).await;
    assert_eq!(
        change(
            &d,
            &admin,
            &before_switch,
            json!({"kind":"disable_project"})
        )
        .await
        .unwrap_err()
        .code,
        ErrorCode::Conflict
    );
    assert_eq!(default_delivery(&d).link, DeliveryLink::Available);
    enable(&d, "default", SECOND).await;
    select(&first.provider).await;
    assert!(matches!(
        default_delivery(&d).link,
        DeliveryLink::Connected { .. }
    ));
    let current = settings(&d, &admin, "default").await;
    change(&d, &admin, &current, json!({"kind":"disable_project"}))
        .await
        .unwrap();
    assert_eq!(default_delivery(&d).link, DeliveryLink::Available);
    select(&other).await;
    assert_eq!(default_delivery(&d).link, DeliveryLink::Available);
    assert!(!default_delivery(&d).project.granted);
}

/// Older discovery data can route incoming work. Only a matching Git host
/// makes a source eligible for publication or unattended follow-up.
/// Reached by: `crates/server/src/connectors/runtime.rs`, `crates/server/src/connectors/selection.rs`, `crates/server/src/dispatch/connectors.rs`
#[tokio::test]
async fn intake_does_not_need_a_repository_host_but_delivery_does() {
    let (_tmp, d) = installed(Installation).await;
    checkout(d.engine().project_root(), "org/alpha");
    let omit = program(&d).root.join("omit-host");
    fs::write(&omit, []).unwrap();
    let link = create_entry(&d, FIRST, None).await;
    assert!(d.connectors.routing(&link.id).unwrap().is_some());
    let initial = default_delivery(&d);
    assert_eq!(
        providers(&d, &operator(), SettingsOwner::Personal {}).await["choices"],
        json!([])
    );
    assert_eq!(initial.source, DeliverySource::Unset);

    let refresh = async |revision| {
        call(
            &d,
            &AuthContext::local_admin("operator".into()),
            "connector.control",
            json!({"connection":FIRST,"revision":revision,"action":"refresh"}),
        )
        .await
        .unwrap();
    };
    fs::remove_file(&omit).unwrap();
    refresh(1).await;
    let restored = default_delivery(&d);
    assert_eq!(restored.source, DeliverySource::Unset);
    assert_eq!(restored.link, DeliveryLink::Unlinked);
    choose_personal(&d).await;
    assert_eq!(default_delivery(&d).link, DeliveryLink::Available);
    enable(&d, "default", FIRST).await;
    assert!(matches!(
        default_delivery(&d).link,
        DeliveryLink::Connected { .. }
    ));
    fs::write(&omit, []).unwrap();
    refresh(3).await;
    let missing = default_delivery(&d);
    assert_eq!(missing.provider, Some(link.provider));
    assert_eq!(missing.link, DeliveryLink::Unlinked);
    assert!(d.connectors.routing(&link.id).unwrap().is_some());

    // With only the PR grant left, discovery controls whether this source can send notices.
    call(
        &d,
        &operator(),
        "connector.configure",
        json!({"connection":FIRST,"revision":4,"routes":{}}),
    )
    .await
    .unwrap();
    let live = async || {
        let book = d.connectors.registry().unwrap();
        program(&d).listeners(book.get(&link.id).unwrap()).await.0
    };
    assert!(live().await.is_empty());
    fs::remove_file(&omit).unwrap();
    refresh(5).await;
    let listeners = live().await;
    assert_eq!(listeners.len(), 1);
    assert!(listeners[0].running);
    fs::write(&omit, []).unwrap();
    refresh(6).await;
    assert!(live().await.is_empty());
}
