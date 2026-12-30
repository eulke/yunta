//! What GitHub sends, and what becomes of each event.
//!
//! GitHub waits ten seconds for an answer, and keeps it where whoever set the webhook up can read
//! it. So the answer says what was done with the event or why nothing was, and no event waits for a
//! run to go on.
//!
//! The same event can come twice. Sent again it has the same delivery, and counts once. A repository
//! and its organization can also have a webhook each, and then a comment comes in two deliveries: it
//! is told by its own number.
//!
//! A change to a pull request asks the engine to read it again. A check can name several pull
//! requests. A commit status names none, so the engine finds it on its next poll.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use yunta_bridge::domain::ingestion::{
    ContentTrust, WorkItemEnvelope, WorkItemPayload, WorkItemTriggerActor,
};
use yunta_bridge::protocol::connectors::ConnectorPullRequestChangedParams;
use yunta_bridge::protocol::error::{ErrorCode, ProtocolError};
use yunta_bridge::protocol::methods::{AckResult, RunSyncParams};
use yunta_bridge::protocol::views::RunView;
use yunta_bridge::refusal::Commander;
use yunta_bridge::webhook::{answer, is_signed};
use yunta_bridge::written_command::{asks_for_a_run, written_command};

use crate::command::CommentCommand;
use crate::comment::MARK;
use crate::ticket::{Repository, Ticket};
use crate::{GitHub, REPOSITORY, TYPE};

/// Who an event is by when GitHub names nobody. No login has parentheses, so nobody is linked to it,
/// and Yunta does not take the event for one of the bridge itself, as it would without an account.
const NOBODY: &str = "(nobody)";

pub(crate) fn routes(github: Arc<GitHub>) -> Router {
    Router::new()
        .route("/webhook", post(receive))
        .route("/github/webhook", post(receive))
        .with_state(github)
}

async fn receive(State(github): State<Arc<GitHub>>, headers: HeaderMap, body: Bytes) -> Response {
    let header = |name| {
        let said = headers.get(name).and_then(|said| said.to_str().ok());
        said.map(str::trim).unwrap_or_default()
    };
    let (secret, signature) = (&github.config.webhook_secret, header("x-hub-signature-256"));
    if !is_signed(secret, "sha256=", &body, signature) {
        let refused = Json(json!({ "error": "invalid_signature" }));
        return (StatusCode::UNAUTHORIZED, refused).into_response();
    }
    let delivery = Some(header("x-github-delivery")).filter(|delivery| !delivery.is_empty());
    let done = github.handle(header("x-github-event"), delivery, &body);
    answer(done.await)
}

/// An event of GitHub, of any kind.
#[derive(Deserialize)]
struct Event {
    #[serde(default)]
    action: String,
    repository: Option<SentRepository>,
    installation: Option<SentInstallation>,
    sender: Option<Account>,
    issue: Option<Issue>,
    comment: Option<Comment>,
    label: Option<Label>,
    pull_request: Option<PullRequest>,
    check_run: Option<Check>,
    check_suite: Option<Check>,
}

#[derive(Deserialize)]
struct SentInstallation {
    id: u64,
}

#[derive(Deserialize)]
struct SentRepository {
    id: Option<u64>,
    #[serde(default)]
    full_name: String,
    #[serde(default)]
    html_url: String,
}

/// Somebody on GitHub, or a bot.
#[derive(Deserialize)]
struct Account {
    id: Option<u64>,
    #[serde(default)]
    login: String,
}

#[derive(Deserialize)]
struct Label {
    name: String,
}

/// An issue, or a pull request as an issue.
#[derive(Deserialize)]
pub(crate) struct Issue {
    pub(crate) number: u64,
    /// Its web address, which is what a run that opened it as a pull request is known by.
    #[serde(default)]
    pub(crate) html_url: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: Option<String>,
    /// What its author is to the repository.
    #[serde(default)]
    author_association: String,
    #[serde(default)]
    labels: Vec<Label>,
    /// Only there when it is a pull request.
    #[serde(default)]
    pull_request: Option<Value>,
}

#[derive(Deserialize)]
struct Comment {
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    body: String,
    #[serde(default)]
    author_association: String,
    user: Option<Account>,
}

#[derive(Deserialize)]
struct Check {
    #[serde(default)]
    pull_requests: Vec<PullRequest>,
}

#[derive(Deserialize)]
struct PullRequest {
    number: Option<u64>,
    /// Its web address, which is what the run that opened it is known by.
    #[serde(default)]
    html_url: String,
    head: Option<Branch>,
    base: Option<Branch>,
}

/// One side of a pull request.
#[derive(Deserialize)]
struct Branch {
    /// Gone when somebody deleted the repository of a fork.
    repo: Option<SentRepository>,
}

impl Event {
    /// What tells it from any other event: the number of the comment it brings, which is the same in
    /// the delivery of another webhook, or else its own `delivery`.
    fn name(&self, kind: &str, delivery: Option<&str>) -> Option<String> {
        let new = self.comment.as_ref().filter(|_| self.action == "created");
        let of_comment = new.and_then(|comment| comment.id);
        let of_comment = of_comment.and_then(|id| match kind {
            "issue_comment" => Some(format!("comment-{id}")),
            "pull_request_review_comment" => Some(format!("review-comment-{id}")),
            _ => None,
        });
        of_comment.or_else(|| delivery.map(Into::into))
    }
}

impl SentRepository {
    fn named(&self) -> Option<Repository> {
        Repository::parse(&self.full_name)
    }

    /// The web address a run uses. A check gives only API addresses, so build the web address
    /// from the signed repository. A conversation gives one that must agree with it.
    fn target(&self, number: Option<u64>, address: Option<String>) -> Option<(String, u64)> {
        let number = number.filter(|number| *number != 0)?;
        let suffix = format!("/pull/{number}");
        let address = address.unwrap_or_else(|| format!("{}{suffix}", self.html_url));
        let root = address.strip_suffix(&suffix)?;
        if !self.html_url.is_empty() && !self.html_url.eq_ignore_ascii_case(root) {
            return None;
        }
        (Ticket::from_url(&address)? == self.named()?.ticket(number)).then_some((address, number))
    }
}

impl Account {
    /// What a person's account is linked by. GitHub takes any case for a login, so it is said in one.
    fn name(account: Option<&Self>) -> String {
        let login = account.map(|account| account.login.trim().to_ascii_lowercase());
        let login = login.filter(|login| !login.is_empty());
        login.unwrap_or_else(|| NOBODY.into())
    }

    /// Whether this is `account`, a login or an account id.
    fn is(&self, account: &str) -> bool {
        self.login.eq_ignore_ascii_case(account)
            || self.id.is_some_and(|id| id.to_string() == account)
    }
}

impl Comment {
    fn excluded(&self, bot: &str) -> Option<Value> {
        if self.body.contains(MARK) {
            return Some(ignored("bridge_marker"));
        }
        self.user
            .as_ref()
            .is_some_and(|user| user.is(bot))
            .then(|| ignored("bot_commenter"))
    }
}

impl Issue {
    pub(crate) const fn is_pull_request(&self) -> bool {
        self.pull_request.is_some()
    }

    /// Whether GitHub says that its author is one of the organization's own.
    pub(crate) fn content_trust(&self) -> ContentTrust {
        if is_own(&self.author_association) {
            ContentTrust::Internal
        } else {
            ContentTrust::ExternalUntrusted
        }
    }

    /// The issue as Yunta takes it, in `repository`.
    pub(crate) fn work_item(&self, repository: &Repository) -> WorkItemPayload {
        let what = if self.is_pull_request() {
            "PullRequest"
        } else {
            "Issue"
        };
        WorkItemPayload {
            title: self.title.clone(),
            body_markdown: self.body.clone().unwrap_or_default(),
            labels: self.labels.iter().map(|label| label.name.clone()).collect(),
            facts: [
                (REPOSITORY, repository.to_string().into()),
                (TYPE, what.into()),
            ]
            .into(),
            artifacts: Vec::new(),
        }
    }
}

impl PullRequest {
    /// Whether it comes from another repository than `base`, where anybody can push. Also when
    /// GitHub does not say where it comes from.
    fn is_from_a_fork(&self, base: &Repository, id: Option<u64>) -> bool {
        let here = |side: &Branch| {
            side.repo.as_ref().is_some_and(|repo| {
                repo.named().as_ref() == Some(base)
                    && id
                        .zip(repo.id)
                        .is_none_or(|(expected, sent)| expected == sent)
            })
        };
        !self.head.as_ref().is_some_and(here)
            || self.base.as_ref().is_some_and(|branch| !here(branch))
    }

    /// A check names the repositories of both branches by ID, without their owners' names.
    fn checked_in(&self, repository: &SentRepository) -> Option<(String, u64)> {
        let id = repository.id.filter(|id| *id != 0)?;
        for branch in [&self.head, &self.base] {
            let repo = branch.as_ref()?.repo.as_ref()?;
            if repo.id != Some(id)
                || (!repo.full_name.is_empty() && repo.named() != repository.named())
            {
                return None;
            }
        }
        repository.target(self.number, None)
    }
}

/// Whether `association` is what GitHub calls people of the organization.
fn is_own(association: &str) -> bool {
    ["MEMBER", "OWNER"]
        .iter()
        .any(|own| association.eq_ignore_ascii_case(own))
}

fn ignored(why: &str) -> Value {
    json!({ "ok": true, "ignored": why })
}

/// The run that a change of a pull request is about, among the `runs` that opened it: one at work
/// goes before one that stopped, and that before one that is over.
fn about(runs: Vec<RunView>) -> Option<RunView> {
    runs.into_iter().max_by_key(|run| {
        let at_work = run.status.is_live();
        (at_work, !run.status.is_final(), run.id.clone())
    })
}

impl GitHub {
    /// Does what the event of this `kind` asks for, once. Gives what GitHub is answered.
    async fn handle(
        self: &Arc<Self>,
        kind: &str,
        delivery: Option<&str>,
        body: &[u8],
    ) -> Result<Value, ProtocolError> {
        if kind == "ping" && self.config.installation.is_none() {
            yunta_bridge::managed::signed_delivery().await;
            return Ok(json!({ "ok": true, "event": "ping" }));
        }
        let event: Event = serde_json::from_slice(body).map_err(|why| {
            tracing::debug!(%why, "malformed GitHub webhook JSON");
            ProtocolError::invalid(
                "invalid_payload",
                "The GitHub webhook payload is not valid JSON.",
            )
        })?;
        let is_of_pull_request = matches!(
            kind,
            "pull_request"
                | "pull_request_review"
                | "pull_request_review_comment"
                | "pull_request_review_thread"
                | "check_run"
                | "check_suite"
        );
        if is_of_pull_request && delivery.is_none() {
            return Err(without_a_name());
        }
        let repository = self.repository_of(&event)?;
        yunta_bridge::managed::signed_delivery().await;
        if kind == "ping" {
            return Ok(json!({ "ok": true, "event": "ping" }));
        }
        let is_mine = |by: &Account| by.is(&self.config.bot_account);
        if event.sender.as_ref().is_some_and(is_mine) {
            return Ok(ignored("bot_sender"));
        }
        if !is_of_pull_request && !matches!(kind, "issues" | "issue_comment") {
            return Ok(ignored("unsupported_event"));
        }
        let name = event.name(kind, delivery);
        let handled = async {
            let name = name.as_deref();
            match kind {
                "issues" => self.issue_changed(&repository, event, name).await,
                "issue_comment" => self.commented(&repository, event, name).await,
                "check_run" => self.checked(event.repository, event.check_run).await,
                "check_suite" => self.checked(event.repository, event.check_suite).await,
                _ => self.pull_request_changed(&repository, event).await,
            }
        };
        let Some(name) = &name else {
            return handled.await;
        };
        let name = format!("event/{name}");
        self.deliveries.handle(&name, handled).await
    }

    /// The repository of `event`, when this bridge is for it.
    fn repository_of(&self, event: &Event) -> Result<Repository, ProtocolError> {
        let sent = event.repository.as_ref().ok_or_else(|| {
            ProtocolError::invalid(
                "missing_repository",
                "GitHub webhook payload is missing `repository`.",
            )
        })?;
        if let Some(expected) = &self.config.installation {
            if event.installation.as_ref().map(|i| i.id) != Some(expected.installation_id.get())
                || sent.id != Some(expected.repository_id.get())
            {
                return Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some("github_installation_mismatch"),
                    "This event belongs to another GitHub installation or repository.",
                ));
            }
        }
        let sent = sent.named().ok_or_else(|| {
            ProtocolError::invalid(
                "invalid_repository",
                "GitHub webhook `repository` must include non-empty owner and name.",
            )
        })?;
        match &self.config.repository {
            Some(own) if *own != sent => {
                let why = format!(
                    "GitHub webhook repository `{sent}` does not match configured `{own}`."
                );
                Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some("repository_mismatch"),
                    why,
                ))
            }
            _ => Ok(sent),
        }
    }

    /// An issue that is opened, or gets a label, asks for the work of every rule that holds for it.
    async fn issue_changed(
        &self,
        repository: &Repository,
        event: Event,
        name: Option<&str>,
    ) -> Result<Value, ProtocolError> {
        let Some(issue) = event.issue else {
            return Ok(ignored("missing_issue"));
        };
        let item = issue.work_item(repository);
        if item.body_markdown.contains(MARK) {
            return Ok(ignored("bridge_marker"));
        }
        let added = match (event.action.as_str(), event.label) {
            ("opened", _) => None,
            ("labeled", Some(label)) => Some(label.name),
            _ => return Ok(ignored("untriggered_issue_action")),
        };
        // The trigger brings an issue in, whatever other labels it has. A label added to one that is
        // already in is news too, because a rule can wait for it.
        let trigger = self.config.trigger_label.trim();
        let is_trigger = |label: &str| label.eq_ignore_ascii_case(trigger);
        let is_in = if trigger.is_empty() {
            yunta_bridge::managed::is_running() || self.bridge.has_workspaces().await?
        } else {
            item.labels
                .iter()
                .chain(&added)
                .any(|label| is_trigger(label))
        };
        if !is_in {
            return Ok(ignored("untriggered_issue_action"));
        }
        let before = added.filter(|label| !is_trigger(label)).map(|added| {
            let mut before = item.clone();
            before
                .labels
                .retain(|label| !label.eq_ignore_ascii_case(&added));
            before
        });
        let ticket = repository.ticket(issue.number);
        let place = &self.config.place;
        let envelope = WorkItemEnvelope {
            trigger_actor: WorkItemTriggerActor {
                external_account_id: Account::name(event.sender.as_ref()),
                trusted: false,
            },
            content_trust: issue.content_trust(),
            before,
            // Without a name, nothing tells this event from another of the issue.
            ..self.bridge.work_item(ticket, name, place, item)
        };
        let ingested = self.bridge.submit_event(envelope).await?;
        Ok(json!({ "ok": true, "ingested": ingested }))
    }

    /// Only a comment in the main conversation can give a command.
    async fn commented(
        self: &Arc<Self>,
        repository: &Repository,
        event: Event,
        name: Option<&str>,
    ) -> Result<Value, ProtocolError> {
        if event.action != "created" {
            return Ok(ignored("non_created_comment"));
        }
        let (Some(issue), Some(comment)) = (event.issue, event.comment) else {
            return Ok(ignored("missing_comment"));
        };
        if let Some(why) = comment.excluded(&self.config.bot_account) {
            return Ok(why);
        }
        let Some(written) = written_command(&comment.body) else {
            let Some(pr) = issue.pull_request else {
                return Ok(ignored("no_command"));
            };
            name.ok_or_else(without_a_name)?;
            let address = pr
                .get("html_url")
                .and_then(Value::as_str)
                .map_or(issue.html_url, str::to_owned);
            return self
                .conversation(
                    event.repository,
                    address,
                    Some(issue.number),
                    Origin::Unknown,
                )
                .await;
        };
        let name = name.ok_or_else(without_a_name)?;
        let account = Account::name(comment.user.as_ref().or(event.sender.as_ref()));
        let by = Commander {
            person: self.bridge.person(account, format!("{repository}:{name}")),
            vouched: asks_for_a_run(written) && self.is_member(&issue, &comment).await,
        };
        let command = CommentCommand {
            ticket: repository.ticket(issue.number),
            issue: &issue,
            name: name.to_owned(),
            written,
            goes_on: comment.body.trim().contains(['\r', '\n']),
            by,
        };
        self.obey(&command).await
    }

    /// Whether GitHub says that whoever wrote `comment` is one of the organization's own. Not on a
    /// pull request from a fork, where anybody can put words in front of them.
    async fn is_member(&self, issue: &Issue, comment: &Comment) -> bool {
        is_own(&comment.author_association)
            && (!issue.is_pull_request() || self.local_address(issue.number).await.is_some())
    }

    /// GitHub must show the pull request and confirm it belongs to this repository.
    async fn local_address(&self, number: u64) -> Option<String> {
        let forge = Arc::clone(&self.forge);
        let shown = tokio::task::spawn_blocking(move || forge.get_pull_request(number))
            .await
            .ok()?
            .ok()?;
        (!shown.is_fork && shown.number == number).then_some(shown.url)
    }

    /// A change of a pull request, or a review of it, has the run that opened it look at it now
    /// instead of at its next turn.
    async fn pull_request_changed(
        &self,
        repository: &Repository,
        event: Event,
    ) -> Result<Value, ProtocolError> {
        let Some(pull_request) = event.pull_request else {
            return Ok(ignored("missing_pull_request"));
        };
        if let Some(why) = event
            .comment
            .and_then(|comment| comment.excluded(&self.config.bot_account))
        {
            return Ok(why);
        }
        let id = event.repository.as_ref().and_then(|repo| repo.id);
        if pull_request.is_from_a_fork(repository, id) {
            return Ok(ignored("fork_pull_request"));
        }
        self.conversation(
            event.repository,
            pull_request.html_url,
            pull_request.number,
            Origin::Here,
        )
        .await
    }

    async fn conversation(
        &self,
        repository: Option<SentRepository>,
        address: String,
        number: Option<u64>,
        origin: Origin,
    ) -> Result<Value, ProtocolError> {
        let target = repository.and_then(|repo| repo.target(number, Some(address)));
        let Some(target) = target else {
            return Ok(ignored("invalid_pull_request"));
        };
        self.wake([target].into(), origin).await
    }

    async fn checked(
        &self,
        repository: Option<SentRepository>,
        check: Option<Check>,
    ) -> Result<Value, ProtocolError> {
        let (Some(repository), Some(check)) = (repository, check) else {
            return Ok(ignored("missing_check"));
        };
        let requests = check
            .pull_requests
            .iter()
            .filter_map(|pr| pr.checked_in(&repository));
        self.wake(requests.collect(), Origin::Here).await
    }

    /// Look up the whole delivery once. A run that mentions an address without opening that
    /// pull request cannot be woken by it, even when it belongs to this connection.
    async fn wake(
        &self,
        requests: BTreeMap<String, u64>,
        origin: Origin,
    ) -> Result<Value, ProtocolError> {
        let runs = self.bridge.runs_of(requests.keys().cloned()).await?;
        let mut opened = BTreeMap::<_, Vec<_>>::new();
        for run in runs {
            let Some(pr) = &run.pull_request else {
                continue;
            };
            if requests.get(&pr.url) == Some(&pr.number) && self.handles(&run) {
                opened.entry(pr.number).or_default().push(run);
            }
        }
        let mut notified = false;
        if yunta_bridge::managed::is_running() {
            let pull_requests = requests
                .iter()
                .filter(|(_, number)| !opened.contains_key(*number))
                .map(|(url, number)| (url.clone(), *number))
                .collect::<BTreeMap<_, _>>();
            if !pull_requests.is_empty() {
                let params = ConnectorPullRequestChangedParams { pull_requests };
                let _: AckResult = self
                    .bridge
                    .call("connector.pull_request_changed", &params)
                    .await?;
                notified = true;
            }
        }
        let mut synced = Vec::new();
        for (number, runs) in opened {
            let Some(run) = about(runs) else { continue };
            if matches!(origin, Origin::Unknown)
                && self
                    .local_address(number)
                    .await
                    .is_none_or(|url| requests.get(&url) != Some(&number))
            {
                return Ok(ignored("fork_pull_request"));
            }
            let sync = RunSyncParams {
                run_id: run.id,
                return_after_commit: true,
            };
            let _: RunView = self.bridge.call("run.sync", &sync).await?;
            synced.push(sync.run_id);
        }
        Ok(match synced.as_slice() {
            [] if notified => json!({"ok":true, "notified":true}),
            [] => ignored("untracked_pr"),
            [run] => json!({ "ok": true, "synced": true, "run_id": run }),
            _ => json!({ "ok": true, "synced": true, "run_ids": synced }),
        })
    }
}

/// An issue comment omits the head repository. Check it at the forge only for a tracked PR.
enum Origin {
    Here,
    Unknown,
}

/// The refusal of an event that nothing tells from the same one sent again.
fn without_a_name() -> ProtocolError {
    ProtocolError::invalid(
        "missing_delivery_id",
        "GitHub webhook requires a non-empty `X-GitHub-Delivery` header.",
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::comment::tests::run_of;
    use yunta_bridge::domain::event::RunStatus;
    use yunta_bridge::domain::id::RunId;

    /// Several runs can have opened one pull request, and it is news for the one at work.
    #[test]
    fn a_change_of_a_pull_request_is_about_the_run_at_work() {
        let id = |last: u8| RunId::parse(format!("01ARZ3NDEKTSV4RRFFQ69G5FH{last}")).unwrap();
        let mut runs = Vec::new();
        assert_eq!(about(runs.clone()), None);
        for (last, status) in [
            (5, RunStatus::Finished),
            (4, RunStatus::Stopped),
            (1, RunStatus::Waiting),
            (2, RunStatus::Held),
            (3, RunStatus::Running),
        ] {
            runs.push(run_of(10, &id(last), status));
            let run = about(runs.clone()).unwrap();
            assert_eq!(run.id, id(last), "{status:?}");
        }
    }

    /// Anybody can push to a fork. A pull request whose origin GitHub does not say counts as one.
    #[test]
    fn a_pull_request_is_of_the_repository_only_when_github_says_so() {
        let app = Repository::parse("acme/app").unwrap();
        let is_from_a_fork = |sides: Value| {
            let sent: PullRequest = serde_json::from_value(sides).unwrap();
            sent.is_from_a_fork(&app, Some(7))
        };
        let of = |name: &str| json!({ "repo": { "full_name": name } });
        for (sides, from_a_fork) in [
            (
                json!({ "head": of("Acme/App"), "base": of("acme/app") }),
                false,
            ),
            (json!({ "head": of("acme/app") }), false),
            (
                json!({ "head": {"repo": {"id": 8, "full_name": "acme/app"}} }),
                true,
            ),
            (
                json!({ "head": of("mallory/app"), "base": of("acme/app") }),
                true,
            ),
            (
                json!({ "head": { "repo": null }, "base": of("acme/app") }),
                true,
            ),
            (json!({ "head": of(""), "base": of("acme/app") }), true),
            (json!({}), true),
        ] {
            assert_eq!(is_from_a_fork(sides.clone()), from_a_fork, "{sides}");
        }
    }

    /// An account is linked by one text, whatever case somebody writes their login in, and an event
    /// of nobody is never one of the bridge itself, which has no account.
    #[test]
    fn an_account_is_said_in_one_way() {
        let account = |login: &str| Account {
            id: Some(7),
            login: login.into(),
        };
        assert_eq!(Account::name(Some(&account("OctoCat"))), "octocat");
        for nobody in [None, Some(&account(" "))] {
            assert_eq!(Account::name(nobody), NOBODY);
        }
        let bot = account("Yunta-Bot");
        assert!(bot.is("yunta-bot") && bot.is("7") && !bot.is("yunta"));
    }
}
