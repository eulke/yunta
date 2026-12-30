//! A project edit is a change to one destination, even when the account serves several.

use super::delivery_settings::{managed_project, operator, person};
use super::*;
use serde_json::Value;

async fn sources(d: &Dispatcher, auth: &AuthContext, project: &str) -> Value {
    call(
        d,
        auth,
        "connector.project_sources",
        json!({"project": project}),
    )
    .await
    .unwrap()
}

/// A name shared by two Git hosts is not enough to recommend a link.
/// Reached by: `crates/server/src/dispatch/project_sources.rs`, `crates/server/src/connectors/selection.rs`
#[tokio::test]
async fn remote_hint_identifies_an_unlinked_source_without_enabling_it() {
    let (_tmp, d) = installed(Installation).await;
    let root = d.engine().project_root();
    let git = checkout(root, "org/beta");
    let admin = operator();
    let entry = create_entry(&d, FIRST, None).await;
    call(
        &d,
        &admin,
        "connector.configure",
        json!({
            "connection": entry.id, "revision": entry.revision, "routes": {}
        }),
    )
    .await
    .unwrap();
    let view = sources(&d, &admin, "default").await;
    let choices = &view["accounts"][0]["choices"];
    assert_eq!(choices[1]["matches_remote"], true);
    assert_eq!(choices[1]["linked"], json!([]));
    assert_ne!(choices[0]["matches_remote"], true);
    git.run(
        root,
        &[
            "remote",
            "set-url",
            "origin",
            "https://another.test/org/beta.git",
        ],
    )
    .unwrap();
    let other = sources(&d, &admin, "default").await;
    assert_ne!(other["accounts"][0]["choices"][1]["matches_remote"], true);
    assert!(d.connectors.registry().unwrap().entries[&entry.id]
        .policy
        .routes
        .is_empty());
}

/// Reached by: `crates/server/src/dispatch/project_sources.rs`, `crates/server/src/dispatch/connectors.rs`, `crates/protocol/src/methods.rs`
#[tokio::test]
async fn project_editor_preserves_other_destinations_and_rejects_stale_selections() {
    let (tmp, d) = installed(Installation).await;
    let admin = operator();
    for project in ["shop", "tools"] {
        let path = tmp.path().join(project);
        checkout(&path, "org/alpha");
        call(
            &d,
            &admin,
            "project.add",
            json!({"name":project, "path":path}),
        )
        .await
        .unwrap();
    }
    for id in ["west", "east"] {
        call(
            &d,
            &admin,
            "workspace.save",
            json!({"workspace":{
                "id":id,"name":id,"projects":["shop","tools"],"members":[]
            }}),
        )
        .await
        .unwrap();
    }
    let before = sources(&d, &admin, "shop").await;
    assert_eq!(before["can_connect"], true);
    assert_eq!(before["accounts"], json!([]));
    let entry = create_entry(&d, FIRST, None).await;
    let shop = json!({"project":"shop","workspace":"west"});
    let east = json!({"project":"shop","workspace":"east"});
    let tools = json!({"project":"tools","workspace":"west"});
    call(
        &d,
        &admin,
        "connector.configure",
        json!({
            "connection":entry.id,"revision":entry.revision,
            "routes":{"alpha":{"kind":"projects","items":[east,tools]}}
        }),
    )
    .await
    .unwrap();
    let view = sources(&d, &admin, "shop").await;
    assert_eq!(view["targets"], json!([east, shop]));
    assert!(!view.to_string().contains("tools"));
    let account = &view["accounts"][0];
    assert_eq!(account["choices"][0]["linked"], json!([east]));
    assert!(account.get("options").is_none());
    let save = |target: Value, ids: Value| {
        json!({
            "connection":entry.id, "revision":account["revision"], "target":target, "sources":ids
        })
    };
    for invalid in [
        save(json!({"project":"shop"}), json!(["alpha"])),
        save(shop.clone(), json!(["unknown"])),
        save(json!({"project":"shop","workspace":"unseen"}), json!([])),
    ] {
        assert!(call(&d, &admin, "connector.set_project_sources", invalid)
            .await
            .is_err());
    }
    let both = save(shop.clone(), json!(["alpha", "beta"]));
    call(&d, &admin, "connector.set_project_sources", both.clone())
        .await
        .unwrap();
    assert!(call(&d, &admin, "connector.set_project_sources", both)
        .await
        .is_err());
    let after = sources(&d, &admin, "shop").await;
    assert_eq!(
        after["accounts"][0]["choices"][0]["linked"],
        json!([east, shop])
    );
    assert_eq!(after["accounts"][0]["choices"][1]["linked"], json!([shop]));
    let mut clear = save(shop, json!([]));
    clear["revision"] = after["accounts"][0]["revision"].clone();
    call(&d, &admin, "connector.set_project_sources", clear)
        .await
        .unwrap();
    let current = d.connectors.registry().unwrap();
    assert_eq!(
        serde_json::to_value(&current.entries[&entry.id].policy.routes).unwrap(),
        json!({"alpha":{"kind":"projects","items":[east,tools]}})
    );
}

/// Reached by: `crates/server/src/dispatch/connector_access.rs`, `crates/server/src/dispatch/project_sources.rs`
#[tokio::test]
async fn project_sources_follow_the_live_owner_and_require_route_access() {
    let (tmp, d) = installed(Installation).await;
    managed_project(&d, &tmp.path().join("shop"), "north", "nora", "shop").await;
    managed_project(&d, &tmp.path().join("store"), "south", "sam", "store").await;
    let entry = create_entry(&d, FIRST, Some("north")).await;
    create_entry(&d, SECOND, Some("south")).await;
    let nora = person("nora");
    let viewer = person("reader");
    let north = sources(&d, &nora, "shop").await;
    assert_eq!(north["organization"], "north");
    assert_eq!(north["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(north["accounts"][0]["connection"], FIRST);
    assert_eq!(sources(&d, &viewer, "shop").await["accounts"], json!([]));
    let edit = json!({
        "connection":entry.id, "revision":entry.revision,
        "target":{"project":"shop","workspace":"north"}, "sources":["alpha"]
    });
    assert!(
        call(&d, &viewer, "connector.set_project_sources", edit.clone())
            .await
            .is_err()
    );
    let mut wrong = edit;
    wrong["connection"] = json!(SECOND);
    assert!(
        call(&d, &operator(), "connector.set_project_sources", wrong)
            .await
            .is_err()
    );
    assert_eq!(
        d.connectors.registry().unwrap().entries[&name(SECOND)].revision,
        1
    );
}
