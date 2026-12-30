//! The provider spends a consent code or refresh token once. A lost receipt
//! leaves a sealed grant for a fresh dispatcher to recover without another exchange.

use url::Url;

use super::*;

fn actor(id: &str, session: &str) -> AuthContext {
    AuthContext {
        web_session: Some(session.into()),
        ..AuthContext::local_admin(id.into())
    }
}

async fn start(d: &Dispatcher, owner: &AuthContext) -> (Value, String) {
    d.set_public_base_url("https://team.invalid".into());
    let list = call(d, owner, "connector.list", json!({})).await.unwrap();
    assert_eq!(list["consent_redirect"], fixture::REDIRECT);
    let manifest = &program(d).manifest;
    let request = json!({
        "name":manifest.description.name,
        "revision":1,
        "credentials":fixture::registration(manifest)
    });
    let result = call(d, owner, "connector.authorize", request)
        .await
        .unwrap();
    pending(manifest, result)
}

pub(super) fn pending(manifest: &Manifest, result: Value) -> (Value, String) {
    let consent = manifest.description.consent.as_ref().unwrap();
    fixture::redacted(&serde_json::to_vec(&result).unwrap());
    assert_eq!(result["kind"], "consent");
    let mut url = Url::parse(result["url"].as_str().unwrap()).unwrap();
    let pending_id = result["pending_id"].as_str().unwrap();
    assert!(!url.as_str().contains(pending_id));
    let query: BTreeMap<_, _> = url.query_pairs().into_owned().collect();
    url.set_query(None);
    assert_eq!(url.as_str(), consent.url);
    assert_eq!(query["client_id"], "client");
    assert_eq!(query["scope"], consent.scope);
    assert_eq!(query["redirect_uri"], fixture::REDIRECT);
    let state = &query["state"];
    assert_ne!(state, pending_id);
    (json!({"pending_id":pending_id}), state.clone())
}

pub(super) fn callback(state: &str) -> String {
    format!("code={}&state={state}", fixture::CODE)
}

/// Reached by: `crates/server/src/connectors/consent.rs`, `crates/server/src/connectors/supervision.rs`
#[tokio::test]
async fn reusing_an_app_requires_the_same_registration_at_completion() {
    let (_tmp, d) = installed(AuthorizationCode).await;
    let program = program(&d);
    fs::write(program.root.join("reply"), "due").unwrap();
    let first = connect(&d).await;
    let owner = actor("alice", "first");
    let request = json!({
        "name":first.provider, "revision":1, "registration":first.id, "credentials":{}
    });
    let consent = call(&d, &owner, "connector.authorize", request)
        .await
        .unwrap();
    let (input, state) = pending(&program.manifest, consent);
    assert!(d.connectors.consent_callback(&callback(&state)));
    d.connectors.reconcile_all(&d, now_ms()).await.unwrap();
    let error = call(&d, &owner, "connector.complete", input)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Conflict);
    assert_eq!(
        fs::read_to_string(program.root.join("calls")).unwrap(),
        "issue\nrenew\nretire\n"
    );
}

/// Reached by: `crates/server/src/connectors/authorization.rs`, `crates/server/src/connectors/lifecycle.rs`, `crates/server/src/connectors/supervision.rs`
#[tokio::test]
async fn consent_needs_a_second_persons_approval_before_renewal() {
    let (_tmp, d) = installed(AuthorizationCode).await;
    access::policy(
        &d,
        ConnectorLimits {
            require_approval: true,
            ..Default::default()
        },
    );
    let first = connect(&d).await;
    let calls = program(&d).root.join("calls");
    d.connectors
        .reconcile_all(&d, first.expires_at_ms)
        .await
        .unwrap();
    assert_eq!(fs::read_to_string(&calls).unwrap(), "issue\n");
    let approve = json!({"connection":first.id,"revision":first.revision,"action":"approve"});
    let owner = actor("alice", "first");
    let reviewer = actor("bob", "second");
    for (who, can_approve) in [(&owner, false), (&reviewer, true)] {
        let list = call(&d, who, "connector.list", json!({})).await.unwrap();
        let item = list["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["description"]["name"] == first.provider.as_str())
            .unwrap();
        let account = &item["connections"][0];
        assert_eq!(account["state"], "awaiting_approval");
        assert_eq!(account["requested_by"], "alice");
        assert_eq!(account["permissions"]["approve"], can_approve);
        fixture::redacted(&serde_json::to_vec(&list).unwrap());
    }
    let denied = call(&d, &owner, "connector.control", approve.clone())
        .await
        .unwrap_err();
    assert_eq!(denied.code, ErrorCode::Forbidden);
    call(&d, &reviewer, "connector.control", approve)
        .await
        .unwrap();
    d.connectors
        .reconcile_all(&d, first.expires_at_ms)
        .await
        .unwrap();
    assert_eq!(
        fs::read_to_string(&calls).unwrap(),
        "issue\nrenew\nretire\n"
    );
}

async fn connect(d: &Dispatcher) -> Connection {
    let owner = actor("alice", "first");
    let (input, state) = start(d, &owner).await;
    assert_eq!(
        call(d, &owner, "connector.complete", input.clone())
            .await
            .unwrap()["kind"],
        "waiting"
    );
    let query = callback(&state);
    assert!(!d
        .connectors
        .consent_callback(&format!("{query}&state=other")));
    assert!(!d
        .connectors
        .consent_callback(&format!("{query}&error=denied")));
    assert!(d.connectors.consent_callback(&query));
    assert!(!d.connectors.consent_callback(&query));
    for wrong in [actor("alice", "other"), actor("bob", "first")] {
        let error = call(d, &wrong, "connector.complete", input.clone())
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Forbidden);
    }
    let assigned = call(d, &owner, "connector.complete", input.clone())
        .await
        .unwrap();
    assert_eq!(assigned["kind"], "connected");
    fixture::redacted(&serde_json::to_vec(&assigned).unwrap());
    assert!(call(d, &owner, "connector.complete", input.clone())
        .await
        .is_err());
    let id = name(assigned["connection"].as_str().unwrap());
    let entry = d.connectors.registry().unwrap().get(&id).unwrap().clone();
    let audit = call(d, &owner, "audit.export", json!({})).await.unwrap();
    let rows = audit["jsonl"].as_str().unwrap();
    assert!(!rows.contains(input["pending_id"].as_str().unwrap()));
    assert!(!rows.contains(&state));
    fixture::redacted(rows.as_bytes());
    entry
}

fn protected(root: &Path) {
    for item in fs::read_dir(root).unwrap() {
        let item = item.unwrap();
        let kind = item.file_type().unwrap();
        if kind.is_dir() {
            protected(&item.path());
        } else if kind.is_file() {
            fixture::redacted(&fs::read(item.path()).unwrap());
        }
    }
}

/// Reached by: `crates/server/src/connectors/consent.rs`, `crates/server/src/dispatch/connectors.rs`
#[tokio::test]
async fn a_cancelled_expired_or_replayed_consent_never_spends_an_authorization_code() {
    let (_tmp, d) = installed(AuthorizationCode).await;
    let owner = actor("alice", "first");
    let (mut input, state) = start(&d, &owner).await;
    input["cancel"] = json!(true);
    assert_eq!(
        call(&d, &owner, "connector.complete", input).await.unwrap()["kind"],
        "cancelled"
    );
    assert!(!d.connectors.consent_callback(&callback(&state)));
    let (input, state) = start(&d, &owner).await;
    assert!(d
        .connectors
        .consent_callback(&format!("state={state}&error=access_denied")));
    assert!(!d.connectors.consent_callback(&callback(&state)));
    assert_eq!(
        call(&d, &owner, "connector.complete", input).await.unwrap()["kind"],
        "cancelled"
    );
    let (input, state) = start(&d, &owner).await;
    d.connectors.consent.expire(u64::MAX);
    assert!(!d.connectors.consent_callback(&callback(&state)));
    assert!(call(&d, &owner, "connector.complete", input).await.is_err());
    assert!(d.connectors.registry().unwrap().entries.is_empty());
    assert!(!program(&d).root.join("calls").exists());
}

/// Reached by: `crates/server/src/connectors/supervision.rs`, `crates/server/src/dispatch.rs`, `crates/server/src/connectors/vault.rs`
#[tokio::test]
async fn sealed_rotation_survives_a_restart_and_a_locked_store_defers_revocation() {
    let (tmp, d) = installed(AuthorizationCode).await;
    let owner = actor("alice", "first");
    let first = connect(&d).await;
    let calls = program(&d).root.join("calls");
    fs::write(tmp.path().join("lose-receipt"), []).unwrap();
    d.connectors
        .reconcile_all(&d, first.expires_at_ms)
        .await
        .unwrap();
    let registry = d.connectors.registry().unwrap();
    assert_eq!(registry.get(&first.id).unwrap().revision, first.revision);
    assert!(registry.staged.contains_key(&first.id));
    assert_eq!(fs::read_to_string(&calls).unwrap(), "issue\nrenew\n");
    protected(&tmp.path().join("data"));
    drop(d);

    let d = open(tmp.path());
    let c = &d.connectors;
    c.reconcile_all(&d, now_ms()).await.unwrap();
    let current = c.registry().unwrap().get(&first.id).unwrap().clone();
    assert_eq!(current.revision, first.revision + 1);
    assert_eq!(current.provider, first.provider);
    assert_eq!(current.authentication, AuthorizationCode);
    assert_eq!(current.expires_at_ms, first.expires_at_ms + 43_200_000);
    assert_eq!(
        fs::read_to_string(&calls).unwrap(),
        "issue\nrenew\nretire\n"
    );
    assert!(c.read_grant(&first.secret()).await.is_err());
    let active = c.read_grant(&current.secret()).await.unwrap();
    let manifest = &program(&d).manifest;
    assert_eq!(active.runtime[&manifest.access_key], "fixture-bearer-2");
    assert_eq!(active.refresh_token.as_deref(), Some("fixture-renewal-2"));
    assert_eq!(active.fields, fixture::registration(manifest));
    assert_eq!(active.identity, "tenant");
    assert_eq!(active.application.as_deref(), Some("app"));
    assert_eq!(active.principal.as_deref(), Some("bot"));
    assert_eq!(active.expires_at_ms, current.expires_at_ms);
    let backup = tmp.path().join("backup");
    call(&d, &owner, "daemon.backup", json!({"destination":backup}))
        .await
        .unwrap();
    assert!(backup.join("yunta.db").is_file());
    protected(&backup);

    let tool = tmp.path().join("keys");
    fs::rename(&tool, tmp.path().join("offline")).unwrap();
    let input = json!({"connection":current.id,"revision":current.revision,"action":"revoke"});
    assert!(call(&d, &owner, "connector.control", input).await.is_err());
    assert!(c.registry().unwrap().get(&current.id).unwrap().removing());
    assert!(c.routing(&current.id).is_err());
    assert_eq!(
        fs::read_to_string(&calls).unwrap(),
        "issue\nrenew\nretire\n"
    );
    fs::rename(tmp.path().join("offline"), &tool).unwrap();
    let hold = tmp.path().join("hold-retirement");
    fs::write(&hold, []).unwrap();
    c.reconcile_all(&d, now_ms()).await.unwrap();
    assert!(c.registry().unwrap().get(&current.id).unwrap().status == Status::Retiring);
    assert_eq!(
        fs::read_to_string(&calls).unwrap(),
        "issue\nrenew\nretire\nrevoke\n"
    );
    fs::remove_file(hold).unwrap();
    c.reconcile_all(&d, now_ms()).await.unwrap();
    assert!(c.registry().unwrap().entries.is_empty());
    assert!(c.read_grant(&current.secret()).await.is_err());
    assert_eq!(
        fs::read_to_string(&calls).unwrap(),
        "issue\nrenew\nretire\nrevoke\n"
    );
    let audit = call(&d, &owner, "audit.export", json!({})).await.unwrap();
    let rows: Vec<Value> = audit["jsonl"]
        .as_str()
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    for (action, allowed) in [
        ("renew", false),
        ("revoke", false),
        ("retire", false),
        ("retire", true),
    ] {
        assert!(
            rows.iter().any(
                |record| record["connector"]["connection"] == current.id.as_str()
                    && record["connector"]["provider"] == current.provider.as_str()
                    && record["connector"]["action"] == action
                    && record["allowed"] == allowed
            ),
            "missing {action} audit"
        );
    }
    fixture::redacted(&serde_json::to_vec(&audit).unwrap());
    protected(&tmp.path().join("data"));
}

/// Reached by: `crates/server/src/connectors/records.rs`, `crates/server/src/connectors/supervision.rs`
#[tokio::test]
async fn an_abandoned_single_use_exchange_cannot_be_retried_or_resumed_as_a_live_connection() {
    let (_tmp, d) = installed(AuthorizationCode).await;
    let first = connect(&d).await;
    let c = &d.connectors;
    c.stage(
        &first.id,
        &first.provider,
        None,
        Some(first.revision),
        Intent::Renew,
    )
    .unwrap();
    c.reconcile_all(&d, now_ms()).await.unwrap();
    let entry = c.registry().unwrap().get(&first.id).unwrap().clone();
    assert!(entry.status == Status::Reconnect);
    let owner = actor("alice", "first");
    for action in ["suspend", "resume"] {
        let control = json!({"connection":entry.id,"revision":entry.revision,"action":action});
        assert!(call(&d, &owner, "connector.control", control)
            .await
            .is_err());
    }
    c.reconcile_all(&d, entry.expires_at_ms).await.unwrap();
    assert_eq!(
        fs::read_to_string(program(&d).root.join("calls")).unwrap(),
        "issue\n"
    );
}

/// Reached by: `crates/server/src/connectors/authorization.rs`, `crates/protocol/src/connectors/exchange.rs`
#[tokio::test]
async fn invalid_grants_and_runtime_registration_secrets_never_reach_discovery() {
    for (reply, rule) in [
        ("expired", "connector_provider"),
        ("missing_token", "connector_provider"),
        ("client_secret", "connector_owner"),
        ("refresh_token", "connector_owner"),
    ] {
        let (tmp, d) = installed(AuthorizationCode).await;
        let owner = actor("alice", "first");
        let (input, state) = start(&d, &owner).await;
        fs::write(program(&d).root.join("reply"), reply).unwrap();
        assert!(d.connectors.consent_callback(&callback(&state)));
        let error = call(&d, &owner, "connector.complete", input)
            .await
            .unwrap_err();
        assert_eq!(error.rule.as_deref(), Some(rule), "{reply}");
        fixture::redacted(&serde_json::to_vec(&error).unwrap());
        assert_eq!(
            fs::read_to_string(program(&d).root.join("calls")).unwrap(),
            "issue\n"
        );
        assert!(d.connectors.registry().unwrap().entries.is_empty());
        protected(&tmp.path().join("data"));
    }
}

/// Reached by: `crates/server/src/connectors/supervision.rs`, `crates/protocol/src/connectors/exchange.rs`
#[tokio::test]
async fn a_refresh_cannot_change_the_account_app_or_principal() {
    for reply in ["identity", "application", "principal"] {
        let (_tmp, d) = installed(AuthorizationCode).await;
        let first = connect(&d).await;
        fs::write(program(&d).root.join("reply"), reply).unwrap();
        let c = &d.connectors;
        c.reconcile_all(&d, first.expires_at_ms).await.unwrap();
        let entry = c.registry().unwrap().get(&first.id).unwrap().clone();
        assert!(entry.status == Status::Reconnect, "{reply}");
        assert!(entry.credential == first.credential);
        assert!(c.routing(&entry.id).is_err());
        c.reconcile_all(&d, first.expires_at_ms).await.unwrap();
        assert_eq!(
            fs::read_to_string(program(&d).root.join("calls")).unwrap(),
            "issue\nrenew\nrevoke\n"
        );
    }
}

/// Provider rejection keeps a superseded grant recoverable until revocation succeeds.
/// Reached by: `crates/server/src/connectors/lifecycle.rs`, `crates/server/src/connectors/records.rs`
#[tokio::test]
async fn replacement_retries_revocation_without_retiring_the_active_grant() {
    let (tmp, d) = installed(AuthorizationCode).await;
    let first = connect(&d).await;
    let refusal = program(&d).root.join("reject-retirement");
    fs::write(&refusal, []).unwrap();
    let calls = program(&d).root.join("calls");
    d.connectors
        .reconcile_all(&d, first.expires_at_ms)
        .await
        .unwrap();
    let active = d
        .connectors
        .registry()
        .unwrap()
        .get(&first.id)
        .unwrap()
        .clone();
    assert!(first.credential != active.credential);
    assert!(d.connectors.read_grant(&first.secret()).await.is_ok());
    assert_eq!(
        fs::read_to_string(&calls).unwrap(),
        "issue\nrenew\nretire\n"
    );
    drop(d);

    fs::remove_file(refusal).unwrap();
    let d = open(tmp.path());
    d.connectors.reconcile_all(&d, now_ms()).await.unwrap();
    assert!(d.connectors.read_grant(&first.secret()).await.is_err());
    assert!(d.connectors.read_grant(&active.secret()).await.is_ok());
    assert!(d.connectors.registry().unwrap().retired.is_empty());
    assert_eq!(
        fs::read_to_string(calls).unwrap(),
        "issue\nrenew\nretire\nretire\n"
    );
}

/// Reached by: `crates/server/src/connectors/authorization.rs`, `crates/server/src/connectors/vault.rs`
#[tokio::test]
async fn an_initial_grant_the_store_refuses_is_revoked_without_writing_a_fallback() {
    let (tmp, d) = installed(AuthorizationCode).await;
    let owner = actor("alice", "first");
    let (input, state) = start(&d, &owner).await;
    assert!(d.connectors.consent_callback(&callback(&state)));
    fs::write(tmp.path().join("refuse-store"), []).unwrap();
    let error = call(&d, &owner, "connector.complete", input)
        .await
        .unwrap_err();
    fixture::redacted(&serde_json::to_vec(&error).unwrap());
    assert!(d.connectors.registry().unwrap().entries.is_empty());
    protected(&tmp.path().join("data"));
    assert_eq!(
        fs::read_to_string(program(&d).root.join("calls")).unwrap(),
        "issue\nretire\n"
    );
}

/// Reached by: `crates/server/src/connectors/supervision.rs`, `crates/server/src/connectors/vault.rs`
#[tokio::test]
async fn a_refused_rotation_revokes_only_the_unsaved_token_and_does_not_replay() {
    let (tmp, d) = installed(AuthorizationCode).await;
    let first = connect(&d).await;
    fs::write(tmp.path().join("refuse-store"), []).unwrap();
    d.connectors
        .reconcile_all(&d, first.expires_at_ms)
        .await
        .unwrap();
    let d = open(tmp.path());
    d.connectors
        .reconcile_all(&d, first.expires_at_ms)
        .await
        .unwrap();
    let latest = d.connectors.registry().unwrap();
    let entry = latest.get(&first.id).unwrap();
    assert!(entry.status == Status::Reconnect);
    assert!(entry.credential == first.credential);
    assert!(d.connectors.read_grant(&first.secret()).await.is_ok());
    assert_eq!(
        fs::read_to_string(program(&d).root.join("calls")).unwrap(),
        "issue\nrenew\nrevoke\n"
    );
    protected(&tmp.path().join("data"));
}
