//! Remote Settings and the CLI share a daemon. A private test release accepts
//! service account grants over a pipe and echoes signed deliveries over the real HTTPS server.

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use yunta_client::{http::HttpClient, ws::WssClient};
use yunta_domain::{event::Surface, id::Timestamp};
use yunta_engine::engine::Engine;
use yunta_forge::port::InMemoryForge;
use yunta_protocol::{
    connectors::ConnectorListResult,
    error::{ErrorCode, ProtocolError},
    methods::{Role, TokenCreateParams, TokenCreatedView, TokenPurpose},
    rpc::{RpcId, RpcRequest},
};
use yunta_server::{
    dispatch::Dispatcher,
    http::RemoteServer,
    maintenance::{configure_dispatcher, DaemonRuntimeConfig},
};

#[path = "connectors/fixture.rs"]
mod fixture;
use fixture::BRIDGE;

struct Host {
    daemon: Arc<Dispatcher>,
    https: RemoteServer,
    pem: String,
    tmp: TempDir,
}

impl Host {
    async fn open() -> Self {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let engine = Arc::new(
            Engine::open(
                root.join("app"),
                root.join("person"),
                root.join("data"),
                Arc::new(InMemoryForge::new()),
                Arc::new(|| Timestamp::from_millis(1_760_000_000_000)),
                true,
                yunta_testkit::host::host_paths(root.join("home")),
            )
            .unwrap(),
        );
        let daemon = Arc::new(
            Dispatcher::new(Arc::clone(&engine), root.join("d.sock"), "owner".into()).unwrap(),
        );
        daemon.attach_self(&daemon);
        let config = DaemonRuntimeConfig {
            env_backend_pref: Some("inmemory".into()),
            connector_installer: Some(|root, name, _| {
                Box::pin(async move {
                    let dir = root.join("bridges");
                    fs::create_dir_all(&dir).unwrap();
                    let path = dir.join(format!("yunta-bridge-{name}"));
                    symlink(std::env::current_exe().unwrap(), dir.join("listener")).unwrap();
                    fs::write(&path, BRIDGE).unwrap();
                    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
                    Ok(Sha256::digest(BRIDGE.as_bytes()).into())
                })
            }),
            ..Default::default()
        };
        configure_dispatcher(&engine, &daemon, &config).unwrap();
        let key = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let pem = key.cert.pem();
        let https = RemoteServer::bind_tls_pem(
            "127.0.0.1:0".parse().unwrap(),
            Arc::clone(&daemon),
            pem.as_bytes(),
            key.signing_key.serialize_pem().as_bytes(),
            None,
        )
        .await
        .unwrap();
        Self {
            daemon,
            https,
            pem,
            tmp,
        }
    }

    fn token(&self, name: &str, role: Role, project: Option<&str>) -> TokenCreatedView {
        self.daemon
            .tokens()
            .create(&TokenCreateParams {
                name: name.into(),
                role,
                project: project.map(str::to_owned),
                purpose: TokenPurpose::Service,
                expires_at_ms: None,
            })
            .unwrap()
    }

    async fn client(&self, token: &str) -> HttpClient {
        let url = format!("https://{}", self.https.local_addr());
        HttpClient::connect_with_ca_pem(&url, token, self.pem.as_bytes(), "cli", "1", Surface::Cli)
            .await
            .unwrap()
    }

    fn sender(&self) -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .tls_certs_only([reqwest::Certificate::from_pem(self.pem.as_bytes()).unwrap()])
            .build()
            .unwrap()
    }
}

fn item<'a>(list: &'a Value, name: &str) -> &'a Value {
    list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["description"]["name"] == name)
        .unwrap()
}

fn forbidden(answer: Result<Value, ProtocolError>, rule: &str) {
    let error = answer.unwrap_err();
    fixture::assert_redacted(&error);
    assert_eq!(error.code, ErrorCode::Forbidden);
    assert_eq!(error.rule.as_deref(), Some(rule));
}

fn routes(connection: &Value, revision: u64) -> Value {
    json!({"connection":connection,"revision":revision,
        "routes":{"r":{"kind":"projects","items":[{"project":"default"}]}}
    })
}

fn control(connection: &Value, revision: u64, action: &str) -> Value {
    json!({"connection":connection,"revision":revision,"action":action})
}

/// Reached by: `crates/server/src/http.rs`, `crates/server/src/auth.rs`, `crates/protocol/src/methods.rs`, `crates/server/src/dispatch/connectors.rs`, `crates/server/src/dispatch/connector_access.rs`, `crates/server/src/connectors.rs`, `crates/server/src/connectors/runtime.rs`, `crates/server/src/dispatch.rs`, `crates/protocol/src/connectors/exchange.rs`
#[tokio::test]
async fn remote_management_requires_a_host_admin_and_tls() -> Result<(), ProtocolError> {
    if fixture::run_with_store("remote_management_requires_a_host_admin_and_tls").await {
        return Ok(());
    }
    let host = Host::open().await;
    let owner = host.token("owner", Role::Admin, None).token;
    let admin = host.client(&owner).await;
    assert!(admin.server_info().can_link_accounts);
    let pem = host.pem.as_bytes();
    let provider = fixture::service_account();
    let name = provider.name.as_str();
    let install = json!({"name":name, "revision":0});
    let request = RpcRequest::new(RpcId::Number(1), "connector.install", install.clone());
    let anonymous = host
        .sender()
        .post(format!("{}/rpc", admin.base_url()))
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), reqwest::StatusCode::UNAUTHORIZED);

    let plain = RemoteServer::bind("127.0.0.1:0".parse().unwrap(), Arc::clone(&host.daemon))
        .await
        .unwrap();
    let http = format!("http://{}", plain.local_addr());
    let insecure =
        HttpClient::connect_with_ca_pem(&http, &owner, pem, "cli", "1", Surface::Cli).await?;
    let viewer = host.token("reader", Role::Viewer, None);
    let scoped = host.token("lead", Role::Admin, Some("default"));
    let viewer = host.client(&viewer.token).await;
    let scoped = host.client(&scoped.token).await;
    assert!(!viewer.server_info().can_link_accounts);
    assert!(!scoped.server_info().can_link_accounts);
    let readers = [
        (&viewer, "role_denied", "workspace_access"),
        (&scoped, "project_scope_denied", "project_scope_denied"),
        (&insecure, "connector_transport", "connector_transport"),
    ];
    let all = json!({"scope":{"kind":"all"}});
    for (client, program_rule, connection_rule) in readers {
        forbidden(
            client.call_raw("connector.install", install.clone()).await,
            program_rule,
        );
        forbidden(
            client.call_raw("connector.preview", all.clone()).await,
            connection_rule,
        );
    }
    let list = admin.call_raw("connector.list", json!({})).await?;
    assert_eq!(list["remote"], true);
    assert_eq!(list["can_install"], true);
    assert_eq!(list["can_manage"], true);
    assert_eq!(list["store"], "Linux Secret Service");
    let preview = admin.call_raw("connector.preview", all.clone()).await?;
    assert_eq!(preview["targets"], json!([{"project":"default"}]));
    assert_eq!(list["catalog"]["targets"], preview["targets"]);
    assert_eq!(item(&list, name)["state"], "available");
    admin.call_raw("connector.install", install).await?;

    let mut malformed = provider.authorization();
    malformed["credentials"] = json!(fixture::WEBHOOK_SECRET);
    let rejected = admin
        .call_raw("connector.authorize", malformed)
        .await
        .unwrap_err();
    assert_eq!(rejected.code, ErrorCode::Invalid);
    fixture::assert_redacted(&rejected);
    let plain_ws =
        WssClient::connect_with_ca_pem(&http, &owner, pem, "web", "1", Surface::Web).await?;
    forbidden(
        plain_ws
            .call_raw("connector.authorize", provider.authorization())
            .await,
        "connector_transport",
    );
    let ws =
        WssClient::connect_with_ca_pem(admin.base_url(), &owner, pem, "web", "1", Surface::Web)
            .await?;
    let ack = ws
        .call_raw("connector.authorize", provider.authorization())
        .await?;
    fixture::assert_redacted(&ack);
    assert_eq!(ack["kind"], "connected");
    let id = &ack["connection"];
    let list = admin.call_raw("connector.list", json!({})).await?;
    let program = item(&list, name);
    assert_eq!(program["state"], "installed");
    assert_eq!(program["can_remove"], false);
    let connection = &program["connections"][0];
    assert_eq!(connection["id"], *id);
    assert_eq!(connection["account"], "review-bot");
    assert_eq!(connection["authentication"], "service_account");
    assert_eq!(connection["state"], "paused");
    assert_eq!(connection["revision"], 1);
    fixture::assert_redacted(&list);

    let remove = json!({"name":name,"revision":1});
    let err = admin
        .call_raw("connector.remove", remove.clone())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Invalid);
    for (client, program_rule, connection_rule) in readers {
        let list = client.call_raw("connector.list", json!({})).await?;
        assert_eq!(list["can_manage"], false);
        assert_eq!(list["can_install"], false);
        assert_eq!(list["catalog"], json!({"targets":[], "teams":[]}));
        assert_eq!(item(&list, name)["connections"], json!([]));
        forbidden(
            client
                .call_raw("connector.authorize", provider.authorization())
                .await,
            connection_rule,
        );
        forbidden(
            client.call_raw("connector.configure", routes(id, 1)).await,
            connection_rule,
        );
        forbidden(
            client.call_raw("connector.remove", remove.clone()).await,
            program_rule,
        );
    }
    let other = admin
        .call_raw("connector.authorize", provider.authorization())
        .await?;
    assert_ne!(other["connection"], *id);
    let access = json!({"connection":id, "revision":1, "access":{
        "editors":["reader","lead"], "managers":[], "rotators":[], "approvers":[]
    }});
    admin.call_raw("connector.access", access).await?;
    let list = viewer.call_raw("connector.list", json!({})).await?;
    fixture::assert_redacted(&list);
    let visible = item(&list, name)["connections"].as_array().unwrap();
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0]["id"], *id);
    assert_eq!(visible[0]["revision"], 2);
    assert_eq!(
        visible[0]["permissions"],
        json!({
            "edit_routes":true,"manage":false,"rotate":false,"approve":false,"delegate":false
        })
    );
    assert!(visible[0].get("access").is_none());
    assert_eq!(viewer.call_raw("connector.preview", all).await?, preview);
    forbidden(
        viewer.call_raw("connector.remove", remove.clone()).await,
        "role_denied",
    );
    forbidden(
        viewer
            .call_raw("connector.control", control(id, 2, "revoke"))
            .await,
        "connector_owner",
    );
    let mut rotation = provider.authorization();
    rotation["connection"] = id.clone();
    rotation["revision"] = json!(2);
    forbidden(
        viewer.call_raw("connector.authorize", rotation).await,
        "workspace_access",
    );
    forbidden(
        scoped.call_raw("connector.configure", routes(id, 2)).await,
        "project_scope_denied",
    );
    let stale = viewer
        .call_raw("connector.configure", routes(id, 1))
        .await
        .unwrap_err();
    assert_eq!(stale.code, ErrorCode::Conflict);
    let linked = viewer
        .call_raw("connector.configure", routes(id, 2))
        .await?;
    assert_eq!(linked["ok"], true);
    let list = admin.call_raw("connector.list", json!({})).await?;
    let program = item(&list, name);
    assert_eq!(program["revision"], 1);
    let connections = program["connections"].as_array().unwrap();
    assert_eq!(connections.len(), 2);
    assert!(connections
        .iter()
        .any(|c| c["id"] == *id && c["revision"] == 3 && c["state"] == "running"));
    assert!(connections
        .iter()
        .any(|c| c["id"] == other["connection"] && c["revision"] == 1 && c["state"] == "paused"));
    fixture::check_files(host.tmp.path());
    admin
        .call_raw("connector.control", control(id, 3, "revoke"))
        .await?;
    admin
        .call_raw(
            "connector.control",
            control(&other["connection"], 1, "revoke"),
        )
        .await?;
    admin.call_raw("connector.remove", remove).await?;
    let audit = admin.call_raw("audit.export", json!({})).await?;
    let rows: Vec<Value> = audit["jsonl"]
        .as_str()
        .unwrap()
        .lines()
        .map(|row| serde_json::from_str(row).unwrap())
        .collect();
    for (method, actor, action, allowed) in [
        ("connector.authorize", "owner", "authorize", true),
        ("connector.control", "reader", "revoke", false),
        ("connector.configure", "reader", "configure", false),
        ("connector.configure", "reader", "configure", true),
        ("connector.control", "owner", "revoke", true),
    ] {
        assert!(
            rows.iter().any(|row| row["method"] == method
                && row["actor_id"] == actor
                && row["allowed"] == allowed
                && row["connector"]["provider"] == name
                && row["connector"]["connection"] == *id
                && row["connector"]["action"] == action),
            "missing {method} audit for {actor} ({action}, allowed={allowed})"
        );
    }
    for reply in [other, linked, list, audit] {
        fixture::assert_redacted(&reply);
    }
    fixture::check_files(host.tmp.path());
    Ok(())
}

/// Reached by: `crates/server/src/http.rs`, `crates/server/src/connectors/delivery.rs`, `crates/server/src/connectors/runtime.rs`, `crates/server/src/dispatch/connectors.rs`, `crates/protocol/src/connectors.rs`, `crates/protocol/src/connectors/exchange.rs`
#[tokio::test]
async fn https_delivers_only_to_a_live_declared_callback() -> Result<(), ProtocolError> {
    if fixture::run_with_store("https_delivers_only_to_a_live_declared_callback").await {
        return Ok(());
    }
    let host = Host::open().await;
    let owner = host.token("owner", Role::Admin, None);
    let admin = host.client(&owner.token).await;
    let provider = fixture::service_account();
    let name = provider.name.as_str();
    let install = json!({"name":name, "revision":0});
    admin.call_raw("connector.install", install).await?;
    let grant = admin
        .call_raw("connector.authorize", provider.authorization())
        .await?;
    fixture::assert_redacted(&grant);
    let id = &grant["connection"];
    admin.call_raw("connector.configure", routes(id, 1)).await?;
    let list = admin.call_raw("connector.list", json!({})).await?;
    let program = item(&list, name);
    let connection = &program["connections"][0];
    assert_eq!(connection["id"], *id);
    assert_eq!(connection["state"], "running");
    assert_eq!(connection["revision"], 2);
    let callback = connection["listeners"][0]["callback"].as_str().unwrap();
    assert!(callback.starts_with(&format!("/hooks/{name}/")));
    let endpoint = program["description"]["endpoints"][0]["path"]
        .as_str()
        .unwrap();
    let base = admin.base_url();
    let url = format!("{base}{callback}{endpoint}");

    let sender = host.sender();
    let payload = " { \"issue\" : { \"key\" : \"R-42\" } }\n";
    let signature = fixture::signature(fixture::WEBHOOK_SECRET, payload.as_bytes());
    let mut signed = vec![
        ("content-type", "application/json"),
        ("x-hub-signature-256", signature.as_str()),
    ];
    signed.extend(
        provider
            .headers
            .iter()
            .filter(|name| name.ends_with("-timestamp"))
            .map(|name| (name.as_str(), "1760000000000")),
    );
    let private = [
        ("authorization", "Bearer private"),
        ("cookie", "session=private"),
        ("x-unrelated", "private"),
    ];
    let deliver = |url: &str| {
        let mut request = sender.post(url).body(payload);
        for (name, value) in signed.iter().copied().chain(private) {
            request = request.header(name, value);
        }
        request.send()
    };
    let unsigned = sender.post(&url).body(payload).send().await.unwrap();
    assert_eq!(unsigned.status(), StatusCode::UNAUTHORIZED);
    let modified = sender
        .post(&url)
        .body(payload.trim())
        .header("x-hub-signature-256", &signature)
        .send()
        .await
        .unwrap();
    assert_eq!(modified.status(), StatusCode::UNAUTHORIZED);
    let before = admin.call_raw("connector.list", json!({})).await?;
    assert_eq!(
        item(&before, name)["connections"][0]["listeners"][0]["received"],
        false
    );
    let response = deliver(&url).await.unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert!(!response.headers().contains_key("set-cookie"));
    assert_eq!(response.headers()["cache-control"], "no-store");
    let echoed: Value = response.json().await.unwrap();
    fixture::assert_redacted(&echoed);
    let after = admin.call_raw("connector.list", json!({})).await?;
    fixture::assert_redacted(&after);
    assert_eq!(
        item(&after, name)["connections"][0]["listeners"][0]["received"],
        true
    );
    assert_eq!(echoed["method"], "POST");
    assert_eq!(echoed["path"], endpoint);
    assert_eq!(echoed["body"], json!(payload.as_bytes()));
    for &(name, value) in &signed {
        assert_eq!(echoed["headers"][name], value);
    }
    for (name, _) in private {
        assert!(echoed["headers"].get(name).is_none(), "{name}");
    }

    let rotation = json!({"connection":id, "name":name, "revision":2,
        "credentials":{(provider.fields[2].key.as_str()):"rejected"}});
    let refused = admin
        .call_raw("connector.authorize", rotation)
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::Refused);
    assert_eq!(refused.rule.as_deref(), Some("connector_authorization"));
    fixture::assert_redacted(&refused);
    assert_eq!(deliver(&url).await.unwrap().status(), StatusCode::ACCEPTED);

    let address = "127.0.0.1:0".parse().unwrap();
    let local = RemoteServer::bind_local_web(address, Arc::clone(&host.daemon))
        .await
        .unwrap();
    let plain = RemoteServer::bind(address, Arc::clone(&host.daemon))
        .await
        .unwrap();
    for other in [
        format!("http://{}{callback}{endpoint}", local.local_addr()),
        format!("http://{}{callback}{endpoint}", plain.local_addr()),
        format!("{base}{callback}/other"),
        format!("{base}{callback}x{endpoint}"),
        format!("{base}{endpoint}"),
    ] {
        assert!(
            deliver(&other).await.unwrap().status().is_client_error(),
            "{other}"
        );
    }
    admin
        .call_raw("connector.control", control(id, 2, "suspend"))
        .await?;
    assert!(deliver(&url).await.unwrap().status().is_client_error());
    admin
        .call_raw("connector.control", control(id, 3, "resume"))
        .await?;
    assert_eq!(deliver(&url).await.unwrap().status(), StatusCode::ACCEPTED);
    admin
        .call_raw("connector.control", control(id, 4, "revoke"))
        .await?;
    assert!(deliver(&url).await.unwrap().status().is_client_error());
    let remove = json!({"name":name, "revision":1});
    admin.call_raw("connector.remove", remove).await?;
    assert!(deliver(&url).await.unwrap().status().is_client_error());
    fixture::assert_redacted(&admin.call_raw("audit.export", json!({})).await?);
    fixture::check_files(host.tmp.path());
    Ok(())
}

/// Reached by: `crates/protocol/src/connectors.rs`, `crates/server/src/dispatch/connectors.rs`, `crates/server/src/connectors.rs`
#[tokio::test]
async fn an_install_request_can_only_name_a_bundled_program() -> Result<(), ProtocolError> {
    let host = Host::open().await;
    let owner = host.token("owner", Role::Admin, None);
    let admin = host.client(&owner.token).await;
    let catalog: ConnectorListResult = admin.call("connector.list", &json!({})).await?;
    let name = catalog.items[0].description.name.as_str();
    for (key, value) in [("program", json!("/tmp/tool")), ("args", json!(["--help"]))] {
        let mut change = json!({"name":name,"revision":0});
        change[key] = value;
        let err = admin
            .call_raw("connector.install", change)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Invalid);
    }
    let unknown = json!({"name":"custom","revision":0});
    let err = admin
        .call_raw("connector.install", unknown)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
    let list = admin.call_raw("connector.list", json!({})).await?;
    assert_eq!(item(&list, name)["state"], "available");
    Ok(())
}

/// Reached by: `crates/server/src/dispatch/bridges.rs`, `crates/server/src/dispatch/connectors.rs`, `crates/server/src/connectors.rs`
#[tokio::test]
async fn cli_registration_outlives_its_relay_token() -> Result<(), ProtocolError> {
    let host = Host::open().await;
    let owner = host.token("owner", Role::Admin, None);
    let admin = host.client(&owner.token).await;
    let catalog: ConnectorListResult = admin.call("connector.list", &json!({})).await?;
    let registered = catalog.items[0].description.name.as_str();
    let pending = catalog.items[1].description.name.as_str();
    let first = host.token(registered, Role::BridgeRelay, None);
    let second = host.token(pending, Role::BridgeRelay, None);
    let cli = host.client(&first.token).await;
    let description = json!({"title":"External chat","version":"1.0"});
    let reply = cli.call_raw("bridge.register", description).await?;
    assert_eq!(reply["name"], registered);
    let list = admin.call_raw("connector.list", json!({})).await?;
    for name in [registered, pending] {
        let connector = item(&list, name);
        assert_eq!(connector["state"], "external");
        assert_eq!(connector["connections"], json!([]));
        let change = json!({"name":name,"revision":0});
        forbidden(
            admin.call_raw("connector.install", change).await,
            "connector_owner",
        );
    }
    for relay in [first, second] {
        admin
            .call_raw("token.revoke", json!({"id":relay.meta.id}))
            .await?;
    }
    let list = admin.call_raw("connector.list", json!({})).await?;
    assert_eq!(item(&list, registered)["state"], "external");
    assert_eq!(item(&list, pending)["state"], "available");
    let change = json!({"name":pending,"revision":0});
    admin.call_raw("connector.install", change).await?;
    let list = admin.call_raw("connector.list", json!({})).await?;
    assert_eq!(item(&list, pending)["state"], "installed");
    Ok(())
}
