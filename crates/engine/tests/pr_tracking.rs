//! Runs reach a real publication through a checked command. The connector is the only double.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use tempfile::TempDir;
use yunta_domain::event::{Actor, DecisionResolutionHow, EventBody, RunStatus, Surface};
use yunta_domain::id::{GateId, OptionId, RunId, Timestamp};
use yunta_domain::pull_request::{
    CiState, PullRequestCi, PullRequestComment, PullRequestFacts, ReviewState,
};
use yunta_engine::engine::Engine;
use yunta_forge::port::{ForgePort, InMemoryForge, PullRequestState};
use yunta_protocol::methods::{DecisionResolveParams, RunRequest};
use yunta_protocol::views::{ExpectedRevision, WorkflowPlace};
use yunta_workspace::git::HermeticGit;

fn now() -> Timestamp {
    Timestamp::from_millis(1_750_000_000_000)
}

fn person() -> Actor {
    Actor::person("lee", Surface::Cli)
}

struct Fixture {
    dir: TempDir,
    forge: Arc<InMemoryForge>,
    elapsed: Arc<AtomicI64>,
}

impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join(".yunta")).unwrap();
        std::fs::write(repo.join("lib.rs"), "pub fn one() {}\n").unwrap();
        std::fs::write(repo.join(".yunta/config.yaml"), "version: 1\n").unwrap();
        let git =
            HermeticGit::new(dir.path().join("git"), &yunta_testkit::host::path_var()).unwrap();
        git.run(&repo, &["init", "-b", "main"]).unwrap();
        git.run(&repo, &["add", "."]).unwrap();
        git.run(&repo, &["commit", "-m", "initial"]).unwrap();
        Self {
            dir,
            forge: Arc::new(InMemoryForge::new()),
            elapsed: Arc::default(),
        }
    }

    fn engine(&self) -> Arc<Engine> {
        self.engine_with(self.forge.clone())
    }

    fn engine_with(&self, forge: Arc<dyn ForgePort>) -> Arc<Engine> {
        let root = self.dir.path();
        let elapsed = self.elapsed.clone();
        Arc::new(
            Engine::open(
                root.join("repo"),
                root.join("person"),
                root.join("data"),
                forge,
                Arc::new(move || now().saturating_add_millis(elapsed.load(Ordering::Relaxed))),
                true,
                yunta_testkit::host::host_paths(root.join("home")),
            )
            .unwrap(),
        )
    }

    async fn start(&self, engine: &Engine, tail: &str) -> RunId {
        let source = format!(
            r#"version: 1
defaults:
  on_failure: {{ "*": ask }}
nodes:
  build:
    kind: command
    permissions: edit
    scope: tree
    script: "echo 'pub fn two() {{}}' >> lib.rs"
  publish: {{kind: pull_request, after: [build]}}
{tail}
"#
        );
        engine
            .workflows()
            .save(
                "check-pr",
                &WorkflowPlace::Project,
                &source,
                &ExpectedRevision::Absent,
            )
            .unwrap();
        let mut request = RunRequest {
            workflow: "check-pr".into(),
            ..Default::default()
        };
        if tail.contains("  watch:") {
            request.gates.insert(
                GateId::parse("watch").unwrap(),
                OptionId::parse("done").unwrap(),
            );
        }
        let run = engine.start_run(&request, person()).await.unwrap();
        let events = engine.events_for_run(&run.id).unwrap();
        assert!(run.pull_request.is_some(), "{events:#?}");
        run.id
    }

    fn facts(&self) -> PullRequestFacts {
        let head = self.forge.get_pull_request(1).unwrap().head_sha;
        PullRequestFacts {
            head_sha: head.clone(),
            base_sha: Some("base".into()),
            ci: Some(PullRequestCi {
                head_sha: head.clone(),
                evaluated_sha: head.clone(),
                state: CiState::Passed,
                checks: vec![yunta_domain::pull_request::PullRequestCheck {
                    name: "Test".into(),
                    state: CiState::Passed,
                    url: None,
                }],
            }),
            review: Some(ReviewState::Approved {
                head_sha: head,
                by: "kim".into(),
            }),
            unresolved_threads: Some(0),
            up_to_date: Some(true),
            mergeable: Some(true),
            wip: Some(false),
            queued: Some(false),
            auto_merge: Some(false),
            ..Default::default()
        }
    }
}

fn answer(engine: &Engine, run: &RunId, option: &str) -> DecisionResolveParams {
    let state = engine.fold_run_state(run).unwrap();
    DecisionResolveParams {
        run_id: run.clone(),
        decision_id: state.open_decisions.keys().next().unwrap().clone(),
        option: OptionId::parse(option).unwrap(),
        text: None,
        answers: Default::default(),
        notes: vec![],
        model: None,
        expected_revision: None,
        outside_plan: None,
    }
}

/// Reached by: `crates/domain/src/scheduler.rs`, `crates/domain/src/fold.rs`, `crates/engine/src/engine/pr_tracking.rs`
#[tokio::test]
async fn a_person_cannot_supply_missing_evidence_and_replay_keeps_the_observed_head() {
    let f = Fixture::new();
    let engine = f.engine();
    let run = f
        .start(
            &engine,
            r#"  watch:
    kind: gate
    after: [publish]
    external: pull_request
    options: [{id: done, on: ready}, {id: merged}, {id: closed}]"#,
        )
        .await;
    let snapshot = engine.get_run(&run).unwrap();
    assert!(snapshot.watching_pull_request() && snapshot.goes_on_by_itself());
    assert!(!snapshot.named_decision().unwrap().asks_person());
    let refused = engine
        .resolve_decision(&answer(&engine, &run, "done"), person())
        .await
        .unwrap_err();
    assert_eq!(refused.rule.as_deref(), Some("forge_evidence_required"));
    let mut facts = f.facts();
    facts.ci.as_mut().unwrap().head_sha = "old".into();
    f.forge.set_facts(1, facts.clone());
    assert!(!engine.hear_from_the_forge(&run).await.unwrap());
    let first = engine.fold_run_state(&run).unwrap();
    assert_eq!(
        first
            .pull_request
            .as_ref()
            .unwrap()
            .facts
            .as_deref()
            .unwrap()
            .ci,
        facts.ci
    );
    let decision = first.open_decisions.keys().next().unwrap();
    let choice = engine.get_decision(&run, decision).unwrap();
    assert!(choice.menu.iter().all(|route| !route.offered));
    assert_eq!(choice.detail.as_deref(), Some("Waits until CI passes"));
    let summary = engine.get_run(&run).unwrap();
    assert_eq!(
        summary.named_decision().unwrap().pull_request_wait,
        choice.detail
    );
    let reader = yunta_engine::thread::RunReader {
        actor: "lee".into(),
        may_start: true,
        may_answer: true,
        ..Default::default()
    };
    let thread = engine.run_thread(&run, &reader).unwrap();
    assert!(thread.addressees.is_empty());
    assert!(
        thread.outlook.text.contains("CI passes"),
        "{}",
        thread.outlook.text
    );
    drop(engine);
    let engine = f.engine();
    assert!(!engine.hear_from_the_forge(&run).await.unwrap());
    assert_eq!(
        engine.fold_run_state(&run).unwrap().last_seq,
        first.last_seq
    );
    f.forge.set_facts(1, f.facts());
    let (a, b) = tokio::join!(
        engine.hear_from_the_forge(&run),
        engine.hear_from_the_forge(&run)
    );
    assert_ne!(a.unwrap(), b.unwrap());
    let events = engine.events_for_run(&run).unwrap();
    assert_eq!(events.iter().filter(|e| matches!(&e.body,
        EventBody::DecisionResolved { how: DecisionResolutionHow::Forge, option, .. } if option.as_str() == "done"
    )).count(), 1);
    engine.drive_run(&run, person()).await.unwrap();
    let finished = engine.get_run(&run).unwrap();
    assert_eq!(finished.status, RunStatus::Finished);
    assert!(finished
        .decisions
        .iter()
        .all(|d| d.pull_request_wait.is_none()));
}

/// Reached by: `crates/engine/src/projection.rs`, `crates/domain/src/outline.rs`, `crates/domain/src/check.rs`
#[tokio::test]
async fn a_called_workflow_names_its_own_outstanding_conditions() {
    let f = Fixture::new();
    let engine = f.engine();
    let child = r#"version: 1
defaults:
  on_failure: { "*": ask }
nodes:
  track:
    kind: gate
    external: pull_request
    options:
      - {id: respond, on: [new_comment, ci_passed]}
      - {id: merged}
      - {id: closed}
"#;
    engine
        .workflows()
        .save(
            "review",
            &WorkflowPlace::Project,
            child,
            &ExpectedRevision::Absent,
        )
        .unwrap();
    let run = f
        .start(
            &engine,
            "  ask: {kind: call, after: [publish], workflow: review}",
        )
        .await;
    f.forge.set_facts(1, f.facts());
    assert!(!engine.hear_from_the_forge(&run).await.unwrap());
    let view = engine.get_run(&run).unwrap();
    let (path, wait) = view.pull_request_waits().next().unwrap();
    assert_eq!(path.leaf().as_str(), "track");
    assert!(path.parent().is_some());
    assert_eq!(wait, "Waits until a new comment arrives");
}

/// Reached by: `crates/engine/src/engine/pr_tracking.rs`, `crates/domain/src/pull_request.rs`
#[tokio::test]
async fn a_reply_can_wait_for_ci_but_only_advance_one_gate() {
    let f = Fixture::new();
    let engine = f.engine();
    let run = f
        .start(
            &engine,
            r#"  watch:
    kind: gate
    after: [publish]
    external: pull_request
    options: [{id: done, on: [new_comment, ci_passed]}, {id: merged}, {id: closed}]
  more:
    kind: gate
    after: [watch]
    external: pull_request
    options: [{id: speak, on: new_comment}, {id: merged}, {id: closed}]"#,
        )
        .await;
    let mut facts = f.facts();
    engine.set_extra_redaction_secrets_hook(Arc::new(|| vec!["private-example-1234".into()]));
    let mut reply = PullRequestComment {
        id: "reply".into(),
        created_at: now().saturating_add_millis(-1),
        author: "lee".into(),
        body: "Fix the empty case. private-example-1234".into(),
        url: Some("https://forge.example/acme/app?token=hidden-value#comment-4".into()),
    };
    facts.comments.push(reply.clone());
    f.forge.set_facts(1, facts.clone());
    assert!(!engine.hear_from_the_forge(&run).await.unwrap());
    reply.created_at = now();
    reply.id = "fresh".into();
    facts.comments.push(reply);
    facts.ci.as_mut().unwrap().state = CiState::Pending;
    f.forge.set_facts(1, facts.clone());
    assert!(!engine.hear_from_the_forge(&run).await.unwrap());
    facts.ci.as_mut().unwrap().state = CiState::Passed;
    f.forge.set_facts(1, facts.clone());
    let view = engine.sync_run(&run, person()).await.unwrap();
    assert_eq!(view.status, RunStatus::Waiting);
    let feedback = engine
        .fold_run_state(&run)
        .unwrap()
        .pull_request
        .unwrap()
        .facts
        .unwrap();
    assert_eq!(feedback.comments.len(), 1);
    let reply = feedback.comments.first().unwrap();
    assert_eq!(
        reply.url.as_deref(),
        Some("https://forge.example/acme/app#comment-4")
    );
    assert!(reply.body.contains("Fix the empty case."));
    assert!(!reply.body.contains("private-example-1234"));
    drop(engine);
    let engine = f.engine();
    assert!(!engine.hear_from_the_forge(&run).await.unwrap());
    facts.comments.last_mut().unwrap().id = "different".into();
    f.forge.set_facts(1, facts);
    assert_eq!(
        engine.sync_run(&run, person()).await.unwrap().status,
        RunStatus::Finished
    );
}

/// Reached by: `crates/engine/src/exec_loop/pr_settings.rs`, `crates/engine/src/exec_loop/judge.rs`
#[tokio::test]
async fn changing_settings_never_republishes_and_enabling_auto_merge_takes_consent() {
    let f = Fixture::new();
    let engine = f.engine();
    let run = f
        .start(
            &engine,
            r#"  park:
    kind: pull_request
    after: [publish]
    set: {draft: true, wip: true, auto_merge: false, queued: false}
  consent:
    kind: gate
    after: [park]
    ask: always
    options: [{id: enable_auto_merge}, {id: decline}]
  enable:
    kind: pull_request
    when: 'gates.consent == "enable_auto_merge"'
    set: {draft: false, wip: false, auto_merge: true}"#,
        )
        .await;
    let first = f.forge.get_pull_request(1).unwrap();
    assert!(first.draft);
    let params = answer(&engine, &run, "enable_auto_merge");
    engine.resolve_decision(&params, person()).await.unwrap();
    let state = engine.fold_run_state(&run).unwrap();
    assert_eq!(
        state.status,
        RunStatus::Finished,
        "{:?}",
        engine.events_for_run(&run)
    );
    let facts = state.pull_request.unwrap().facts.unwrap();
    assert_eq!(
        (facts.auto_merge, facts.wip, facts.draft),
        (Some(true), Some(false), Some(false))
    );
    let after = f.forge.get_pull_request(1).unwrap();
    assert_eq!(after.body, first.body);
    assert_eq!(after.head_sha, first.head_sha);
    assert_eq!(
        engine
            .events_for_run(&run)
            .unwrap()
            .iter()
            .filter(|e| matches!(e.body, EventBody::PullRequestOpened { .. }))
            .count(),
        1
    );
}

/// Reached by: `crates/engine/src/engine/pr_tracking.rs`
#[tokio::test]
async fn a_fork_and_a_new_head_do_not_supply_evidence_and_closure_wins_over_ci() {
    let f = Fixture::new();
    let engine = f.engine();
    let run = f
        .start(
            &engine,
            r#"  watch:
    kind: gate
    after: [publish]
    external: pull_request
    options: [{id: done, on: ci_passed}, {id: merged}, {id: closed}]"#,
        )
        .await;
    let facts = f.facts();
    f.forge.set_facts(1, facts.clone());
    f.forge.set_is_fork(1, true).unwrap();
    assert!(engine.hear_from_the_forge(&run).await.is_err());
    f.forge.set_is_fork(1, false).unwrap();
    f.forge
        .update_pull_request(1, None, None, Some("another"))
        .unwrap();
    assert!(engine.hear_from_the_forge(&run).await.is_err());
    f.forge
        .update_pull_request(1, None, None, Some(&facts.head_sha))
        .unwrap();
    f.forge.set_state(1, PullRequestState::Closed).unwrap();
    let view = engine.sync_run(&run, person()).await.unwrap();
    assert_eq!(view.status, RunStatus::Finished);
    let state = engine.fold_run_state(&run).unwrap();
    assert_eq!(
        state
            .gates
            .get(&GateId::parse("watch").unwrap())
            .unwrap()
            .as_str(),
        "closed"
    );
}

/// Reached by: `crates/domain/src/scheduler.rs`, `crates/engine/src/engine/pr_tracking.rs`
#[tokio::test]
async fn the_deadline_wins_even_if_the_forge_becomes_unreadable() {
    let f = Fixture::new();
    let engine = f.engine();
    let run = f
        .start(
            &engine,
            r#"  watch:
    kind: gate
    after: [publish]
    external: pull_request
    expires: 1m
    on_expiry: timeout
    options: [{id: done, on: ci_passed}, {id: timeout}, {id: closed}, {id: merged}]"#,
        )
        .await;
    f.forge.set_facts(1, f.facts());
    f.forge.set_is_fork(1, true).unwrap();
    f.elapsed.store(60_000, Ordering::Relaxed);
    let view = engine.sync_run(&run, person()).await.unwrap();
    assert_eq!(view.status, RunStatus::Finished);
    assert!(engine
        .events_for_run(&run)
        .unwrap()
        .iter()
        .any(|e| matches!(&e.body,
        EventBody::DecisionResolved { how: DecisionResolutionHow::Expiry, option, .. }
        if option.as_str() == "timeout")));
}

/// Reached by: `crates/domain/src/workflow.rs`, `crates/engine/src/engine/pr_tracking.rs`
#[tokio::test]
async fn the_first_matching_route_wins_and_reviews_can_omit_on() {
    let f = Fixture::new();
    let engine = f.engine();
    let run = f
        .start(
            &engine,
            r#"  watch:
    kind: gate
    after: [publish]
    external: pull_request
    options: [{id: approved}, {id: done, on: ci_passed}, {id: merged}, {id: closed}]"#,
        )
        .await;
    f.forge.set_facts(1, f.facts());
    engine.sync_run(&run, person()).await.unwrap();
    let state = engine.fold_run_state(&run).unwrap();
    assert_eq!(
        state
            .gates
            .get(&GateId::parse("watch").unwrap())
            .unwrap()
            .as_str(),
        "approved"
    );
}

/// Reached by: `crates/engine/src/exec_loop/pr_settings.rs`, `crates/forge/src/port.rs`
#[tokio::test]
async fn a_human_approval_cannot_enable_automatic_merge_of_a_different_commit() {
    let f = Fixture::new();
    let engine = f.engine();
    let run = f
        .start(
            &engine,
            r#"  consent:
    kind: gate
    after: [publish]
    ask: always
    options: [{id: enable_auto_merge}, {id: decline}]
  enable:
    kind: pull_request
    when: 'gates.consent == "enable_auto_merge"'
    set: {auto_merge: true}"#,
        )
        .await;
    f.forge
        .update_pull_request(1, None, None, Some("outside"))
        .unwrap();
    engine
        .resolve_decision(&answer(&engine, &run, "enable_auto_merge"), person())
        .await
        .unwrap();
    let observed = f.forge.observe_pull_request(1, Default::default()).unwrap();
    assert_ne!(observed.facts.auto_merge, Some(true));
    assert!(engine
        .events_for_run(&run)
        .unwrap()
        .iter()
        .any(|event| matches!(&event.body,
        EventBody::NodeFailed { node, failure: yunta_domain::event::Failure::Forge { .. }, .. }
            if node.as_str() == "enable")));
}

/// One repository can use HTTPS for reads and SSH for pushes. A second push
/// destination cannot silently receive the same code.
/// Reached by: `crates/engine/src/engine/pr_tracking.rs`, `crates/domain/src/config.rs`, `crates/engine/src/exec_loop/judge.rs`, `crates/server/src/dispatch.rs`
#[test]
fn publication_checks_the_git_push_destination_only_for_a_bound_repository() {
    use yunta_domain::config::ForgeConfig;
    use yunta_domain::id::BridgeName;
    use yunta_forge::program::ProgramForge;

    let f = Fixture::new();
    let repo = f.dir.path().join("repo");
    let git = HermeticGit::new(
        f.dir.path().join("git-remote"),
        &yunta_testkit::host::path_var(),
    )
    .unwrap();
    let url = "https://git.example/org/app.git";
    git.run(&repo, &["remote", "add", "origin", url]).unwrap();
    let (id, name) = ForgeConfig::repository_origin(url).unwrap();
    let port = ProgramForge::new(
        BridgeName::parse("office").unwrap(),
        name,
        || Ok(()),
        |_| panic!("checking a push must not publish"),
    )
    .with_repository_id(id);
    let engine = f.engine_with(Arc::new(port));
    let push_to = |url: &str| {
        git.run(
            &repo,
            &["config", "--replace-all", "remote.origin.pushurl", url],
        )
        .unwrap();
    };
    let refused = || {
        let error = engine.check_forge_publication().unwrap_err();
        assert_eq!(error.rule.as_deref(), Some("forge_push_target"));
        assert!(!error.problem.contains("PRIVATE"));
    };
    engine.check_forge_publication().unwrap();
    push_to("git@git.example:org/app.git");
    engine.check_forge_publication().unwrap();
    git.run(&repo, &["config", "--add", "remote.origin.pushurl", url])
        .unwrap();
    refused();
    for other in [
        "git@git.example:org/other.git",
        "https://alice:PRIVATE@elsewhere.example/org/app.git",
        "ssh://git@git.example:2222/org/app.git",
        "ext::PRIVATE",
    ] {
        push_to(other);
        refused();
    }
    push_to(repo.to_str().unwrap());
    refused();
    let sink = f.dir.path().join("mirror.git");
    git.run(&repo, &["init", "--bare", sink.to_str().unwrap()])
        .unwrap();
    push_to(sink.to_str().unwrap());
    engine.check_forge_publication().unwrap();
    let file = url::Url::from_file_path(&sink).unwrap();
    push_to(file.as_str());
    engine.check_forge_publication().unwrap();
    push_to(&format!("{file}?other"));
    refused();
    push_to(&format!("/{}", sink.display()));
    refused();
}

/// A restarted daemon cannot follow another owner's PR, even through the same provider.
/// Reached by: `crates/engine/src/engine/pr_tracking.rs`, `crates/domain/src/config.rs`, `crates/engine/src/target.rs`, `crates/engine/src/engine.rs`, `crates/engine/src/exec_loop/judge.rs`, `crates/engine/src/follow.rs`
#[tokio::test]
async fn the_connector_and_repository_stay_with_the_run_after_a_restart() {
    use yunta_domain::id::BridgeName;
    use yunta_forge::program::ProgramForge;

    let f = Fixture::new();
    let person_root = f.dir.path().join("person");
    std::fs::create_dir_all(&person_root).unwrap();
    std::fs::write(
        person_root.join("config.yaml"),
        "version: 1\nforge: {connector: personal}\n",
    )
    .unwrap();
    let repo = f.dir.path().join("repo");
    let sink = f.dir.path().join("push.git");
    let path_var = yunta_testkit::host::path_var();
    let git = HermeticGit::new(f.dir.path().join("git-remote"), &path_var).unwrap();
    let original_url = "https://git.example/org/app.git";
    git.run(&repo, &["init", "--bare", sink.to_str().unwrap()])
        .unwrap();
    // Git can choose an additional destination inside linked worktrees.
    let alternate = f.dir.path().join("other.git");
    let linked = f.dir.path().join("linked.config");
    git.run(&repo, &["init", "--bare", alternate.to_str().unwrap()])
        .unwrap();
    git.run(
        &repo,
        &[
            "config",
            "--file",
            linked.to_str().unwrap(),
            "remote.origin.pushurl",
            alternate.to_str().unwrap(),
        ],
    )
    .unwrap();
    git.run(
        &repo,
        &[
            "config",
            "includeIf.gitdir:**/.git/worktrees/**.path",
            linked.to_str().unwrap(),
        ],
    )
    .unwrap();
    git.run(
        &repo,
        &["config", "remote.origin.pushurl", sink.to_str().unwrap()],
    )
    .unwrap();
    let open = |provider: &str, url: &str, owner: Option<&str>| {
        git.run(&repo, &["config", "remote.origin.url", url])
            .unwrap();
        let (id, repository) = yunta_domain::config::ForgeConfig::repository_origin(url).unwrap();
        let double = f.forge.clone();
        let original = provider == "office" && url == original_url && owner == Some("team");
        f.engine_with(Arc::new(
            ProgramForge::new(
                BridgeName::parse(provider).unwrap(),
                repository,
                || Ok(()),
                move |op| {
                    assert!(original, "a different binding must receive no operation");
                    Ok(op.execute(double.as_ref()))
                },
            )
            .with_repository_id(id)
            .with_organization(owner.map(str::to_owned)),
        ))
    };
    let engine = open("office", original_url, Some("team"));
    let run = f
        .start(
            &engine,
            r#"  watch:
    kind: gate
    after: [publish]
    external: pull_request
    options: [{id: done, on: ci_passed}, {id: merged}, {id: closed}]"#,
        )
        .await;
    let state = engine.fold_run_state(&run).unwrap();
    let pushed = git
        .run(
            &sink,
            &["for-each-ref", "--format=%(objectname)", "refs/heads"],
        )
        .unwrap();
    assert_eq!(pushed.stdout.trim(), state.head_commit);
    let other = git
        .run(&alternate, &["for-each-ref", "refs/heads"])
        .unwrap();
    assert!(
        other.stdout.is_empty(),
        "the run's worktree cannot add a push destination"
    );
    assert_eq!(state.config.forge.organization.as_deref(), Some("team"));
    assert_eq!(
        state.config.forge.connector,
        Some(BridgeName::parse("office").unwrap())
    );
    assert_eq!(
        state.target.as_ref().unwrap().repository_id,
        yunta_domain::config::ForgeConfig::repository_origin(original_url)
            .unwrap()
            .0
    );
    let end = state.last_seq;
    // A retained engine still has the old port when Git changes under it.
    git.run(
        &repo,
        &[
            "config",
            "remote.origin.url",
            "https://other.example/org/app.git",
        ],
    )
    .unwrap();
    let error = engine.hear_from_the_forge(&run).await.unwrap_err();
    assert_eq!(error.rule.as_deref(), Some("forge_binding_changed"));
    assert_eq!(engine.fold_run_state(&run).unwrap().last_seq, end);
    drop(engine);
    f.forge.set_facts(1, f.facts());
    for (provider, url, owner) in [
        ("other", original_url, Some("team")),
        (
            "office",
            "https://git.example/org/elsewhere.git",
            Some("team"),
        ),
        ("office", "https://other.example/org/app.git", Some("team")),
        ("office", original_url, Some("another")),
        ("office", original_url, None),
    ] {
        let engine = open(provider, url, owner);
        let err = engine.hear_from_the_forge(&run).await.unwrap_err();
        assert_eq!(err.rule.as_deref(), Some("forge_binding_changed"));
        assert_eq!(engine.fold_run_state(&run).unwrap().last_seq, end);
    }
    let restored = open("office", original_url, Some("team"));
    assert!(restored.hear_from_the_forge(&run).await.unwrap());
    restored.drive_run(&run, person()).await.unwrap();
    let finished = restored.get_run(&run).unwrap();
    let receipt = finished.receipt.unwrap();
    let before = f.forge.get_pull_request_calls(1);
    assert!(restored.put_verified_check(&run, &receipt));
    assert_eq!(f.forge.get_pull_request_calls(1), before + 1);
    assert!(f.forge.checks_for(1).iter().any(|check| {
        check.context == "yunta/verified" && check.receipt_digest == receipt.as_str()
    }));
    let pr = f.forge.get_pull_request(1).unwrap();
    let enqueue = yunta_protocol::methods::MergeQueueEnqueueParams {
        project_id: None,
        pr_number: pr.number,
        run_id: run,
        branch_name: pr.head_branch,
        target_branch: pr.base_branch,
        pr_head_sha: pr.head_sha,
    };
    drop(restored);
    let moved = open("office", "https://other.example/org/app.git", Some("team"));
    let error = moved
        .followed_run(
            &enqueue.run_id,
            &RunRequest {
                workflow: finished.workflow,
                ..Default::default()
            },
            finished.project.as_deref().unwrap(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.rule.as_deref(), Some("followed_run"));
    drop(moved);
    for switched in [
        open("office", original_url, Some("other")),
        f.engine_with(Arc::new(yunta_forge::port::UnconfiguredForge::default())),
    ] {
        assert!(!switched.put_verified_check(&enqueue.run_id, &receipt));
        let error = switched.merge_queue_enqueue(&enqueue).unwrap_err();
        assert_eq!(error.rule.as_deref(), Some("forge_binding_changed"));
    }
}
