//! Exercise the port against a local GitHub API. The server records each request so
//! tests can reject unexpected calls even when the resulting settings look right.

#![allow(clippy::indexing_slicing, clippy::unwrap_used)]

use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use yunta_connector_github::github::{GitHubForge, GitHubForgeConfig};
use yunta_domain::id::Timestamp;
use yunta_domain::pull_request::{CiState, PullRequestSettings, PullRequestSignal, ReviewState};
use yunta_forge::port::{ForgeError, ForgePort, PullRequestNeeds, PullRequestTarget};

struct Call {
    line: String,
    body: Value,
}

struct Wire {
    forge: GitHubForge,
    calls: Arc<Mutex<Vec<Call>>>,
}

impl Wire {
    async fn new(responses: Vec<Value>) -> Self {
        Self::with_api("", responses).await
    }

    async fn with_api(prefix: &str, responses: Vec<Value>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}{prefix}", listener.local_addr().unwrap());
        let config = GitHubForgeConfig::new("acme", "shop", "token")
            .with_api_base_url(&url)
            .with_retries(2, 1);
        let forge = GitHubForge::new(config, reqwest::Client::builder()).unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&calls);
        tokio::spawn(async move {
            let mut responses = responses.into_iter();
            while let Ok((stream, _)) = listener.accept().await {
                let mut incoming = BufReader::new(stream);
                let mut line = String::new();
                incoming.read_line(&mut line).await.unwrap();
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    incoming.read_line(&mut header).await.unwrap();
                    if header.trim().is_empty() {
                        break;
                    }
                    if let Some(len) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = len.trim().parse().unwrap();
                    }
                }
                let mut bytes = vec![0; length];
                incoming.read_exact(&mut bytes).await.unwrap();
                let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                log.lock().unwrap().push(Call { line, body });
                let response = responses.next().unwrap_or(Value::Null);
                let status = if response.is_null() {
                    "503 Unavailable"
                } else {
                    "200 OK"
                };
                let mut link = String::new();
                let text = if let Some(next) = response.get("next").and_then(Value::as_str) {
                    let absolute = if next.starts_with('/') {
                        format!("{url}{next}")
                    } else {
                        next.to_owned()
                    };
                    link = format!("Link: <{absolute}>; rel=\"next\"\r\n");
                    response["items"].to_string()
                } else {
                    response.to_string()
                };
                let answer = format!(
                    "HTTP/1.1 {status}\r\n{link}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                    text.len()
                );
                incoming
                    .get_mut()
                    .write_all(answer.as_bytes())
                    .await
                    .unwrap();
            }
        });
        Self { forge, calls }
    }
}

fn target() -> PullRequestTarget {
    PullRequestTarget {
        number: 42,
        url: "https://github.com/acme/shop/pull/42".into(),
        head_branch: "feature".into(),
        base_branch: "main".into(),
        head_sha: "abc123".into(),
    }
}

fn pr() -> Value {
    json!({
        "id": "PR_42", "number": 42, "url": target().url, "state": "OPEN",
        "updatedAt": "2026-01-01T00:00:00Z",
        "title": "Improve checkout", "body": "One change", "isDraft": false,
        "headRefName": "feature", "headRefOid": "abc123", "headRepository": {"nameWithOwner": "acme/shop"},
        "baseRefName": "main", "baseRefOid": "def456", "baseRepository": {"nameWithOwner": "acme/shop"},
        "mergeCommit": null
    })
}

fn data(pr: &Value) -> Value {
    json!({"data": {"repository": {"pullRequest": pr}}})
}

fn page(nodes: Value) -> Value {
    json!({"totalCount": nodes.as_array().unwrap().len(), "nodes": nodes,
        "pageInfo": {"hasNextPage": false, "endCursor": null}})
}

fn checks(state: &str) -> Value {
    json!({"state": state,
        "contexts": page(json!([{"__typename":"StatusContext", "id":"ci-1",
            "context":"build", "state":state, "targetUrl":"https://ci.test/build"}]))})
}

fn ready() -> Value {
    let mut current = pr();
    current["autoMergeRequest"] = Value::Null;
    current["isInMergeQueue"] = json!(false);
    current["mergeable"] = json!("MERGEABLE");
    current["baseRef"] = json!({"branchProtectionRule":null, "rules":page(json!([]))});
    current["potentialMergeCommit"] = Value::Null;
    current["statusCheckRollup"] = checks("SUCCESS");
    current["reviewDecision"] = json!("APPROVED");
    current["latestOpinionatedReviews"] = page(json!([{
        "id": "r1", "state": "APPROVED", "commit": {"oid":"abc123"},
        "author": {"__typename":"User", "login":"lee"}
    }]));
    current["reviewThreads"] = page(json!([]));
    current
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn draft_and_wip_observation_asks_for_neither_checks_nor_conversations() {
    let mut current = pr();
    current["title"] = json!("[wip] Improve checkout");
    let wire = Wire::new(vec![data(&current)]).await;
    let observation = wire
        .forge
        .observe_pull_request(42, PullRequestNeeds::default())
        .unwrap();
    target().check_open(&observation.record).unwrap();
    assert!(observation.facts.matches(PullRequestSignal::Wip));
    assert!(observation.facts.matches(PullRequestSignal::NotDraft));
    assert!(!observation.facts.matches(PullRequestSignal::NotQueued));
    assert!(!observation.facts.matches(PullRequestSignal::AutoMergeOff));
    let calls = wire.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].line.starts_with("POST /graphql "));
    let query = calls[0].body["query"].as_str().unwrap();
    for unnecessary in [
        "statusCheckRollup",
        "reviewThreads",
        "reviews",
        "isInMergeQueue",
        "autoMergeRequest",
    ] {
        assert!(!query.contains(unnecessary), "{query}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readiness_requires_current_human_approval_and_the_test_merge_checks_when_present() {
    let mut current = ready();
    current["potentialMergeCommit"] = json!({
        "oid":"c0ffee", "parents":{"totalCount":2,"nodes":[{"oid":"def456"},{"oid":"abc123"}]},
        "statusCheckRollup":checks("FAILURE")
    });
    let compare = json!({"base_commit":{"sha":"def456"},"behind_by":0});
    let wire = Wire::new(vec![data(&current), compare.clone(), data(&current)]).await;
    let needs = PullRequestNeeds {
        ci: true,
        reviews: true,
        threads: true,
        mergeability: true,
        auto_merge: true,
        queue: true,
        comments_since: None,
    };
    let seen = wire.forge.observe_pull_request(42, needs).unwrap();
    let ci = seen.facts.ci.as_ref().unwrap();
    assert_eq!(ci.evaluated_sha, "c0ffee");
    assert_eq!(ci.state, CiState::Failed);
    assert!(!seen.facts.matches(PullRequestSignal::Ready));
    assert!(matches!(seen.facts.review, Some(ReviewState::Approved { ref by, .. }) if by == "lee"));
    let wire = Wire::new(vec![data(&ready()), compare, data(&ready())]).await;
    let seen = wire.forge.observe_pull_request(42, needs).unwrap();
    assert!(
        seen.facts.matches(PullRequestSignal::Ready),
        "{:?}",
        seen.facts
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_current_human_review_is_independent_of_draft_status() {
    let mut current = ready();
    current["isDraft"] = json!(true);
    let wire = Wire::new(vec![data(&current)]).await;
    let needs = PullRequestNeeds {
        reviews: true,
        ..Default::default()
    };
    let seen = wire.forge.observe_pull_request(42, needs).unwrap();
    assert!(seen.facts.matches(PullRequestSignal::Draft));
    assert!(seen.facts.matches(PullRequestSignal::Approved));
    assert!(!seen.facts.matches(PullRequestSignal::Ready));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_current_approval_needs_a_human_and_cannot_override_a_required_review() {
    let needs = PullRequestNeeds {
        reviews: true,
        ..Default::default()
    };
    for (author, commit, decision) in [
        ("Bot", "abc123", "APPROVED"),
        ("User", "old", "APPROVED"),
        ("User", "abc123", "REVIEW_REQUIRED"),
    ] {
        let mut current = ready();
        current["latestOpinionatedReviews"]["nodes"][0]["author"]["__typename"] = json!(author);
        current["latestOpinionatedReviews"]["nodes"][0]["commit"]["oid"] = json!(commit);
        current["reviewDecision"] = json!(decision);
        let wire = Wire::new(vec![data(&current)]).await;
        let seen = wire.forge.observe_pull_request(42, needs).unwrap();
        assert!(!seen.facts.matches(PullRequestSignal::Approved));
        assert_eq!(seen.record.approved_head_sha, None);
    }
    let mut current = ready();
    current["reviewDecision"] = json!("CHANGES_REQUESTED");
    let wire = Wire::new(vec![data(&current)]).await;
    assert!(wire
        .forge
        .observe_pull_request(42, needs)
        .unwrap()
        .facts
        .matches(PullRequestSignal::ChangesRequested));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_unresolved_thread_counts_even_on_an_outdated_diff_or_a_later_page() {
    let needs = PullRequestNeeds {
        threads: true,
        ..Default::default()
    };
    let mut first = pr();
    first["reviewThreads"] = json!({"nodes":[{"id":"A","isResolved":true}],"totalCount":2,
        "pageInfo":{"hasNextPage":true,"endCursor":"end-of-first"}});
    let mut next = pr();
    next["reviewThreads"] = json!({"nodes":[{"id":"B","isResolved":false,"isOutdated":true}],"totalCount":2,
        "pageInfo":{"hasNextPage":false,"endCursor":null}});
    let wire = Wire::new(vec![data(&first), data(&next)]).await;
    let seen = wire.forge.observe_pull_request(42, needs).unwrap();
    assert_eq!(seen.facts.unresolved_threads, Some(1));
    assert_eq!(
        wire.calls.lock().unwrap()[1].body["variables"]["after"],
        "end-of-first"
    );
    for key in ["headRefOid", "baseRefOid", "id", "baseRefName", "updatedAt"] {
        let mut changed = next.clone();
        changed[key] = json!("moved");
        let wire = Wire::new(vec![data(&first), data(&changed)]).await;
        assert!(matches!(
            wire.forge.observe_pull_request(42, needs),
            Err(ForgeError::Conflict(_))
        ));
    }
    next["reviewThreads"]["nodes"][0]["id"] = json!("A");
    let wire = Wire::new(vec![data(&first), data(&next)]).await;
    assert!(wire.forge.observe_pull_request(42, needs).is_err());
    first["reviewThreads"]["pageInfo"]["hasNextPage"] = json!(false);
    let wire = Wire::new(vec![data(&first)]).await;
    assert!(wire.forge.observe_pull_request(42, needs).is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_checks_or_only_the_runs_own_verification_cannot_pass_ci() {
    let needs = PullRequestNeeds {
        ci: true,
        ..Default::default()
    };
    for rollup in [
        Value::Null,
        json!({"state":"SUCCESS","contexts":page(json!([]))}),
        {
            let mut own = checks("SUCCESS");
            own["contexts"]["nodes"][0]["context"] = json!("yunta/verified");
            own
        },
    ] {
        let mut current = ready();
        current["statusCheckRollup"] = rollup;
        let wire = Wire::new(vec![data(&current)]).await;
        let seen = wire.forge.observe_pull_request(42, needs).unwrap();
        assert!(seen.facts.ci.is_none());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn required_checks_bind_to_the_expected_app_and_include_missing_results() {
    let needs = PullRequestNeeds {
        ci: true,
        ..Default::default()
    };
    let mut current = ready();
    current["baseRef"]["branchProtectionRule"] = json!({
        "requiresStatusChecks":true,
        "requiredStatusChecks":[{"context":"build","app":{"databaseId":9}}]
    });
    current["baseRef"]["rules"] = page(json!([{
        "id":"rule", "type":"REQUIRED_STATUS_CHECKS",
        "parameters":{"requiredStatusChecks":[{"context":"lint","integrationId":null}]}
    }]));
    let mut build = json!({"__typename":"CheckRun","id":"build","name":"build","status":"COMPLETED",
        "conclusion":"SUCCESS","detailsUrl":"https://ci.test/job","checkSuite":{"app":{"databaseId":10}}});
    current["statusCheckRollup"]["contexts"] = page(json!([&build]));
    let wire = Wire::new(vec![data(&current)]).await;
    let ci = wire
        .forge
        .observe_pull_request(42, needs)
        .unwrap()
        .facts
        .ci
        .unwrap();
    assert_eq!(ci.state, CiState::Pending);
    assert_eq!(
        ci.checks
            .iter()
            .filter(|c| c.state == CiState::Pending)
            .count(),
        2
    );

    build["checkSuite"]["app"]["databaseId"] = json!(9);
    current["statusCheckRollup"]["contexts"] = page(json!([
        build, {"__typename":"StatusContext","id":"lint","context":"lint","state":"SUCCESS"}
    ]));
    let wire = Wire::new(vec![data(&current)]).await;
    let ci = wire
        .forge
        .observe_pull_request(42, needs)
        .unwrap()
        .facts
        .ci
        .unwrap();
    assert_eq!(ci.state, CiState::Passed);
    assert_eq!(ci.evaluated_sha, target().head_sha);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paged_checks_never_mix_revisions_or_ignore_a_failure_on_the_last_page() {
    let needs = PullRequestNeeds {
        ci: true,
        ..Default::default()
    };
    let mut first = ready();
    let mut next = ready();
    first["statusCheckRollup"]["contexts"]["totalCount"] = json!(2);
    first["statusCheckRollup"]["contexts"]["pageInfo"] =
        json!({"hasNextPage":true,"endCursor":"1"});
    next["statusCheckRollup"]["contexts"]["totalCount"] = json!(2);
    next["statusCheckRollup"]["contexts"]["nodes"][0] = json!({
        "id":"other","__typename":"CheckRun", "name":"test", "status":"COMPLETED", "conclusion":"TIMED_OUT"
    });
    let wire = Wire::new(vec![data(&first), data(&next)]).await;
    assert!(wire
        .forge
        .observe_pull_request(42, needs)
        .unwrap()
        .facts
        .matches(PullRequestSignal::CiFailed));
    next["headRefOid"] = json!("changed");
    let wire = Wire::new(vec![data(&first), data(&next)]).await;
    assert!(wire.forge.observe_pull_request(42, needs).is_err());
    let mut wrong_merge = ready();
    wrong_merge["potentialMergeCommit"] = json!({"oid":"other", "parents":{"totalCount":2,
        "nodes":[{"oid":"def456"},{"oid":"old"}]},"statusCheckRollup":checks("SUCCESS")});
    let wire = Wire::new(vec![data(&wrong_merge)]).await;
    assert!(wire.forge.observe_pull_request(42, needs).is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_evidence_and_graphql_partial_errors_cannot_prove_negative_conditions() {
    let needs = PullRequestNeeds {
        auto_merge: true,
        queue: true,
        ..Default::default()
    };
    let wire = Wire::new(vec![data(&pr())]).await;
    let facts = wire.forge.observe_pull_request(42, needs).unwrap().facts;
    for signal in [
        PullRequestSignal::AutoMergeOff,
        PullRequestSignal::NotQueued,
    ] {
        assert!(!facts.matches(signal));
    }
    let mut partial = data(&ready());
    partial["errors"] = json!([{"type":"FORBIDDEN","message":"private diagnostic"}]);
    let wire = Wire::new(vec![partial]).await;
    let error = wire.forge.observe_pull_request(42, needs).unwrap_err();
    assert!(matches!(error, ForgeError::AuthRefused(_)));
    assert!(!error.to_string().contains("private diagnostic"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_comments_reviews_and_replies_keep_their_ids_and_creation_dates() {
    let needs = PullRequestNeeds {
        comments_since: Some(Timestamp::from_millis(1000)),
        ..Default::default()
    };
    let discussion = json!([
        {"id":1,"created_at":"1970-01-01T00:00:00Z","updated_at":"1970-01-01T00:00:03Z","body":"old edit"},
        {"id":2,"created_at":"1970-01-01T00:00:01Z","user":{"login":"alex"},"body":"hello","html_url":"https://example.test/2"},
        {"id":3,"created_at":"1970-01-01T00:00:04Z","body":"Update\n<!-- yunta:bridge-github -->"}
    ]);
    let reviews = json!([
        {"id":2,"submitted_at":"1970-01-01T00:00:03Z","user":{"login":"lee"},"body":"review"},
        {"id":3,"submitted_at":null,"body":"not submitted"},
        {"id":4,"submitted_at":"1970-01-01T00:00:05Z","body":"  "}
    ]);
    let replies = json!([
        {"id":2,"created_at":"1970-01-01T00:00:02Z","user":{"login":"kim"},"body":"reply","in_reply_to_id":3}
    ]);
    let wire = Wire::new(vec![data(&pr()), discussion, reviews, replies, data(&pr())]).await;
    let seen = wire.forge.observe_pull_request(42, needs).unwrap();
    let received: Vec<_> = seen
        .facts
        .comments
        .iter()
        .map(|c| (c.id.as_str(), c.author.as_str(), c.created_at.as_millis()))
        .collect();
    assert_eq!(
        received,
        [
            ("comment:2", "alex", 1000),
            ("reply:2", "kim", 2000),
            ("review:2", "lee", 3000)
        ]
    );
    let calls = wire.calls.lock().unwrap();
    assert!(calls[1]
        .line
        .starts_with("GET /repos/acme/shop/issues/42/comments?"));
    assert!(calls[2]
        .line
        .starts_with("GET /repos/acme/shop/pulls/42/reviews?"));
    assert!(calls[3]
        .line
        .starts_with("GET /repos/acme/shop/pulls/42/comments?"));
    for call in [&calls[1], &calls[3]] {
        assert!(
            call.line.contains("since=1970-01-01T00%3A00%3A00Z"),
            "{}",
            call.line
        );
    }
    assert!(!calls[2].line.contains("since="));
}

fn accepted(field: &str) -> Value {
    json!({"data":{(field):{"clientMutationId":null}}})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disable_auto_merge_first_then_leave_the_queue_and_mark_work_in_progress_once() {
    let mut current = ready();
    current["autoMergeRequest"] = json!({"enabledAt":"2026-01-01T00:00:00Z"});
    current["isInMergeQueue"] = json!(true);
    let mut replies = vec![data(&current)];
    for (field, key, value) in [
        (
            "disablePullRequestAutoMerge",
            "autoMergeRequest",
            Value::Null,
        ),
        ("dequeuePullRequest", "isInMergeQueue", json!(false)),
        ("convertPullRequestToDraft", "isDraft", json!(true)),
        ("updatePullRequest", "title", json!("WIP: Improve checkout")),
    ] {
        current[key] = value;
        replies.extend([accepted(field), data(&current)]);
    }
    replies.push(data(&current));
    let settings = PullRequestSettings {
        draft: Some(true),
        wip: Some(true),
        auto_merge: Some(false),
        queued: Some(false),
    };
    let wire = Wire::new(replies).await;
    for _ in 0..2 {
        let after = wire
            .forge
            .reconcile_pull_request(&target(), settings)
            .unwrap();
        assert!(after.facts.confirms(&settings));
    }
    let calls = wire.calls.lock().unwrap();
    assert_eq!(calls.len(), 10);
    assert!(calls[1].body["query"]
        .as_str()
        .unwrap()
        .contains("disablePullRequestAutoMerge"));
    assert_eq!(calls[3].body["variables"]["input"], json!({"id":"PR_42"}));
    assert_eq!(
        calls[7].body["variables"]["input"]["title"],
        "WIP: Improve checkout"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readiness_precedes_arming_auto_merge_at_the_published_head() {
    let mut current = ready();
    current["isDraft"] = json!(true);
    current["title"] = json!("[WIP] Improve checkout");
    current["baseRepository"]["squashMergeAllowed"] = json!(true);
    let mut replies = vec![data(&current)];
    for (field, key, value) in [
        ("markPullRequestReadyForReview", "isDraft", json!(false)),
        ("updatePullRequest", "title", json!("Improve checkout")),
        (
            "enablePullRequestAutoMerge",
            "autoMergeRequest",
            json!({"enabledAt":"2026-01-01T00:00:00Z"}),
        ),
    ] {
        current[key] = value;
        replies.extend([accepted(field), data(&current)]);
    }
    let wire = Wire::new(replies).await;
    let settings = PullRequestSettings {
        draft: Some(false),
        wip: Some(false),
        auto_merge: Some(true),
        queued: None,
    };
    let after = wire
        .forge
        .reconcile_pull_request(&target(), settings)
        .unwrap();
    assert!(after.facts.confirms(&settings));
    let calls = wire.calls.lock().unwrap();
    assert_eq!(calls.len(), 7);
    assert_eq!(
        calls[3].body["variables"]["input"]["title"],
        "Improve checkout"
    );
    assert_eq!(
        calls[5].body["variables"]["input"],
        json!({"pullRequestId":"PR_42","expectedHeadOid":"abc123","mergeMethod":"SQUASH"})
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn never_write_to_another_revision_or_retry_an_ambiguous_mutation() {
    let settings = PullRequestSettings {
        draft: Some(true),
        wip: Some(true),
        ..Default::default()
    };
    for (key, value) in [
        ("headRefOid", json!("other")),
        ("baseRefName", json!("other")),
        ("state", json!("CLOSED")),
        ("headRepository", json!({"nameWithOwner":"someone/shop"})),
    ] {
        let mut other = pr();
        other[key] = value;
        let wire = Wire::new(vec![data(&other)]).await;
        assert!(matches!(
            wire.forge.reconcile_pull_request(&target(), settings),
            Err(ForgeError::Conflict(_))
        ));
        assert_eq!(wire.calls.lock().unwrap().len(), 1);
    }
    let wire = Wire::new(vec![data(&pr()), Value::Null]).await;
    assert!(wire
        .forge
        .reconcile_pull_request(&target(), settings)
        .is_err());
    assert_eq!(wire.calls.lock().unwrap().len(), 2);
    let mut other = pr();
    other["isDraft"] = json!(true);
    other["headRefOid"] = json!("new");
    let wire = Wire::new(vec![
        data(&pr()),
        accepted("convertPullRequestToDraft"),
        data(&other),
    ])
    .await;
    assert!(wire
        .forge
        .reconcile_pull_request(&target(), settings)
        .is_err());
    assert_eq!(wire.calls.lock().unwrap().len(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_without_branch_rule_access_can_still_see_an_approval_but_never_green_ci() {
    let needs = PullRequestNeeds {
        ci: true,
        reviews: true,
        ..Default::default()
    };
    for (status, expected) in [
        ("SUCCESS", None),
        ("FAILURE", Some(CiState::Failed)),
        ("PENDING", Some(CiState::Pending)),
    ] {
        let mut current = ready();
        current["statusCheckRollup"] = checks(status);
        let mut partial = data(&current);
        partial["errors"] = json!([{"type":"FORBIDDEN", "path":["repository","pullRequest","baseRef","branchProtectionRule"]}]);
        let wire = Wire::new(vec![partial]).await;
        let facts = wire.forge.observe_pull_request(42, needs).unwrap().facts;
        assert!(facts.matches(PullRequestSignal::Approved));
        assert!(!facts.matches(PullRequestSignal::CiPassed));
        assert_eq!(facts.ci.map(|ci| ci.state), expected, "{status}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn partial_read_discards_only_the_facts_whose_fields_failed() {
    let mut partial = data(&ready());
    partial["errors"] = json!([
        {"type":"FORBIDDEN", "path":["repository","pullRequest","reviewDecision"]},
        {"type":"FORBIDDEN", "path":["repository","pullRequest","reviewThreads","nodes",0,"isResolved"]},
        {"type":"FORBIDDEN", "path":["repository","pullRequest","isInMergeQueue"]},
        {"type":"FORBIDDEN", "path":["repository","pullRequest","autoMergeRequest","enabledAt"]}
    ]);
    let wire = Wire::new(vec![partial]).await;
    let needs = PullRequestNeeds {
        ci: true,
        reviews: true,
        threads: true,
        queue: true,
        auto_merge: true,
        ..Default::default()
    };
    let facts = wire.forge.observe_pull_request(42, needs).unwrap().facts;
    assert!(facts.matches(PullRequestSignal::CiPassed));
    assert!(facts.review.is_none());
    assert!(facts.unresolved_threads.is_none());
    assert!(facts.queued.is_none());
    assert!(facts.auto_merge.is_none());

    let mut first = ready();
    first["reviewThreads"] = json!({"nodes":[{"id":"A","isResolved":true}],"totalCount":2,
        "pageInfo":{"hasNextPage":true,"endCursor":"first"}});
    let mut second = data(&ready());
    second["errors"] =
        json!([{"type":"FORBIDDEN","path":["repository","pullRequest","reviewThreads"]}]);
    let wire = Wire::new(vec![data(&first), second]).await;
    let facts = wire.forge.observe_pull_request(42, needs).unwrap().facts;
    assert!(facts.matches(PullRequestSignal::Approved));
    assert!(facts.matches(PullRequestSignal::CiPassed));
    assert!(facts.unresolved_threads.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_runs_own_check_alone_is_insufficient_even_when_explicitly_required() {
    let mut current = ready();
    current["statusCheckRollup"]["contexts"]["nodes"][0]["context"] = json!("yunta/verified");
    current["baseRef"]["branchProtectionRule"] = json!({"requiresStatusChecks":true,
        "requiredStatusChecks":[{"context":"yunta/verified","app":null}]});
    let needs = PullRequestNeeds {
        ci: true,
        ..Default::default()
    };
    let wire = Wire::new(vec![data(&current)]).await;
    let facts = wire.forge.observe_pull_request(42, needs).unwrap().facts;
    assert!(facts.ci.is_none());
    assert!(!facts.matches(PullRequestSignal::CiPassed));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_verification_requirements_do_not_hide_other_missing_checks() {
    let mut current = ready();
    current["statusCheckRollup"]["contexts"]["nodes"][0]["context"] = json!("yunta/verified");
    current["baseRef"]["branchProtectionRule"] = json!({"requiresStatusChecks":true,
        "requiredStatusChecks":[{"context":"yunta/verified","app":null},{"context":"test","app":null}]});
    let needs = PullRequestNeeds {
        ci: true,
        ..Default::default()
    };
    let wire = Wire::new(vec![data(&current)]).await;
    let ci = wire
        .forge
        .observe_pull_request(42, needs)
        .unwrap()
        .facts
        .ci
        .unwrap();
    assert_eq!(ci.state, CiState::Pending);
    assert!(ci
        .checks
        .iter()
        .any(|item| item.name == "test" && item.state == CiState::Pending));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_conflict_and_a_branch_behind_the_base_are_separate_observations() {
    let mut current = pr();
    current["mergeable"] = json!("CONFLICTING");
    let compare = json!({"base_commit":{"sha":"def456"},"behind_by":2});
    let needs = PullRequestNeeds {
        mergeability: true,
        ..Default::default()
    };
    let wire = Wire::new(vec![data(&current), compare.clone(), data(&current)]).await;
    let facts = wire.forge.observe_pull_request(42, needs).unwrap().facts;
    assert!(facts.matches(PullRequestSignal::Conflicts));
    assert!(facts.matches(PullRequestSignal::Behind));
    assert!(wire.calls.lock().unwrap()[1]
        .line
        .starts_with("GET /repos/acme/shop/compare/def456...abc123?"));
    let mut replaced = current.clone();
    replaced["baseRefOid"] = json!("new");
    let wire = Wire::new(vec![data(&current), compare, data(&replaced)]).await;
    assert!(matches!(
        wire.forge.observe_pull_request(42, needs),
        Err(ForgeError::Conflict(_))
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_setting_or_incompatible_change_never_enables_auto_merge() {
    let settings = PullRequestSettings {
        auto_merge: Some(true),
        ..Default::default()
    };
    for mut current in [pr(), ready()] {
        current["title"] = json!("WIP: Partial implementation");
        let wire = Wire::new(vec![data(&current)]).await;
        assert!(wire
            .forge
            .reconcile_pull_request(&target(), settings)
            .is_err());
        assert_eq!(wire.calls.lock().unwrap().len(), 1);
    }
    let wire = Wire::new(vec![]).await;
    let queue = PullRequestSettings {
        queued: Some(true),
        ..Default::default()
    };
    assert!(wire.forge.reconcile_pull_request(&target(), queue).is_err());
    assert!(wire.calls.lock().unwrap().is_empty());

    let mut current = pr();
    current["autoMergeRequest"] = json!({"enabledAt":"2026-01-01T00:00:00Z"});
    let wire = Wire::new(vec![data(&current)]).await;
    let both = PullRequestSettings {
        auto_merge: Some(false),
        queued: Some(false),
        ..Default::default()
    };
    assert!(wire.forge.reconcile_pull_request(&target(), both).is_err());
    assert_eq!(wire.calls.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enterprise_rest_and_graphql_requests_stay_on_the_configured_server() {
    let current = ready();
    let compare = json!({"base_commit":{"sha":"def456"},"behind_by":0});
    let wire = Wire::with_api("/api/v3", vec![data(&current), compare, data(&current)]).await;
    let needs = PullRequestNeeds {
        mergeability: true,
        ..Default::default()
    };
    let facts = wire.forge.observe_pull_request(42, needs).unwrap().facts;
    assert_eq!(facts.up_to_date, Some(true));
    let calls = wire.calls.lock().unwrap();
    assert!(calls[0].line.starts_with("POST /api/graphql "));
    assert!(calls[1]
        .line
        .starts_with("GET /api/v3/repos/acme/shop/compare/"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn follow_comment_pages_on_the_same_host_and_reject_a_truncated_discussion() {
    let needs = PullRequestNeeds {
        comments_since: Some(Timestamp::from_millis(0)),
        ..Default::default()
    };
    let first = json!({"next":"/repos/acme/shop/issues/42/comments?page=2","items":[]});
    let second = json!([{"id":9,"created_at":"2026-01-01T00:00:00Z","body":"the next page","user":{"login":"kim"}}]);
    let wire = Wire::new(vec![
        data(&pr()),
        first,
        second,
        json!([]),
        json!([]),
        data(&pr()),
    ])
    .await;
    let seen = wire.forge.observe_pull_request(42, needs).unwrap();
    assert_eq!(seen.facts.comments[0].body, "the next page");
    let invalid = json!({"next":"https://other.example/comments?page=2","items":[]});
    let wire = Wire::new(vec![data(&pr()), invalid]).await;
    assert!(wire.forge.observe_pull_request(42, needs).is_err());
    assert_eq!(wire.calls.lock().unwrap().len(), 2);
}
