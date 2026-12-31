//! Owner reviews use authorized programs and visible projects, independent of Git.

use super::delivery_settings::{
    change_provider, choose, operator, organization, person, providers,
};
use super::*;
use yunta_domain::event::{Actor, Event, EventBody};
use yunta_domain::id::{Digest, ProjectId, RunId, Seq, WorkflowName};
use yunta_store::traits::EventStore;

/// Reached by: `crates/domain/src/settings/shared.rs`, `crates/protocol/src/connectors.rs`, `crates/server/src/dispatch/defaults.rs`, `crates/server/src/dispatch/delivery.rs`, `crates/server/src/connectors/selection.rs`
#[tokio::test]
async fn an_empty_organization_can_choose_only_its_authorized_provider() {
    let (_tmp, d) = installed(Installation).await;
    let admin = operator();
    let nora = person("nora");
    let north = organization("north");
    let unknown = json!({"owner":north});
    assert!(call(&d, &admin, "connector.delivery_provider", unknown)
        .await
        .is_err());
    for params in [
        json!({"owner":{"kind":"personal","id":"north"}}),
        json!({"owner":{"kind":"personal"},"project":"default"}),
        json!({"owner":{"kind":"organization"}}),
    ] {
        assert_eq!(
            call(&d, &admin, "connector.delivery_provider", params)
                .await
                .unwrap_err()
                .code,
            ErrorCode::Invalid
        );
    }
    let created = call(
        &d,
        &admin,
        "organization.save",
        json!({"organization":{
            "id":"north","name":"North","owners":["nora"],"projects":[]
        }}),
    )
    .await
    .unwrap();
    let personal = create_entry(&d, FIRST, None).await;
    let choose_provider = json!({"kind":"use","provider":personal.provider});
    let unlinked = providers(&d, &nora, north.clone()).await;
    assert_eq!(unlinked["choices"], json!([]));
    assert_eq!(
        change_provider(&d, &nora, &unlinked, choose_provider)
            .await
            .unwrap_err()
            .code,
        ErrorCode::Refused
    );

    let account = create_entry(&d, SECOND, Some("north")).await;
    choose(&d, &nora, north.clone(), &account.provider).await;
    let linked = providers(&d, &nora, north.clone()).await;
    assert_eq!(linked["owner"], json!(north));
    assert_eq!(linked["source"], "selected");
    assert_eq!(linked["projects"], json!([]));
    assert_eq!(linked["open_runs"], json!([]));
    assert_eq!(
        providers(&d, &admin, SettingsOwner::Personal {}).await["source"],
        "unset"
    );
    let mut wrong_owner = linked.clone();
    wrong_owner["owner"] = json!(SettingsOwner::Personal {});
    assert_eq!(
        change_provider(&d, &admin, &wrong_owner, json!({"kind":"disable"}))
            .await
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
    call(
        &d,
        &admin,
        "organization.save",
        json!({"organization":{
            "id":"north","name":"North","revision":created["revision"],"owners":["sam"],"projects":[]
        }}),
    ).await.unwrap();
    assert_eq!(
        change_provider(&d, &nora, &linked, json!({"kind":"disable"}))
            .await
            .unwrap_err()
            .code,
        ErrorCode::Forbidden
    );
    assert_eq!(
        providers(&d, &person("sam"), north).await["source"],
        "selected"
    );
}

/// Reached by: `crates/server/src/dispatch/delivery.rs`, `crates/server/src/connectors/selection.rs`, `crates/engine/src/engine/config_layers.rs`
#[tokio::test]
async fn provider_reviews_ignore_the_checkout_and_recheck_trust_and_authorization() {
    let (tmp, d) = installed(Installation).await;
    let admin = operator();
    let entry = create_entry(&d, FIRST, None).await;
    let project = d.engine().project_root().join(".yunta");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join("config.yaml"), "broken: [").unwrap();
    let initial = providers(&d, &admin, SettingsOwner::Personal {}).await;
    let choice = json!({"kind":"use","provider":entry.provider});
    let config = tmp.path().join("data/org-config.yaml");
    fs::write(&config, "version: 1\nforge:\n  connector: null\n").unwrap();
    assert_eq!(
        change_provider(&d, &admin, &initial, choice.clone())
            .await
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
    let trusted = providers(&d, &admin, SettingsOwner::Personal {}).await;
    assert_eq!(trusted["source"], "trusted_disabled");
    fs::write(&config, "broken: [").unwrap();
    assert!(call(
        &d,
        &admin,
        "connector.delivery_provider",
        json!({"owner":SettingsOwner::Personal {}})
    )
    .await
    .is_err());
    fs::remove_file(&config).unwrap();

    let fresh = providers(&d, &admin, SettingsOwner::Personal {}).await;
    change_provider(&d, &admin, &fresh, choice.clone())
        .await
        .unwrap();
    let selected = providers(&d, &admin, SettingsOwner::Personal {}).await;
    call(
        &d,
        &admin,
        "connector.control",
        json!({"connection":FIRST,"revision":entry.revision,"action":"suspend"}),
    )
    .await
    .unwrap();
    assert_eq!(
        change_provider(&d, &admin, &selected, choice.clone())
            .await
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
    let suspended = providers(&d, &admin, SettingsOwner::Personal {}).await;
    assert_eq!(suspended["choices"], json!([]));
    assert_eq!(
        change_provider(&d, &admin, &suspended, choice)
            .await
            .unwrap_err()
            .code,
        ErrorCode::Refused
    );
    assert_eq!(suspended["source"], "selected");
    assert_eq!(suspended["provider"], selected["provider"]);
}

fn open_pull_request(d: &Dispatcher, project: &str, number: u64) -> RunId {
    let run = RunId::from_parts(1_760_000_000_000, number.into());
    let at = Timestamp::from_millis(1_760_000_000_001);
    let store = d.engine().store_arc();
    store
        .append(&Event {
            run: run.clone(),
            seq: Seq::FIRST,
            at,
            actor: Actor::person("operator", Surface::Web),
            body: EventBody::RunCreated {
                target: None,
                project: ProjectId::example(),
                workflow: WorkflowName::parse("check").unwrap(),
                workflow_digest: Digest::of_bytes(b"check"),
                config: Box::default(),
                base_sha: "HEAD".into(),
                inputs: BTreeMap::new(),
                given_gates: BTreeMap::new(),
                work_item_fingerprint: None,
                effective_level: None,
                spend_project: Some(project.into()),
                ask_always: false,
                agent_profile_overrides: BTreeMap::new(),
                models: Default::default(),
                merge_repair_item_id: None,
                workflow_pack: None,
                workflow_pack_digest: None,
                project_config_blob: None,
                remote_caller: false,
            },
        })
        .unwrap();
    let opened = EventBody::PullRequestOpened {
        number,
        url: format!("https://example.test/org/{project}/changes/{number}"),
        receipt: Digest::of_bytes(b"receipt"),
        head_branch: "yunta/fix".into(),
        base_branch: "main".into(),
    };
    store
        .append_next_batch(&run, at, vec![(Actor::engine(), opened)])
        .unwrap();
    run
}

/// An owner can change the shared provider without access to every workspace.
/// Reached by: `crates/server/src/dispatch/delivery.rs`, `crates/server/src/dispatch/access.rs`, `crates/server/src/dispatch/workspaces.rs`
#[tokio::test]
async fn only_visible_projects_and_pull_requests_enter_the_owner_review() {
    let (tmp, d) = installed(Installation).await;
    let admin = operator();
    for project in ["visible", "hidden", "other"] {
        let root = tmp.path().join(project);
        checkout(&root, "org/alpha");
        call(
            &d,
            &admin,
            "project.add",
            json!({"name":project,"path":root}),
        )
        .await
        .unwrap();
    }
    call(
        &d,
        &admin,
        "organization.save",
        json!({"organization":{
            "id":"north","name":"North","owners":["nora"],"projects":["visible","hidden"]
        }}),
    )
    .await
    .unwrap();
    for workspace in ["one", "two"] {
        call(
            &d,
            &admin,
            "workspace.save",
            json!({"workspace":{
                "id":workspace,"name":workspace,"organization":"north","projects":["visible"],
                "members":[{"subject":"nora","project":"visible","access":"read"}]
            }}),
        )
        .await
        .unwrap();
    }
    let nora = person("nora");
    let north = organization("north");
    let initial = providers(&d, &nora, north.clone()).await;
    assert_eq!(initial["projects"], json!(["visible"]));
    open_pull_request(&d, "hidden", 1);
    open_pull_request(&d, "other", 2);
    assert_eq!(providers(&d, &nora, north.clone()).await, initial);
    let run = open_pull_request(&d, "visible", 3);
    let current = providers(&d, &nora, north.clone()).await;
    assert_eq!(
        current["open_runs"],
        json!([{"run_id":run,"project":"visible","number":3}])
    );
    assert_eq!(
        change_provider(&d, &nora, &initial, json!({"kind":"disable"}))
            .await
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
    let full = providers(&d, &admin, north).await;
    assert_eq!(full["projects"], json!(["hidden", "visible"]));
    assert_eq!(full["open_runs"].as_array().unwrap().len(), 2);
    change_provider(&d, &nora, &current, json!({"kind":"disable"}))
        .await
        .unwrap();
}
