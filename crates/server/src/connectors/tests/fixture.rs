//! The installed test program runs in its own process. It accepts the bundled
//! registration fields, spends each refresh token once and records only actions.

use std::io::Write;

use yunta_protocol::connectors::exchange::{Fields, Reply, Request};
use yunta_protocol::connectors::manifest::ListenerPurpose;

use super::*;

pub(super) const PROGRAM: &str = r#"#!/bin/sh
set -eu
case "$YUNTA_CONNECTOR_MODE" in
    exchange|discover|forge) test "$#" = 0 ;;
    run)
        test "$#" = 4 && test "$1" = --listen && test "$3" = --reader || exit 1
        export TEST_ADDRESS="$2" TEST_READER="$4" ;;
    *) exit 1 ;;
esac
# Send the test runner's progress to stderr and the exchange reply to stdout.
exec "${0%/*}/fixture" --ignored --exact connectors::tests::fixture::connector --nocapture 3>&2 2>&1 1>&3 3>&-
"#;

pub(super) const CODE: &str = "fixture-consent-code";
pub(super) const REDIRECT: &str = "https://team.invalid/connectors/callback";
const CLIENT_SECRET: &str = "fixture-client-secret";
const SIGNING_SECRET: &str = "fixture-webhook-secret";
const BEARER: &str = "fixture-bearer-";
const RENEWAL: &str = "fixture-renewal-";

pub(super) fn redacted(bytes: &[u8]) {
    let contents = String::from_utf8_lossy(bytes);
    for secret in [
        CLIENT_SECRET,
        SIGNING_SECRET,
        BEARER,
        RENEWAL,
        CODE,
        "synthetic-secret",
        "secret-app-value",
        "rotating-refresh",
        "scoped-alpha",
        "scoped-beta",
    ] {
        assert!(!contents.contains(secret), "connector credential escaped");
    }
}

pub(super) fn registration(manifest: &Manifest) -> Fields {
    let consent = manifest.description.consent.as_ref().unwrap();
    manifest
        .description
        .fields
        .iter()
        .map(|field| {
            let value = if field.key == consent.client_field {
                "client"
            } else if field.key == manifest.signature_key {
                SIGNING_SECRET
            } else {
                assert_eq!(field.kind, ConnectorFieldKind::Secret);
                CLIENT_SECRET
            };
            (field.key.clone(), value.into())
        })
        .collect()
}

pub(super) fn synthetic(manifest: &Manifest) -> Grant {
    let fields = if manifest.description.consent.is_some() {
        registration(manifest)
    } else {
        manifest
            .description
            .fields
            .iter()
            .filter(|f| {
                matches!(
                    f.kind,
                    ConnectorFieldKind::PrivateKey | ConnectorFieldKind::Secret
                )
            })
            .map(|f| (f.key.clone(), "secret-app-value".into()))
            .collect()
    };
    Grant {
        fields,
        runtime: [(manifest.access_key.clone(), "synthetic-secret".into())].into(),
        expires_at_ms: u64::MAX,
        identity: "tenant".into(),
        application: manifest.callback.as_ref().map(|_| "app".into()),
        principal: None,
        refresh_token: manifest
            .description
            .consent
            .as_ref()
            .map(|_| "rotating-refresh".into()),
    }
}

fn exchange(manifest: &Manifest, request: Request) -> Reply {
    let mut calls = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("calls")
        .unwrap();
    match request {
        Request::Issue {
            mut fields,
            refresh_token,
            now_ms,
        } => {
            let previous = fs::read_to_string("calls")
                .unwrap()
                .lines()
                .filter(|line| matches!(*line, "issue" | "renew"))
                .count();
            if let Some(refresh) = refresh_token {
                writeln!(calls, "renew").unwrap();
                assert_eq!(refresh, format!("{RENEWAL}{previous}"));
            } else {
                writeln!(calls, "issue").unwrap();
                assert_eq!(previous, 0);
                assert_eq!(fields.remove("OAUTH_CODE").as_deref(), Some(CODE));
                assert_eq!(
                    fields.remove("OAUTH_REDIRECT_URI").as_deref(),
                    Some(REDIRECT)
                );
            }
            assert_eq!(fields, registration(manifest));
            let generation = previous + 1;
            let mut grant = Grant {
                fields,
                runtime: [
                    (manifest.access_key.clone(), format!("{BEARER}{generation}")),
                    (manifest.signature_key.clone(), SIGNING_SECRET.into()),
                ]
                .into(),
                expires_at_ms: now_ms + 43_200_000,
                identity: "tenant".into(),
                application: Some("app".into()),
                principal: Some("bot".into()),
                refresh_token: Some(format!("{RENEWAL}{generation}")),
            };
            match fs::read_to_string("reply").as_deref() {
                Ok("identity") => grant.identity = "other".into(),
                Ok("application") => grant.application = Some("other".into()),
                Ok("principal") => grant.principal = Some("other".into()),
                Ok("expired") => grant.expires_at_ms = now_ms,
                Ok("due") => grant.expires_at_ms = now_ms + 120_000,
                Ok("missing_token") => grant.runtime.clear(),
                Ok("client_secret") => {
                    grant.runtime.insert("extra".into(), CLIENT_SECRET.into());
                }
                Ok("refresh_token") => {
                    grant
                        .runtime
                        .insert("extra".into(), grant.refresh_token.clone().unwrap());
                }
                _ => {}
            }
            Reply::Issued {
                grant: Box::new(grant),
            }
        }
        Request::Revoke { token } => {
            if manifest.description.consent.is_some() {
                if token == format!("{BEARER}1") {
                    writeln!(calls, "retire").unwrap();
                    if Path::new("reject-retirement").is_file() {
                        return Reply::Refused {
                            reason: yunta_protocol::connectors::exchange::Refusal::Unavailable,
                        };
                    }
                    return Reply::Revoked;
                }
                assert_eq!(token, format!("{BEARER}2"));
            } else if let Some(source) = token.strip_prefix("scoped-") {
                assert!(matches!(source, "alpha" | "beta"));
                fs::write(format!("released-{source}"), []).unwrap();
                return Reply::Revoked;
            } else {
                assert_eq!(token, "synthetic-secret");
            }
            writeln!(calls, "revoke").unwrap();
            Reply::Revoked
        }
        Request::Scope {
            fields,
            source,
            forge,
            ..
        } => {
            if let Some(forge) = forge {
                use yunta_protocol::connectors::exchange::{ForgeAccess, Refusal};
                writeln!(calls, "grant {source} {forge:?}").unwrap();
                if (Path::new("refuse-checks").is_file()
                    && matches!(
                        forge,
                        ForgeAccess::Observe { ci: true, .. } | ForgeAccess::PublishCheck
                    ))
                    || (Path::new("refuse-comparison").is_file()
                        && matches!(
                            forge,
                            ForgeAccess::Observe {
                                mergeability: true,
                                ..
                            }
                        ))
                {
                    return Reply::Refused {
                        reason: Refusal::Permissions,
                    };
                }
            }
            assert_eq!(fields, synthetic(manifest).fields);
            Reply::Scoped {
                token: format!("scoped-{source}"),
            }
        }
    }
}

#[test]
#[ignore = "the verified program starts this process"]
fn connector() {
    let Ok(mode) = std::env::var("YUNTA_CONNECTOR_MODE") else {
        return;
    };
    let root = std::env::current_dir().unwrap();
    let manifests: Vec<Manifest> =
        serde_json::from_str(include_str!(concat!(env!("OUT_DIR"), "/connectors.json"))).unwrap();
    let manifest = manifests
        .into_iter()
        .find(|m| root.ends_with(m.description.name.as_str()))
        .unwrap();
    for arg in std::env::args().chain(std::env::vars().map(|(_, value)| value)) {
        redacted(arg.as_bytes());
    }
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
    if mode == "exchange" {
        let reply = exchange(&manifest, serde_json::from_str(&line).unwrap());
        eprintln!("{}", serde_json::to_string(&reply).unwrap());
        return;
    }
    if mode == "forge" {
        use yunta_forge::program::{Operation, Request};
        let request: Request = serde_json::from_str(&line).unwrap();
        assert_eq!(request.token, format!("scoped-{}", request.source));
        assert_eq!(request.repository, format!("org/{}", request.source));
        let repository = request.repository.clone();
        let response = match request.into_operation() {
            Operation::DefaultBranch => json!({"kind":"default_branch","branch":"trunk"}),
            Operation::ObservePullRequest { number, .. } => json!({
                "kind":"observed",
                "observation":{
                    "record":{"number":number,"url":format!("https://example.test/{repository}/changes/{number}"),
                        "head_branch":"work","base_branch":"trunk","head_sha":"abc",
                        "title":"Change","body":"","state":"open","draft":false},
                    "facts":{"head_sha":"abc","auto_merge":false,"unresolved_threads":2,"mergeable":true,
                        "ci":{"head_sha":"abc","evaluated_sha":"abc","state":"passed",
                              "checks":[{"name":"test","state":"passed","url":null}]}}
                }
            }),
            _ => json!({"kind":"auth_refused"}),
        };
        eprintln!("{response}");
        return;
    }
    let mut fields: Fields = serde_json::from_str(&line).unwrap();
    let token = fields.remove(&manifest.access_key);
    if token
        .as_ref()
        .is_some_and(|token| token.starts_with(BEARER))
    {
        assert_eq!(
            fields.remove(&manifest.signature_key).as_deref(),
            Some(SIGNING_SECRET)
        );
    }
    if mode == "discover" {
        let token = token.unwrap();
        assert!(fields.is_empty());
        assert!(token == "synthetic-secret" || token.starts_with(BEARER));
        let fact = manifest
            .binding
            .as_ref()
            .map_or("project", |b| b.fact.as_str());
        let sources = ["alpha", "beta"].map(|id| {
            let value = if manifest.forge {
                format!("org/{id}")
            } else {
                id.to_owned()
            };
            let mut source = json!({"id":id,"title":id,"facts":{(fact):value}});
            if manifest.forge && !Path::new("omit-host").exists() {
                source["repository_host"] = json!("example.test");
            }
            source
        });
        eprintln!(
            "{}",
            json!({"account":"bot","account_label":"Acme","sources":sources})
        );
        return;
    }
    assert_eq!(mode, "run");
    assert!(fields.remove("YUNTA_TOKEN").is_some());
    assert!(fields.is_empty());
    let purpose =
        ListenerPurpose::parse(&std::env::var(ListenerPurpose::VARIABLE).unwrap()).unwrap();
    assert_eq!(purpose.accepts_work(), token.is_some());
    assert!(manifest.forge || !purpose.sends_notices());
    if manifest.per_source {
        let source = std::env::var("YUNTA_CONNECTOR_SOURCE").unwrap();
        if let Some(token) = token {
            assert_eq!(token, format!("scoped-{source}"));
        }
        assert_eq!(
            std::env::var(&manifest.binding.unwrap().variable).unwrap(),
            if manifest.forge {
                format!("org/{source}")
            } else {
                source
            }
        );
    }
    eprintln!("ready");
    line.clear();
    std::io::stdin().read_line(&mut line).unwrap();
}
