//! Remote Settings and the CLI share a daemon. A private test release checks the credentials
//! on its input pipe and echoes deliveries without contacting a provider.

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::sync::Arc;

use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::{Json, Router};
use bytes::Bytes;
use serde_json::{json, Value};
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

const BRIDGE: &str = r#"#!/bin/sh
if [ "$YUNTA_CONNECTOR_MODE" = run ]; then
    export TEST_LISTEN="$2"
    # Only the readiness signal belongs on the pipe. Discard the test runner's output.
    exec "${0%/*}/listener" --ignored --exact test_listener --nocapture 2>&1 >/dev/null
fi
[ "$YUNTA_CONNECTOR_MODE" = discover ] && [ "$#" = 0 ] || exit 1
[ -z "$GITHUB_TOKEN$YUNTA_GITHUB_WEBHOOK_SECRET" ] || exit 1
IFS= read -r fields
case "$fields" in *private-hook*) ;; *) exit 1 ;; esac
case "$fields" in
    *private-token*) echo '{"account":"review-bot","sources":[]}' ;;
    *listener-token*) echo '{"account":"review-bot","sources":[{"id":"r","title":"Repo","facts":{"repo":"r"}}]}' ;;
    *) exit 1 ;;
esac
"#;

#[tokio::test]
#[ignore = "the managed connector starts this test as a child process"]
async fn test_listener() {
    let Ok(address) = std::env::var("TEST_LISTEN") else {
        return;
    };
    let listener = tokio::net::TcpListener::bind(address).await.unwrap();
    let echo = Router::new().fallback(
        |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| async move {
            let headers: std::collections::BTreeMap<_, _> = headers
                .iter()
                .map(|(name, value)| (name.as_str(), value.to_str().unwrap()))
                .collect();
            let request = json!({
                "method": method.as_str(), "path": uri.path(),
                "headers": headers, "body": body.as_ref()
            });
            (
                StatusCode::ACCEPTED,
                [("set-cookie", "child=private")],
                Json(request),
            )
        },
    );
    eprintln!("ready");
    axum::serve(listener, echo).await.unwrap();
}

struct Host {
    daemon: Arc<Dispatcher>,
    https: RemoteServer,
    pem: String,
    _tmp: TempDir,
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
            connector_installer: Some(|root, name| {
                Box::pin(async move {
                    let dir = root.join("bridges");
                    fs::create_dir(&dir).unwrap();
                    let path = dir.join(format!("yunta-bridge-{name}"));
                    symlink(std::env::current_exe().unwrap(), dir.join("listener")).unwrap();
                    fs::write(&path, BRIDGE).unwrap();
                    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
                    Ok(())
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
            _tmp: tmp,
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
    assert_eq!(error.code, ErrorCode::Forbidden);
    assert_eq!(error.rule.as_deref(), Some(rule));
}

/// Reached by: `crates/server/src/http.rs`, `crates/server/src/auth.rs`, `crates/protocol/src/methods.rs`, `crates/server/src/dispatch/connectors.rs`, `crates/server/src/connectors.rs`, `crates/server/src/connectors/runtime.rs`
#[tokio::test]
async fn remote_management_requires_a_host_admin_and_tls() -> Result<(), ProtocolError> {
    let host = Host::open().await;
    let owner = host.token("owner", Role::Admin, None).token;
    let admin = host.client(&owner).await;
    assert!(admin.server_info().can_link_accounts);
    let pem = host.pem.as_bytes();
    let install = json!({"name":"github", "revision":0});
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
        (viewer, "role_denied"),
        (scoped, "project_scope_denied"),
        (insecure, "connector_transport"),
    ];
    let all = json!({"kind":"all"});
    for (client, rule) in &readers {
        forbidden(
            client.call_raw("connector.install", install.clone()).await,
            rule,
        );
        forbidden(
            client.call_raw("connector.preview", all.clone()).await,
            rule,
        );
    }
    let list = admin.call_raw("connector.list", json!({})).await?;
    assert_eq!(list["remote"], true);
    assert_eq!(list["can_manage"], true);
    let preview = admin.call_raw("connector.preview", all).await?;
    assert_eq!(preview["targets"], json!([{"project":"default"}]));
    assert_eq!(list["catalog"]["targets"], preview["targets"]);
    assert_eq!(item(&list, "github")["state"], "available");
    admin.call_raw("connector.install", install).await?;

    let check = json!({"name":"github", "revision":1, "credentials":{
        "GITHUB_TOKEN":"private-token", "YUNTA_GITHUB_WEBHOOK_SECRET":"private-hook"
    }});
    let mut save = check.clone();
    save["routes"] = json!({});
    for (client, rule) in &readers {
        forbidden(
            client.call_raw("connector.check", check.clone()).await,
            rule,
        );
        forbidden(client.call_raw("connector.save", save.clone()).await, rule);
    }
    for (url, secure) in [(http.as_str(), false), (admin.base_url(), true)] {
        let ws = WssClient::connect_with_ca_pem(url, &owner, pem, "web", "1", Surface::Web).await?;
        let answer = ws.call_raw("connector.check", check.clone()).await;
        if secure {
            assert_eq!(answer?, json!({"account":"review-bot","sources":[]}));
        } else {
            forbidden(answer, "connector_transport");
        }
    }
    let malformed = json!({"name":"github", "revision":1, "credentials":"private-token"});
    let rejected = admin
        .call_raw("connector.check", malformed)
        .await
        .unwrap_err();
    assert_eq!(rejected.code, ErrorCode::Invalid);
    let ack = admin.call_raw("connector.save", save).await?;
    let list = admin.call_raw("connector.list", json!({})).await?;
    assert_eq!(item(&list, "github")["settings"]["account"], "review-bot");
    let audit = admin.call_raw("audit.export", json!({})).await?;
    assert!(audit["jsonl"].as_str().unwrap().contains("connector.save"));
    for reply in [json!(rejected), ack, list, audit] {
        let text = reply.to_string();
        assert!(!text.contains("private-token") && !text.contains("private-hook"));
    }

    let remove = json!({"name":"github","revision":2});
    for (client, rule) in readers {
        let list = client.call_raw("connector.list", json!({})).await?;
        assert_eq!(list["can_manage"], false);
        assert_eq!(list["catalog"], json!({"targets":[], "teams":[]}));
        let github = item(&list, "github");
        assert_eq!(github["state"], "paused");
        assert!(github.get("settings").is_none());
        forbidden(
            client.call_raw("connector.remove", remove.clone()).await,
            rule,
        );
    }
    admin.call_raw("connector.remove", remove).await?;
    Ok(())
}

/// Reached by: `crates/server/src/http.rs`, `crates/server/src/connectors/delivery.rs`, `crates/server/src/connectors/runtime.rs`, `crates/server/src/dispatch/connectors.rs`, `crates/protocol/src/connectors.rs`
#[tokio::test]
async fn https_delivers_only_to_a_live_declared_callback() -> Result<(), ProtocolError> {
    let host = Host::open().await;
    let owner = host.token("owner", Role::Admin, None);
    let admin = host.client(&owner.token).await;
    let install = json!({"name":"github", "revision":0});
    admin.call_raw("connector.install", install).await?;
    let save = json!({
        "name":"github", "revision":1,
        "credentials":{"GITHUB_TOKEN":"listener-token", "YUNTA_GITHUB_WEBHOOK_SECRET":"private-hook"},
        "routes":{"r":{"kind":"projects", "items":[{"project":"default"}]}}
    });
    admin.call_raw("connector.save", save).await?;
    let list = admin.call_raw("connector.list", json!({})).await?;
    let github = item(&list, "github");
    assert_eq!(github["state"], "running");
    let callback = github["settings"]["listeners"][0]["callback"]
        .as_str()
        .unwrap();
    assert!(callback.starts_with("/hooks/"));
    let endpoint = github["description"]["endpoints"][0]["path"]
        .as_str()
        .unwrap();
    let base = admin.base_url();
    let url = format!("{base}{callback}{endpoint}");

    let sender = host.sender();
    let payload = " { \"issue\" : 42 }\n";
    let signed = [
        ("content-type", "application/json"),
        ("x-hub-signature-256", "sha256=abc"),
        ("x-github-event", "issues"),
        ("x-github-delivery", "event-42"),
    ];
    let private = [
        ("authorization", "Bearer private"),
        ("cookie", "session=private"),
        ("x-unrelated", "private"),
    ];
    let deliver = |url: &str| {
        let mut request = sender.post(url).body(payload);
        for (name, value) in signed.into_iter().chain(private) {
            request = request.header(name, value);
        }
        request.send()
    };
    let response = deliver(&url).await.unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert!(!response.headers().contains_key("set-cookie"));
    let echoed: Value = response.json().await.unwrap();
    assert_eq!(echoed["method"], "POST");
    assert_eq!(echoed["path"], endpoint);
    assert_eq!(echoed["body"], json!(payload.as_bytes()));
    for (name, value) in signed {
        assert_eq!(echoed["headers"][name], value);
    }
    for (name, _) in private {
        assert!(echoed["headers"].get(name).is_none(), "{name}");
    }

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
    let remove = json!({"name":"github", "revision":2});
    admin.call_raw("connector.remove", remove).await?;
    assert!(deliver(&url).await.unwrap().status().is_client_error());
    Ok(())
}

/// Reached by: `crates/protocol/src/connectors.rs`, `crates/server/src/dispatch/connectors.rs`, `crates/server/src/connectors.rs`
#[tokio::test]
async fn an_install_request_can_only_name_a_bundled_program() -> Result<(), ProtocolError> {
    let host = Host::open().await;
    let owner = host.token("owner", Role::Admin, None);
    let admin = host.client(&owner.token).await;
    for (key, value) in [("program", json!("/tmp/tool")), ("args", json!(["--help"]))] {
        let mut change = json!({"name":"github","revision":0});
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
    assert_eq!(item(&list, "github")["state"], "available");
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
        assert!(connector.get("settings").is_none());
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
