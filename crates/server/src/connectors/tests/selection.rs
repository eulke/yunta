//! Some hosts start with authorized repositories and no delivery choice.
//! Construct that persisted state directly, before the leader loads it.

use super::*;

fn existing_links(d: &Dispatcher, registry: &Registry) {
    let mut body = serde_json::to_value(registry).unwrap();
    body.as_object_mut().unwrap().remove("delivery");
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

/// A leader that has no edits to make still records the initial decision once.
/// Reached by: `crates/server/src/connectors/records.rs`, `crates/server/src/connectors/supervision.rs`, `crates/server/src/connectors/selection.rs`
#[tokio::test]
async fn an_existing_unambiguous_link_is_selected_once_on_startup() {
    let (_tmp, d) = installed(Installation).await;
    checkout(d.engine().project_root(), "org/alpha");
    let first = create_entry(&d, FIRST, None).await;
    existing_links(&d, &d.connectors.registry().unwrap());
    assert_eq!(default_delivery(&d).source, DeliverySource::Unset);
    d.connectors.reconcile_all(&d, now_ms()).await.unwrap();
    let selected = default_delivery(&d);
    assert_eq!(selected.source, DeliverySource::Automatic);
    assert_eq!(selected.provider, Some(first.provider));
    let revision = d.connectors.registry().unwrap().revision();
    d.connectors.reconcile_all(&d, now_ms()).await.unwrap();
    assert_eq!(d.connectors.registry().unwrap().revision(), revision);
    program(&d).stop_all().await;
}

/// Ambiguity is owner-wide, even if only one provider covers this repository.
/// Reached by: `crates/server/src/connectors/selection.rs`, `crates/server/src/connectors/records.rs`
#[tokio::test]
async fn a_second_provider_needs_a_choice_even_for_disjoint_repositories() {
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
    // Give a second fixture program the same repository capability. Its
    // grant covers beta exclusively and never goes through the operation pipe.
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
    let undecided = default_delivery(&d);
    assert_eq!(undecided.choices.len(), 2);
    assert_eq!(undecided.choices[&other], DeliveryLink::Unlinked);
    assert_eq!(
        undecided.choices[&first.provider],
        DeliveryLink::Connected {
            account: "Acme".into()
        }
    );

    // The first registry edit can itself be the revocation. Looking only at
    // the surviving connections here would silently pick a provider.
    d.write_connectors(|book| {
        book.entries.remove(&name(SECOND));
        Ok(())
    })
    .unwrap();
    assert_eq!(default_delivery(&d).source, DeliverySource::Unset);
    d.write_connectors(|book| book.entries.get_mut(&first.id).unwrap().bump())
        .unwrap();
    assert_eq!(default_delivery(&d).source, DeliverySource::Unset);
    call(
        &d,
        &AuthContext::local_admin("operator".into()),
        "connector.configure",
        json!({"connection": FIRST, "revision": 2, "routes": {
            "alpha": {"kind": "projects", "items": [{"project": "default"}]}
        }}),
    )
    .await
    .unwrap();
    assert_eq!(default_delivery(&d).source, DeliverySource::Automatic);
    d.connectors
        .program(&first.provider)
        .unwrap()
        .stop_all()
        .await;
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
    assert!(initial.choices.is_empty());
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
    assert_eq!(restored.source, DeliverySource::Automatic);
    assert!(matches!(restored.link, DeliveryLink::Connected { .. }));
    fs::write(&omit, []).unwrap();
    refresh(2).await;
    let missing = default_delivery(&d);
    assert_eq!(missing.provider, Some(link.provider));
    assert_eq!(missing.link, DeliveryLink::Unlinked);
    assert!(d.connectors.routing(&link.id).unwrap().is_some());
    program(&d).stop_all().await;
}
