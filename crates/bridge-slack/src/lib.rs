//! The bridge between Slack and Yunta, a program of its own: `yunta-bridge-slack`.
//!
//! `/yunta run` in a channel asks for runs, and each run gets a thread, where people talk to it and
//! answer what it asks. All that Yunta knows of it is a reference, the fact of the channel and the
//! accounts of people: what a channel, a thread, a button or a dialog is belongs here.
//!
//! On a server with workspaces the runs belong to teams, and a channel can have people of none. So
//! there every answer is private, a request waits for the person who made it to confirm it, and
//! nothing of a run is written in Slack, also when a team lets the bridge read its runs.
//!
//! A listener installed through Settings keeps requests private on every server. It offers a
//! project picker and only sends work that the requester confirms. It follows no run events.
//!
//! Every request carries `X-Slack-Signature`, an HMAC-SHA256 of the body and of the time it was
//! signed at. One that is unsigned or old is refused, and so is every one while there is no secret.
//! What a bot writes is left out, or the bridge would answer itself.
//!
//! - `place`: the channel or the thread something is asked for in, and the accounts of people.
//! - `api`: Slack Web API client (`chat.postMessage`, `views.open` with jittered retries).
//! - `runs`: the run that something written in a thread, or in a channel, is for.
//! - `start`: what `/yunta run` starts on a server without workspaces.
//! - `update`: what happens in the runs, each in a thread of its own.
//! - `workspaces`: commands on a server with workspaces, with project confirmation and scoped status.
//! - `mentions`: natural Slack `@yunta` mentions with private ephemeral replies.
//! - `picker`: managed requests, private project search, review and delivery after confirmation.
//! - `blocks`: validated Block Kit decision card, review-link button, confirmation modal, and receipt builders.

mod api;
mod blocks;
mod mentions;
mod picker;
mod place;
mod runs;
mod start;
mod update;
mod workspaces;

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use slack_blocks::Block;
use surco_markdown::Limits;
use tokio::sync::Mutex;
use yunta_bridge::command::BridgeCommand;
use yunta_bridge::deliveries::Deliveries;
use yunta_bridge::domain::bridges::{BridgeDescription, BridgeField};
use yunta_bridge::domain::id::{DecisionId, OptionId, RunId};
use yunta_bridge::domain::model::ModelPick;
use yunta_bridge::protocol::bridges::rule;
use yunta_bridge::protocol::error::{rule as error_rule, ErrorCode, ProtocolError};
use yunta_bridge::protocol::methods::{
    AckResult, DecisionGetParams, DecisionMarkOpenedParams, DecisionResolveParams, RunIdParams,
};
use yunta_bridge::protocol::views::{DaemonStatusView, DecisionView, RunView, WrittenAmount};
use yunta_bridge::refusal::{refusal_in_words, Commander};
use yunta_bridge::render::plan::{limit_to_raise, lines_after_command, Applied};
use yunta_bridge::written_command::{asks_for_a_run, written_command, RunChoice, WrittenCommand};
use yunta_bridge::{webhook, Bridge, DefaultPlace, Person, RunningBridge};

use blocks::{
    build_confirmation_modal, build_run_message, SLACK_CONFIRM_NOTE_ACTION_ID,
    SLACK_CONFIRM_NOTE_BLOCK_ID,
};
use place::CHANNEL;

pub use api::{SlackApiClient, DEFAULT_SLACK_API_URL};
pub use place::Place;

/// Slack Block Kit section Markdown character limit (matching [`Limits::SLACK`]).
const SLACK_TEXT_LIMIT: usize = Limits::SLACK.markdown;

/// Maximum permitted timestamp skew (`300` seconds = ±5 minutes) on `X-Slack-Request-Timestamp`
/// per Slack webhook replay-protection specification.
const SLACK_SIGNATURE_MAX_SKEW_SECS: i64 = 300;

/// Minimum elapsed time (`400` ms) required for duplicate-click suppression and
/// 2-step Slack modal confirmation lock before a decision can be committed.
const SLACK_CONFIRM_LOCK_MS: i64 = 400;

/// Maximum number of pending Slack confirmation tokens retained in memory before pruning (`1024`).
const MAX_PENDING_SLACK_CONFIRMS: usize = 1_024;

/// Maximum clicks remembered to tell one that comes twice (`4096`): more than a team makes in the
/// moment that they count for.
const MAX_SLACK_CLICKS: usize = 4_096;

/// Milliseconds per second used to derive Unix seconds from the bridge millisecond clock (`1000`).
const MILLIS_PER_SECOND: i64 = 1_000;

/// What tells the time in milliseconds, so that a test can give the bridge its own.
pub type SlackClock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// Verifies a Slack `X-Slack-Signature` (`v0=<hex>`) and ±5 minute `X-Slack-Request-Timestamp`
/// replay guard in constant time. Always fails closed when `signing_secret` is empty.
fn verify_slack_signature(
    signing_secret: &str,
    timestamp_header: &str,
    body: &[u8],
    signature_header: &str,
    now_epoch_secs: i64,
) -> Result<(), ProtocolError> {
    if signing_secret.trim().is_empty() {
        return Err(ProtocolError::new(
            ErrorCode::Unauthenticated,
            Some("missing_slack_signing_secret"),
            "Slack bridge signing secret must be configured",
        ));
    }
    let ts: i64 = timestamp_header.trim().parse().map_err(|_| {
        ProtocolError::new(
            ErrorCode::Unauthenticated,
            Some("invalid_slack_timestamp"),
            "missing or non-integer X-Slack-Request-Timestamp header",
        )
    })?;
    if now_epoch_secs.abs_diff(ts) > SLACK_SIGNATURE_MAX_SKEW_SECS.unsigned_abs() {
        return Err(ProtocolError::new(
            ErrorCode::Unauthenticated,
            Some("stale_slack_timestamp"),
            "X-Slack-Request-Timestamp outside +/-5 minute replay window",
        ));
    }
    let mut basestring = format!("v0:{}:", timestamp_header.trim()).into_bytes();
    basestring.extend_from_slice(body);
    if !webhook::is_signed(signing_secret, "v0=", &basestring, signature_header) {
        return Err(ProtocolError::new(
            ErrorCode::Unauthenticated,
            Some("invalid_slack_signature"),
            "Slack request failed v0 HMAC-SHA256 signature verification",
        ));
    }
    Ok(())
}

/// One interactive button in a Slack decision card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SlackButton {
    pub action_id: String,
    pub label: String,
    pub value: String,
}

/// Rendered Slack Block Kit decision payload.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct SlackDecisionCard {
    pub decision_id: DecisionId,
    pub markdown_body: String,
    pub plain_fallback: String,
    pub messages: Vec<String>,
    pub buttons: Vec<SlackButton>,
    pub blocks: Vec<Block<'static>>,
}

/// A single Slack installation. Both values come from the bot's OAuth response.
#[derive(Debug, Clone)]
pub struct SlackWorkspace {
    pub team_id: String,
    pub app_id: String,
}

/// How the bridge is set up.
#[derive(Debug, Clone)]
pub struct SlackBridgeConfig {
    /// The app and workspace that signed events must name for this OAuth connection.
    pub workspace: Option<SlackWorkspace>,
    /// Where Slack sends its events, its commands and its interactions.
    pub listen: SocketAddr,
    /// What Slack signs its requests with. An empty one takes none.
    pub signing_secret: String,
    /// The id of the user the bridge writes as, whose own messages are left out.
    pub bot_user: String,
    /// The channel that hears of the runs nobody asked for in Slack.
    pub default_channel: Option<Place>,
    /// The ids of the only users who may use the bridge, and whose requests it vouches for. When it
    /// is empty everybody may, and nobody is vouched for.
    pub allowed_users: BTreeSet<String>,
    pub place: DefaultPlace,
    /// Where people open Yunta, for the links in the messages.
    pub public_url: Option<String>,
    /// The name of this program among the readers of events.
    pub reader: String,
    pub poll_interval: Duration,
    /// The file with the messages that the bridge wrote, so it writes none twice after it starts
    /// again.
    pub deliveries: Option<PathBuf>,
}

/// How the bridge presents itself: the fact of its requests, and what a person's account is.
#[must_use]
pub fn description() -> BridgeDescription {
    let field = |title: &str, example: &str, hint: &str| BridgeField {
        title: title.into(),
        example: example.into(),
        hint: Some(hint.into()),
    };
    let channel = field(
        "Slack channel",
        "T012/C345",
        "The address of the channel in a browser has both ids: app.slack.com/client/T012/C345",
    );
    let account = field(
        "Slack account",
        "T012/U345",
        "The workspace id, which the address of Slack in a browser has, and the member id, from Copy member ID in the profile",
    );
    BridgeDescription {
        facts: [(CHANNEL, channel)].into(),
        account: Some(account),
        ..BridgeDescription::new("Slack", env!("CARGO_PKG_VERSION"))
    }
}

/// Puts `bridge` at work as `config` says: it takes the requests of Slack, and writes its messages
/// through `api`. Without `api` it writes none.
pub async fn start(
    config: SlackBridgeConfig,
    bridge: Bridge,
    api: Option<SlackApiClient>,
) -> Result<RunningBridge, ProtocolError> {
    let started_at_ms = jiff::Timestamp::now().as_millisecond();
    let started = Instant::now();
    // The system can set its own clock back, which would hold a confirmation for longer.
    let monotonic: SlackClock = Arc::new(move || {
        let elapsed = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
        started_at_ms.saturating_add(elapsed)
    });
    let wall_secs: SlackClock = Arc::new(|| jiff::Timestamp::now().as_second());
    start_with_clocks(config, bridge, api, monotonic, wall_secs).await
}

/// [`start()`] with the time that `now_ms` tells, for the lock of a confirmation, the clicks that come
/// twice and the age of a request.
pub async fn start_with_clock(
    config: SlackBridgeConfig,
    bridge: Bridge,
    api: Option<SlackApiClient>,
    now_ms: SlackClock,
) -> Result<RunningBridge, ProtocolError> {
    let of_requests = Arc::clone(&now_ms);
    let wall_secs: SlackClock = Arc::new(move || of_requests() / MILLIS_PER_SECOND);
    start_with_clocks(config, bridge, api, now_ms, wall_secs).await
}

async fn start_with_clocks(
    config: SlackBridgeConfig,
    bridge: Bridge,
    api: Option<SlackApiClient>,
    now_ms: SlackClock,
    wall_now_secs: SlackClock,
) -> Result<RunningBridge, ProtocolError> {
    let mut running = RunningBridge::new(&bridge);
    let state = Arc::new(SlackServerState {
        bridge,
        api,
        now_ms,
        wall_now_secs,
        picker: picker::Picker::managed()?,
        deliveries: Deliveries::open(config.deliveries.clone()).await,
        thread_begins: Mutex::default(),
        last_action_ms: Mutex::default(),
        in_flight_opens: Mutex::default(),
        pending_confirms: Mutex::default(),
        confirm_seq: AtomicU64::new(1),
        config,
    });
    let SlackBridgeConfig {
        listen,
        ref reader,
        poll_interval,
        ..
    } = state.config;
    if state.picker.is_none() {
        let of_runs = Arc::clone(&state);
        let on_event = move |event| {
            let state = Arc::clone(&of_runs);
            async move { state.tell(event).await }
        };
        running
            .follow(reader.clone(), poll_interval, on_event)
            .await?;
    }

    let routes = Router::new()
        .route("/slack/events", post(handle_slack_events))
        .route("/slack/commands", post(handle_slack_commands))
        .route("/slack/interactions", post(handle_slack_interactions))
        .with_state(Arc::clone(&state));
    running.listen(listen, routes).await?;
    if let Some(picker) = &state.picker {
        picker.recover(&state).await?;
    }
    Ok(running)
}

fn insert_bounded<K: Ord, V>(map: &mut BTreeMap<K, V>, key: K, value: V, max: usize) {
    if !map.contains_key(&key) && map.len() >= max {
        map.pop_first();
    }
    map.insert(key, value);
}

/// What a person answers a decision with, before they confirm it.
#[derive(Debug, Clone)]
struct Answer {
    option: OptionId,
    text: Option<String>,
    model: Option<ModelPick>,
}

impl Answer {
    /// A shortcut says an option and nothing else. A button says the amount too, when the option
    /// grants one.
    const fn of(option: OptionId, amount: Option<String>) -> Self {
        Self {
            option,
            text: amount,
            model: None,
        }
    }
}

#[derive(Debug, Clone)]
struct PendingSlackConfirm {
    /// Where the dialog was opened, and the account of whoever did.
    place: Place,
    account: String,
    /// The dialog as it opened, to show it again.
    modal: Value,
    run_id: RunId,
    decision_id: DecisionId,
    answer: Answer,
    review_rev: u64,
    note_count: usize,
    opened_at_ms: i64,
    server_instance_id: Option<String>,
    server_build_id: Option<String>,
    server_uptime_secs: u64,
}

impl PendingSlackConfirm {
    /// Whether `payload` confirms this dialog, whose metadata is `meta`, and comes from whoever
    /// opened it.
    fn is_confirmed_by(
        &self,
        payload: &SlackInteractionPayload,
        meta: &SlackConfirmMetadata,
    ) -> bool {
        let account = payload
            .team()
            .map(|team| place::account(team, &payload.user.id));
        account.as_ref() == Some(&self.account)
            && self.run_id == meta.run_id
            && self.decision_id == meta.decision_id
            && self.answer.option == meta.option
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SlackConfirmMetadata {
    confirm_id: String,
    run_id: RunId,
    decision_id: DecisionId,
    option: OptionId,
    review_rev: u64,
    note_count: usize,
    opened_at_ms: i64,
    /// Whether the dialog has a field for a note, which is where Slack shows an error.
    takes_a_note: bool,
}

/// The bridge at work.
struct SlackServerState {
    config: SlackBridgeConfig,
    picker: Option<picker::Picker>,
    bridge: Bridge,
    api: Option<SlackApiClient>,
    now_ms: SlackClock,
    /// Wall-clock Unix seconds used solely for `X-Slack-Request-Timestamp` freshness checks
    /// so monotonic sleep drift never rejects legitimate Slack webhooks.
    wall_now_secs: SlackClock,
    /// The messages about the runs that are in Slack already.
    deliveries: Deliveries,
    /// Held from before a message that begins the thread of a run is in Slack until the server knows
    /// that the thread is of that run.
    thread_begins: Mutex<()>,
    /// Per-`(actor, decision, option)` last completed modal-open timestamp for `>= 400 ms` debounce.
    last_action_ms: Mutex<BTreeMap<(String, DecisionId, OptionId), i64>>,
    /// Per-`(actor, decision, option)` in-flight modal open guard preventing concurrent clicks while `views.open` is pending.
    in_flight_opens: Mutex<BTreeSet<(String, DecisionId, OptionId)>>,
    /// Single-use pending 2-step confirmation modals keyed by `confirm_id`.
    pending_confirms: Mutex<BTreeMap<String, PendingSlackConfirm>>,
    /// Monotonic sequence counter for unique confirmation identifiers.
    confirm_seq: AtomicU64,
}

fn verify_slack_headers(
    state: &SlackServerState,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<(), ProtocolError> {
    let ts = headers
        .get("x-slack-request-timestamp")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let sig = headers
        .get("x-slack-signature")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    verify_slack_signature(
        &state.config.signing_secret,
        ts,
        body,
        sig,
        (state.wall_now_secs)(),
    )
}

async fn confirm_workspace(
    state: &SlackServerState,
    app: Option<&str>,
    team: Option<&str>,
    actor_team: Option<&str>,
) -> Result<(), ProtocolError> {
    if let Some(expected) = &state.config.workspace {
        if app != Some(&expected.app_id)
            || team != Some(&expected.team_id)
            || actor_team.is_some_and(|id| id != expected.team_id)
        {
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("slack_installation_mismatch"),
                "This request belongs to another Slack app or workspace.",
            ));
        }
    }
    yunta_bridge::managed::signed_delivery().await;
    Ok(())
}

fn check_allowed_slack_user(
    config: &SlackBridgeConfig,
    user_id: &str,
) -> Result<(), ProtocolError> {
    if !config.allowed_users.is_empty() && !config.allowed_users.contains(user_id) {
        return Err(ProtocolError::new(
            ErrorCode::Forbidden,
            Some("slack_user_not_allowed"),
            format!("Slack user `{user_id}` is not authorized to operate Yunta"),
        ));
    }
    Ok(())
}

fn map_err_response(err: ProtocolError) -> Response {
    webhook::answer(Err(err))
}

/// What Slack is answered about a message that is `refused`. It sends again, up to three times, what
/// it gets an error for. So a refusal that stays the same is answered as a message that arrived.
fn refused_message(refused: ProtocolError) -> Response {
    let can_change = matches!(
        refused.code,
        ErrorCode::Unauthenticated
            | ErrorCode::Unavailable
            | ErrorCode::Incompatible
            | ErrorCode::Internal
    );
    if can_change {
        return map_err_response(refused);
    }
    let answer = json!({ "ok": true, "ignored": refused.rule });
    (StatusCode::OK, Json(answer)).into_response()
}

#[derive(Debug, Deserialize)]
struct SlackEventEnvelope {
    api_app_id: Option<String>,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    team_id: Option<String>,
    #[serde(default)]
    challenge: Option<String>,
    #[serde(default)]
    event_id: Option<String>,
    #[serde(default)]
    event: Option<SlackInnerEvent>,
}

#[derive(Debug, Deserialize)]
struct SlackInnerEvent {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    subtype: Option<String>,
    #[serde(default)]
    bot_id: Option<String>,
    #[serde(default)]
    team: Option<String>,
    #[serde(default)]
    user: Option<String>,
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    thread_ts: Option<String>,
    #[serde(default)]
    ts: Option<String>,
    #[serde(default)]
    text: String,
}

async fn handle_slack_events(
    State(state): State<Arc<SlackServerState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(err) = verify_slack_headers(&state, &headers, &body) {
        return map_err_response(err);
    }
    let env: SlackEventEnvelope = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            tracing::debug!(%e, "malformed Slack event JSON");
            return map_err_response(ProtocolError::invalid(
                "invalid_slack_event",
                "The Slack event payload is not valid JSON.",
            ));
        }
    };
    if env.kind == "url_verification" {
        if state.config.workspace.is_none() {
            yunta_bridge::managed::signed_delivery().await;
        }
        return (
            StatusCode::OK,
            Json(json!({ "challenge": env.challenge.unwrap_or_default() })),
        )
            .into_response();
    }
    if let Err(err) = confirm_workspace(
        &state,
        env.api_app_id.as_deref(),
        env.team_id.as_deref(),
        env.event.as_ref().and_then(|event| event.team.as_deref()),
    )
    .await
    {
        return map_err_response(err);
    }
    if env.kind != "event_callback" {
        return (StatusCode::OK, Json(json!({ "ok": true }))).into_response();
    }
    let Some(ev) = env.event else {
        return (StatusCode::OK, Json(json!({ "ok": true }))).into_response();
    };
    // Anti-loop: ignore bot messages and our own bot user ID.
    if ev.bot_id.is_some()
        || ev.subtype.as_deref() == Some("bot_message")
        || ev.user.as_deref() == Some(state.config.bot_user.as_str())
    {
        return (
            StatusCode::OK,
            Json(json!({ "ok": true, "ignored": "bot" })),
        )
            .into_response();
    }
    if ev.kind != "message" && ev.kind != "app_mention" {
        return (StatusCode::OK, Json(json!({ "ok": true }))).into_response();
    }
    let (Some(user), Some(channel)) = (ev.user.clone(), ev.channel.clone()) else {
        return (StatusCode::OK, Json(json!({ "ok": true }))).into_response();
    };
    // An app that hears messages and mentions gets a mention in a thread as two events. They have the
    // time of the message in common.
    let name = || place::named("event", ev.ts.as_deref().or(env.event_id.as_deref()));
    let in_thread = |thread: Option<&str>| {
        let team = env.team_id.as_deref().or(ev.team.as_deref());
        Place::of_request(team, Some(&channel), thread)
    };
    if ev.kind == "app_mention" {
        let private = if state.picker.is_some() {
            true
        } else {
            match state.bridge.has_workspaces().await {
                Ok(enabled) => enabled,
                Err(err) => return map_err_response(err),
            }
        };
        if private {
            let begins = ev.thread_ts.as_deref().or(ev.ts.as_deref());
            let (place, name) = match (in_thread(begins), name()) {
                (Ok(place), Ok(name)) => (place, name),
                (Err(err), _) | (_, Err(err)) => return map_err_response(err),
            };
            return mentions::handle_workspace_mention(&state, &place, &user, &name, &ev.text)
                .await;
        }
    }
    if state.picker.is_some() {
        // A mention can also arrive as a message. Only the mention asks for work.
        return Json(json!({"ok": true})).into_response();
    }
    let thread = ev.thread_ts.as_deref().map(str::trim);
    let Some(thread) = thread.filter(|thread| !thread.is_empty()) else {
        return (
            StatusCode::OK,
            Json(json!({ "ok": true, "ignored": "non_thread" })),
        )
            .into_response();
    };
    if let Some(reply) = workspaces::ignore_live_event(&state.bridge).await {
        return reply;
    }
    let place = match in_thread(Some(thread)) {
        Ok(place) => place,
        Err(err) => return map_err_response(err),
    };
    let run = match runs::of_thread(&state, &place).await {
        Ok(run) => run,
        Err(err) => return map_err_response(err),
    };
    let command = written_command(&ev.text);
    if run.is_none() && command.is_none() {
        let answer = json!({ "ok": true, "ignored": "untracked_thread" });
        return (StatusCode::OK, Json(answer)).into_response();
    }
    if let Err(err) = check_allowed_slack_user(&state.config, &user) {
        return refused_message(err);
    }
    let person = match name() {
        Ok(name) => place.person(&state.bridge, &user, &name),
        Err(err) => return map_err_response(err),
    };

    let text = ev.text.trim();
    if text.is_empty() {
        return (StatusCode::OK, Json(json!({ "ok": true }))).into_response();
    }
    let shown = command.map_or_else(|| format!("/yunta say {text}"), str::to_owned);
    let tell = |told| tell_in_thread(&state, place, user, told);
    let refused = match relay_in_thread(&state, &person, run.as_ref(), text, &shown).await {
        Ok((run_id, told)) => {
            tell(told);
            return (
                StatusCode::OK,
                Json(json!({ "ok": true, "relayed": true, "run_id": run_id })),
            )
                .into_response();
        }
        Err(refused) => refused,
    };
    if command.is_none() && finds_no_agent(&refused) {
        return refused_message(refused);
    }
    let commander = Commander {
        person,
        vouched: false,
    };
    let refused = match commander.refusal_to_tell(refused).await {
        Ok(refused) => refused,
        // Words that give no command can be for the other people of the thread.
        Err(refused) if command.is_some() && is_not_linked(&refused) => refused,
        Err(refused) => return refused_message(refused),
    };
    tell(slack_lines(&shown, Err(&refused)).into());
    let answer = json!({ "ok": true, "relayed": false, "refused": refused });
    (StatusCode::OK, Json(answer)).into_response()
}

/// What somebody reads in private of what they wrote in a thread.
struct Told {
    text: String,
    /// The same with its buttons, or none for text alone.
    blocks: Vec<Block<'static>>,
}

impl From<Vec<String>> for Told {
    fn from(lines: Vec<String>) -> Self {
        Self {
            text: lines.join("\n"),
            blocks: Vec::new(),
        }
    }
}

/// Does to `run`, the run of a thread, what `person` says there with `text`, and gives what they read
/// of it, where `shown` stands for the command. A text that gives no command is a message to the
/// agent.
async fn relay_in_thread(
    state: &SlackServerState,
    person: &Person,
    run: Option<&RunId>,
    text: &str,
    shown: &str,
) -> Result<(RunId, Told), ProtocolError> {
    let command = match written_command(text) {
        Some(command) => read_in_thread(command)?.command,
        None => BridgeCommand::Say {
            message: Some(text.to_owned()),
            interrupt: false,
            session: None,
        },
    };
    let run_id = run.ok_or_else(|| {
        run_not_found("No active Yunta run belongs to this Slack thread.")
            .with_fix("Reply inside an active run thread or pass `--run <id>` in a channel.")
    })?;
    if matches!(command, BridgeCommand::Decide { .. }) {
        return Err(ProtocolError::refused(
            "confirmation_modal_required",
            "Slack decisions require a confirmation modal.",
        )
        .with_fix("Click the decision card button or run `/yunta decide`."));
    }
    if command == BridgeCommand::Status {
        let (plain, blocks) = message_of_run(state, person, run_id).await?;
        // It changes nothing, so the message it is asked with is still to use up.
        person.claim_delivery().await?;
        let text = blocks::escape_slack_text(&plain);
        return Ok((run_id.clone(), Told { text, blocks }));
    }
    let applied = person.apply(run_id, command).await?;
    Ok((run_id.clone(), slack_lines(shown, Ok(&applied)).into()))
}

/// How `run_id` goes, as a message for `person`, with the decision it waits for when it waits for
/// one.
async fn message_of_run(
    state: &SlackServerState,
    person: &Person,
    run_id: &RunId,
) -> Result<(String, Vec<Block<'static>>), ProtocolError> {
    let of_run = RunIdParams {
        run_id: run_id.clone(),
    };
    let run: RunView = person.call("run.get", &of_run).await?;
    let asks: Option<DecisionView> = match run.decisions.iter().find(|held| held.asks_person()) {
        Some(held) => {
            let wanted = decision_params(run_id, &held.id);
            Some(person.call("decision.get", &wanted).await?)
        }
        None => None,
    };
    let public_url = state.config.public_url.as_deref();
    Ok(build_run_message(&run, asks.as_ref(), public_url))
}

/// Whether a message is `refused` because no agent is at work to hear it. People talk to each other
/// in the thread of a run that waits or that is over, so one that gives no command is left to them.
fn finds_no_agent(refused: &ProtocolError) -> bool {
    let rule = refused.rule.as_deref();
    matches!(rule, Some("session_unavailable" | "run_already_final"))
}

/// Reads a command written in a thread. It names no run: one that did would reach another run, where
/// nobody who reads the thread would see it.
fn read_in_thread(command: &str) -> Result<WrittenCommand, ProtocolError> {
    let written = WrittenCommand::read(command)?;
    if written.run.is_some() {
        return Err(ProtocolError::invalid(
            "unsupported_run_flag",
            "A thread belongs to one run, so its commands do not take `--run`.",
        )
        .with_fix("Reply in the thread of the run you mean, or send `/yunta` in the channel."));
    }
    Ok(written)
}

/// Tells `user` in private, in the thread of the command they wrote, what became of it. The event
/// does not wait for it: Slack gives an event three seconds, and a rate limit can hold a message
/// for a minute. The command is settled by then, so a message Slack does not take is only logged.
fn tell_in_thread(state: &SlackServerState, thread: Place, user: String, told: Told) {
    let Some(api) = state.api.clone().filter(|_| !told.text.is_empty()) else {
        return;
    };
    tokio::spawn(async move {
        let Told { text, blocks } = told;
        let told = api.post_ephemeral(thread.channel(), &user, thread.thread(), &text, &blocks);
        if let Err(err) = told.await {
            tracing::warn!(error = %err, "failed to tell what became of a command");
        }
    });
}

/// The lines a person reads of what became of their `command`, as Slack text.
fn slack_lines(command: &str, outcome: Result<&Applied, &ProtocolError>) -> Vec<String> {
    lines_after_command(command, outcome)
        .iter()
        .map(|line| blocks::escape_slack_text(line))
        .collect()
}

/// Why a command, or a shortcut, in a thread no run belongs to is refused.
const NO_RUN_IN_THREAD: &str = "No active Yunta run belongs to this Slack thread.";

fn run_not_found(why: &str) -> ProtocolError {
    ProtocolError::new(ErrorCode::NotFound, Some(error_rule::RUN_NOT_FOUND), why)
}

#[derive(Debug, Deserialize)]
struct SlackSlashForm {
    api_app_id: Option<String>,
    #[serde(default)]
    team_id: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    user_id: String,
    #[serde(default)]
    channel_id: String,
    #[serde(default)]
    trigger_id: String,
    #[serde(default)]
    thread_ts: Option<String>,
}

/// A slash command that Slack sent.
#[derive(Debug)]
struct SlackCommand {
    place: Place,
    /// The id of whoever wrote it.
    user: String,
    /// What follows `/yunta`.
    text: String,
    /// What opens a dialog, for the few seconds that Slack takes it.
    trigger: Option<String>,
    /// What tells it from the other commands of its place.
    name: String,
}

impl SlackCommand {
    /// Reads `form`, which Slack signed at `sent_at`.
    fn of(form: SlackSlashForm, sent_at: &str) -> Result<Self, ProtocolError> {
        let SlackSlashForm {
            api_app_id: _,
            team_id,
            text,
            user_id: user,
            channel_id,
            trigger_id,
            thread_ts,
        } = form;
        let trigger = Some(trigger_id.trim().to_owned()).filter(|trigger| !trigger.is_empty());
        Ok(Self {
            place: Place::of_request(Some(&team_id), Some(&channel_id), thread_ts.as_deref())?,
            name: trigger
                .clone()
                .unwrap_or_else(|| format!("{}-{user}", sent_at.trim())),
            user,
            text,
            trigger,
        })
    }
}

async fn handle_slack_commands(
    State(state): State<Arc<SlackServerState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(err) = verify_slack_headers(&state, &headers, &body) {
        return map_err_response(err);
    }
    let form: SlackSlashForm = match serde_urlencoded::from_bytes(&body) {
        Ok(f) => f,
        Err(e) => {
            tracing::debug!(%e, "malformed Slack slash command form body");
            return map_err_response(ProtocolError::invalid(
                "invalid_slack_form",
                "The Slack slash command payload is malformed.",
            ));
        }
    };
    if let Err(err) = confirm_workspace(
        &state,
        form.api_app_id.as_deref(),
        Some(&form.team_id),
        None,
    )
    .await
    {
        return map_err_response(err);
    }
    if check_allowed_slack_user(&state.config, &form.user_id).is_err() {
        return workspaces::unavailable();
    }
    let sent_at = headers
        .get("x-slack-request-timestamp")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("0");
    let sent = match SlackCommand::of(form, sent_at) {
        Ok(sent) => sent,
        Err(err) => return map_err_response(err),
    };
    if let Some(picker) = &state.picker {
        if let Some(reply) = picker.command(&state, &sent).await {
            return reply;
        }
    }
    let event = format!("cmd:{}", sent.name);
    let person = sent.place.person(&state.bridge, &sent.user, &event);
    if let Some(reply) = workspaces::handle_command(&state, &sent, &person).await {
        return reply;
    }
    let starts = asks_for_a_run(&sent.text);
    let commander = Commander {
        person,
        vouched: starts && state.config.allowed_users.contains(&sent.user),
    };
    let refused = match run_slash_command(&state, &sent, &commander).await {
        Ok(reply) => return reply,
        Err(refused) => refused,
    };
    let refused = match commander.refusal_to_tell(refused).await {
        Ok(refused) => refused,
        Err(refused) if is_not_linked(&refused) => refused,
        // Whoever may not do it learns that much, and not whether the run or the project is there.
        Err(refused) if refused.code == ErrorCode::Forbidden => return workspaces::unavailable(),
        Err(failed) => return map_err_response(failed),
    };
    let command = format!("/yunta {}", sent.text.trim());
    let why = |command: &str, why: &ProtocolError| slack_lines(command, Err(why)).join("\n");
    ephemeral_reply(&[refusal_in_words(command.trim_end(), &refused, why)])
}

/// The reply of a slash command, which only the person who gave it sees.
fn ephemeral_reply(lines: &[String]) -> Response {
    let reply = json!({ "response_type": "ephemeral", "text": lines.join("\n") });
    (StatusCode::OK, Json(reply)).into_response()
}

/// Runs the slash command `sent` and answers it. An error is why it is refused.
async fn run_slash_command(
    state: &SlackServerState,
    sent: &SlackCommand,
    commander: &Commander,
) -> Result<Response, ProtocolError> {
    let SlackCommand {
        place,
        text: line,
        trigger,
        ..
    } = sent;
    let written = match place.thread() {
        Some(_) => read_in_thread(line)?,
        None => WrittenCommand::read(line)?,
    };
    if let BridgeCommand::Run(asked) = written.command {
        return start::start_work(state, sent, commander, asked).await;
    }
    let person = &commander.person;
    let choice = match place.thread() {
        Some(_) => {
            let run = runs::of_thread(state, place).await?;
            run.map(RunChoice::Run)
        }
        None => runs::of_channel(person, place, &written).await?,
    };
    let choice = choice.ok_or_else(|| {
        run_not_found("No active Yunta run was found for this Slack channel or thread.")
            .with_fix("Pass `--run <id>` or reply inside a run thread.")
    })?;
    let run_id = match choice {
        RunChoice::Run(run_id) => run_id,
        RunChoice::Ask(question) => {
            return Ok(ephemeral_reply(&[blocks::escape_slack_text(
                &question.text,
            )]));
        }
    };
    match written.command {
        BridgeCommand::Decide {
            option,
            text,
            decision,
            model,
        } => {
            let Some(trigger) = trigger else {
                return Err(ProtocolError::refused(
                    "confirmation_modal_required",
                    "Slack `/yunta decide` requires a trigger to open the confirmation modal.",
                )
                .with_fix("Click a decision button instead."));
            };
            let answer = Answer {
                option,
                text,
                model,
            };
            let decision_id = open_decision(person, &run_id, decision).await?;
            let asked = Asked {
                place: place.clone(),
                person: person.clone(),
                trigger: Some(trigger.clone()),
                suffix: trigger.clone(),
            };
            open_slack_confirmation_modal(state, asked, run_id, decision_id, answer).await
        }
        BridgeCommand::Status => {
            let (plain, blocks) = message_of_run(state, person, &run_id).await?;
            let reply = json!({
                "response_type": "ephemeral", "text": plain, "blocks": blocks, "run_id": run_id,
            });
            Ok((StatusCode::OK, Json(reply)).into_response())
        }
        live_cmd => {
            let applied = person.apply(&run_id, live_cmd).await?;
            let mut lines = vec![format!("Relayed command for run `{run_id}`.")];
            lines.extend(slack_lines(line, Ok(&applied)));
            Ok(ephemeral_reply(&lines))
        }
    }
}

/// Reads for `person` what a dialog shows. Somebody the server does not know gets it as the bridge
/// reads it: only the answer to the dialog can say in words that their account is not linked, because
/// Slack shows nothing of the answer to a button.
async fn read_for_dialog<R: serde::de::DeserializeOwned>(
    person: &Person,
    method: &str,
    params: &(impl Serialize + Sync),
) -> Result<R, ProtocolError> {
    match person.call(method, params).await {
        Err(unknown) if is_not_linked(&unknown) => person.bridge().call(method, params).await,
        read => read,
    }
}

/// The decision of `run_id` that `person` answers: the one `named`, or the only one that is open.
async fn open_decision(
    person: &Person,
    run_id: &RunId,
    named: Option<DecisionId>,
) -> Result<DecisionId, ProtocolError> {
    let unknown = match person.open_decision(run_id, named).await {
        Err(unknown) if is_not_linked(&unknown) => unknown,
        found => return found,
    };
    let of_run = RunIdParams {
        run_id: run_id.clone(),
    };
    let run: RunView = person.bridge().call("run.get", &of_run).await?;
    let mut open = run.decisions.into_iter().filter(|held| held.asks_person());
    match (open.next(), open.next()) {
        (Some(only), None) => Ok(only.id),
        _ => Err(unknown),
    }
}

fn is_not_linked(refused: &ProtocolError) -> bool {
    refused.rule.as_deref() == Some(rule::ACCOUNT_NOT_LINKED)
}

#[derive(Debug, Deserialize)]
struct SlackInteractionForm {
    payload: String,
}

#[derive(Debug, Deserialize)]
struct SlackInteractionPayload {
    api_app_id: Option<String>,
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    team: Option<SlackInteractionTeam>,
    user: SlackInteractionUser,
    #[serde(default)]
    trigger_id: Option<String>,
    #[serde(default)]
    callback_id: Option<String>,
    #[serde(default)]
    channel: Option<SlackInteractionChannel>,
    #[serde(default)]
    container: Option<SlackInteractionContainer>,
    #[serde(default)]
    message: Option<SlackInteractionMessage>,
    #[serde(default)]
    actions: Vec<SlackInteractionAction>,
    #[serde(default)]
    action_id: Option<String>,
    #[serde(default)]
    block_id: Option<String>,
    #[serde(default)]
    value: Option<String>,
    #[serde(default)]
    view: Option<SlackInteractionView>,
}

impl SlackInteractionPayload {
    /// The team it comes from. An app that a whole organization of Slack installed gets it with the
    /// person alone.
    fn team(&self) -> Option<&str> {
        let team = self.team.as_ref().map(|team| team.id.as_str());
        team.or(self.user.team_id.as_deref())
    }

    /// The thread of the message it is about, which begins at that message when it has none.
    fn thread(&self) -> Option<&str> {
        let message = self.message.as_ref()?;
        message.thread_ts.as_deref().or(message.ts.as_deref())
    }

    fn place(&self) -> Result<Place, ProtocolError> {
        let channel = self.channel.as_ref().map(|channel| channel.id.as_str());
        Place::of_request(self.team(), channel, self.thread())
    }
}

#[derive(Debug, Deserialize)]
struct SlackInteractionTeam {
    id: String,
    enterprise_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SlackInteractionUser {
    id: String,
    #[serde(default)]
    team_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SlackInteractionChannel {
    id: String,
}

#[derive(Debug, Deserialize)]
struct SlackInteractionContainer {
    channel_id: Option<String>,
    view_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SlackInteractionMessage {
    #[serde(default)]
    ts: Option<String>,
    #[serde(default)]
    thread_ts: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SlackInteractionAction {
    action_id: String,
    #[serde(default)]
    value: Option<String>,
    #[serde(default)]
    action_ts: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SlackInteractionView {
    #[serde(default)]
    id: String,
    #[serde(default)]
    root_view_id: Option<String>,
    #[serde(default)]
    callback_id: String,
    #[serde(default)]
    private_metadata: String,
    #[serde(default)]
    state: Option<Value>,
}

async fn handle_slack_interactions(
    State(state): State<Arc<SlackServerState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(err) = verify_slack_headers(&state, &headers, &body) {
        return map_err_response(err);
    }
    let form: SlackInteractionForm = match serde_urlencoded::from_bytes(&body) {
        Ok(f) => f,
        Err(e) => {
            tracing::debug!(%e, "malformed Slack interaction form body");
            return map_err_response(ProtocolError::invalid(
                "invalid_slack_interaction",
                "The Slack interaction form payload is malformed.",
            ));
        }
    };
    let payload: SlackInteractionPayload = match serde_json::from_str(&form.payload) {
        Ok(p) => p,
        Err(e) => {
            tracing::debug!(%e, "malformed Slack interaction JSON payload");
            return map_err_response(ProtocolError::invalid(
                "invalid_slack_interaction",
                "The Slack interaction JSON payload is malformed.",
            ));
        }
    };
    if let Err(err) = confirm_workspace(
        &state,
        payload.api_app_id.as_deref(),
        payload.team(),
        payload.user.team_id.as_deref(),
    )
    .await
    {
        return map_err_response(err);
    }
    if let Err(err) = check_allowed_slack_user(&state.config, &payload.user.id) {
        return map_err_response(err);
    }

    if let Some(picker) = &state.picker {
        if let Some(reply) = picker.interaction(&state, &payload).await {
            return reply;
        }
    }
    if let Some(reply) = workspaces::ignore_live_event(&state.bridge).await {
        return reply;
    }
    let answered = match payload.kind.as_str() {
        "block_actions" => handle_slack_block_action(&state, payload).await,
        "message_action" => handle_slack_message_shortcut(&state, payload).await,
        "view_submission" => Ok(handle_slack_view_submission(&state, payload).await),
        _ => Ok((StatusCode::OK, Json(json!({ "ok": true }))).into_response()),
    };
    answered.unwrap_or_else(map_err_response)
}

async fn handle_slack_message_shortcut(
    state: &SlackServerState,
    payload: SlackInteractionPayload,
) -> Result<Response, ProtocolError> {
    let place = payload.place()?;
    let run = runs::of_thread(state, &place).await?;
    let run_id = run.ok_or_else(|| {
        run_not_found(NO_RUN_IN_THREAD).with_fix("Use this shortcut inside an active run thread.")
    })?;
    let trigger = payload.trigger_id.as_deref().map(str::trim);
    let Some(trigger) = trigger.filter(|trigger| !trigger.is_empty()) else {
        return Err(ProtocolError::refused(
            "confirmation_modal_required",
            "Slack message shortcut requires a trigger to open the confirmation modal.",
        ));
    };
    let person = place.person(
        &state.bridge,
        &payload.user.id,
        &format!("shortcut:{trigger}"),
    );
    let decision_id = open_decision(&person, &run_id, None).await?;
    let wanted = decision_params(&run_id, &decision_id);
    let dec: DecisionView = read_for_dialog(&person, "decision.get", &wanted).await?;
    let requested_opt = payload
        .callback_id
        .as_deref()
        .and_then(|cid| cid.strip_prefix("yunta:decide:"))
        .and_then(|opt| OptionId::parse(opt).ok());
    let offered = || dec.menu.iter().filter(|entry| entry.offered);
    let option = requested_opt.or_else(|| {
        let entry = offered().find(|entry| entry.recommended);
        entry
            .or_else(|| offered().next())
            .map(|entry| entry.option.clone())
    });
    let Some(option) = option else {
        return Err(ProtocolError::invalid(
            "no_offered_option",
            format!("decision `{decision_id}` has no offered options"),
        ));
    };
    let asked = Asked {
        trigger: Some(trigger.to_owned()),
        suffix: trigger.to_owned(),
        place,
        person,
    };
    let answer = Answer::of(option, None);
    open_slack_confirmation_modal(state, asked, run_id, decision_id, answer).await
}

/// Tells the server that whoever clicked the link of a card opened the place it leads to, and
/// answers how many of the decision they have opened, anywhere. The link opens by itself: somebody
/// the server does not know follows it all the same.
async fn record_opened_place(
    state: &SlackServerState,
    payload: &SlackInteractionPayload,
    decision: &str,
    link: Option<&str>,
) -> Result<Response, ProtocolError> {
    let place = payload.place()?;
    let person = place.person(&state.bridge, &payload.user.id, "opened");
    let (run, opened) = link.and_then(|link| link.split_once(':')).unzip();
    let ids = (
        run.and_then(|run| RunId::parse(run).ok()),
        DecisionId::parse(decision).ok(),
    );
    let (Some(opened), (Some(run_id), Some(decision_id))) = (opened, ids) else {
        return Err(ProtocolError::invalid(
            "invalid_slack_action_value",
            "a link carries `<run_id>:<place>`",
        ));
    };
    let opened = DecisionMarkOpenedParams {
        run_id,
        decision_id,
        place: opened.to_owned(),
    };
    let marked: Result<AckResult, _> = person.call("decision.mark_opened", &opened).await;
    let count = match marked {
        Ok(marked) => marked.opened_places().len(),
        Err(error) => {
            tracing::debug!(%error, "a place opened from Slack is not kept");
            0
        }
    };
    let answer = json!({ "ok": true, "opened_places_count": count });
    Ok((StatusCode::OK, Json(answer)).into_response())
}

async fn handle_slack_block_action(
    state: &SlackServerState,
    payload: SlackInteractionPayload,
) -> Result<Response, ProtocolError> {
    let Some(action) = payload.actions.first() else {
        return Ok((StatusCode::OK, Json(json!({ "ok": true }))).into_response());
    };
    let value = action.value.as_deref();
    if let Some(decision) = action.action_id.strip_prefix("yunta:gate_link:") {
        return record_opened_place(state, &payload, decision, value).await;
    }
    if action.action_id.starts_with(blocks::SLACK_LINK_ACTION) {
        return Ok((StatusCode::OK, Json(json!({ "ok": true }))).into_response());
    }

    let Some(rest) = action.action_id.strip_prefix("yunta:decide:") else {
        return Err(ProtocolError::invalid(
            "unknown_slack_action",
            format!("unsupported Slack action_id `{}`", action.action_id),
        ));
    };
    let Some(raw_val) = value else {
        return Err(ProtocolError::invalid(
            "invalid_slack_action_value",
            "missing action value (`<run_id>:<decision_id>:<option>[:<amount>]`)",
        ));
    };
    let mut parts = raw_val.splitn(4, ':');
    let (Some(run_str), Some(dec_str), Some(opt_str)) = (parts.next(), parts.next(), parts.next())
    else {
        return Err(ProtocolError::invalid(
            "invalid_slack_action_value",
            format!("invalid action value `{raw_val}` (action `{rest}`)"),
        ));
    };
    let amount = parts.next().map(str::to_owned);
    let (Ok(run_id), Ok(decision_id), Ok(option)) = (
        RunId::parse(run_str),
        DecisionId::parse(dec_str),
        OptionId::parse(opt_str),
    ) else {
        return Err(ProtocolError::invalid(
            "invalid_slack_action_value",
            "action value carries invalid run_id, decision_id, or option",
        ));
    };

    let place = payload.place()?;
    let clicked = action.action_ts.as_deref();
    let suffix = clicked.filter(|s| !s.trim().is_empty()).unwrap_or("click");
    let asked = Asked {
        person: place.person(&state.bridge, &payload.user.id, &format!("click:{suffix}")),
        place,
        trigger: payload.trigger_id.clone(),
        suffix: suffix.to_owned(),
    };
    let answer = Answer::of(option, amount);
    open_slack_confirmation_modal(state, asked, run_id, decision_id, answer).await
}

/// A dialog that somebody asks for with a button, a shortcut or a command.
struct Asked {
    place: Place,
    person: Person,
    /// What Slack opens a dialog with.
    trigger: Option<String>,
    /// What tells it from any other, at the end of the name of the confirmation. The server remembers
    /// that name, so it differs from those of before the bridge started again too.
    suffix: String,
}

fn decision_params(run_id: &RunId, decision_id: &DecisionId) -> DecisionGetParams {
    DecisionGetParams {
        run_id: run_id.clone(),
        decision_id: decision_id.clone(),
        text: None,
        notes: Vec::new(),
    }
}

async fn open_slack_confirmation_modal(
    state: &SlackServerState,
    asked: Asked,
    run_id: RunId,
    decision_id: DecisionId,
    answer: Answer,
) -> Result<Response, ProtocolError> {
    let Asked {
        place,
        person,
        trigger,
        suffix,
    } = asked;
    let account = person.account().to_owned();
    let option = &answer.option;
    let click_ms = (state.now_ms)();
    let debounce_key = (account.clone(), decision_id.clone(), option.clone());
    {
        let mut in_flight = state.in_flight_opens.lock().await;
        if in_flight.contains(&debounce_key) {
            return Err(ProtocolError::new(
                ErrorCode::Conflict,
                Some("duplicate_slack_action"),
                "duplicate Slack click suppressed while confirmation modal is opening",
            ));
        }
        let clicks = state.last_action_ms.lock().await;
        if let Some(&prev_ms) = clicks.get(&debounce_key) {
            if click_ms.saturating_sub(prev_ms) < SLACK_CONFIRM_LOCK_MS {
                return Err(ProtocolError::new(
                    ErrorCode::Conflict,
                    Some("duplicate_slack_action"),
                    format!(
                        "duplicate Slack click suppressed within {SLACK_CONFIRM_LOCK_MS}ms debounce window"
                    ),
                ));
            }
        }
        in_flight.insert(debounce_key.clone());
    }

    let run: RunView = match state
        .bridge
        .call(
            "run.get",
            &RunIdParams {
                run_id: run_id.clone(),
            },
        )
        .await
    {
        Ok(r) => r,
        Err(err) => {
            state.in_flight_opens.lock().await.remove(&debounce_key);
            return Err(err);
        }
    };
    let wanted = DecisionGetParams {
        // Each option then says what it does with this text: a grant, what the amount gives.
        text: answer.text.clone(),
        ..decision_params(&run_id, &decision_id)
    };
    let decision: DecisionView = match read_for_dialog(&person, "decision.get", &wanted).await {
        Ok(d) => d,
        Err(err) => {
            state.in_flight_opens.lock().await.remove(&debounce_key);
            return Err(err);
        }
    };
    let server: DaemonStatusView = match state.bridge.call("daemon.status", &json!({})).await {
        Ok(status) => status,
        Err(err) => {
            state.in_flight_opens.lock().await.remove(&debounce_key);
            return Err(err);
        }
    };

    if !decision.open {
        state.in_flight_opens.lock().await.remove(&debounce_key);
        return Err(ProtocolError::new(
            ErrorCode::Conflict,
            Some("decision_already_resolved"),
            format!("decision `{decision_id}` is already closed"),
        ));
    }
    if !decision
        .menu
        .iter()
        .any(|entry| entry.offered && entry.option == *option)
    {
        state.in_flight_opens.lock().await.remove(&debounce_key);
        return Err(ProtocolError::invalid(
            "option_not_offered",
            format!("option `{option}` is not offered for decision `{decision_id}`"),
        ));
    }
    let written = limit_to_raise(&decision).and_then(|grant| grant.written.as_ref());
    if let Some(WrittenAmount::Refused { reason }) = written.filter(|_| option.as_str() == "grant")
    {
        state.in_flight_opens.lock().await.remove(&debounce_key);
        return Err(ProtocolError::invalid("grant_amount", reason));
    }

    let opened: BTreeSet<String> = decision.opened_places.iter().cloned().collect();
    let opened_places_count = blocks::decision_review_places(&decision)
        .iter()
        .filter(|place| opened.contains(place.as_str()))
        .count();

    let seq = state.confirm_seq.fetch_add(1, Ordering::Relaxed);
    let confirm_id = format!("slack-confirm-{seq:020}-{}-{suffix}", run.revision);
    let preview_opened_at_ms = (state.now_ms)();
    let meta = SlackConfirmMetadata {
        confirm_id: confirm_id.clone(),
        run_id: run_id.clone(),
        decision_id: decision_id.clone(),
        option: option.clone(),
        review_rev: run.revision,
        note_count: decision.notes.len(),
        opened_at_ms: preview_opened_at_ms,
        takes_a_note: blocks::takes_a_note(&decision, option),
    };
    let private_metadata = match serde_json::to_string(&meta) {
        Ok(s) => s,
        Err(err) => {
            state.in_flight_opens.lock().await.remove(&debounce_key);
            tracing::warn!(%err, "failed to encode Slack modal metadata");
            return Err(ProtocolError::internal(
                "Could not prepare the Slack confirmation modal.",
            ));
        }
    };
    let modal = build_confirmation_modal(
        &decision,
        option,
        answer.model.as_ref(),
        run.revision,
        &opened,
        &private_metadata,
    );

    if let (Some(api), Some(trig)) = (
        state.api.as_ref(),
        trigger.as_deref().filter(|t| !t.trim().is_empty()),
    ) {
        if let Err(err) = api.open_view(trig, &modal).await {
            state.in_flight_opens.lock().await.remove(&debounce_key);
            return Err(err);
        }
    }

    // Start BOTH the >= 400 ms post-open debounce window AND the >= 400 ms confirm lock
    // AFTER views.open completes so slow network RTT never eats into either window.
    let lock_start_ms = (state.now_ms)();
    {
        let mut in_flight = state.in_flight_opens.lock().await;
        let mut clicks = state.last_action_ms.lock().await;
        insert_bounded(
            &mut clicks,
            debounce_key.clone(),
            lock_start_ms,
            MAX_SLACK_CLICKS,
        );
        in_flight.remove(&debounce_key);
    }
    {
        let mut pending = state.pending_confirms.lock().await;
        insert_bounded(
            &mut pending,
            confirm_id.clone(),
            PendingSlackConfirm {
                place,
                account,
                modal: modal.clone(),
                run_id: run_id.clone(),
                decision_id: decision_id.clone(),
                answer,
                review_rev: run.revision,
                note_count: decision.notes.len(),
                opened_at_ms: lock_start_ms,
                server_instance_id: server.instance_id,
                server_build_id: server.build_id,
                server_uptime_secs: server.uptime_secs,
            },
            MAX_PENDING_SLACK_CONFIRMS,
        );
    }

    Ok((
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "modal_opened": true,
            "confirm_id": confirm_id,
            "review_rev": run.revision,
            "opened_places_count": opened_places_count,
            "modal": modal,
        })),
    )
        .into_response())
}

fn extract_modal_note_text(view: &SlackInteractionView) -> Option<String> {
    view.state
        .as_ref()?
        .get("values")?
        .get(SLACK_CONFIRM_NOTE_BLOCK_ID)?
        .get(SLACK_CONFIRM_NOTE_ACTION_ID)?
        .get("value")?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

/// What Slack is answered once somebody confirms a dialog. It always arrived (`HTTP 200`), or Slack
/// would say that it cannot connect: the dialog itself shows what was done, or why nothing was.
async fn handle_slack_view_submission(
    state: &SlackServerState,
    payload: SlackInteractionPayload,
) -> Response {
    let ours = |view: &&SlackInteractionView| view.callback_id == "yunta:confirm";
    let Some(view) = payload.view.as_ref().filter(ours) else {
        return (StatusCode::OK, Json(json!({ "response_action": "clear" }))).into_response();
    };
    let meta: SlackConfirmMetadata = match serde_json::from_str(&view.private_metadata) {
        Ok(meta) => meta,
        Err(err) => {
            tracing::debug!(%err, "malformed confirmation metadata");
            let refused = ProtocolError::invalid(
                "invalid_slack_interaction",
                "The confirmation modal metadata is malformed.",
            );
            return map_err_response(refused);
        }
    };
    let answer = match confirm(state, &payload, view, &meta).await {
        Ok(lines) if lines.is_empty() => json!({ "response_action": "clear" }),
        Ok(lines) => {
            let view = blocks::build_applied_modal(&lines);
            json!({ "response_action": "update", "view": view })
        }
        // Slack shows an error only beside a field.
        Err(why) if meta.takes_a_note => {
            json!({ "response_action": "errors", "errors": { SLACK_CONFIRM_NOTE_BLOCK_ID: why } })
        }
        Err(why) => {
            let pending = state.pending_confirms.lock().await;
            let held = pending.get(&meta.confirm_id);
            // What it shows is for whoever opened it.
            let again = held.filter(|held| held.is_confirmed_by(&payload, &meta));
            let view = blocks::build_refused_modal(again.map(|held| &held.modal), &why);
            json!({ "response_action": "update", "view": view })
        }
    };
    (StatusCode::OK, Json(answer)).into_response()
}

/// Gives the answer that somebody confirmed in the dialog of `meta`, and the lines that say what was
/// done. The error is why nothing was, in words for the dialog.
async fn confirm(
    state: &SlackServerState,
    payload: &SlackInteractionPayload,
    view: &SlackInteractionView,
    meta: &SlackConfirmMetadata,
) -> Result<Vec<String>, String> {
    let modal_note = extract_modal_note_text(view);

    let pending = {
        let guard = state.pending_confirms.lock().await;
        guard.get(&meta.confirm_id).cloned()
    };
    let pending =
        pending.ok_or("This confirmation modal is unknown, expired, or already submitted.")?;
    if !pending.is_confirmed_by(payload, meta) {
        return Err(
            "This confirmation does not match the person or option that opened this modal.".into(),
        );
    }

    let now_ms = (state.now_ms)();
    let elapsed_ms = now_ms.saturating_sub(pending.opened_at_ms);
    if elapsed_ms < SLACK_CONFIRM_LOCK_MS {
        return Err(format!(
            "Wait at least {SLACK_CONFIRM_LOCK_MS}ms before confirming (elapsed {elapsed_ms}ms)."
        ));
    }

    // Re-check live run revision and decision state before consuming/committing.
    let in_words =
        |err: ProtocolError| yunta_bridge::render::views::present_error(&err).inline_text();
    let of_run = RunIdParams {
        run_id: pending.run_id.clone(),
    };
    let live_run = state.bridge.call("run.get", &of_run).await;
    let live_run: RunView = live_run.map_err(in_words)?;
    let wanted = decision_params(&pending.run_id, &pending.decision_id);
    let live_dec = state.bridge.call("decision.get", &wanted).await;
    let live_dec: DecisionView = live_dec.map_err(in_words)?;
    let live_server = state.bridge.call("daemon.status", &json!({})).await;
    let live_server: DaemonStatusView = live_server.map_err(in_words)?;

    let server_restarted = match (&pending.server_instance_id, &live_server.instance_id) {
        (Some(prev_id), Some(cur_id)) if prev_id != cur_id => true,
        _ => {
            live_server.uptime_secs < pending.server_uptime_secs
                || live_server.build_id != pending.server_build_id
        }
    };

    if server_restarted
        || !live_dec.open
        || live_run.revision != pending.review_rev
        || live_dec.notes.len() != pending.note_count
    {
        state.pending_confirms.lock().await.remove(&meta.confirm_id);
        return Err(format!(
            "Decision review changed (modal r{}, live r{}). Re-open confirmation to review the latest state.",
            pending.review_rev, live_run.revision
        ));
    }

    // Single-use consume before committing.
    let removed = state.pending_confirms.lock().await.remove(&meta.confirm_id);
    if removed.is_none() {
        return Err("This confirmation modal was already submitted.".into());
    }

    let event = format!("confirm:{}", meta.confirm_id);
    let person = pending
        .place
        .person(&state.bridge, &payload.user.id, &event);
    let answer = DecisionResolveParams {
        run_id: pending.run_id,
        decision_id: pending.decision_id,
        option: pending.answer.option,
        text: modal_note.or(pending.answer.text),
        answers: BTreeMap::new(),
        notes: Vec::new(),
        model: pending.answer.model,
        expected_revision: Some(pending.review_rev),
        outside_plan: None,
    };
    match person.decide(answer).await {
        Ok(applied) => Ok(lines_after_command("/yunta decide", Ok(&applied))),
        // What the server says is what to do: link the account, or answer in Yunta.
        Err(err)
            if matches!(
                err.rule.as_deref(),
                Some(rule::ACCOUNT_NOT_LINKED | rule::TRUSTED_IDENTITY_MAPPING)
            ) =>
        {
            Err(yunta_bridge::render::views::present_error(&err).inline_text())
        }
        Err(err) => {
            let presented = yunta_bridge::render::views::present_error(&err);
            let mut text = presented.inline_text();
            if presented.fix.is_none() {
                if !text.ends_with(['.', '!', '?']) {
                    text.push('.');
                }
                let remedy = match err.code {
                    ErrorCode::Forbidden => "An eligible project approver must sign this decision.",
                    ErrorCode::Conflict => "Open the latest decision before confirming again.",
                    ErrorCode::Unavailable => "Check the run in Yunta before trying again.",
                    _ => "Inspect the decision in Yunta.",
                };
                text.push(' ');
                text.push_str(remedy);
            }
            Err(text)
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// Signs `body` as Slack does at `timestamp`.
    fn sign_slack_request(signing_secret: &str, timestamp: i64, body: &[u8]) -> String {
        let signed = [format!("v0:{timestamp}:").as_bytes(), body].concat();
        format!("v0={}", webhook::hmac_sha256_hex(signing_secret, &signed))
    }

    #[test]
    fn slack_signature_enforces_hmac_replay_window_and_non_empty_secret() {
        let secret = "slack-signing-secret-xyz";
        let body = b"command=%2Fyunta&text=stop&user_id=U123";
        let now = 1_700_000_000i64;
        let sig = sign_slack_request(secret, now, body);

        verify_slack_signature(secret, &now.to_string(), body, &sig, now + 60).unwrap();
        assert!(verify_slack_signature(secret, &now.to_string(), body, &sig, now + 301).is_err());
        assert!(verify_slack_signature(secret, &now.to_string(), body, &sig, now - 301).is_err());
        assert!(verify_slack_signature("wrong", &now.to_string(), body, &sig, now).is_err());
        assert!(verify_slack_signature("", &now.to_string(), body, &sig, now).is_err());
        let empty_sig = sign_slack_request("", now, body);
        assert!(verify_slack_signature("", &now.to_string(), body, &empty_sig, now).is_err());
    }
}
