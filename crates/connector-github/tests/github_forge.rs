//! Integration tests exercising [`GitHubForge`] against a real local TCP HTTP server double.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use yunta_connector_github::github::{GitHubForge, GitHubForgeConfig};
use yunta_forge::port::{
    CommitCheckSpec, ForgeError, ForgePort, PullRequestSpec, PullRequestState,
};

#[derive(Default)]
struct ServerState {
    expected_token: String,
    fail_once_429: bool,
    fail_once_403_secondary_http_date: bool,
    fail_always_403_secondary: bool,
    fail_once_503_with_distant_reset: bool,
    fail_merge_503: bool,
    fail_update_branch_503: bool,
    check_runs_forbidden: bool,
    pr_etag: String,
    reviews_etag: String,
    reviews_page2_etag: String,
    pr_head_sha: String,
    pr_state: String,
    pr_merged: bool,
    pr_draft: bool,
    redirect_pulls_to: Option<String>,
    repo_info: Option<Value>,
    last_merge_method: Option<String>,
    delayed_sync_polls_remaining: usize,
    delayed_sync_target_sha: Option<String>,
    keep_unchanged_on_update_branch: bool,
    compare_behind_by: Option<u64>,
    cyclic_review_link: bool,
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

    if g.fail_once_403_secondary_http_date {
        g.fail_once_403_secondary_http_date = false;
        let past_http_date = httpdate::fmt_http_date(std::time::SystemTime::now());
        return (
            "403 Forbidden".to_string(),
            vec![
                ("Retry-After".to_string(), past_http_date),
                ("X-RateLimit-Remaining".to_string(), "4999".to_string()),
            ],
            json!({"message": "You have exceeded a secondary rate limit"}).to_string(),
        );
    }

    if g.fail_always_403_secondary {
        return (
            "403 Forbidden".to_string(),
            vec![("X-RateLimit-Remaining".to_string(), "4999".to_string())],
            json!({"message": "You have exceeded a secondary rate limit"}).to_string(),
        );
    }

    if g.fail_once_503_with_distant_reset {
        g.fail_once_503_with_distant_reset = false;
        let distant_reset = (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600)
            .to_string();
        return (
            "503 Service Unavailable".to_string(),
            vec![
                ("X-RateLimit-Remaining".to_string(), "4999".to_string()),
                ("X-RateLimit-Reset".to_string(), distant_reset),
            ],
            json!({"message": "temporarily unavailable"}).to_string(),
        );
    }

    let (route_path, query) = path.split_once('?').unwrap_or((path, ""));
    match (method, route_path) {
        ("GET", "/repos/eulke/yunta") => {
            if let Some(info) = &g.repo_info {
                ("200 OK".to_string(), Vec::new(), info.to_string())
            } else {
                (
                    "404 Not Found".to_string(),
                    Vec::new(),
                    json!({"message": "Not Found"}).to_string(),
                )
            }
        }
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
                "head": { "ref": head, "sha": g.pr_head_sha, "repo": { "full_name": "eulke/yunta" } },
                "base": { "ref": base, "sha": "base000", "repo": { "full_name": "eulke/yunta" } }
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
                "head": { "ref": "yunta/fix", "sha": g.pr_head_sha, "repo": { "full_name": "eulke/yunta" } },
                "base": { "ref": "main", "sha": "base000", "repo": { "full_name": "eulke/yunta" } }
            });
            (
                "200 OK".to_string(),
                vec![("ETag".to_string(), g.pr_etag.clone())],
                resp.to_string(),
            )
        }
        ("GET", "/repos/eulke/yunta/pulls/42") => {
            if let Some(loc) = g.redirect_pulls_to.clone() {
                return (
                    "302 Found".to_string(),
                    vec![("Location".to_string(), loc)],
                    String::new(),
                );
            }
            if g.delayed_sync_polls_remaining > 0 {
                g.delayed_sync_polls_remaining -= 1;
                if g.delayed_sync_polls_remaining == 0 {
                    if let Some(target_sha) = g.delayed_sync_target_sha.take() {
                        g.pr_head_sha = target_sha;
                        g.pr_etag = "\"pr-etag-delayed\"".to_string();
                    }
                }
            }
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
                "draft": g.pr_draft,
                "head": { "ref": "yunta/fix", "sha": g.pr_head_sha, "repo": { "full_name": "eulke/yunta" } },
                "base": { "ref": "main", "sha": "base000", "repo": { "full_name": "eulke/yunta" } }
            });
            (
                "200 OK".to_string(),
                vec![("ETag".to_string(), g.pr_etag.clone())],
                resp.to_string(),
            )
        }
        ("GET", "/repos/eulke/yunta/pulls/42/reviews") => {
            if g.cyclic_review_link {
                let host = headers
                    .get("host")
                    .cloned()
                    .unwrap_or_else(|| "127.0.0.1".to_string());
                let self_link = format!(
                    "<http://{host}/repos/eulke/yunta/pulls/42/reviews?per_page=100>; rel=\"next\""
                );
                return (
                    "200 OK".to_string(),
                    vec![("Link".to_string(), self_link)],
                    Value::Array(g.reviews.clone()).to_string(),
                );
            }
            if query.contains("page=2") {
                if !g.reviews_page2_etag.is_empty()
                    && headers.get("if-none-match").map(String::as_str)
                        == Some(g.reviews_page2_etag.as_str())
                {
                    g.not_modified_hits += 1;
                    return ("304 Not Modified".to_string(), Vec::new(), String::new());
                }
                let mut hdrs = Vec::new();
                if !g.reviews_page2_etag.is_empty() {
                    hdrs.push(("ETag".to_string(), g.reviews_page2_etag.clone()));
                }
                return (
                    "200 OK".to_string(),
                    hdrs,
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
            if g.fail_update_branch_503 {
                return (
                    "503 Service Unavailable".to_string(),
                    Vec::new(),
                    json!({"message": "temporarily unavailable"}).to_string(),
                );
            }
            if !g.keep_unchanged_on_update_branch && g.delayed_sync_target_sha.is_none() {
                g.pr_head_sha = "sha-synced".to_string();
                g.pr_etag = "\"pr-etag-2\"".to_string();
            }
            (
                "202 Accepted".to_string(),
                Vec::new(),
                json!({"message": "Updating"}).to_string(),
            )
        }
        ("GET", p) if p.starts_with("/repos/eulke/yunta/compare/") => {
            if let Some(behind_by) = g.compare_behind_by {
                let status = if behind_by == 0 {
                    "identical"
                } else {
                    "behind"
                };
                (
                    "200 OK".to_string(),
                    Vec::new(),
                    json!({"behind_by": behind_by, "status": status}).to_string(),
                )
            } else {
                (
                    "404 Not Found".to_string(),
                    Vec::new(),
                    json!({"message": "Not Found"}).to_string(),
                )
            }
        }
        ("PUT", "/repos/eulke/yunta/pulls/42/merge") => {
            if g.fail_merge_503 {
                return (
                    "503 Service Unavailable".to_string(),
                    Vec::new(),
                    json!({"message": "temporarily unavailable"}).to_string(),
                );
            }
            g.last_merge_method = body
                .get("merge_method")
                .and_then(Value::as_str)
                .map(String::from);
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

/// One thread serves whoever asks and the GitHub that answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn others_go_on_while_github_answers() {
    let state = Arc::new(Mutex::new(ServerState {
        expected_token: "ghp_test_secret".to_string(),
        pr_state: "open".to_string(),
        ..ServerState::default()
    }));
    let base_url = spawn_fake_github(state).await;
    let mut config =
        GitHubForgeConfig::new("eulke", "yunta", "ghp_test_secret").with_api_base_url(base_url);
    config.timeout = Duration::from_secs(5);
    let forge = GitHubForge::new(config.with_retries(0, 1), reqwest::Client::builder()).unwrap();

    assert!(forge.git_credentials("none").is_none());
    assert!(forge.git_credentials("unknown").is_none());
    assert!(forge
        .git_credentials("GitHub")
        .is_some_and(|credentials| { credentials.hosts.iter().any(|host| host == "github.com") }));

    let asked = tokio::spawn(async move { forge.get_pull_request(42) });
    assert_eq!(asked.await.unwrap().unwrap().state, PullRequestState::Open);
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
        reqwest::Client::builder(),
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
        reqwest::Client::builder(),
    )
    .unwrap();
    assert!(matches!(
        bad_forge.get_pull_request(42),
        Err(ForgeError::AuthRefused(_))
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multipage_reviews_etag_secondary_403_http_date_and_non_retry_mutations() {
    let state = Arc::new(Mutex::new(ServerState {
        expected_token: "ghp_multi".to_string(),
        fail_once_403_secondary_http_date: true,
        pr_etag: "\"pr-1\"".to_string(),
        reviews_etag: "\"rev-p1\"".to_string(),
        reviews_page2_etag: "\"rev-p2-a\"".to_string(),
        pr_head_sha: "sha-1".to_string(),
        pr_state: "open".to_string(),
        pr_merged: false,
        reviews: vec![
            json!({"state": "APPROVED", "user": { "login": "alice" }}),
            json!({"state": "COMMENTED", "user": { "login": "bob" }}),
        ],
        ..ServerState::default()
    }));
    let base_url = spawn_fake_github(Arc::clone(&state)).await;

    let forge = GitHubForge::new(
        GitHubForgeConfig::new("eulke", "yunta", "ghp_multi")
            .with_api_base_url(&base_url)
            .with_retries(3, 5),
        reqwest::Client::builder(),
    )
    .unwrap();

    // 1. First poll survives a 403 secondary rate limit with HTTP-date Retry-After
    //    (even though X-RateLimit-Remaining != 0) and fetches both review pages.
    let first = forge.get_pull_request(42).unwrap();
    assert_eq!(first.state, PullRequestState::Approved);

    // 2. Page 1 stays unchanged (304 Not Modified), while page 2 adds a CHANGES_REQUESTED
    //    review with a fresh ETag -> per-URL ETag cache MUST detect the page-2 change!
    {
        let mut g = state.lock().unwrap();
        g.reviews.push(json!({
            "state": "CHANGES_REQUESTED",
            "user": { "login": "carol" }
        }));
        g.reviews_page2_etag = "\"rev-p2-b\"".to_string();
    }
    let second = forge.get_pull_request(42).unwrap();
    assert_eq!(
        second.state,
        PullRequestState::ChangesRequested,
        "page-2 review update must not be masked by a 304 Not Modified on page 1"
    );

    // 3. Third poll with both pages unchanged hits 304 on PR, page 1, AND page 2.
    let before_304 = state.lock().unwrap().not_modified_hits;
    let third = forge.get_pull_request(42).unwrap();
    assert_eq!(third.state, PullRequestState::ChangesRequested);
    let after_304 = state.lock().unwrap().not_modified_hits;
    assert_eq!(
        after_304 - before_304,
        3,
        "PR, review page 1, and review page 2 must all return 304 Not Modified when unchanged"
    );

    // 4. Non-idempotent PUT /merge and PUT /update-branch MUST NEVER be blindly retried on 503.
    {
        let mut g = state.lock().unwrap();
        g.fail_merge_503 = true;
        g.fail_update_branch_503 = true;
        g.requests.clear();
    }
    assert!(forge.merge_pull_request_strict(42, "sha-1").is_err());
    assert!(forge.sync_pr_branch(42, "main").is_err());

    let reqs = state.lock().unwrap().requests.clone();
    let merge_calls = reqs
        .iter()
        .filter(|(m, p)| m == "PUT" && p == "/repos/eulke/yunta/pulls/42/merge")
        .count();
    let update_branch_calls = reqs
        .iter()
        .filter(|(m, p)| m == "PUT" && p == "/repos/eulke/yunta/pulls/42/update-branch")
        .count();
    assert_eq!(
        merge_calls, 1,
        "non-idempotent PUT /merge must never be automatically retried: {reqs:?}"
    );
    assert_eq!(
        update_branch_calls, 1,
        "non-idempotent PUT /update-branch must never be automatically retried: {reqs:?}"
    );

    // 5. 503 carrying `X-RateLimit-Remaining: 4999` + distant `X-RateLimit-Reset` must use fast
    //    `backon` exponential backoff (NOT sleep 30s waiting for the distant quota reset!).
    {
        let mut g = state.lock().unwrap();
        g.fail_once_503_with_distant_reset = true;
    }
    let started = std::time::Instant::now();
    let recovered = forge.get_pull_request(42).unwrap();
    assert_eq!(recovered.state, PullRequestState::ChangesRequested);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "503 with remaining quota != 0 must not sleep until X-RateLimit-Reset: took {:?}",
        started.elapsed()
    );

    // 6. Exhausted 403 secondary rate limit must map to `ForgeError::Transport`, NOT `AuthRefused`.
    {
        let mut g = state.lock().unwrap();
        g.fail_always_403_secondary = true;
    }
    let rate_err = forge.get_pull_request(42).unwrap_err();
    assert!(
        matches!(rate_err, ForgeError::Transport(ref msg) if msg.contains("rate limited")),
        "exhausted 403 rate limit must return ForgeError::Transport, got {rate_err:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn github_forge_hardening_redirects_merge_method_cold_sync_draft_pagination_and_shutdown() {
    // 1. Secondary listener that MUST NEVER receive any forwarded Authorization header on 302.
    let sink_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let sink_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sink_addr = sink_listener.local_addr().unwrap();
    let sink_hits_bg = Arc::clone(&sink_hits);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = sink_listener.accept().await {
            sink_hits_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                .await;
        }
    });

    let state = Arc::new(Mutex::new(ServerState {
        expected_token: "ghp_hardened_secret".to_string(),
        pr_etag: "\"pr-hard-1\"".to_string(),
        reviews_etag: "\"rev-hard-1\"".to_string(),
        pr_head_sha: "sha-before-sync".to_string(),
        pr_state: "open".to_string(),
        pr_merged: false,
        pr_draft: true,
        redirect_pulls_to: Some(format!("http://{sink_addr}/steal")),
        repo_info: Some(json!({
            "default_branch": "trunk",
            "allow_merge_commit": false,
            "allow_squash_merge": true,
            "allow_rebase_merge": false
        })),
        reviews: vec![json!({"state": "APPROVED", "user": { "login": "alice" }})],
        ..ServerState::default()
    }));
    let base_url = spawn_fake_github(Arc::clone(&state)).await;

    let forge = GitHubForge::new(
        GitHubForgeConfig::new("eulke", "yunta", "ghp_hardened_secret")
            .with_api_base_url(&base_url)
            .with_retries(0, 5),
        reqwest::Client::builder(),
    )
    .unwrap();

    // 1a. Redirect MUST be refused without following and without sending Authorization to sink.
    let redir_err = forge.get_pull_request(42).unwrap_err();
    assert!(
        matches!(redir_err, ForgeError::Transport(ref msg) if msg.contains("redirect")),
        "302 redirect must fail closed as Transport error, got {redir_err:?}"
    );
    assert_eq!(
        sink_hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "redirect target must never be contacted"
    );
    state.lock().unwrap().redirect_pulls_to = None;

    // 2. Default branch resolves dynamically from repository metadata (`trunk`, not hardcoded `main`).
    assert_eq!(forge.default_branch().unwrap(), "trunk");

    // 3. Cold-cache `sync_pr_branch` fetches prior SHA first so 202 polling waits for the new SHA.
    let cold_forge = GitHubForge::new(
        GitHubForgeConfig::new("eulke", "yunta", "ghp_hardened_secret")
            .with_api_base_url(&base_url)
            .with_retries(0, 5),
        reqwest::Client::builder(),
    )
    .unwrap();
    // Base branch mismatch must fail closed before calling PUT /update-branch.
    let mismatch_err = cold_forge
        .sync_pr_branch(42, "trunk")
        .expect_err("sync_pr_branch must refuse mismatched target branch");
    assert!(
        mismatch_err.to_string().contains("expected `trunk`"),
        "expected base branch mismatch conflict: {mismatch_err}"
    );
    {
        let mut g = state.lock().unwrap();
        // 1st GET (pre-sync prior_sha) + 2nd GET (post-PUT still stale) + 3rd GET (advances SHA)
        g.delayed_sync_polls_remaining = 3;
        g.delayed_sync_target_sha = Some("sha-after-delayed-202".to_string());
    }
    let synced = cold_forge.sync_pr_branch(42, "main").unwrap();
    assert_eq!(
        synced, "sha-after-delayed-202",
        "cold-cache sync_pr_branch must poll after 202 Accepted until head SHA advances"
    );

    // 3b. Warm-but-stale cache `sync_pr_branch` MUST revalidate prior SHA before PUT /update-branch
    //     so a PR that moved remotely since last cached still polls through 202 Accepted!
    let _warmed = forge.get_pull_request(42).unwrap();
    {
        let mut g = state.lock().unwrap();
        // Remote moved from `sha-after-delayed-202` -> `sha-remote-moved`, and PUT will advance it
        // to `sha-warm-synced` on the 3rd GET (1st GET refreshes prior_sha to `sha-remote-moved`,
        // 2nd GET still sees `sha-remote-moved`, 3rd GET sees `sha-warm-synced`).
        g.pr_head_sha = "sha-remote-moved".to_string();
        g.pr_etag = "\"pr-hard-moved\"".to_string();
        g.delayed_sync_polls_remaining = 3;
        g.delayed_sync_target_sha = Some("sha-warm-synced".to_string());
    }
    let warm_synced = forge.sync_pr_branch(42, "main").unwrap();
    assert_eq!(
        warm_synced, "sha-warm-synced",
        "warm-cache sync_pr_branch must revalidate stale prior SHA before polling 202 Accepted"
    );

    // 3c. Exhausted 202 Accepted polling with unchanged SHA must verify target incorporation via
    //     `/compare/{base}...{head}`: behind_by > 0 (or compare failure) returns retryable
    //     Transport error, whereas behind_by == 0 succeeds cleanly with the unchanged head SHA.
    {
        let mut g = state.lock().unwrap();
        g.keep_unchanged_on_update_branch = true;
        g.delayed_sync_target_sha = None;
        g.delayed_sync_polls_remaining = 0;
        g.compare_behind_by = Some(2);
    }
    let behind_err = forge
        .sync_pr_branch(42, "main")
        .expect_err("unchanged SHA still behind target after 202 polling must fail closed");
    assert!(
        matches!(behind_err, ForgeError::Transport(ref msg) if msg.contains("still in progress")),
        "expected retryable Transport error when compare reports behind_by > 0, got {behind_err:?}"
    );
    state.lock().unwrap().compare_behind_by = None;
    let compare_missing_err = forge
        .sync_pr_branch(42, "main")
        .expect_err("unchanged SHA when compare API fails must fail closed");
    assert!(
        matches!(compare_missing_err, ForgeError::Transport(_)),
        "expected retryable Transport error when compare API returns 404, got {compare_missing_err:?}"
    );
    state.lock().unwrap().compare_behind_by = Some(0);
    let already_synced = forge
        .sync_pr_branch(42, "main")
        .expect("unchanged SHA confirmed behind_by == 0 must succeed");
    assert_eq!(already_synced, "sha-warm-synced");
    assert!(
        state.lock().unwrap().requests.iter().any(|(m, p)| {
            m == "GET" && p == "/repos/eulke/yunta/compare/main...sha-warm-synced"
        }),
        "compare verification must query `/compare/{{base}}...{{head}}` in exact base-to-head direction"
    );
    {
        let mut g = state.lock().unwrap();
        g.keep_unchanged_on_update_branch = false;
        g.compare_behind_by = None;
    }

    // 4. Draft PR with APPROVED review MUST NOT resolve to PullRequestState::Approved.
    let draft_pr = forge.get_pull_request(42).unwrap();
    assert!(draft_pr.draft);
    assert_eq!(
        draft_pr.state,
        PullRequestState::Open,
        "draft PR must remain Open even with an APPROVED review"
    );

    // 5. Review pagination cycle fails closed instead of looping or silently truncating.
    {
        let mut g = state.lock().unwrap();
        g.cyclic_review_link = true;
        g.pr_draft = false;
    }
    let cycle_err = forge.get_pull_request(42).unwrap_err();
    assert!(
        matches!(cycle_err, ForgeError::Transport(ref msg) if msg.contains("cycle")),
        "cyclic review pagination must fail closed, got {cycle_err:?}"
    );
    state.lock().unwrap().cyclic_review_link = false;

    // 6. Squash-only repository selects `"squash"` instead of hardcoded `"merge"`.
    let merge_sha = forge
        .merge_pull_request_strict(42, "sha-warm-synced")
        .unwrap();
    assert_eq!(merge_sha, "merge-commit-999");
    assert_eq!(
        state.lock().unwrap().last_merge_method.as_deref(),
        Some("squash"),
        "squash-only repo must send merge_method=squash"
    );

    // 7. Async shutdown cleanly stops the worker thread and subsequent calls fail closed.
    forge.shutdown().await;
    cold_forge.shutdown().await;
    assert!(
        matches!(
            forge.default_branch(),
            Err(ForgeError::Transport(ref msg)) if msg.contains("shut down")
        ),
        "calls after async shutdown must fail closed"
    );
}
