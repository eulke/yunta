//! Each grant test runs in its own process with a private Secret Service outside
//! the daemon data. The verified test program handles the grant and the listener.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::{Json, Router};
use bytes::Bytes;
use hmac::{Hmac, KeyInit, Mac};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::Sha256;
use tokio::net::TcpListener;
use yunta_protocol::connectors::{
    exchange::{Fields, Grant, Refusal, Reply, Request},
    ConnectorField,
};

const CLIENT_SECRET: &str = "synthetic-service-secret";
const ACCESS_TOKEN: &str = "synthetic-access-token";
pub(super) const WEBHOOK_SECRET: &str = "synthetic-webhook-secret";
const TENANT: &str = "5ae0a1a5-780a-4e87-905e-f92054715d84";
const SITE: &str = "https://acme.example";

#[derive(Deserialize)]
pub(super) struct ServiceAccount {
    pub name: String,
    pub fields: [ConnectorField; 5],
    pub headers: Vec<String>,
    access_key: String,
    binding: Binding,
}

#[derive(Deserialize)]
struct Binding {
    fact: String,
    variable: String,
}

pub(super) fn service_account() -> ServiceAccount {
    let catalog: Vec<Value> =
        serde_json::from_str(include_str!(concat!(env!("OUT_DIR"), "/connectors.json"))).unwrap();
    let provider = catalog
        .into_iter()
        .find(|p| p["authentication"] == "service_account")
        .unwrap();
    serde_json::from_value(provider).unwrap()
}

impl ServiceAccount {
    pub fn authorization(&self) -> Value {
        let values = [SITE, TENANT, "service", CLIENT_SECRET, WEBHOOK_SECRET];
        let fields: Fields = self
            .fields
            .iter()
            .zip(values)
            .map(|(field, value)| (field.key.clone(), value.into()))
            .collect();
        json!({"name":self.name, "revision":1, "credentials":fields})
    }

    fn exchange(&self, request: Request) -> Reply {
        match request {
            Request::Issue {
                fields,
                refresh_token,
                now_ms,
            } => {
                let [site, tenant, client, secret, webhook] = &self.fields;
                assert!(refresh_token.is_none());
                assert!(fields[&secret.key] == CLIENT_SECRET);
                assert!(fields[&webhook.key] == WEBHOOK_SECRET);
                assert_eq!(fields[&site.key], SITE);
                assert_eq!(fields[&tenant.key], TENANT);
                if fields[&client.key] == "rejected" {
                    // A provider diagnostic can echo the rejected credential.
                    println!("{}", fields[&secret.key]);
                    return Reply::Refused {
                        reason: Refusal::Credentials,
                    };
                }
                assert_eq!(fields[&client.key], "service");
                let runtime = [
                    (site.key.clone(), fields[&site.key].clone()),
                    (tenant.key.clone(), fields[&tenant.key].clone()),
                    (webhook.key.clone(), fields[&webhook.key].clone()),
                    (self.access_key.clone(), ACCESS_TOKEN.into()),
                ]
                .into();
                Reply::Issued {
                    grant: Box::new(Grant {
                        fields,
                        runtime,
                        expires_at_ms: now_ms + 3_600_000,
                        identity: TENANT.into(),
                        application: None,
                        principal: None,
                        refresh_token: None,
                    }),
                }
            }
            Request::Revoke { token } => {
                assert!(token == ACCESS_TOKEN);
                Reply::Revoked
            }
            Request::Scope { .. } => Reply::Refused {
                reason: Refusal::Permissions,
            },
        }
    }
}

pub(super) fn assert_redacted(reply: &impl serde::Serialize) {
    check_bytes(&serde_json::to_vec(reply).unwrap());
}

fn check_bytes(bytes: &[u8]) {
    let text = String::from_utf8_lossy(bytes);
    for secret in [CLIENT_SECRET, ACCESS_TOKEN, WEBHOOK_SECRET] {
        assert!(!text.contains(secret), "connector credential escaped");
    }
}

pub(super) fn check_files(root: &Path) {
    for entry in fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            check_files(&entry.path());
        } else if kind.is_file() {
            check_bytes(&fs::read(entry.path()).unwrap());
        }
    }
}

const SECRET_SERVICE: &str = r#"#!/bin/sh
set -eu
umask 077
action=$1
shift
if [ "$action" = store ]; then
    [ "$1" = --label=Yunta ]
    shift
fi
[ "$#" = 2 ] && [ "$1" = yunta-connector ] || exit 2
case "$2" in *[!a-z0-9-]*) exit 2 ;; yunta-*) ;; *) exit 2 ;; esac
key="${0%/*}/$2"
case "$action" in
    lookup) [ -f "$key" ] || exit 1; cat "$key" ;;
    store) set -C; cat > "$key" ;;
    clear) [ -f "$key" ] || exit 1; rm "$key" ;;
    *) exit 2 ;;
esac
"#;

pub(super) async fn run_with_store(test: &str) -> bool {
    if std::env::var("YUNTA_TEST_CONNECTOR").as_deref() == Ok(test) {
        assert!(std::env::var_os("YUNTA_CONNECTOR_STORES").is_some());
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .init();
        return false;
    }
    let dir = tempfile::tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let vendor = dir.path().join("secret-tool");
    fs::write(&vendor, SECRET_SERVICE).unwrap();
    fs::set_permissions(&vendor, fs::Permissions::from_mode(0o700)).unwrap();
    let config = dir.path().join("stores.json");
    let settings =
        json!({"deployment":"test", "standalone":{"kind":"secret_service", "executable":vendor}});
    fs::write(&config, settings.to_string()).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();

    let output = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env_clear()
        .env("YUNTA_TEST_CONNECTOR", test)
        .env("YUNTA_CONNECTOR_STORES", config)
        .output()
        .await
        .unwrap();
    check_bytes(&output.stdout);
    check_bytes(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        fs::read_dir(dir.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("yunta-")
        }),
        "revocation must retire the external keys"
    );
    true
}

pub(super) const BRIDGE: &str = r#"#!/bin/sh
set -eu
case "$YUNTA_CONNECTOR_MODE" in
    exchange|discover) [ "$#" = 0 ] || exit 1 ;;
    run)
        [ "$#" = 4 ] && [ "$1" = --listen ] && [ "$3" = --reader ] || exit 1
        export TEST_LISTEN="$2" TEST_READER="$4" ;;
    *) exit 1 ;;
esac
# Swap streams so test output goes to stderr and only protocol replies reach stdout.
exec "${0%/*}/listener" --ignored --exact fixture::test_listener --nocapture 3>&2 2>&1 1>&3 3>&-
"#;

pub(super) fn signature(secret: &str, bytes: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(bytes);
    format!("sha256={}", const_hex::encode(mac.finalize().into_bytes()))
}

#[tokio::test]
#[ignore = "the managed connector starts this test as a child process"]
async fn test_listener() {
    let Ok(mode) = std::env::var("YUNTA_CONNECTOR_MODE") else {
        return;
    };
    for (_, value) in std::env::vars() {
        check_bytes(value.as_bytes());
    }
    for arg in std::env::args() {
        check_bytes(arg.as_bytes());
    }
    let provider = service_account();
    let mut fields = String::new();
    std::io::stdin().read_line(&mut fields).unwrap();
    if mode == "exchange" {
        let reply = provider.exchange(serde_json::from_str(&fields).unwrap());
        eprintln!("{}", serde_json::to_string(&reply).unwrap());
        return;
    }
    let fields: Fields = serde_json::from_str(&fields).unwrap();
    let [_, _, _, client_secret, webhook] = &provider.fields;
    assert!(!fields.contains_key(&client_secret.key));
    assert!(fields[&provider.access_key] == ACCESS_TOKEN);
    let secret = &fields[&webhook.key];
    assert!(secret == WEBHOOK_SECRET);
    if mode == "discover" {
        eprintln!(
            "{}",
            json!({"account":"review-bot","sources":[
                {"id":"r","title":"Review","facts":{(provider.binding.fact):"R"}}
            ]})
        );
        return;
    }
    assert_eq!(
        std::env::var(&provider.binding.variable).unwrap(),
        r#"["R"]"#
    );
    let address = std::env::var("TEST_LISTEN").unwrap();
    let listener = TcpListener::bind(address).await.unwrap();
    let secret = secret.to_owned();
    let echo = Router::new().fallback(
        move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| async move {
            if !headers
                .get("x-hub-signature-256")
                .is_some_and(|h| h == signature(&secret, &body).as_str())
            {
                return Err(StatusCode::UNAUTHORIZED);
            }
            let dir = std::env::var("YUNTA_DATA_DIR").unwrap();
            let receipt = std::env::var("YUNTA_CONNECTOR_RECEIPT").unwrap();
            fs::write(
                Path::new(&dir).join(format!("signed-delivery-{receipt}")),
                [],
            )
            .unwrap();
            let headers: BTreeMap<_, _> = headers
                .iter()
                .map(|(name, value)| (name.as_str(), value.to_str().unwrap()))
                .collect();
            let request = json!({
                "method": method.as_str(), "path": uri.path(),
                "headers": headers, "body": body.as_ref()
            });
            Ok((
                StatusCode::ACCEPTED,
                [("set-cookie", "child=private")],
                Json(request),
            ))
        },
    );
    eprintln!("ready");
    axum::serve(listener, echo).await.unwrap();
}
