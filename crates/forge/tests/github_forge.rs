//! Integration tests exercising [`GitHubForge`] against a real local TCP HTTP server double.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use yunta_forge::github::{GitHubForge, GitHubForgeConfig};
use yunta_forge::port::{
    CommitCheckSpec, ForgeError, ForgePort, PullRequestSpec, PullRequestState,
};

#[derive(Default)]
struct ServerState {
    expected_token: String,
    fail_once_429: bool,
    check_runs_forbidden: bool,
    pr_etag: String,
    reviews_etag: String,
    pr_head_sha: String,
    pr_state: String,
    pr_merged: bool,
    reviews: Vec<Value>,
    comments: Vec<String>,
    check_runs: Vec<Value>,
    commit_statuses: Vec<Value>,
    not_modified_hits: usize,
    requests: Vec<(String, String)>,
}

async fn spawn_fake_github(state: Arc<Mutex<ServerState>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let st = Arc::clone(&state);
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r);
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                    return;
                }
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or("").to_string();
                let path = parts.next().unwrap_or("").to_string();

                let mut headers = BTreeMap::new();
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        break;
                    }
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = trimmed.split_once(':') {
                        let key = k.trim().to_ascii_lowercase();
                        let val = v.trim().to_string();
                        if key == "content-length" {
                            content_len = val.parse().unwrap_or(0);
                        }
                        headers.insert(key, val);
                    }
                }

                let mut body = vec![0u8; content_len];
                if content_len > 0 {
                    let _ = reader.read_exact(&mut body).await;
                }
                let body_val: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));

                let (status_line, extra_headers, resp_body) =
                    handle_req(&st, &method, &path, &headers, &body_val);

                let mut resp = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                    resp_body.len()
                );
                for (k, v) in extra_headers {
                    resp.push_str(&format!("{k}: {v}\r\n"));
                }
                resp.push_str("\r\n");
                resp.push_str(&resp_body);
                let _ = w.write_all(resp.as_bytes()).await;
                let _ = w.flush().await;
            });
        }
    });
    format!("http://{addr}")
}

fn handle_req(
    state: &Arc<Mutex<ServerState>>,
    method: &str,
    path: &str,
    headers: &BTreeMap<String, String>,
    body: &Value,
) -> (String, Vec<(String, String)>, String) {
    let mut g = state.lock().unwrap();
    g.requests.push((method.to_string(), path.to_string()));

    let want_auth = format!("Bearer {}", g.expected_token);
    if headers.get("authorization").map(String::as_str) != Some(want_auth.as_str()) {
        return (
            "401 Unauthorized".to_string(),
            Vec::new(),
            json!({"message": "Bad credentials"}).to_string(),
        );
    }

    if g.fail_once_429 {
        g.fail_once_429 = false;
        return (
            "429 Too Many Requests".to_string(),
            vec![("Retry-After".to_string(), "0".to_string())],
            json!({"message": "rate limit"}).to_string(),
        );
    }

    let (route_path, query) = path.split_once('?').unwrap_or((path, ""));
    match (method, route_path) {
        ("POST", "/repos/eulke/yunta/pulls") => {
            let head = body.get("head").and_then(Value::as_str).unwrap_or("feat");
            let base = body.get("base").and_then(Value::as_str).unwrap_or("main");
            let title = body.get("title").and_then(Value::as_str).unwrap_or("");
            let pr_body = body.get("body").and_then(Value::as_str).unwrap_or("");
            let draft = body.get("draft").and_then(Value::as_bool).unwrap_or(false);
            let resp = json!({
                "number": 42,
                "html_url": "https://github.com/eulke/yunta/pull/42",
                "title": title,
                "body": pr_body,
                "state": "open",
                "merged": false,
                "draft": draft,
                "head": { "ref": head, "sha": g.pr_head_sha },
                "base": { "ref": base, "sha": "base000" }
            });
            (
                "201 Created".to_string(),
                vec![("ETag".to_string(), g.pr_etag.clone())],
                resp.to_string(),
            )
        }
        ("PATCH", "/repos/eulke/yunta/pulls/42") => {
            let title = body
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Updated title");
            let pr_body = body
                .get("body")
                .and_then(Value::as_str)
                .unwrap_or("Updated body");
            let resp = json!({
                "number": 42,
                "html_url": "https://github.com/eulke/yunta/pull/42",
                "title": title,
                "body": pr_body,
                "state": g.pr_state,
                "merged": g.pr_merged,
                "draft": false,
                "head": { "ref": "yunta/fix", "sha": g.pr_head_sha },
                "base": { "ref": "main", "sha": "base000" }
            });
            (
                "200 OK".to_string(),
                vec![("ETag".to_string(), g.pr_etag.clone())],
                resp.to_string(),
            )
        }
        ("GET", "/repos/eulke/yunta/pulls/42") => {
            if headers.get("if-none-match").map(String::as_str) == Some(g.pr_etag.as_str()) {
                g.not_modified_hits += 1;
                return ("304 Not Modified".to_string(), Vec::new(), String::new());
            }
            let resp = json!({
                "number": 42,
                "html_url": "https://github.com/eulke/yunta/pull/42",
                "title": "Fix bug",
                "body": "Receipt",
                "state": g.pr_state,
                "merged": g.pr_merged,
                "draft": false,
                "head": { "ref": "yunta/fix", "sha": g.pr_head_sha },
                "base": { "ref": "main", "sha": "base000" }
            });
            (
                "200 OK".to_string(),
                vec![("ETag".to_string(), g.pr_etag.clone())],
                resp.to_string(),
            )
        }
        ("GET", "/repos/eulke/yunta/pulls/42/reviews") => {
            if query.contains("page=2") {
                return (
                    "200 OK".to_string(),
                    Vec::new(),
                    Value::Array(g.reviews.get(1..).unwrap_or(&[]).to_vec()).to_string(),
                );
            }
            if headers.get("if-none-match").map(String::as_str) == Some(g.reviews_etag.as_str()) {
                g.not_modified_hits += 1;
                return ("304 Not Modified".to_string(), Vec::new(), String::new());
            }
            if g.reviews.len() > 1 {
                let host = headers
                    .get("host")
                    .cloned()
                    .unwrap_or_else(|| "127.0.0.1".to_string());
                let next_link = format!(
                    "<http://{host}/repos/eulke/yunta/pulls/42/reviews?per_page=100&page=2>; rel=\"next\""
                );
                return (
                    "200 OK".to_string(),
                    vec![
                        ("ETag".to_string(), g.reviews_etag.clone()),
                        ("Link".to_string(), next_link),
                    ],
                    Value::Array(g.reviews.get(..1).unwrap_or(&[]).to_vec()).to_string(),
                );
            }
            (
                "200 OK".to_string(),
                vec![("ETag".to_string(), g.reviews_etag.clone())],
                Value::Array(g.reviews.clone()).to_string(),
            )
        }
        ("POST", "/repos/eulke/yunta/issues/42/comments") => {
            let txt = body
                .get("body")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            g.comments.push(txt);
            (
                "201 Created".to_string(),
                Vec::new(),
                json!({"id": 1}).to_string(),
            )
        }
        ("POST", "/repos/eulke/yunta/check-runs") => {
            if g.check_runs_forbidden {
                return (
                    "403 Forbidden".to_string(),
                    Vec::new(),
                    json!({"message": "Resource not accessible by personal access token"})
                        .to_string(),
                );
            }
            g.check_runs.push(body.clone());
            (
                "201 Created".to_string(),
                Vec::new(),
                json!({"id": 9}).to_string(),
            )
        }
        ("POST", "/repos/eulke/yunta/statuses/sha-synced") => {
            g.commit_statuses.push(body.clone());
            (
                "201 Created".to_string(),
                Vec::new(),
                json!({"id": 10}).to_string(),
            )
        }
        ("PUT", "/repos/eulke/yunta/pulls/42/update-branch") => {
            g.pr_head_sha = "sha-synced".to_string();
            g.pr_etag = "\"pr-etag-2\"".to_string();
            (
                "202 Accepted".to_string(),
                Vec::new(),
                json!({"message": "Updating"}).to_string(),
            )
        }
        ("PUT", "/repos/eulke/yunta/pulls/42/merge") => {
            let sha = body.get("sha").and_then(Value::as_str).unwrap_or("");
            if sha != g.pr_head_sha {
                return (
                    "409 Conflict".to_string(),
                    Vec::new(),
                    json!({"message": "Head branch was modified"}).to_string(),
                );
            }
            g.pr_merged = true;
            g.pr_state = "closed".to_string();
            (
                "200 OK".to_string(),
                Vec::new(),
                json!({"sha": "merge-commit-999", "merged": true}).to_string(),
            )
        }
        _ => (
            "404 Not Found".to_string(),
            Vec::new(),
            json!({"message": "Not Found"}).to_string(),
        ),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn github_forge_full_lifecycle_etag_retry_checks_and_strict_merge() {
    let state = Arc::new(Mutex::new(ServerState {
        expected_token: "ghp_test_secret".to_string(),
        fail_once_429: true,
        check_runs_forbidden: false,
        pr_etag: "\"pr-etag-1\"".to_string(),
        reviews_etag: "\"rev-etag-1\"".to_string(),
        pr_head_sha: "sha-initial".to_string(),
        pr_state: "open".to_string(),
        pr_merged: false,
        reviews: vec![json!({
            "state": "APPROVED",
            "user": { "login": "reviewer1" }
        })],
        ..ServerState::default()
    }));
    let base_url = spawn_fake_github(Arc::clone(&state)).await;

    let forge = GitHubForge::new(
        GitHubForgeConfig::new("eulke", "yunta", "ghp_test_secret")
            .with_api_base_url(&base_url)
            .with_retries(3, 5),
    )
    .unwrap();

    // 1. Open PR (survives transient 429 retry automatically).
    let pr = forge
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "yunta/fix".into(),
                base_branch: "main".into(),
                title: "Fix bug".into(),
                body: "Receipt".into(),
                draft: false,
            },
            "sha-initial",
        )
        .unwrap();
    assert_eq!(pr.number, 42);
    assert_eq!(pr.head_sha, "sha-initial");

    // 2. Get PR hits cached ETag (304 Not Modified) and reads reviews -> Approved.
    let fetched1 = forge.get_pull_request(42).unwrap();
    assert_eq!(fetched1.state, PullRequestState::Approved);
    let fetched2 = forge.get_pull_request(42).unwrap();
    assert_eq!(fetched2.state, PullRequestState::Approved);
    assert!(
        state.lock().unwrap().not_modified_hits >= 2,
        "conditional ETag polling must yield 304 Not Modified hits"
    );

    // 3. Update PR + post comment.
    let updated = forge
        .update_pull_request(42, Some("Fix bug updated"), Some("Receipt updated"), None)
        .unwrap();
    assert_eq!(updated.title, "Fix bug updated");
    forge.post_comment(42, "Verified receipt").unwrap();
    assert_eq!(state.lock().unwrap().comments, vec!["Verified receipt"]);

    // 4. Sync PR branch refreshes head SHA.
    let synced_sha = forge.sync_pr_branch(42, "main").unwrap();
    assert_eq!(synced_sha, "sha-synced");

    // 5. Publish check run (`yunta/verified`), then verify fallback to Commit Status on 403.
    let check = CommitCheckSpec {
        sha: synced_sha.clone(),
        context: "yunta/verified".into(),
        state: "success".into(),
        description: "All criteria and guards green".into(),
        workflow_digest: "sha256:wf".into(),
        receipt_digest: "sha256:rcpt".into(),
    };
    forge.publish_commit_check(42, &check).unwrap();
    assert_eq!(state.lock().unwrap().check_runs.len(), 1);

    state.lock().unwrap().check_runs_forbidden = true;
    forge.publish_commit_check(42, &check).unwrap();
    assert_eq!(state.lock().unwrap().commit_statuses.len(), 1);

    // 6. Strict merge rejects stale SHA with Conflict, succeeds with matching SHA.
    let conflict = forge.merge_pull_request_strict(42, "sha-stale");
    assert!(matches!(conflict, Err(ForgeError::Conflict(_))));
    let merge_sha = forge.merge_pull_request_strict(42, &synced_sha).unwrap();
    assert_eq!(merge_sha, "merge-commit-999");

    // 7. Bad token yields AuthRefused.
    let bad_forge = GitHubForge::new(
        GitHubForgeConfig::new("eulke", "yunta", "wrong-token")
            .with_api_base_url(&base_url)
            .with_retries(0, 1),
    )
    .unwrap();
    assert!(matches!(
        bad_forge.get_pull_request(42),
        Err(ForgeError::AuthRefused(_))
    ));
}
