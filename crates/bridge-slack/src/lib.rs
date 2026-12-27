//! The bridge between Slack and Yunta, a program of its own: `yunta-bridge-slack`.
//!
//! `/yunta run` in a channel asks for runs, and each run gets a thread, where people talk to it and
//! answer what it asks. All that Yunta knows of it is a reference, the fact of the channel and the
//! accounts of people: what a channel, a thread, a button or a dialog is belongs here.
//!
//! On a server with workspaces the runs belong to teams, and a channel can have people of none. So
//! there every answer is private, a request waits for the person who made it to confirm it, and
//! nothing of a run is written in Slack: the server tells a bridge nothing of what those runs do.
//!
//! Every request carries `X-Slack-Signature`, an HMAC-SHA256 of the body and of the time it was
//! signed at. One that is unsigned or old is refused, and so is every one while there is no secret.
//! What a bot writes is left out, or the bridge would answer itself.
//!
//! - `place`: the channel or the thread something is asked for in, and the accounts of people.
//! - `api`: Slack Web API client (`chat.postMessage`, `views.open` with jittered retries).
//! - `channel`: the run a command typed in a channel goes to.
//! - `start`: what `/yunta run` starts on a server without workspaces, with a thread for each run.
//! - `workspaces`: commands on a server with workspaces, with project confirmation and scoped status.
//! - `mentions`: natural Slack `@yunta` mentions with private ephemeral replies.
//! - `blocks`: validated Block Kit decision card, review-link button, confirmation modal, and receipt builders.

mod api;
mod blocks;
mod channel;
mod mentions;
mod place;
mod start;
mod workspaces;

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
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
use yunta_bridge::domain::bridges::{BridgeDescription, BridgeField};
use yunta_bridge::domain::document::Receipt;
use yunta_bridge::domain::event::{DecisionKind, RunStatus};
use yunta_bridge::domain::id::{DecisionId, OptionId, RunId};
use yunta_bridge::domain::model::ModelPick;
use yunta_bridge::protocol::bridges::rule;
use yunta_bridge::protocol::error::{ErrorCode, ProtocolError};
use yunta_bridge::protocol::methods::{
    AckResult, DecisionGetParams, DecisionMarkOpenedParams, DecisionResolveParams,
    PublicEventRecord, RunIdParams,
};
use yunta_bridge::protocol::views::{DaemonStatusView, DecisionView, RunView};
use yunta_bridge::refusal::{refusal_in_words, Commander};
use yunta_bridge::render::plan::{lines_after_command, Applied};
use yunta_bridge::written_command::{asks_for_a_run, written_command, RunChoice, WrittenCommand};
use yunta_bridge::{links, webhook, Bridge, DefaultPlace, Person, RunningBridge};

use blocks::{
    build_confirmation_modal, build_decision_card, build_receipt_blocks, build_run_status_blocks,
    markdown_section_block, SLACK_CONFIRM_NOTE_ACTION_ID, SLACK_CONFIRM_NOTE_BLOCK_ID,
};
use place::{Place, CHANNEL};

pub use api::{SlackApiClient, DEFAULT_SLACK_API_URL};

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

/// Maximum entries retained in bounded in-memory Slack correlation and debounce maps (`4096`).
const MAX_SLACK_CACHE_ENTRIES: usize = 4_096;

/// Single-request snapshot size for non-terminal `run.list(all: false)` Slack recovery (`2000` live runs).
const MAX_SLACK_NONTERMINAL_SNAPSHOT: usize = 2_000;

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

/// How the bridge is set up.
#[derive(Debug, Clone)]
pub struct SlackBridgeConfig {
    /// Where Slack sends its events, its commands and its interactions.
    pub listen: SocketAddr,
    /// What Slack signs its requests with. An empty one takes none.
    pub signing_secret: String,
    /// The id of the user the bridge writes as, whose own messages are left out.
    pub bot_user: String,
    /// The channel that hears of the runs nobody asked for in Slack. Empty for none.
    pub default_channel: String,
    /// The ids of the only users who may use the bridge, and whose requests it vouches for. When it
    /// is empty everybody may, and nobody is vouched for.
    pub allowed_users: BTreeSet<String>,
    pub place: DefaultPlace,
    /// Where people open Yunta, for the links in the messages.
    pub public_url: Option<String>,
    /// The name of this program among the readers of events.
    pub reader: String,
    pub poll_interval: Duration,
    /// Where the threads of the runs are kept, for the next start.
    pub threads: Option<PathBuf>,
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

/// [`start`] with the time that `now_ms` tells, for the lock of a confirmation, the clicks that come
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
        correlations: Mutex::default(),
        channel_state: Mutex::default(),
        thread_store_flush_lock: Mutex::default(),
        recovery_lock: Mutex::default(),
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
        ref threads,
        ..
    } = state.config;
    let kept = load_slack_thread_store_async(threads.clone()).await;
    (state.correlations.lock().await).restore_persisted_records(kept);

    let of_runs = Arc::clone(&state);
    let on_event = move |event| {
        let state = Arc::clone(&of_runs);
        async move { state.tell(event).await }
    };
    running
        .follow(reader.clone(), poll_interval, on_event)
        .await?;

    // If recovery fails here, `recovery_complete` remains false so the first implicit command
    // retries cleanly, while persisted `live` flags keep restored live runs protected from eviction.
    if matches!(state.bridge.has_workspaces().await, Ok(false)) {
        if let Err(err) = state.recover_mappings().await {
            tracing::warn!(error = %err, "initial Slack run mapping recovery failed");
        }
    }
    let routes = Router::new()
        .route("/slack/events", post(handle_slack_events))
        .route("/slack/commands", post(handle_slack_commands))
        .route("/slack/interactions", post(handle_slack_interactions))
        .with_state(Arc::clone(&state));
    running.listen(listen, routes).await?;
    Ok(running)
}

/// Maximum additional concurrent inbound thread roots retained per run alongside its primary root.
const MAX_EXTRA_THREAD_ROOTS_PER_RUN: usize = 4;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedSlackRunRecord {
    channel: String,
    #[serde(default)]
    thread_ts: String,
    #[serde(default)]
    extra_thread_ts: Vec<String>,
    run_id: RunId,
    #[serde(default)]
    slack_origin: bool,
    /// Provisional or confirmed liveness persisted across restarts so eviction always prefers
    /// finished runs even if startup recovery fails before reconciling.
    #[serde(default)]
    live: bool,
    #[serde(default)]
    introduced: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SlackRunRecord {
    channel: String,
    /// Established primary outbound thread root (`None` until the first root post succeeds).
    primary_thread_ts: Option<String>,
    /// Additional concurrent inbound roots for this run in `channel` (e.g. slash intro + poller card).
    extra_thread_ts: BTreeSet<String>,
    /// True only when the run originated from or carries an explicit Slack correlation,
    /// never for `default_channel` broadcasts of runs asked for elsewhere.
    slack_origin: bool,
    /// Provisional or server-confirmed liveness used to keep live runs ahead of finished runs
    /// during bounded eviction and restart restoration.
    live: bool,
    /// Monotonic table write sequence at last mutation, used by recovery to distinguish
    /// pre-snapshot restored `live` flags from post-snapshot concurrent submissions.
    updated_seq: u64,
    /// Whether the message that introduces the run is posted or on its way. Not whether the run has a
    /// record, which an event of the run makes too.
    introduced: bool,
}

impl SlackRunRecord {
    fn owns_thread(&self, channel: &str, thread_ts: &str) -> bool {
        self.channel == channel
            && (self.primary_thread_ts.as_deref() == Some(thread_ts)
                || self.extra_thread_ts.contains(thread_ts))
    }
}

/// Single canonical bounded table owning both per-run Slack correlation (`runs`, capped at
/// `MAX_SLACK_CACHE_ENTRIES`) and its derived inbound index (`thread_index`).
///
/// Eviction and persistence operate exclusively on `runs`, so outbound primary roots, secondary
/// inbound roots, and liveness never diverge across dual caches or restarts.
#[derive(Default)]
struct SlackCorrelationTable {
    runs: BTreeMap<RunId, SlackRunRecord>,
    thread_index: BTreeMap<(String, String), RunId>,
    /// Sequence numbers of `run_stopped` / inactive transitions so recovery honors post-snapshot
    /// stops even for runs that were not yet present in `runs` when `run_stopped` arrived.
    stopped_seq: BTreeMap<RunId, u64>,
    write_seq: u64,
}

impl SlackCorrelationTable {
    fn next_seq(&mut self) -> u64 {
        self.write_seq = self.write_seq.wrapping_add(1);
        self.write_seq
    }

    fn get_run(&self, run_id: &RunId) -> Option<&SlackRunRecord> {
        self.runs.get(run_id)
    }

    fn get_thread(&self, channel: &str, thread_ts: &str) -> Option<&RunId> {
        self.thread_index
            .get(&(channel.to_string(), thread_ts.to_string()))
    }

    fn was_stopped_after(&self, run_id: &RunId, started_seq: u64) -> bool {
        self.stopped_seq
            .get(run_id)
            .is_some_and(|&seq| seq > started_seq)
    }

    fn clear_stopped_at_or_before(&mut self, run_id: &RunId, started_seq: u64) {
        if self
            .stopped_seq
            .get(run_id)
            .is_some_and(|&seq| seq <= started_seq)
        {
            self.stopped_seq.remove(run_id);
        }
    }

    fn set_live(&mut self, run_id: &RunId, live: bool) {
        let seq = self.next_seq();
        if live {
            self.stopped_seq.remove(run_id);
        } else {
            insert_bounded(
                &mut self.stopped_seq,
                run_id.clone(),
                seq,
                MAX_SLACK_CACHE_ENTRIES,
            );
        }
        if let Some(rec) = self.runs.get_mut(run_id) {
            rec.live = live;
            rec.updated_seq = seq;
        }
    }

    /// Updates liveness from a recovery snapshot without advancing `write_seq` or `stopped_seq`,
    /// so an older overlapping recovery never masquerades as a newer lifecycle transition.
    fn set_live_from_recovery(&mut self, run_id: &RunId, live: bool) {
        if let Some(rec) = self.runs.get_mut(run_id) {
            rec.live = live;
        }
    }

    fn clear_stale_pre_snapshot_live(
        &mut self,
        started_seq: u64,
        nonterminal_ids: &BTreeSet<RunId>,
    ) -> BTreeSet<RunId> {
        let mut stale_absent = BTreeSet::new();
        for (rid, rec) in &mut self.runs {
            if rec.updated_seq <= started_seq && !nonterminal_ids.contains(rid) {
                rec.live = false;
                stale_absent.insert(rid.clone());
            }
        }
        stale_absent
    }

    fn bind_thread(&mut self, channel: String, thread_ts: String, run_id: RunId) {
        if !channel.trim().is_empty() && !thread_ts.trim().is_empty() {
            self.thread_index.insert((channel, thread_ts), run_id);
        }
    }

    fn remove_run(&mut self, run_id: &RunId) {
        if let Some(removed) = self.runs.remove(run_id) {
            self.unlink_run_threads(run_id, &removed);
        }
    }

    fn remove_thread_if_matches(&mut self, channel: &str, thread_ts: &str, run_id: &RunId) {
        let key = (channel.to_string(), thread_ts.to_string());
        if self.thread_index.get(&key) == Some(run_id) {
            self.thread_index.remove(&key);
        }
        self.remove_run(run_id);
    }

    fn unlink_run_threads(&mut self, run_id: &RunId, record: &SlackRunRecord) {
        for ts in record
            .primary_thread_ts
            .iter()
            .chain(record.extra_thread_ts.iter())
        {
            let key = (record.channel.clone(), ts.clone());
            if self.thread_index.get(&key) == Some(run_id) {
                self.thread_index.remove(&key);
                // If another retained run shares the same Slack thread, promote the best survivor
                // while excluding the departing `run_id` (which may still be in `runs` during a
                // channel switch).
                let replacement = self
                    .runs
                    .iter()
                    .filter(|(other_rid, r)| {
                        *other_rid != run_id
                            && r.channel == record.channel
                            && (r.primary_thread_ts.as_deref() == Some(ts.as_str())
                                || r.extra_thread_ts.contains(ts))
                    })
                    .max_by(|(rid_a, rec_a), (rid_b, rec_b)| {
                        (rec_a.live, *rid_a).cmp(&(rec_b.live, *rid_b))
                    })
                    .map(|(rid, _)| rid.clone());
                if let Some(winner) = replacement {
                    self.thread_index.insert(key, winner);
                }
            }
        }
    }

    fn evict_one(&mut self, protected: &BTreeSet<RunId>, terminal_runs: &BTreeSet<RunId>) {
        let victim = self
            .runs
            .iter()
            .find(|(rid, _)| !protected.contains(*rid) && terminal_runs.contains(*rid))
            .or_else(|| {
                self.runs
                    .iter()
                    .find(|(rid, rec)| !protected.contains(*rid) && !rec.live)
            })
            .or_else(|| self.runs.iter().find(|(rid, _)| !protected.contains(*rid)))
            .or_else(|| self.runs.iter().next())
            .map(|(rid, _)| rid.clone());
        if let Some(victim_id) = victim {
            self.remove_run(&victim_id);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn upsert_run(
        &mut self,
        run_id: RunId,
        channel: String,
        incoming_ts: Option<String>,
        slack_origin: bool,
        live: Option<bool>,
        protected: &BTreeSet<RunId>,
        terminal_runs: &BTreeSet<RunId>,
    ) -> SlackRunRecord {
        self.upsert_run_inner(
            run_id,
            channel,
            incoming_ts,
            slack_origin,
            live,
            protected,
            terminal_runs,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn upsert_run_from_snapshot(
        &mut self,
        run_id: RunId,
        channel: String,
        incoming_ts: Option<String>,
        slack_origin: bool,
        live: Option<bool>,
        protected: &BTreeSet<RunId>,
        terminal_runs: &BTreeSet<RunId>,
    ) -> SlackRunRecord {
        self.upsert_run_inner(
            run_id,
            channel,
            incoming_ts,
            slack_origin,
            live,
            protected,
            terminal_runs,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn upsert_run_inner(
        &mut self,
        run_id: RunId,
        channel: String,
        incoming_ts: Option<String>,
        slack_origin: bool,
        live: Option<bool>,
        protected: &BTreeSet<RunId>,
        terminal_runs: &BTreeSet<RunId>,
        bump_lifecycle_seq: bool,
    ) -> SlackRunRecord {
        let incoming_ts = incoming_ts.filter(|ts| !ts.trim().is_empty());
        // Only advance `write_seq` / `updated_seq` when `live` is explicitly asserted by an
        // authoritative lifecycle write (`live.is_some()`), never on metadata-only root writes.
        let seq = if bump_lifecycle_seq && live.is_some() {
            Some(self.next_seq())
        } else {
            None
        };
        if bump_lifecycle_seq && live == Some(true) {
            self.stopped_seq.remove(&run_id);
        }
        if let Some(existing) = self.runs.get(&run_id).cloned() {
            let mut updated = existing.clone();
            updated.slack_origin |= slack_origin;
            if let Some(l) = live {
                updated.live = l;
            }
            if let Some(s) = seq {
                updated.updated_seq = s;
            }
            if updated.channel == channel {
                if let Some(ts) = incoming_ts {
                    if updated.primary_thread_ts.is_none() {
                        updated.primary_thread_ts = Some(ts);
                    } else if updated.primary_thread_ts.as_deref() != Some(ts.as_str())
                        && updated.extra_thread_ts.len() < MAX_EXTRA_THREAD_ROOTS_PER_RUN
                    {
                        updated.extra_thread_ts.insert(ts);
                    }
                }
            } else if slack_origin || !updated.slack_origin {
                self.unlink_run_threads(&run_id, &existing);
                updated.channel = channel;
                updated.primary_thread_ts = incoming_ts;
                updated.extra_thread_ts.clear();
            }
            self.runs.insert(run_id, updated.clone());
            return updated;
        }
        if self.runs.len() >= MAX_SLACK_CACHE_ENTRIES {
            self.evict_one(protected, terminal_runs);
        }
        let rec = SlackRunRecord {
            channel,
            primary_thread_ts: incoming_ts,
            extra_thread_ts: BTreeSet::new(),
            slack_origin,
            live: live.unwrap_or(false),
            updated_seq: seq.unwrap_or(0),
            introduced: false,
        };
        self.runs.insert(run_id, rec.clone());
        rec
    }

    /// Marks `run_id` as introduced, or not, and says whether that is news. `false` without a record.
    fn set_introduced(&mut self, run_id: &RunId, introduced: bool) -> bool {
        let run = self.runs.get_mut(run_id);
        run.is_some_and(|run| std::mem::replace(&mut run.introduced, introduced) != introduced)
    }

    /// Returns the highest-ranked retained run owning `(channel, thread_ts)`, ordering
    /// live runs ahead of non-terminal inactive runs ahead of terminal runs, breaking ties
    /// by newest `RunId`.
    fn best_retained_thread_owner(
        &self,
        channel: &str,
        thread_ts: &str,
        terminal_runs: &BTreeSet<RunId>,
    ) -> Option<RunId> {
        let tier = |rid: &RunId, rec: &SlackRunRecord| -> u8 {
            if terminal_runs.contains(rid) {
                0
            } else if rec.live {
                2
            } else {
                1
            }
        };
        self.runs
            .iter()
            .filter(|(_, rec)| rec.owns_thread(channel, thread_ts))
            .max_by(|(rid_a, rec_a), (rid_b, rec_b)| {
                (tier(rid_a, rec_a), *rid_a).cmp(&(tier(rid_b, rec_b), *rid_b))
            })
            .map(|(rid, _)| rid.clone())
    }

    fn record_posted_root(
        &mut self,
        run_id: RunId,
        channel: String,
        incoming_ts: Option<String>,
        slack_origin: bool,
        live: Option<bool>,
        terminal_runs: &BTreeSet<RunId>,
    ) -> (SlackRunRecord, bool) {
        self.record_posted_root_inner(
            run_id,
            channel,
            incoming_ts,
            slack_origin,
            live,
            terminal_runs,
            true,
        )
    }

    fn record_posted_root_without_seq_bump(
        &mut self,
        run_id: RunId,
        channel: String,
        incoming_ts: Option<String>,
        slack_origin: bool,
        live: Option<bool>,
        terminal_runs: &BTreeSet<RunId>,
    ) -> (SlackRunRecord, bool) {
        self.record_posted_root_inner(
            run_id,
            channel,
            incoming_ts,
            slack_origin,
            live,
            terminal_runs,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn record_posted_root_inner(
        &mut self,
        run_id: RunId,
        channel: String,
        incoming_ts: Option<String>,
        slack_origin: bool,
        live: Option<bool>,
        terminal_runs: &BTreeSet<RunId>,
        bump_lifecycle_seq: bool,
    ) -> (SlackRunRecord, bool) {
        let incoming_clean = incoming_ts.filter(|ts| !ts.trim().is_empty());
        let empty = BTreeSet::new();
        let merged = self.upsert_run_inner(
            run_id,
            channel.clone(),
            incoming_clean.clone(),
            slack_origin,
            live,
            &empty,
            terminal_runs,
            bump_lifecycle_seq,
        );
        let mut recorded_thread = false;
        if let Some(ts) = incoming_clean {
            if merged.owns_thread(&channel, &ts) {
                // Recompute the highest-ranked retained owner across ALL runs owning
                // `(channel, ts)` so replacing a stopped indexed owner `C` when `A < B < C`
                // with active `B` selects `B` rather than older `A`.
                if let Some(winner) = self.best_retained_thread_owner(&channel, &ts, terminal_runs)
                {
                    self.bind_thread(channel, ts, winner);
                    recorded_thread = true;
                }
            }
        }
        if let Some(ref primary_ts) = merged.primary_thread_ts {
            let key = (merged.channel.clone(), primary_ts.clone());
            if !self.thread_index.contains_key(&key) {
                if let Some(winner) =
                    self.best_retained_thread_owner(&merged.channel, primary_ts, terminal_runs)
                {
                    self.bind_thread(merged.channel.clone(), primary_ts.clone(), winner);
                    recorded_thread = true;
                }
            }
        }
        (merged, recorded_thread)
    }

    fn to_persisted_records(&self) -> Vec<PersistedSlackRunRecord> {
        self.runs
            .iter()
            .filter_map(|(run_id, rec)| {
                let primary = rec.primary_thread_ts.clone().unwrap_or_default();
                if primary.trim().is_empty() && rec.extra_thread_ts.is_empty() {
                    return None;
                }
                Some(PersistedSlackRunRecord {
                    channel: rec.channel.clone(),
                    thread_ts: primary,
                    extra_thread_ts: rec.extra_thread_ts.iter().cloned().collect(),
                    run_id: run_id.clone(),
                    slack_origin: rec.slack_origin,
                    live: rec.live,
                    introduced: rec.introduced,
                })
            })
            .collect()
    }

    fn restore_persisted_records(&mut self, records: Vec<PersistedSlackRunRecord>) {
        // Partition live records ahead of finished records so an oversized file can never evict a
        // live record in favor of a finished record.
        let (live_records, finished_records): (Vec<_>, Vec<_>) =
            records.into_iter().partition(|r| r.live);
        let live_ids: BTreeSet<RunId> = live_records.iter().map(|r| r.run_id.clone()).collect();
        let empty_terminal = BTreeSet::new();
        for rec in live_records.into_iter().chain(finished_records) {
            if rec.channel.trim().is_empty() {
                continue;
            }
            if !rec.live
                && !self.runs.contains_key(&rec.run_id)
                && self.runs.len() >= MAX_SLACK_CACHE_ENTRIES
            {
                continue;
            }
            let primary = (!rec.thread_ts.trim().is_empty()).then_some(rec.thread_ts);
            let merged = self.upsert_run(
                rec.run_id.clone(),
                rec.channel.clone(),
                primary,
                rec.slack_origin,
                Some(rec.live),
                &live_ids,
                &empty_terminal,
            );
            if let Some(stored) = self.runs.get_mut(&rec.run_id) {
                stored.introduced |= rec.introduced;
                if stored.channel == merged.channel {
                    for extra in rec.extra_thread_ts {
                        if !extra.trim().is_empty()
                            && stored.primary_thread_ts.as_deref() != Some(extra.as_str())
                            && stored.extra_thread_ts.len() < MAX_EXTRA_THREAD_ROOTS_PER_RUN
                        {
                            stored.extra_thread_ts.insert(extra);
                        }
                    }
                }
            }
        }
        // Rebuild the derived inbound thread index deterministically from the canonical `runs` table.
        self.thread_index.clear();
        for (rid, rec) in &self.runs {
            for ts in rec
                .primary_thread_ts
                .iter()
                .chain(rec.extra_thread_ts.iter())
            {
                let key = (rec.channel.clone(), ts.clone());
                let should_update = match self.thread_index.get(&key) {
                    None => true,
                    Some(existing_rid) => {
                        let existing_live = self.runs.get(existing_rid).is_some_and(|r| r.live);
                        (rec.live, rid) > (existing_live, existing_rid)
                    }
                };
                if should_update {
                    self.thread_index.insert(key, rid.clone());
                }
            }
        }
    }
}

async fn load_slack_thread_store_async(path: Option<PathBuf>) -> Vec<PersistedSlackRunRecord> {
    let Some(path) = path else {
        return Vec::new();
    };
    tokio::task::spawn_blocking(move || {
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return Vec::new();
        };
        serde_json::from_str::<Vec<PersistedSlackRunRecord>>(&raw).unwrap_or_default()
    })
    .await
    .unwrap_or_default()
}

fn flush_slack_thread_store_blocking(
    path: &Path,
    entries: &[PersistedSlackRunRecord],
) -> Result<(), ProtocolError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| {
                ProtocolError::internal(format!(
                    "failed to create Slack thread store directory {}: {e}",
                    parent.display()
                ))
            })?;
        }
    }
    let tmp = path.with_extension("tmp");
    let data = serde_json::to_vec(entries).map_err(|e| {
        ProtocolError::internal(format!("failed to serialize Slack thread store: {e}"))
    })?;
    std::fs::write(&tmp, data).map_err(|e| {
        ProtocolError::internal(format!(
            "failed to write Slack thread store {}: {e}",
            tmp.display()
        ))
    })?;
    std::fs::rename(&tmp, path).map_err(|e| {
        ProtocolError::internal(format!(
            "failed to commit Slack thread store {}: {e}",
            path.display()
        ))
    })
}

async fn persist_slack_thread_store(
    path: Option<&Path>,
    flush_lock: &Mutex<()>,
    correlations: &Mutex<SlackCorrelationTable>,
) {
    let Some(path) = path.map(Path::to_path_buf) else {
        return;
    };
    let _guard = flush_lock.lock().await;
    let entries = { correlations.lock().await.to_persisted_records() };
    if let Ok(Err(err)) =
        tokio::task::spawn_blocking(move || flush_slack_thread_store_blocking(&path, &entries))
            .await
    {
        tracing::warn!(error = %err, "failed to persist Slack thread correlation store");
    }
}

fn insert_bounded<K: Ord, V>(map: &mut BTreeMap<K, V>, key: K, value: V, max: usize) {
    if !map.contains_key(&key) && map.len() >= max {
        map.pop_first();
    }
    map.insert(key, value);
}

/// The channel and the thread that `run` was asked for in, when this bridge brought it.
fn asked_in(bridge: &Bridge, run: &RunView) -> Option<(String, Option<String>)> {
    Place::of_run(bridge, run).map(Place::into_channel_and_thread)
}

#[derive(Debug)]
struct PreparedSlackPost {
    channel: String,
    thread_ts: Option<String>,
    plain: String,
    blocks: Vec<Block<'static>>,
    /// True when the target came from an established Slack correlation rather than `default_channel`.
    has_slack_correlation: bool,
}

fn append_run_link(
    plain: &mut String,
    blocks: &mut Vec<Block<'static>>,
    public_url: Option<&str>,
    run_id: &RunId,
    receipt: bool,
) {
    let page = if receipt { links::receipt } else { links::run };
    if let Some(link) = public_url.and_then(|base| page(base, run_id).ok()) {
        let label = if receipt {
            "Verify receipt"
        } else {
            "Open run"
        };
        *plain = format!("{label} {link}\n{plain}");
        blocks.push(markdown_section_block(format!("<{link}|{label}>")));
    }
}

async fn prepare_slack_public_event(
    bridge: &Bridge,
    ev: &PublicEventRecord,
    default_channel: &str,
    correlations: &Mutex<SlackCorrelationTable>,
    channel_state: Option<&Mutex<ChannelRunState>>,
    public_url: Option<&str>,
) -> Result<Option<PreparedSlackPost>, ProtocolError> {
    let mut target = correlations.lock().await.get_run(&ev.run_id).map(|rec| {
        (
            rec.channel.clone(),
            rec.primary_thread_ts.clone(),
            rec.slack_origin,
        )
    });
    if target.is_none() {
        let run_res = bridge
            .call::<_, RunView>(
                "run.get",
                &RunIdParams {
                    run_id: ev.run_id.clone(),
                },
            )
            .await;
        match run_res {
            Ok(run) => {
                if let Some((ch, ts)) = asked_in(bridge, &run) {
                    let run_is_active =
                        matches!(run.status, RunStatus::Running | RunStatus::Waiting);
                    let empty = BTreeSet::new();
                    let merged = {
                        let mut table = correlations.lock().await;
                        if let Some(cstate) = channel_state {
                            let st = cstate.lock().await;
                            table.upsert_run_from_snapshot(
                                ev.run_id.clone(),
                                ch,
                                ts,
                                true,
                                Some(run_is_active),
                                &empty,
                                &st.terminal_runs,
                            )
                        } else {
                            table.upsert_run_from_snapshot(
                                ev.run_id.clone(),
                                ch,
                                ts,
                                true,
                                Some(run_is_active),
                                &empty,
                                &empty,
                            )
                        }
                    };
                    target = Some((
                        merged.channel,
                        merged.primary_thread_ts,
                        merged.slack_origin,
                    ));
                }
            }
            Err(err) => {
                return Err(err);
            }
        }
    }
    let has_slack_correlation = target.as_ref().is_some_and(|(_, _, origin)| *origin);
    let target = target.or_else(|| {
        (!default_channel.trim().is_empty()).then(|| (default_channel.to_string(), None, false))
    });
    let Some((channel, thread_ts, _)) = target else {
        return Ok(None);
    };

    match ev.kind.as_str() {
        "decision_opened" => {
            let Some(dec_id) = ev
                .payload
                .get("decision")
                .or_else(|| ev.payload.get("decision_id"))
                .and_then(Value::as_str)
                .and_then(|s| DecisionId::parse(s).ok())
            else {
                return Ok(None);
            };
            let dec: DecisionView = bridge
                .call(
                    "decision.get",
                    &DecisionGetParams {
                        run_id: ev.run_id.clone(),
                        decision_id: dec_id.clone(),
                        text: None,
                        notes: Vec::new(),
                    },
                )
                .await?;
            if !dec.open || dec.run != ev.run_id || dec.id != dec_id {
                return Ok(None);
            }
            let review_link = public_url.and_then(|base| {
                links::decision(base, &ev.run_id, &dec_id, &links::Anchor::of(&dec)).ok()
            });
            let mut card = build_decision_card(&dec, review_link.as_deref());
            let run: RunView = bridge
                .call(
                    "run.get",
                    &RunIdParams {
                        run_id: ev.run_id.clone(),
                    },
                )
                .await?;
            if !run.decisions.iter().any(|d| d.id == dec.id && d.open) {
                return Ok(None);
            }
            let revision = format!("Run {} · revision r{}", run.id.short_id(), run.revision);
            card.plain_fallback = format!("{revision}\n{}", card.plain_fallback);
            card.blocks.insert(0, markdown_section_block(revision));
            if dec.kind == DecisionKind::Failure {
                let checks =
                    yunta_bridge::render::views::checks_failed(&dec.node, dec.about_the_checks);
                let headline = checks.unwrap_or_else(|| {
                    let detail =
                        yunta_bridge::render::views::failure_summary(&run, Some(&dec.node))
                            .unwrap_or_else(|| {
                                "Diagnostic unavailable. Inspect this step in Yunta.".into()
                            });
                    format!("Step failed · {detail}")
                });
                card.plain_fallback = format!("{headline}\n{}", card.plain_fallback);
                card.blocks.insert(0, markdown_section_block(headline));
            }
            if let Some(link) = &review_link {
                card.plain_fallback = format!("Review in Yunta {link}\n{}", card.plain_fallback);
            }
            Ok(Some(PreparedSlackPost {
                channel,
                thread_ts,
                plain: card.plain_fallback,
                blocks: card.blocks,
                has_slack_correlation,
            }))
        }
        "decision_resolved" => {
            let Some(decision) = ev
                .payload
                .get("decision")
                .or_else(|| ev.payload.get("decision_id"))
                .and_then(Value::as_str)
                .and_then(|id| DecisionId::parse(id).ok())
            else {
                return Ok(None);
            };
            let run: RunView = bridge
                .call(
                    "run.get",
                    &RunIdParams {
                        run_id: ev.run_id.clone(),
                    },
                )
                .await?;
            let Some(resolved) = run.decisions.iter().find(|d| d.id == decision && !d.open) else {
                return Ok(None);
            };
            let Some(option) = resolved.resolved_option.as_ref() else {
                return Ok(None);
            };
            let headline = format!(
                "Decision recorded · {} · {}. Run {} is {}. Check the receipt for verification.",
                resolved.node,
                option,
                run.id,
                yunta_bridge::render::views::run_status_label(run.status)
            );
            let mut blocks = vec![markdown_section_block(headline.clone())];
            let mut plain = headline;
            append_run_link(
                &mut plain,
                &mut blocks,
                public_url,
                &run.id,
                run.receipt.is_some(),
            );
            Ok(Some(PreparedSlackPost {
                channel,
                thread_ts,
                plain,
                blocks,
                has_slack_correlation,
            }))
        }
        "run_finished" | "run_stopped" | "run_closed" => {
            let (mut plain, mut blocks) = if ev.kind == "run_finished" {
                match bridge
                    .call::<_, Receipt>(
                        "run.receipt",
                        &RunIdParams {
                            run_id: ev.run_id.clone(),
                        },
                    )
                    .await
                {
                    Ok(receipt) => build_receipt_blocks(&receipt),
                    Err(_) => {
                        let run: RunView = bridge
                            .call(
                                "run.get",
                                &RunIdParams {
                                    run_id: ev.run_id.clone(),
                                },
                            )
                            .await?;
                        build_run_status_blocks(&run)
                    }
                }
            } else {
                let run: RunView = bridge
                    .call(
                        "run.get",
                        &RunIdParams {
                            run_id: ev.run_id.clone(),
                        },
                    )
                    .await?;
                let (mut text, mut sections) = build_run_status_blocks(&run);
                if run.status == RunStatus::Stopped {
                    let action="Run stopped. Inspect the cause before resuming. To test a new commit, prepare a correction.";
                    text = format!("{action}\n{text}");
                    sections.insert(0, markdown_section_block(action));
                }
                (text, sections)
            };
            append_run_link(
                &mut plain,
                &mut blocks,
                public_url,
                &ev.run_id,
                ev.kind == "run_finished",
            );
            Ok(Some(PreparedSlackPost {
                channel,
                thread_ts,
                plain,
                blocks,
                has_slack_correlation,
            }))
        }
        _ => Ok(None),
    }
}

/// What a person answers a decision with, before they confirm it.
#[derive(Debug, Clone)]
struct Answer {
    option: OptionId,
    text: Option<String>,
    model: Option<ModelPick>,
}

impl Answer {
    /// A button and a shortcut say an option and nothing else.
    const fn of(option: OptionId) -> Self {
        Self {
            option,
            text: None,
            model: None,
        }
    }
}

#[derive(Debug, Clone)]
struct PendingSlackConfirm {
    /// Where the dialog was opened, and the account of whoever did.
    place: Place,
    account: String,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SlackConfirmMetadata {
    confirm_id: String,
    run_id: RunId,
    decision_id: DecisionId,
    option: OptionId,
    review_rev: u64,
    note_count: usize,
    opened_at_ms: i64,
}

#[derive(Default)]
struct ChannelRunState {
    terminal_runs: BTreeSet<RunId>,
    /// True once a full `recover_slack_mappings` scan completed at the current
    /// `recovery_epoch` without an intervening lifecycle invalidation.
    recovery_complete: bool,
    /// Monotonic invalidation epoch bumped whenever a lifecycle lookup fails so an already
    /// running recovery scan cannot overwrite a newer invalidation.
    recovery_epoch: u64,
    /// Monotonic recovery scan sequence assigned when a recovery starts so an older overlapping
    /// recovery never overwrites a strictly newer committed recovery snapshot.
    recovery_scan_seq: u64,
    /// Scan sequence of the newest recovery snapshot already committed.
    last_committed_recovery_seq: u64,
}

impl ChannelRunState {
    fn invalidate_recovery(&mut self) {
        self.recovery_complete = false;
        self.recovery_epoch = self.recovery_epoch.wrapping_add(1);
    }

    fn mark_recovery_complete_if_epoch(&mut self, started_epoch: u64) {
        if self.recovery_epoch == started_epoch {
            self.recovery_complete = true;
        }
    }

    fn mark_terminal(&mut self, run_id: RunId) {
        if !self.terminal_runs.contains(&run_id)
            && self.terminal_runs.len() >= MAX_SLACK_CACHE_ENTRIES
        {
            if let Some(oldest) = self.terminal_runs.iter().next().cloned() {
                self.terminal_runs.remove(&oldest);
            }
        }
        self.terminal_runs.insert(run_id);
    }

    fn clear_terminal(&mut self, run_id: &RunId) {
        self.terminal_runs.remove(run_id);
    }
}

/// The bridge at work.
struct SlackServerState {
    config: SlackBridgeConfig,
    bridge: Bridge,
    api: Option<SlackApiClient>,
    now_ms: SlackClock,
    /// Wall-clock Unix seconds used solely for `X-Slack-Request-Timestamp` freshness checks
    /// so monotonic sleep drift never rejects legitimate Slack webhooks.
    wall_now_secs: SlackClock,
    /// Single canonical bounded correlation table owning per-run primary/extra roots and the
    /// derived `(channel_id, thread_ts) -> RunId` inbound index.
    correlations: Mutex<SlackCorrelationTable>,
    /// Synchronized latest-active channel mapping and bounded terminal-run set so
    /// terminal invalidation never races with cache writes or recovery.
    channel_state: Mutex<ChannelRunState>,
    /// Serializes async persistence of the Slack thread correlation store.
    thread_store_flush_lock: Mutex<()>,
    /// Single-flight lock serializing Slack recovery scans on `SlackServerState` so two
    /// command-triggered recoveries never overlap.
    recovery_lock: Mutex<()>,
    /// Per-`(actor, decision, option)` last completed modal-open timestamp for `>= 400 ms` debounce.
    last_action_ms: Mutex<BTreeMap<(String, DecisionId, OptionId), i64>>,
    /// Per-`(actor, decision, option)` in-flight modal open guard preventing concurrent clicks while `views.open` is pending.
    in_flight_opens: Mutex<BTreeSet<(String, DecisionId, OptionId)>>,
    /// Single-use pending 2-step confirmation modals keyed by `confirm_id`.
    pending_confirms: Mutex<BTreeMap<String, PendingSlackConfirm>>,
    /// Monotonic sequence counter for unique confirmation identifiers.
    confirm_seq: AtomicU64,
}

impl SlackServerState {
    /// Records a newly submitted Slack run immediately after `ingestion.submit` returns
    /// (before awaiting outbound Slack `chat.postMessage`), stamping its lifecycle sequence
    /// at submission time rather than at delayed Slack delivery time.
    ///
    /// Says whether the run has to be introduced in its channel. A command that comes again gets
    /// `false` for a run it introduced before.
    async fn record_submitted_run(
        &self,
        channel: String,
        thread_ts: Option<String>,
        run_id: RunId,
    ) -> bool {
        let mut to_introduce = false;
        if !channel.trim().is_empty() {
            let recorded_thread = {
                let mut table = self.correlations.lock().await;
                let st = self.channel_state.lock().await;
                // Do not resurrect a run already observed terminal or stopped if a lifecycle
                // event raced ahead of `ingestion.submit` returning.
                let already_inactive =
                    st.terminal_runs.contains(&run_id) || table.stopped_seq.contains_key(&run_id);
                let live = (!already_inactive).then_some(true);
                let (_, recorded) = table.record_posted_root(
                    run_id.clone(),
                    channel,
                    thread_ts,
                    true,
                    live,
                    &st.terminal_runs,
                );
                to_introduce = table.set_introduced(&run_id, true);
                recorded
            };
            if recorded_thread {
                self.save_threads().await;
            }
        }
        to_introduce
    }

    /// Records that the message that introduces `run_id` did not get through, so that the next
    /// command that gives this run sends it.
    async fn record_not_introduced(&self, run_id: &RunId) {
        self.correlations.lock().await.set_introduced(run_id, false);
        self.save_threads().await;
    }

    async fn save_threads(&self) {
        persist_slack_thread_store(
            self.config.threads.as_deref(),
            &self.thread_store_flush_lock,
            &self.correlations,
        )
        .await;
    }

    /// Attaches a Slack message root returned by `chat.postMessage` after slash-command
    /// submission as a metadata-only write (`live = None`, no lifecycle sequence bump),
    /// so delayed Slack delivery can never resurrect a stopped run or override recovery.
    async fn attach_posted_thread_root(
        &self,
        channel: String,
        thread_ts: Option<String>,
        run_id: RunId,
    ) {
        if !channel.trim().is_empty() {
            let recorded_thread = {
                let mut table = self.correlations.lock().await;
                let st = self.channel_state.lock().await;
                let (_, recorded) = table.record_posted_root_without_seq_bump(
                    run_id,
                    channel,
                    thread_ts,
                    true,
                    None,
                    &st.terminal_runs,
                );
                recorded
            };
            if recorded_thread {
                self.save_threads().await;
            }
        }
    }

    async fn recover_mappings(&self) -> Result<(), ProtocolError> {
        let _guard = self.recovery_lock.lock().await;
        recover_slack_mappings(&self.bridge, &self.correlations, &self.channel_state).await
    }

    /// Writes in Slack what `ev` says of a run, in its thread or where a thread of its own begins. The
    /// server gives a bridge no event of the run of a team, so none of those is written here.
    async fn tell(&self, ev: PublicEventRecord) -> Result<(), ProtocolError> {
        let Self {
            bridge,
            correlations,
            channel_state,
            config,
            ..
        } = self;
        let (is_final, is_stopped) =
            apply_slack_poller_lifecycle_event(bridge, &ev, correlations, channel_state).await?;
        let Some(api) = &self.api else {
            return Ok(());
        };
        let prepared = prepare_slack_public_event(
            bridge,
            &ev,
            &config.default_channel,
            correlations,
            Some(channel_state),
            config.public_url.as_deref(),
        );
        let Some(post) = prepared.await? else {
            return Ok(());
        };
        let PreparedSlackPost {
            channel, thread_ts, ..
        } = &post;
        let ts = api
            .post_message(channel, thread_ts.as_deref(), &post.plain, &post.blocks)
            .await?;
        if thread_ts.is_none() && !ts.is_empty() {
            record_poller_posted_root(
                correlations,
                channel_state,
                ev.run_id,
                post.channel,
                ts,
                post.has_slack_correlation,
                !is_final && !is_stopped,
            )
            .await;
            self.save_threads().await;
        }
        Ok(())
    }
}

async fn recover_slack_mappings(
    bridge: &Bridge,
    correlations: &Mutex<SlackCorrelationTable>,
    channel_state: &Mutex<ChannelRunState>,
) -> Result<(), ProtocolError> {
    let started_seq = { correlations.lock().await.write_seq };
    let (started_epoch, my_scan_seq) = {
        let mut cstate = channel_state.lock().await;
        cstate.recovery_scan_seq = cstate.recovery_scan_seq.wrapping_add(1);
        (cstate.recovery_epoch, cstate.recovery_scan_seq)
    };
    // Fetch live non-terminal runs (`all: false`) in a single bounded snapshot so large terminal
    // history (>2,000 finished runs) never blocks active Slack channel or thread recovery.
    let live = channel::all_of(bridge.call("run.list", &channel::not_over()).await?)?;
    let mut discovered: Vec<(String, Option<String>, RunId, bool)> = Vec::new();
    let mut nonterminal_ids = BTreeSet::new();
    for run in live {
        nonterminal_ids.insert(run.id.clone());
        if let Some((ch, ts)) = asked_in(bridge, &run) {
            let is_active = matches!(run.status, RunStatus::Running | RunStatus::Waiting);
            discovered.push((ch, ts, run.id, is_active));
        }
    }
    // Channel-level `/yunta run` fingerprints have `ts = None`, while their established root
    // timestamp lives in `correlations`. Merge cached matching-channel Slack roots and identify
    // colliding persisted thread entries outside locks before calling `run.get`.
    let (reval_started_seq, stale_thread_candidates): (u64, Vec<RunId>) = {
        let table = correlations.lock().await;
        for (ch, ts, run_id, _) in &mut discovered {
            if ts.is_none() {
                if let Some(cached) = table.get_run(run_id) {
                    if cached.slack_origin && cached.channel == *ch {
                        *ts = cached.primary_thread_ts.clone();
                    }
                }
            }
        }
        let mut to_check = BTreeSet::new();
        for (ch, ts, run_id, is_active) in &discovered {
            // Check collisions across BOTH the primary timestamp and every retained secondary
            // root owned by `run_id` in `ch` so finished collisions on secondary roots are
            // revalidated too.
            let mut candidate_roots: BTreeSet<&str> = BTreeSet::new();
            if let Some(ref thread_ts) = ts {
                candidate_roots.insert(thread_ts.as_str());
            }
            if let Some(cached) = table.get_run(run_id) {
                if cached.channel == *ch {
                    if let Some(ref primary) = cached.primary_thread_ts {
                        candidate_roots.insert(primary.as_str());
                    }
                    for extra in &cached.extra_thread_ts {
                        candidate_roots.insert(extra.as_str());
                    }
                }
            }
            for thread_ts in candidate_roots {
                if let Some(existing) = table.get_thread(ch, thread_ts) {
                    let needs_revalidation = if *is_active {
                        existing > run_id
                    } else {
                        existing != run_id
                    };
                    if needs_revalidation && !nonterminal_ids.contains(existing) {
                        to_check.insert(existing.clone());
                    }
                }
            }
        }
        (table.write_seq, to_check.into_iter().collect())
    };
    let mut confirmed_inactive_threads = BTreeSet::new();
    let mut confirmed_terminal_threads = BTreeSet::new();
    for rid in stale_thread_candidates {
        match bridge
            .call::<_, RunView>(
                "run.get",
                &RunIdParams {
                    run_id: rid.clone(),
                },
            )
            .await
        {
            Ok(view) if matches!(view.status, RunStatus::Running | RunStatus::Waiting) => {}
            Ok(view) => {
                confirmed_inactive_threads.insert(rid.clone());
                if view.status.is_final() {
                    confirmed_terminal_threads.insert(rid);
                }
            }
            Err(err) if err.code == ErrorCode::NotFound => {
                confirmed_inactive_threads.insert(rid.clone());
                confirmed_terminal_threads.insert(rid);
            }
            Err(err) => return Err(err),
        }
    }
    let mut table = correlations.lock().await;
    let mut cstate = channel_state.lock().await;
    if cstate.recovery_epoch != started_epoch {
        return Err(ProtocolError::new(
            ErrorCode::Unavailable,
            Some("slack_recovery_invalidated"),
            "Slack run recovery was invalidated by a concurrent lifecycle lookup error; retry",
        ));
    }
    if my_scan_seq < cstate.last_committed_recovery_seq {
        // A strictly newer recovery scan already committed at this same epoch; skip applying
        // our superseded snapshot so we never regress its fresher state.
        return Ok(());
    }
    for term_id in &confirmed_terminal_threads {
        table.set_live_from_recovery(term_id, false);
        cstate.mark_terminal(term_id.clone());
    }
    let mut still_inactive_threads = BTreeSet::new();
    for inactive_id in confirmed_inactive_threads {
        // Do not undo a concurrent resume (`live = true`, `updated_seq > reval_started_seq`)
        // that arrived while `run.get` was checking a non-terminal stopped candidate.
        if !confirmed_terminal_threads.contains(&inactive_id)
            && table
                .get_run(&inactive_id)
                .is_some_and(|r| r.live && r.updated_seq > reval_started_seq)
        {
            continue;
        }
        table.set_live_from_recovery(&inactive_id, false);
        still_inactive_threads.insert(inactive_id);
    }
    // Clear stale pre-snapshot runs (including runs installed by an older overlapping recovery
    // with `updated_seq <= started_seq`) that are absent from the complete `all: false` snapshot,
    // while preserving concurrent post-snapshot lifecycle writes (`updated_seq > started_seq`).
    let stale_absent_runs = table.clear_stale_pre_snapshot_live(started_seq, &nonterminal_ids);
    confirmed_terminal_threads.extend(stale_absent_runs.iter().cloned());
    // Re-merge any matching-channel cached root timestamps recorded concurrently during `run.get`,
    // and reconcile snapshot liveness against post-snapshot concurrent lifecycle transitions
    // (`updated_seq > started_seq` resume OR stop, `stopped_seq > started_seq`, or terminal state).
    for (ch, ts, run_id, is_active) in &mut discovered {
        if cstate.terminal_runs.contains(run_id) {
            *is_active = false;
        } else if let Some(rec) = table
            .get_run(run_id)
            .filter(|r| r.updated_seq > started_seq)
        {
            *is_active = rec.live;
        } else if table.was_stopped_after(run_id, started_seq) {
            *is_active = false;
        }
        if ts.is_none() {
            if let Some(cached) = table.get_run(run_id) {
                if cached.slack_origin && cached.channel == *ch {
                    *ts = cached.primary_thread_ts.clone();
                }
            }
        }
    }
    let protected_runs: BTreeSet<RunId> = discovered
        .iter()
        .map(|(_, _, rid, _)| rid.clone())
        .collect();
    let mut inactive_runs: BTreeSet<RunId> = discovered
        .iter()
        .filter(|(_, _, _, is_active)| !*is_active)
        .map(|(_, _, rid, _)| rid.clone())
        .collect();
    inactive_runs.extend(still_inactive_threads);
    inactive_runs.extend(stale_absent_runs);
    for (ch, ts, run_id, is_active) in discovered {
        let is_now_terminal = cstate.terminal_runs.contains(&run_id);
        let merged = table.upsert_run_from_snapshot(
            run_id.clone(),
            ch.clone(),
            ts,
            true,
            Some(is_active && !is_now_terminal),
            &protected_runs,
            &cstate.terminal_runs,
        );
        if is_now_terminal {
            continue;
        }
        for thread_ts in merged
            .primary_thread_ts
            .iter()
            .chain(merged.extra_thread_ts.iter())
        {
            if is_active {
                let should_update = match table.get_thread(&ch, thread_ts) {
                    None => true,
                    Some(existing) => {
                        existing < &run_id
                            || inactive_runs.contains(existing)
                            || cstate.terminal_runs.contains(existing)
                    }
                };
                if should_update {
                    table.bind_thread(ch.clone(), thread_ts.clone(), run_id.clone());
                }
            } else {
                let should_update = match table.get_thread(&ch, thread_ts) {
                    None => true,
                    Some(existing) => {
                        confirmed_terminal_threads.contains(existing)
                            || cstate.terminal_runs.contains(existing)
                            || (inactive_runs.contains(existing) && existing < &run_id)
                    }
                };
                if should_update {
                    table.bind_thread(ch.clone(), thread_ts.clone(), run_id.clone());
                }
            }
        }
        if is_active {
            table.clear_stopped_at_or_before(&run_id, started_seq);
        }
    }
    cstate.last_committed_recovery_seq = my_scan_seq;
    cstate.mark_recovery_complete_if_epoch(started_epoch);
    Ok(())
}

async fn apply_slack_poller_lifecycle_event(
    bridge: &Bridge,
    ev: &PublicEventRecord,
    correlations: &Mutex<SlackCorrelationTable>,
    channel_state: &Mutex<ChannelRunState>,
) -> Result<(bool, bool), ProtocolError> {
    let is_final = matches!(ev.kind.as_str(), "run_finished" | "run_closed");
    let is_stopped = ev.kind == "run_stopped";
    if is_final {
        // Irreversible final states permanently exclude the run from implicit
        // channel selection, independent of outbound Slack API delivery.
        let mut table = correlations.lock().await;
        let mut st = channel_state.lock().await;
        table.set_live(&ev.run_id, false);
        st.mark_terminal(ev.run_id.clone());
    } else if is_stopped {
        // A stopped run can be resumed later, so it does not go to `terminal_runs`.
        correlations.lock().await.set_live(&ev.run_id, false);
    } else if matches!(ev.kind.as_str(), "run_started" | "run_resumed") {
        let cached_entry = correlations.lock().await.get_run(&ev.run_id).cloned();
        if let Some(ref entry) = cached_entry {
            if !entry.slack_origin {
                // Known `default_channel` broadcast for a non-Slack run: never treat as Slack-owned.
                return Ok((is_final, is_stopped));
            }
        }
        let run: RunView = match bridge
            .call(
                "run.get",
                &RunIdParams {
                    run_id: ev.run_id.clone(),
                },
            )
            .await
        {
            Ok(run) => run,
            Err(err) => {
                // Bump the recovery invalidation epoch so neither cached state nor an
                // already in-flight `recover_slack_mappings` scan can mask a missed run.
                channel_state.lock().await.invalidate_recovery();
                return Err(err);
            }
        };
        let resolved_origin = match asked_in(bridge, &run) {
            Some((fp_ch, fp_ts)) => {
                let merged_ts = fp_ts.or_else(|| {
                    cached_entry
                        .as_ref()
                        .filter(|e| e.slack_origin && e.channel == fp_ch)
                        .and_then(|e| e.primary_thread_ts.clone())
                });
                Some((fp_ch, merged_ts))
            }
            None => cached_entry
                .as_ref()
                .filter(|e| e.slack_origin)
                .map(|e| (e.channel.clone(), e.primary_thread_ts.clone())),
        };
        // Only runs with an established Slack correlation update implicit Slack command
        // routing; runs asked for elsewhere must never hijack `default_channel`.
        if let Some((ch, ts)) = resolved_origin {
            let run_is_active = matches!(run.status, RunStatus::Running | RunStatus::Waiting);
            let run_is_final = run.status.is_final();
            let empty = BTreeSet::new();
            let merged = {
                let mut table = correlations.lock().await;
                let st = channel_state.lock().await;
                table.upsert_run(
                    ev.run_id.clone(),
                    ch.clone(),
                    ts,
                    true,
                    Some(run_is_active),
                    &empty,
                    &st.terminal_runs,
                )
            };
            let effective_ts = merged.primary_thread_ts;
            // Revalidate any colliding cached thread target outside locks so lifecycle replays
            // enforce the same priority rules (`Active > Stopped > Terminal`, tie-broken by newer
            // `RunId`) as startup recovery and never let a finished replay overwrite an active run.
            let mut confirmed_inactive_id: Option<RunId> = None;
            let mut confirmed_terminal_id: Option<RunId> = None;
            if let Some(ref thread_ts) = effective_ts {
                let existing = correlations
                    .lock()
                    .await
                    .get_thread(&ch, thread_ts)
                    .cloned();
                if let Some(existing_id) = existing {
                    let needs_check = if run_is_active {
                        existing_id > ev.run_id
                    } else if !run_is_final {
                        existing_id != ev.run_id
                    } else {
                        false
                    };
                    if needs_check {
                        match bridge
                            .call::<_, RunView>(
                                "run.get",
                                &RunIdParams {
                                    run_id: existing_id.clone(),
                                },
                            )
                            .await
                        {
                            Ok(view)
                                if matches!(
                                    view.status,
                                    RunStatus::Running | RunStatus::Waiting
                                ) => {}
                            Ok(view) => {
                                confirmed_inactive_id = Some(existing_id.clone());
                                if view.status.is_final() {
                                    confirmed_terminal_id = Some(existing_id);
                                }
                            }
                            Err(err) if err.code == ErrorCode::NotFound => {
                                confirmed_inactive_id = Some(existing_id.clone());
                                confirmed_terminal_id = Some(existing_id);
                            }
                            Err(err) => {
                                channel_state.lock().await.invalidate_recovery();
                                return Err(err);
                            }
                        }
                    }
                }
            }
            let mut table = correlations.lock().await;
            let mut st = channel_state.lock().await;
            if let Some(ref term_id) = confirmed_terminal_id {
                table.set_live(term_id, false);
                st.mark_terminal(term_id.clone());
            }
            if run_is_final {
                table.set_live(&ev.run_id, false);
                st.mark_terminal(ev.run_id.clone());
            } else if !run_is_active {
                table.set_live(&ev.run_id, false);
            } else if ev.kind == "run_resumed" {
                st.clear_terminal(&ev.run_id);
            }
            if let Some(thread_ts) = effective_ts {
                let should_update = match table.get_thread(&ch, &thread_ts) {
                    None => true,
                    Some(existing) if run_is_active => {
                        existing < &ev.run_id
                            || confirmed_inactive_id.as_ref() == Some(existing)
                            || st.terminal_runs.contains(existing)
                    }
                    Some(existing) if !run_is_final => {
                        confirmed_terminal_id.as_ref() == Some(existing)
                            || st.terminal_runs.contains(existing)
                            || (confirmed_inactive_id.as_ref() == Some(existing)
                                && existing < &ev.run_id)
                    }
                    Some(_) => false,
                };
                if should_update {
                    table.bind_thread(ch, thread_ts, ev.run_id.clone());
                }
            }
        }
    }
    Ok((is_final, is_stopped))
}

async fn record_poller_posted_root(
    correlations: &Mutex<SlackCorrelationTable>,
    channel_state: &Mutex<ChannelRunState>,
    run_id: RunId,
    channel: String,
    posted_ts: String,
    slack_origin: bool,
    is_live: bool,
) {
    let mut table = correlations.lock().await;
    let st = channel_state.lock().await;
    // Preserve stopped/terminal liveness when recording a notification root (e.g. `run_stopped`
    // or a delayed post for a run already recorded in `stopped_seq`, `terminal_runs`, or
    // marked inactive), without advancing the run's lifecycle sequence so delayed Slack
    // delivery never overrides a recovery snapshot.
    let live = if !is_live || st.terminal_runs.contains(&run_id) {
        Some(false)
    } else if table.stopped_seq.contains_key(&run_id)
        || table.get_run(&run_id).is_some_and(|r| !r.live)
    {
        None
    } else {
        Some(true)
    };
    table.record_posted_root_without_seq_bump(
        run_id,
        channel,
        Some(posted_ts),
        slack_origin,
        live,
        &st.terminal_runs,
    );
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
    let status = webhook::status_of(err.code);
    (status, Json(json!({ "error": err }))).into_response()
}

/// Returns a Slack Block Kit `view_submission` validation error response (`HTTP 200` with
/// `{ "response_action": "errors", "errors": { ... } }`) so Slack displays the error cleanly
/// inside the confirmation modal instead of showing a connection failure banner.
fn view_submission_error_response(message: impl Into<String>) -> Response {
    (
        StatusCode::OK,
        Json(json!({
            "response_action": "errors",
            "errors": {
                SLACK_CONFIRM_NOTE_BLOCK_ID: message.into()
            }
        })),
    )
        .into_response()
}

async fn resolve_slack_thread_run(
    state: &SlackServerState,
    channel_id: &str,
    thread_ts: &str,
) -> Result<Option<RunId>, ProtocolError> {
    let recovery_complete = { state.channel_state.lock().await.recovery_complete };
    if !recovery_complete {
        state.recover_mappings().await?;
    }
    let cached = state
        .correlations
        .lock()
        .await
        .get_thread(channel_id, thread_ts)
        .cloned();
    if let Some(rid) = cached {
        match state
            .bridge
            .call::<_, RunView>(
                "run.get",
                &RunIdParams {
                    run_id: rid.clone(),
                },
            )
            .await
        {
            Ok(view) if matches!(view.status, RunStatus::Running | RunStatus::Waiting) => {
                return Ok(Some(rid));
            }
            Ok(view) => {
                {
                    let mut table = state.correlations.lock().await;
                    table.set_live(&rid, false);
                    if view.status.is_final() {
                        state.channel_state.lock().await.mark_terminal(rid.clone());
                    }
                }
                state.recover_mappings().await?;
                return Ok(state
                    .correlations
                    .lock()
                    .await
                    .get_thread(channel_id, thread_ts)
                    .cloned()
                    .or(Some(rid)));
            }
            Err(err) if err.code == ErrorCode::NotFound => {
                state
                    .correlations
                    .lock()
                    .await
                    .remove_thread_if_matches(channel_id, thread_ts, &rid);
                state.recover_mappings().await?;
                return Ok(state
                    .correlations
                    .lock()
                    .await
                    .get_thread(channel_id, thread_ts)
                    .cloned());
            }
            Err(err) => return Err(err),
        }
    }
    state.recover_mappings().await?;
    Ok(state
        .correlations
        .lock()
        .await
        .get_thread(channel_id, thread_ts)
        .cloned())
}

#[derive(Debug, Deserialize)]
struct SlackEventEnvelope {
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
            return map_err_response(ProtocolError::invalid(
                "invalid_slack_event",
                format!("malformed Slack event JSON: {e}"),
            ));
        }
    };
    if env.kind == "url_verification" {
        return (
            StatusCode::OK,
            Json(json!({ "challenge": env.challenge.unwrap_or_default() })),
        )
            .into_response();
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
    let name = || place::named("event", env.event_id.as_deref().or(ev.ts.as_deref()));
    let in_thread = |thread: Option<&str>| {
        let team = env.team_id.as_deref().or(ev.team.as_deref());
        Place::of_request(team, Some(&channel), thread)
    };
    if ev.kind == "app_mention" {
        match state.bridge.has_workspaces().await {
            Ok(true) => {
                let begins = ev.thread_ts.as_deref().or(ev.ts.as_deref());
                let (place, name) = match (in_thread(begins), name()) {
                    (Ok(place), Ok(name)) => (place, name),
                    (Err(err), _) | (_, Err(err)) => return map_err_response(err),
                };
                return mentions::handle_workspace_mention(&state, &place, &user, &name, &ev.text)
                    .await;
            }
            Ok(false) => {}
            Err(err) => return map_err_response(err),
        }
    }
    let Some(thread_ts) = ev.thread_ts.clone() else {
        return (
            StatusCode::OK,
            Json(json!({ "ok": true, "ignored": "non_thread" })),
        )
            .into_response();
    };
    if let Some(reply) = workspaces::ignore_live_event(&state.bridge).await {
        return reply;
    }
    let run = match resolve_slack_thread_run(&state, &channel, &thread_ts).await {
        Ok(run) => run,
        Err(err) => return map_err_response(err),
    };
    let command = written_command(&ev.text);
    let untracked = || {
        let answer = json!({ "ok": true, "ignored": "untracked_thread" });
        (StatusCode::OK, Json(answer)).into_response()
    };
    if run.is_none() && command.is_none() {
        return untracked();
    }
    if let Err(err) = check_allowed_slack_user(&state.config, &user) {
        return if run.is_none() {
            untracked()
        } else {
            map_err_response(err)
        };
    }
    let person = match (in_thread(Some(&thread_ts)), name()) {
        (Ok(place), Ok(name)) => place.person(&state.bridge, &user, &name),
        (Err(err), _) | (_, Err(err)) => return map_err_response(err),
    };

    let Some(command) = command else {
        return relay_plain_reply(&person, run, ev.text.trim()).await;
    };
    let tell = |outcome| {
        let lines = slack_lines(command, outcome);
        tell_in_thread(&state, channel, thread_ts, user, lines);
    };
    let refused = match relay_thread_command(&person, run.as_ref(), command).await {
        Ok((run_id, applied)) => {
            tell(Ok(&applied));
            return (
                StatusCode::OK,
                Json(json!({ "ok": true, "relayed": true, "run_id": run_id })),
            )
                .into_response();
        }
        Err(refused) => refused,
    };
    let commander = Commander {
        person,
        vouched: false,
    };
    match commander.refusal_to_tell(refused).await {
        Ok(refused) => {
            tell(Err(&refused));
            (
                StatusCode::OK,
                Json(json!({ "ok": true, "relayed": false, "refused": refused })),
            )
                .into_response()
        }
        Err(_) if run.is_none() => untracked(),
        Err(err) => map_err_response(err),
    }
}

/// Relays a reply of `person` that gives no command as a message to the agent of `run`, preserving
/// multi-session disambiguation.
async fn relay_plain_reply(person: &Person, run: Option<RunId>, text: &str) -> Response {
    let Some(run_id) = run.filter(|_| !text.is_empty()) else {
        return (StatusCode::OK, Json(json!({ "ok": true }))).into_response();
    };
    let say = BridgeCommand::Say {
        message: Some(text.to_string()),
        interrupt: false,
        session: None,
    };
    match person.apply(&run_id, say).await {
        Ok(_) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "steered": true, "run_id": run_id })),
        )
            .into_response(),
        Err(err) => map_err_response(err),
    }
}

/// Runs the `command` that `person` wrote in a thread on `run`, the run of the thread.
async fn relay_thread_command(
    person: &Person,
    run: Option<&RunId>,
    command: &str,
) -> Result<(RunId, Applied), ProtocolError> {
    let command = read_in_thread(command)?.command;
    let run_id = run.ok_or_else(|| run_not_found(NO_RUN_IN_THREAD))?;
    if matches!(command, BridgeCommand::Decide { .. }) {
        return Err(ProtocolError::refused(
            "confirmation_modal_required",
            "Slack decisions require the 2-step confirmation modal; click the decision card button or run `/yunta decide`",
        ));
    }
    let applied = person.apply(run_id, command).await?;
    Ok((run_id.clone(), applied))
}

/// Reads a command written in a thread. It names no run: one that did would reach another run, where
/// nobody who reads the thread would see it.
fn read_in_thread(command: &str) -> Result<WrittenCommand, ProtocolError> {
    let written = WrittenCommand::read(command)?;
    if written.run.is_some() {
        return Err(ProtocolError::invalid(
            "unsupported_run_flag",
            "a thread belongs to one run, so its commands take no `--run`; reply in the thread of the run you mean, or send `/yunta` in the channel",
        ));
    }
    Ok(written)
}

/// Tells `user` in private, in the thread of the command they wrote, what became of it. The event
/// does not wait for it: Slack gives an event three seconds, and a rate limit can hold a message
/// for a minute. The command is settled by then, so a message Slack does not take is only logged.
fn tell_in_thread(
    state: &SlackServerState,
    channel: String,
    thread_ts: String,
    user: String,
    lines: Vec<String>,
) {
    let Some(api) = state.api.clone().filter(|_| !lines.is_empty()) else {
        return;
    };
    tokio::spawn(async move {
        let text = lines.join("\n");
        let told = api.post_ephemeral(&channel, &user, Some(&thread_ts), &text);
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
const NO_RUN_IN_THREAD: &str = "no active Yunta run associated with this Slack message thread";

fn run_not_found(why: &str) -> ProtocolError {
    ProtocolError::new(ErrorCode::NotFound, Some("run_not_found"), why)
}

#[derive(Debug, Deserialize)]
struct SlackSlashForm {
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
#[derive(Debug, Clone)]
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
            return map_err_response(ProtocolError::invalid(
                "invalid_slack_form",
                format!("malformed Slack slash command form body: {e}"),
            ));
        }
    };
    if let Err(err) = check_allowed_slack_user(&state.config, &form.user_id) {
        return map_err_response(err);
    }
    let sent_at = headers
        .get("x-slack-request-timestamp")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("0");
    let sent = match SlackCommand::of(form, sent_at) {
        Ok(sent) => sent,
        Err(err) => return map_err_response(err),
    };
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
    match commander.refusal_to_tell(refused).await {
        Ok(refused) => {
            let command = format!("/yunta {}", sent.text.trim());
            let why =
                |command: &str, why: &ProtocolError| slack_lines(command, Err(why)).join("\n");
            ephemeral_reply(&[refusal_in_words(command.trim_end(), &refused, why)])
        }
        // Whoever may not start work there learns that much, and not whether the place is there.
        Err(err) if starts && err.code == ErrorCode::Forbidden => workspaces::unavailable(),
        Err(err) => map_err_response(err),
    }
}

/// The reply of a slash command, which only the person who gave it sees.
fn ephemeral_reply(lines: &[String]) -> Response {
    let reply = json!({ "response_type": "ephemeral", "text": lines.join("\n") });
    (StatusCode::OK, Json(reply)).into_response()
}

/// Runs the slash command `sent` and answers it. An error is why it is refused.
async fn run_slash_command(
    state: &Arc<SlackServerState>,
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
        // Slack hangs up after a few seconds. A run that started is introduced also then.
        let (state, sent, commander) = (Arc::clone(state), sent.clone(), commander.clone());
        let start = async move { start::start_work(&state, &sent, &commander, asked).await };
        let started = tokio::spawn(start).await;
        return started.unwrap_or_else(|error| Err(ProtocolError::internal(error.to_string())));
    }
    let person = &commander.person;
    let choice = match place.thread() {
        Some(thread) => {
            let run = resolve_slack_thread_run(state, place.channel(), thread).await?;
            run.map(RunChoice::Run)
        }
        None => channel::choose_run(person, place, &written).await?,
    };
    let choice = choice.ok_or_else(|| {
        run_not_found(
            "no active Yunta run found for this Slack channel or thread; pass `--run <id>` or reply inside a run thread",
        )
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
                    "Slack `/yunta decide` requires a `trigger_id` to open the 2-step confirmation modal; click a decision button instead",
                ));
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
                suffix: "slash".into(),
            };
            open_slack_confirmation_modal(state, asked, run_id, decision_id, answer).await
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
    let mut open = run.decisions.into_iter().filter(|held| held.open);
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
    message: Option<SlackInteractionMessage>,
    #[serde(default)]
    actions: Vec<SlackInteractionAction>,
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
            return map_err_response(ProtocolError::invalid(
                "invalid_slack_interaction",
                format!("malformed Slack interaction form body: {e}"),
            ));
        }
    };
    let payload: SlackInteractionPayload = match serde_json::from_str(&form.payload) {
        Ok(p) => p,
        Err(e) => {
            return map_err_response(ProtocolError::invalid(
                "invalid_slack_interaction",
                format!("malformed Slack interaction JSON payload: {e}"),
            ));
        }
    };
    if let Err(err) = check_allowed_slack_user(&state.config, &payload.user.id) {
        return map_err_response(err);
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
    let run = match place.thread() {
        Some(thread) => resolve_slack_thread_run(state, place.channel(), thread).await?,
        None => None,
    };
    let run_id = run.ok_or_else(|| run_not_found(NO_RUN_IN_THREAD))?;
    let trigger = payload.trigger_id.as_deref().map(str::trim);
    let Some(trigger) = trigger.filter(|trigger| !trigger.is_empty()) else {
        return Err(ProtocolError::refused(
            "confirmation_modal_required",
            "Slack message shortcut requires a `trigger_id` to open the 2-step confirmation modal",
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
        suffix: "shortcut".into(),
        place,
        person,
    };
    open_slack_confirmation_modal(state, asked, run_id, decision_id, Answer::of(option)).await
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

    let Some(rest) = action.action_id.strip_prefix("yunta:decide:") else {
        return Err(ProtocolError::invalid(
            "unknown_slack_action",
            format!("unsupported Slack action_id `{}`", action.action_id),
        ));
    };
    let Some(raw_val) = value else {
        return Err(ProtocolError::invalid(
            "invalid_slack_action_value",
            "missing action value (`<run_id>:<decision_id>:<option>`)",
        ));
    };
    let mut parts = raw_val.splitn(3, ':');
    let (Some(run_str), Some(dec_str), Some(opt_str)) = (parts.next(), parts.next(), parts.next())
    else {
        return Err(ProtocolError::invalid(
            "invalid_slack_action_value",
            format!("invalid action value `{raw_val}` (action `{rest}`)"),
        ));
    };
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
    open_slack_confirmation_modal(state, asked, run_id, decision_id, Answer::of(option)).await
}

/// A dialog that somebody asks for with a button, a shortcut or a command.
struct Asked {
    place: Place,
    person: Person,
    /// What Slack opens a dialog with.
    trigger: Option<String>,
    /// What tells the click from others, at the end of the name of the confirmation.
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
    let wanted = decision_params(&run_id, &decision_id);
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
    };
    let private_metadata = match serde_json::to_string(&meta) {
        Ok(s) => s,
        Err(err) => {
            state.in_flight_opens.lock().await.remove(&debounce_key);
            return Err(ProtocolError::internal(format!(
                "failed to encode Slack modal metadata: {err}"
            )));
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
            MAX_SLACK_CACHE_ENTRIES,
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

async fn handle_slack_view_submission(
    state: &SlackServerState,
    payload: SlackInteractionPayload,
) -> Response {
    let Some(view) = &payload.view else {
        return view_submission_error_response("Slack view_submission payload missing `view`.");
    };
    if view.callback_id != "yunta:confirm" {
        return (StatusCode::OK, Json(json!({ "response_action": "clear" }))).into_response();
    }
    let meta: SlackConfirmMetadata = match serde_json::from_str(&view.private_metadata) {
        Ok(m) => m,
        Err(err) => {
            return view_submission_error_response(format!(
                "Malformed confirmation metadata: {err}"
            ));
        }
    };
    let modal_note = extract_modal_note_text(view);

    let pending = {
        let guard = state.pending_confirms.lock().await;
        guard.get(&meta.confirm_id).cloned()
    };
    let Some(pending) = pending else {
        return view_submission_error_response(
            "Confirmation modal is unknown, expired, or already submitted (invalid_or_replayed_confirmation).",
        );
    };
    let account = payload
        .team()
        .map(|team| place::account(team, &payload.user.id));
    if account.as_deref() != Some(pending.account.as_str())
        || pending.run_id != meta.run_id
        || pending.decision_id != meta.decision_id
        || pending.answer.option != meta.option
    {
        return view_submission_error_response(
            "Confirmation submission does not match the actor or option that opened this modal (confirmation_actor_mismatch).",
        );
    }

    let now_ms = (state.now_ms)();
    let elapsed_ms = now_ms.saturating_sub(pending.opened_at_ms);
    if elapsed_ms < SLACK_CONFIRM_LOCK_MS {
        return view_submission_error_response(format!(
            "Wait at least {SLACK_CONFIRM_LOCK_MS}ms before confirming (elapsed {elapsed_ms}ms; confirm_lock_active)."
        ));
    }

    // Re-check live run revision and decision state before consuming/committing.
    let live_run: RunView = match state
        .bridge
        .call(
            "run.get",
            &RunIdParams {
                run_id: pending.run_id.clone(),
            },
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return view_submission_error_response(err.to_string()),
    };
    let wanted = decision_params(&pending.run_id, &pending.decision_id);
    let live_dec: DecisionView = match state.bridge.call("decision.get", &wanted).await {
        Ok(d) => d,
        Err(err) => return view_submission_error_response(err.to_string()),
    };
    let live_server: DaemonStatusView = match state.bridge.call("daemon.status", &json!({})).await {
        Ok(status) => status,
        Err(err) => return view_submission_error_response(err.to_string()),
    };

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
        return view_submission_error_response(format!(
            "Decision review changed (modal r{}, live r{}; stale_review_revision). Re-open confirmation to review latest state.",
            pending.review_rev, live_run.revision
        ));
    }

    // Single-use consume before committing.
    let removed = state.pending_confirms.lock().await.remove(&meta.confirm_id);
    if removed.is_none() {
        return view_submission_error_response(
            "Confirmation modal was already submitted (invalid_or_replayed_confirmation).",
        );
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
    };
    match person.decide(answer).await {
        Ok(applied) => {
            let lines = lines_after_command("/yunta decide", Ok(&applied));
            let answer = if lines.is_empty() {
                json!({ "response_action": "clear" })
            } else {
                let view = blocks::build_applied_modal(&lines);
                json!({ "response_action": "update", "view": view })
            };
            (StatusCode::OK, Json(answer)).into_response()
        }
        // What the server says is what to do, and it names the account to link.
        Err(err) if is_not_linked(&err) => view_submission_error_response(err.fix),
        Err(err) => {
            let remedy = match err.code {
                ErrorCode::Forbidden => "An eligible project approver must sign this decision.",
                ErrorCode::Conflict => "Open the latest decision before confirming again.",
                ErrorCode::Unavailable => "Check the run in Yunta before trying again.",
                _ => "Inspect the decision in Yunta.",
            };
            view_submission_error_response(format!("{err} {remedy}"))
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use yunta_bridge::protocol::methods::PROTOCOL_VERSION;

    /// What a server that knows the bridge as `slack` answers it when it connects.
    fn connected(method: &str, id: &Value) -> Response {
        let result = if method == "initialize" {
            json!({
                "protocol_version": PROTOCOL_VERSION,
                "server_version": "0.1.0",
                "capabilities": [],
                "actor_id": "slack",
                "role": "bridge_relay"
            })
        } else {
            json!({ "name": "slack", "title": "Slack", "version": "0.1.0" })
        };
        Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })).into_response()
    }

    async fn connect(address: SocketAddr) -> Bridge {
        let server = format!("http://{address}");
        Bridge::connect(&server, "test-token", &description())
            .await
            .unwrap()
    }

    /// A bridge at work that writes nothing in Slack.
    fn state_of(
        bridge: Bridge,
        correlations: SlackCorrelationTable,
        channel_state: ChannelRunState,
    ) -> SlackServerState {
        SlackServerState {
            config: SlackBridgeConfig {
                listen: ([127, 0, 0, 1], 0).into(),
                signing_secret: "slack-signing-secret".into(),
                bot_user: "yunta-bot".into(),
                default_channel: String::new(),
                allowed_users: BTreeSet::new(),
                place: DefaultPlace::default(),
                public_url: None,
                reader: "bridge-slack".into(),
                poll_interval: Duration::from_millis(25),
                threads: None,
            },
            bridge,
            api: None,
            now_ms: Arc::new(|| 0),
            wall_now_secs: Arc::new(|| 0),
            correlations: Mutex::new(correlations),
            channel_state: Mutex::new(channel_state),
            thread_store_flush_lock: Mutex::default(),
            recovery_lock: Mutex::default(),
            last_action_ms: Mutex::default(),
            in_flight_opens: Mutex::default(),
            pending_confirms: Mutex::default(),
            confirm_seq: AtomicU64::new(1),
        }
    }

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

    #[tokio::test]
    async fn prepare_slack_event_propagates_run_get_failure_even_with_default_channel() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/rpc",
            post(|Json(body): Json<Value>| async move {
                let id = body.get("id").cloned().unwrap_or(json!(1));
                let method = body.get("method").and_then(Value::as_str).unwrap_or("");
                if matches!(method, "initialize" | "bridge.register") {
                    return connected(method, &id);
                }
                (StatusCode::SERVICE_UNAVAILABLE, "temporarily unavailable").into_response()
            }),
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let bridge = connect(addr).await;
        let run_id = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FA3").unwrap();
        let ev = PublicEventRecord {
            position: 1,
            kind: "run_completed".into(),
            run_id,
            payload: json!({}),
        };
        let correlations = Mutex::new(SlackCorrelationTable::default());
        let err = prepare_slack_public_event(&bridge, &ev, "C-DEFAULT", &correlations, None, None)
            .await
            .expect_err(
                "transient run.get failure must propagate instead of falling back to default_channel",
            );
        assert_eq!(err.code, ErrorCode::Unavailable);
        server.abort();
    }

    #[tokio::test]
    async fn recover_slack_mappings_picks_newer_active_run_b_even_when_older_run_a_is_returned_first(
    ) {
        let older_a = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FE1").unwrap();
        let newer_b = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FE2").unwrap();
        let persisted_finished_c = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FE3").unwrap();
        let make_run_json = |id: &RunId, status: RunStatus| {
            serde_json::to_value(RunView {
                target: None,
                id: id.clone(),
                revision: 2,
                workflow: "fix".into(),
                status,
                stop_reason: None,
                outcome: None,
                request: None,
                base_sha: "abc1234".into(),
                head_commit: "def5678".into(),
                branch: None,
                route: yunta_bridge::protocol::views::RouteView::default(),
                tasks: Vec::new(),
                decisions: Vec::new(),
                findings: Vec::new(),
                sessions: Vec::new(),
                usage: yunta_bridge::protocol::views::UsageView {
                    tokens: Default::default(),
                    weighted_tokens: 0,
                    cap: 0,
                    cache_hit_rate: 0.0,
                },
                trees: Vec::new(),
                delivery: Vec::new(),
                pull_request: None,
                receipt: None,
                failures: Vec::new(),
                follows: None,
                worker_recovery: None,
                work_item_fingerprint: Some("slack:T1/C-REC/1700000000.000100".into()),
                project: None,
                stopped_on: None,
            })
            .unwrap()
        };
        let run_a_json = make_run_json(&older_a, RunStatus::Running);
        let run_b_json = make_run_json(&newer_b, RunStatus::Running);
        let run_c_finished_json = make_run_json(&persisted_finished_c, RunStatus::Finished);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/rpc",
            post(move |Json(body): Json<Value>| {
                let run_a_json = run_a_json.clone();
                let run_b_json = run_b_json.clone();
                let run_c_finished_json = run_c_finished_json.clone();
                async move {
                    let id = body.get("id").cloned().unwrap_or(json!(1));
                    let method = body.get("method").and_then(Value::as_str).unwrap_or("");
                    match method {
                        "initialize" | "bridge.register" => connected(method, &id),
                        "run.list" => (
                            StatusCode::OK,
                            Json(json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    // Simulate `updated_at_ms DESC` returning older resumed run A before newer active run B;
                                    // finished run C is excluded from `all: false`.
                                    "items": [run_a_json, run_b_json],
                                    "next_cursor": null
                                }
                            })),
                        )
                            .into_response(),
                        "run.get" => (
                            StatusCode::OK,
                            Json(json!({ "jsonrpc": "2.0", "id": id, "result": run_c_finished_json })),
                        )
                            .into_response(),
                        other => {
                            (StatusCode::BAD_REQUEST, format!("unexpected {other}")).into_response()
                        }
                    }
                }
            }),
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let bridge = connect(addr).await;
        // Seed a persisted thread mapping pointing to newer finished run C on the same thread.
        let mut initial_corr = SlackCorrelationTable::default();
        initial_corr.record_posted_root(
            persisted_finished_c.clone(),
            "C-REC".into(),
            Some("1700000000.000100".into()),
            true,
            Some(false),
            &BTreeSet::new(),
        );
        let correlations = Mutex::new(initial_corr);
        let cstate = Mutex::new(ChannelRunState::default());

        recover_slack_mappings(&bridge, &correlations, &cstate)
            .await
            .unwrap();

        assert!(cstate.lock().await.recovery_complete);
        assert_eq!(
            correlations
                .lock()
                .await
                .get_thread("C-REC", "1700000000.000100"),
            Some(&newer_b),
            "thread recovery must replace persisted newer finished run C with newer active run B even when older active run A appears first in run.list"
        );

        // Replaying `run_started` for newer finished run C must not undo
        // recovery or displace active run B in `correlations`.
        let replay_start_c = PublicEventRecord {
            position: 99,
            kind: "run_started".into(),
            run_id: persisted_finished_c.clone(),
            payload: json!({}),
        };
        apply_slack_poller_lifecycle_event(&bridge, &replay_start_c, &correlations, &cstate)
            .await
            .unwrap();
        assert_eq!(
            correlations
                .lock()
                .await
                .get_thread("C-REC", "1700000000.000100"),
            Some(&newer_b),
            "replayed run_started for newer finished run C must not overwrite active thread target B"
        );
        server.abort();
    }

    #[tokio::test]
    async fn slack_lifecycle_preserves_root_thread_ts_and_full_cache_recovery_protects_live_keys() {
        let active_first = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FG2").unwrap();
        let active_other = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FG3").unwrap();
        let finished_first = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FG4").unwrap();
        let channel_run = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FG5").unwrap();
        let make_run_json = |id: &RunId, status: RunStatus, fp: &str| {
            serde_json::to_value(RunView {
                target: None,
                id: id.clone(),
                revision: 2,
                workflow: "fix".into(),
                status,
                stop_reason: None,
                outcome: None,
                request: None,
                base_sha: "abc1234".into(),
                head_commit: "def5678".into(),
                branch: None,
                route: yunta_bridge::protocol::views::RouteView::default(),
                tasks: Vec::new(),
                decisions: Vec::new(),
                findings: Vec::new(),
                sessions: Vec::new(),
                usage: yunta_bridge::protocol::views::UsageView {
                    tokens: Default::default(),
                    weighted_tokens: 0,
                    cap: 0,
                    cache_hit_rate: 0.0,
                },
                trees: Vec::new(),
                delivery: Vec::new(),
                pull_request: None,
                receipt: None,
                failures: Vec::new(),
                follows: None,
                worker_recovery: None,
                work_item_fingerprint: Some(fp.into()),
                project: None,
                stopped_on: None,
            })
            .unwrap()
        };
        let active_first_json = make_run_json(
            &active_first,
            RunStatus::Running,
            "slack:T1/C-AAA/1700000000.000001",
        );
        let active_other_json = make_run_json(
            &active_other,
            RunStatus::Running,
            "slack:T1/C-ZZZ/1700000000.999999",
        );
        let finished_first_json = make_run_json(
            &finished_first,
            RunStatus::Finished,
            "slack:T1/C-AAA/1700000000.000001",
        );
        // Channel-level `/yunta run` produces a trigger-based fingerprint whose `thread_ts` is `None`.
        let channel_run_json = make_run_json(
            &channel_run,
            RunStatus::Running,
            "slack:T1/C-CHAN/trigger-99",
        );
        let finished_first_str = finished_first.to_string();
        let channel_run_str = channel_run.to_string();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/rpc",
            post(move |Json(body): Json<Value>| {
                let active_first_json = active_first_json.clone();
                let active_other_json = active_other_json.clone();
                let finished_first_json = finished_first_json.clone();
                let channel_run_json = channel_run_json.clone();
                let finished_first_str = finished_first_str.clone();
                let channel_run_str = channel_run_str.clone();
                async move {
                    let id = body.get("id").cloned().unwrap_or(json!(1));
                    let method = body.get("method").and_then(Value::as_str).unwrap_or("");
                    match method {
                        "initialize" | "bridge.register" => connected(method, &id),
                        "run.list" => (
                            StatusCode::OK,
                            Json(json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "items": [active_first_json, channel_run_json, active_other_json],
                                    "next_cursor": null
                                }
                            })),
                        )
                            .into_response(),
                        "run.get" => {
                            let req_id = body
                                .get("params")
                                .and_then(|p| p.get("run_id"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let result = if req_id == finished_first_str {
                                finished_first_json
                            } else if req_id == channel_run_str {
                                channel_run_json
                            } else {
                                return (
                                    StatusCode::OK,
                                    Json(json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "error": { "code": "not_found", "message": "not found" }
                                    })),
                                )
                                    .into_response();
                            };
                            (
                                StatusCode::OK,
                                Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })),
                            )
                                .into_response()
                        }
                        other => {
                            (StatusCode::BAD_REQUEST, format!("unexpected {other}")).into_response()
                        }
                    }
                }
            }),
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let bridge = connect(addr).await;

        // 1. Channel-level `/yunta run` stores its Slack root message timestamp in `correlations`;
        // processing `run_started` / `run_resumed` with a trigger-based fingerprint `(channel, None)`
        // must preserve that established `thread_ts` instead of overwriting it with `None`.
        let mut initial_corr = SlackCorrelationTable::default();
        initial_corr.record_posted_root(
            channel_run.clone(),
            "C-CHAN".into(),
            Some("1700000000.777777".into()),
            true,
            Some(true),
            &BTreeSet::new(),
        );
        let corr = Mutex::new(initial_corr);
        let cstate = Mutex::new(ChannelRunState::default());
        let start_ev = PublicEventRecord {
            position: 10,
            kind: "run_started".into(),
            run_id: channel_run.clone(),
            payload: json!({}),
        };
        apply_slack_poller_lifecycle_event(&bridge, &start_ev, &corr, &cstate)
            .await
            .unwrap();
        assert_eq!(
            corr.lock()
                .await
                .get_run(&channel_run)
                .and_then(|e| e.primary_thread_ts.as_deref()),
            Some("1700000000.777777"),
            "run_started with a channel-only trigger fingerprint must preserve cached root thread_ts"
        );
        assert_eq!(
            corr.lock().await.get_thread("C-CHAN", "1700000000.777777"),
            Some(&channel_run),
            "run_started must keep thread_index linked to the preserved root thread_ts"
        );

        // 2. Full-cache recovery (`MAX_SLACK_CACHE_ENTRIES`): replacing finished `C-AAA` with
        // active `active_first`, protecting a live slash-created root `C-CHAN` (with `ts = None`
        // trigger fingerprint) AND a concurrently submitted live run (with secondary root) not in
        // the `run.list` snapshot, while inserting new live `C-ZZZ` must evict finished runs.
        const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
        let make_fin_id = |idx: usize| {
            let d2 = CROCKFORD[(idx >> 10) & 31] as char;
            let d1 = CROCKFORD[(idx >> 5) & 31] as char;
            let d0 = CROCKFORD[idx & 31] as char;
            RunId::parse(format!("01ARZ3NDEKTSV4RRFFQ69G6{d2}{d1}{d0}")).unwrap()
        };
        let mut full_corr = SlackCorrelationTable::default();
        full_corr.record_posted_root(
            finished_first.clone(),
            "C-AAA".into(),
            Some("1700000000.000001".into()),
            true,
            Some(false),
            &BTreeSet::new(),
        );
        full_corr.record_posted_root(
            channel_run.clone(),
            "C-CHAN".into(),
            Some("1700000000.777777".into()),
            true,
            Some(true),
            &BTreeSet::new(),
        );
        for idx in 2..MAX_SLACK_CACHE_ENTRIES {
            let fin_id = make_fin_id(idx);
            full_corr.record_posted_root(
                fin_id,
                "C-MMM".into(),
                Some(format!("1700000000.{idx:06}")),
                true,
                Some(false),
                &BTreeSet::new(),
            );
        }
        assert_eq!(full_corr.runs.len(), MAX_SLACK_CACHE_ENTRIES);
        let full_corr = Mutex::new(full_corr);
        let full_cstate = Mutex::new(ChannelRunState::default());

        recover_slack_mappings(&bridge, &full_corr, &full_cstate)
            .await
            .unwrap();

        {
            let guard = full_corr.lock().await;
            assert_eq!(guard.runs.len(), MAX_SLACK_CACHE_ENTRIES);
            assert_eq!(
                guard.get_thread("C-AAA", "1700000000.000001"),
                Some(&active_first),
                "full-cache Slack recovery must protect its live replacement for C-AAA from eviction"
            );
            assert_eq!(
                guard.get_thread("C-CHAN", "1700000000.777777"),
                Some(&channel_run),
                "full-cache Slack recovery must protect cached slash-created roots with ts = None fingerprints"
            );
            assert_eq!(
                guard.get_thread("C-ZZZ", "1700000000.999999"),
                Some(&active_other),
                "full-cache Slack recovery must install additional live threads by evicting finished runs"
            );
        }

        // 3. Failed slash-command introduction (`attach_posted_thread_root(..., None, ...)`) must not
        // erase a concurrently established decision-card root timestamp in `correlations`.
        let mut racing_corr = SlackCorrelationTable::default();
        racing_corr.upsert_run(
            channel_run.clone(),
            "C-CHAN".into(),
            Some("1700000000.888888".into()),
            false,
            Some(true),
            &BTreeSet::new(),
            &BTreeSet::new(),
        );
        let state = state_of(bridge, racing_corr, ChannelRunState::default());
        state
            .attach_posted_thread_root("C-CHAN".into(), None, channel_run.clone())
            .await;
        let stored = state
            .correlations
            .lock()
            .await
            .get_run(&channel_run)
            .cloned()
            .expect("correlation entry preserved");
        assert!(stored.slack_origin);
        assert_eq!(
            stored.primary_thread_ts.as_deref(),
            Some("1700000000.888888"),
            "attach_posted_thread_root with None must preserve a concurrently established matching-channel root"
        );
        assert_eq!(
            state
                .correlations
                .lock()
                .await
                .get_thread("C-CHAN", "1700000000.888888"),
            Some(&channel_run),
            "attach_posted_thread_root must ensure thread_index points to the preserved root"
        );

        // 4. Concurrent slash-command intro and poller decision-card roots: in BOTH completion
        // orders, the winning outbound root stays stable while BOTH visible roots resolve inbound.
        // Order A: poller posts root first, then slash intro finishes with a second root.
        state
            .attach_posted_thread_root(
                "C-CHAN".into(),
                Some("1700000000.888889".into()),
                channel_run.clone(),
            )
            .await;
        {
            let guard = state.correlations.lock().await;
            assert_eq!(
                guard
                    .get_run(&channel_run)
                    .and_then(|e| e.primary_thread_ts.as_deref()),
                Some("1700000000.888888"),
                "order A must keep the first established outbound root stable"
            );
            assert_eq!(
                guard.get_thread("C-CHAN", "1700000000.888888"),
                Some(&channel_run)
            );
            assert_eq!(
                guard.get_thread("C-CHAN", "1700000000.888889"),
                Some(&channel_run),
                "order A must also register the concurrent slash root for inbound routing"
            );
        }

        // Order B: slash intro posts root first, then poller finishes with a second root.
        let run_order_b = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FG6").unwrap();
        state
            .record_submitted_run("C-CHAN".into(), None, run_order_b.clone())
            .await;
        state
            .attach_posted_thread_root(
                "C-CHAN".into(),
                Some("1700000000.999901".into()),
                run_order_b.clone(),
            )
            .await;
        record_poller_posted_root(
            &state.correlations,
            &state.channel_state,
            run_order_b.clone(),
            "C-CHAN".into(),
            "1700000000.999902".into(),
            true,
            true,
        )
        .await;
        {
            let guard = state.correlations.lock().await;
            assert_eq!(
                guard
                    .get_run(&run_order_b)
                    .and_then(|e| e.primary_thread_ts.as_deref()),
                Some("1700000000.999901"),
                "order B must keep the first established outbound root stable"
            );
            assert_eq!(
                guard.get_thread("C-CHAN", "1700000000.999901"),
                Some(&run_order_b)
            );
            assert_eq!(
                guard.get_thread("C-CHAN", "1700000000.999902"),
                Some(&run_order_b),
                "order B must also register the concurrent poller root for inbound routing"
            );
        }

        // 5. Persisting and restoring dual-root entries across restart must preserve the
        // established outbound root for BOTH completion orders (earlier root wins vs later root wins).
        let run_later_first = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FG7").unwrap();
        state
            .record_submitted_run("C-CHAN".into(), None, run_later_first.clone())
            .await;
        state
            .attach_posted_thread_root(
                "C-CHAN".into(),
                Some("1700000000.999920".into()),
                run_later_first.clone(),
            )
            .await;
        record_poller_posted_root(
            &state.correlations,
            &state.channel_state,
            run_later_first.clone(),
            "C-CHAN".into(),
            "1700000000.999910".into(),
            true,
            true,
        )
        .await;
        let tmp_dir = tempfile::tempdir().unwrap();
        let store_path = tmp_dir.path().join("slack-threads.json");
        persist_slack_thread_store(
            Some(&store_path),
            &state.thread_store_flush_lock,
            &state.correlations,
        )
        .await;
        let loaded = load_slack_thread_store_async(Some(store_path)).await;
        let mut restored = SlackCorrelationTable::default();
        restored.restore_persisted_records(loaded);
        assert_eq!(
            restored
                .get_run(&channel_run)
                .and_then(|e| e.primary_thread_ts.as_deref()),
            Some("1700000000.888888"),
            "restart must preserve earlier established outbound root when later root also exists"
        );
        assert_eq!(
            restored
                .get_run(&run_order_b)
                .and_then(|e| e.primary_thread_ts.as_deref()),
            Some("1700000000.999901"),
            "restart must preserve slash-first earlier outbound root"
        );
        assert_eq!(
            restored
                .get_run(&run_later_first)
                .and_then(|e| e.primary_thread_ts.as_deref()),
            Some("1700000000.999920"),
            "restart must preserve later established outbound root when an earlier inbound root also exists"
        );
        assert_eq!(
            restored.get_thread("C-CHAN", "1700000000.888889"),
            Some(&channel_run)
        );
        assert_eq!(
            restored.get_thread("C-CHAN", "1700000000.999910"),
            Some(&run_later_first)
        );

        // 6. Full-cache dual-root stress with 4,095 DISTINCT finished RunIds alongside the oldest
        // live run `active_first`: secondary root + unrelated live run + persist + restore WITHOUT
        // startup recovery (verifying provisional `live` eviction protection survives failed
        // startup recovery, and persistence stays `<= MAX_SLACK_CACHE_ENTRIES` even at 4,096 live runs).
        let mut full_dual = SlackCorrelationTable::default();
        let mut initial_dual_cstate = ChannelRunState::default();
        full_dual.record_posted_root(
            active_first.clone(),
            "C-AAA".into(),
            Some("1700000000.000001".into()),
            true,
            Some(true),
            &BTreeSet::new(),
        );
        for idx in 1..MAX_SLACK_CACHE_ENTRIES {
            let fin_id = make_fin_id(idx);
            let fin_ts = format!("1700000000.{idx:06}");
            full_dual.record_posted_root(
                fin_id.clone(),
                "C-MMM".into(),
                Some(fin_ts),
                true,
                Some(false),
                &BTreeSet::new(),
            );
            initial_dual_cstate.mark_terminal(fin_id);
        }
        assert_eq!(full_dual.runs.len(), MAX_SLACK_CACHE_ENTRIES);
        let full_dual = Mutex::new(full_dual);
        let full_dual_cstate = Mutex::new(initial_dual_cstate);
        record_poller_posted_root(
            &full_dual,
            &full_dual_cstate,
            active_first.clone(),
            "C-AAA".into(),
            "1700000000.000002".into(),
            true,
            true,
        )
        .await;
        record_poller_posted_root(
            &full_dual,
            &full_dual_cstate,
            active_other.clone(),
            "C-ZZZ".into(),
            "1700000000.999999".into(),
            true,
            true,
        )
        .await;
        {
            let guard = full_dual.lock().await;
            assert_eq!(guard.runs.len(), MAX_SLACK_CACHE_ENTRIES);
            assert_eq!(
                guard
                    .get_run(&active_first)
                    .and_then(|e| e.primary_thread_ts.as_deref()),
                Some("1700000000.000001"),
                "full-cache insert must evict finished runs rather than oldest live run active_first"
            );
            assert_eq!(
                guard.get_thread("C-AAA", "1700000000.000001"),
                Some(&active_first)
            );
            assert_eq!(
                guard.get_thread("C-AAA", "1700000000.000002"),
                Some(&active_first)
            );
            assert_eq!(
                guard.get_thread("C-ZZZ", "1700000000.999999"),
                Some(&active_other)
            );
        }
        let dual_store_path = tmp_dir.path().join("slack-threads-full.json");
        let dual_flush_lock = Mutex::new(());
        persist_slack_thread_store(Some(&dual_store_path), &dual_flush_lock, &full_dual).await;
        let dual_loaded = load_slack_thread_store_async(Some(dual_store_path)).await;
        assert_eq!(
            dual_loaded.len(),
            MAX_SLACK_CACHE_ENTRIES,
            "persistence must never exceed MAX_SLACK_CACHE_ENTRIES"
        );
        let mut dual_restored = SlackCorrelationTable::default();
        dual_restored.restore_persisted_records(dual_loaded);
        // Simulate failed startup recovery (no `recover_slack_mappings` call yet) followed by a
        // brand-new slash submission: restored provisional `live = true` must protect `active_first`
        // (and BOTH its roots) by evicting a finished `C-MMM` entry instead!
        let new_slash_after_failed_recovery = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FG8").unwrap();
        dual_restored.record_posted_root(
            new_slash_after_failed_recovery.clone(),
            "C-NEW".into(),
            Some("1700000001.000001".into()),
            true,
            Some(true),
            &BTreeSet::new(),
        );
        assert_eq!(dual_restored.runs.len(), MAX_SLACK_CACHE_ENTRIES);
        assert_eq!(
            dual_restored
                .get_run(&active_first)
                .and_then(|e| e.primary_thread_ts.as_deref()),
            Some("1700000000.000001"),
            "provisional restored live flag must protect oldest live run even if startup recovery fails"
        );
        assert_eq!(
            dual_restored.get_thread("C-AAA", "1700000000.000001"),
            Some(&active_first)
        );
        assert_eq!(
            dual_restored.get_thread("C-AAA", "1700000000.000002"),
            Some(&active_first),
            "live secondary root must survive restart and subsequent full-cache insertion"
        );
        assert_eq!(
            dual_restored.get_thread("C-ZZZ", "1700000000.999999"),
            Some(&active_other)
        );
        assert_eq!(
            dual_restored.get_thread("C-NEW", "1700000001.000001"),
            Some(&new_slash_after_failed_recovery)
        );

        // 7. All-live capacity check (4,096 distinct live runs + secondary root + another live
        // insertion): persisted count remains strictly bounded at `MAX_SLACK_CACHE_ENTRIES`.
        let mut all_live = SlackCorrelationTable::default();
        all_live.record_posted_root(
            active_first.clone(),
            "C-AAA".into(),
            Some("1700000000.000001".into()),
            true,
            Some(true),
            &BTreeSet::new(),
        );
        all_live.record_posted_root(
            active_first.clone(),
            "C-AAA".into(),
            Some("1700000000.000002".into()),
            true,
            Some(true),
            &BTreeSet::new(),
        );
        for idx in 1..MAX_SLACK_CACHE_ENTRIES {
            let live_id = make_fin_id(idx);
            all_live.record_posted_root(
                live_id,
                "C-LIVE".into(),
                Some(format!("1700000000.{idx:06}")),
                true,
                Some(true),
                &BTreeSet::new(),
            );
        }
        all_live.record_posted_root(
            active_other,
            "C-ZZZ".into(),
            Some("1700000000.999999".into()),
            true,
            Some(true),
            &BTreeSet::new(),
        );
        assert_eq!(all_live.runs.len(), MAX_SLACK_CACHE_ENTRIES);
        assert!(
            all_live.to_persisted_records().len() <= MAX_SLACK_CACHE_ENTRIES,
            "all-live store with secondary roots must never exceed MAX_SLACK_CACHE_ENTRIES on disk"
        );

        // 8. Concurrent post-snapshot live slash run (with secondary root) must survive a
        // full-cache recovery merge that evicts finished entries instead of the concurrent run.
        let mut conc_table = SlackCorrelationTable::default();
        for idx in 1..MAX_SLACK_CACHE_ENTRIES {
            let fin_id = make_fin_id(idx);
            conc_table.record_posted_root(
                fin_id,
                "C-MMM".into(),
                Some(format!("1700000000.{idx:06}")),
                true,
                Some(false),
                &BTreeSet::new(),
            );
        }
        let stale_pre_snapshot_live = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FG0").unwrap();
        conc_table.record_posted_root(
            stale_pre_snapshot_live.clone(),
            "C-OLD".into(),
            Some("1700000000.000000".into()),
            true,
            Some(true),
            &BTreeSet::new(),
        );
        let started_seq = conc_table.write_seq;
        // Post-snapshot concurrent slash submission with both primary and secondary roots:
        let concurrent_slash = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FG1").unwrap();
        conc_table.record_posted_root(
            concurrent_slash.clone(),
            "C-AAA".into(),
            Some("1700000000.000001".into()),
            true,
            Some(true),
            &BTreeSet::new(),
        );
        conc_table.record_posted_root(
            concurrent_slash.clone(),
            "C-AAA".into(),
            Some("1700000000.000002".into()),
            true,
            Some(true),
            &BTreeSet::new(),
        );
        // Recovery completes with a snapshot containing only `active_first` (not `concurrent_slash`):
        let nonterminal_snapshot = BTreeSet::from([active_first.clone()]);
        conc_table.clear_stale_pre_snapshot_live(started_seq, &nonterminal_snapshot);
        assert!(
            !conc_table
                .get_run(&stale_pre_snapshot_live)
                .is_some_and(|r| r.live),
            "stale pre-snapshot provisional live flag absent from snapshot must clear"
        );
        assert!(
            conc_table
                .get_run(&concurrent_slash)
                .is_some_and(|r| r.live),
            "post-snapshot concurrent slash run must retain live = true across recovery"
        );
        conc_table.upsert_run(
            active_first.clone(),
            "C-ZZZ".into(),
            Some("1700000000.999999".into()),
            true,
            Some(true),
            &nonterminal_snapshot,
            &BTreeSet::new(),
        );
        conc_table.bind_thread("C-ZZZ".into(), "1700000000.999999".into(), active_first);
        assert_eq!(conc_table.runs.len(), MAX_SLACK_CACHE_ENTRIES);
        assert_eq!(
            conc_table.get_thread("C-AAA", "1700000000.000001"),
            Some(&concurrent_slash),
            "concurrent live slash primary root must survive full-cache recovery"
        );
        assert_eq!(
            conc_table.get_thread("C-AAA", "1700000000.000002"),
            Some(&concurrent_slash),
            "concurrent live slash secondary root must survive full-cache recovery"
        );
        server.abort();
    }

    #[tokio::test]
    async fn slack_table_revalidates_secondary_roots_preserves_concurrent_resume_bounds_index_and_skips_finished_overflow(
    ) {
        let active_a = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FH1").unwrap();
        let stopped_then_resumed_b = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FH2").unwrap();
        let finished_on_secondary_c = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FH3").unwrap();
        let make_run_json = |id: &RunId, status: RunStatus, fp: &str| {
            serde_json::to_value(RunView {
                target: None,
                id: id.clone(),
                revision: 2,
                workflow: "fix".into(),
                status,
                stop_reason: None,
                outcome: None,
                request: None,
                base_sha: "abc1234".into(),
                head_commit: "def5678".into(),
                branch: None,
                route: yunta_bridge::protocol::views::RouteView::default(),
                tasks: Vec::new(),
                decisions: Vec::new(),
                findings: Vec::new(),
                sessions: Vec::new(),
                usage: yunta_bridge::protocol::views::UsageView {
                    tokens: Default::default(),
                    weighted_tokens: 0,
                    cap: 0,
                    cache_hit_rate: 0.0,
                },
                trees: Vec::new(),
                delivery: Vec::new(),
                pull_request: None,
                receipt: None,
                failures: Vec::new(),
                follows: None,
                worker_recovery: None,
                work_item_fingerprint: Some(fp.into()),
                project: None,
                stopped_on: None,
            })
            .unwrap()
        };
        let run_a_json = make_run_json(
            &active_a,
            RunStatus::Running,
            "slack:T1/C-SEC/1700000000.000100",
        );
        // `run.list` snapshot observes B as Stopped before B concurrently resumes.
        let run_b_stopped_json = make_run_json(
            &stopped_then_resumed_b,
            RunStatus::Stopped,
            "slack:T1/C-SEC/1700000000.000100",
        );
        let run_c_finished_json = make_run_json(
            &finished_on_secondary_c,
            RunStatus::Finished,
            "slack:T1/C-SEC/1700000000.000200",
        );
        let run_c_str = finished_on_secondary_c.to_string();

        let list_entered = Arc::new(tokio::sync::Notify::new());
        let list_release = Arc::new(tokio::sync::Notify::new());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/rpc",
            post({
                let list_entered = Arc::clone(&list_entered);
                let list_release = Arc::clone(&list_release);
                move |Json(body): Json<Value>| {
                    let run_a_json = run_a_json.clone();
                    let run_b_stopped_json = run_b_stopped_json.clone();
                    let run_c_finished_json = run_c_finished_json.clone();
                    let run_c_str = run_c_str.clone();
                    let list_entered = Arc::clone(&list_entered);
                    let list_release = Arc::clone(&list_release);
                    async move {
                        let id = body.get("id").cloned().unwrap_or(json!(1));
                        let method = body.get("method").and_then(Value::as_str).unwrap_or("");
                        match method {
                            "initialize" | "bridge.register" => connected(method, &id),
                            "run.list" => {
                                list_entered.notify_one();
                                list_release.notified().await;
                                (
                                    StatusCode::OK,
                                    Json(json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {
                                            "items": [run_a_json, run_b_stopped_json],
                                            "next_cursor": null
                                        }
                                    })),
                                )
                                    .into_response()
                            }
                            "run.get" => {
                                let req_id = body
                                    .get("params")
                                    .and_then(|p| p.get("run_id"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                if req_id == run_c_str {
                                    (
                                        StatusCode::OK,
                                        Json(json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": run_c_finished_json
                                        })),
                                    )
                                        .into_response()
                                } else {
                                    (
                                        StatusCode::BAD_REQUEST,
                                        format!("unexpected run.get {req_id}"),
                                    )
                                        .into_response()
                                }
                            }
                            other => (StatusCode::BAD_REQUEST, format!("unexpected {other}"))
                                .into_response(),
                        }
                    }
                }
            }),
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let bridge = connect(addr).await;

        // 1 & 2. Seed active A with primary `1700000000.000100` AND secondary `1700000000.000200`,
        // with newer finished C currently colliding on A's secondary root `1700000000.000200`.
        // While `run.list` is paused (having observed B as Stopped), B resumes concurrently and
        // binds `1700000000.000100` with `live = true` (`updated_seq > started_seq`).
        let mut initial = SlackCorrelationTable::default();
        initial.record_posted_root(
            active_a.clone(),
            "C-SEC".into(),
            Some("1700000000.000100".into()),
            true,
            Some(true),
            &BTreeSet::new(),
        );
        initial.record_posted_root(
            active_a.clone(),
            "C-SEC".into(),
            Some("1700000000.000200".into()),
            true,
            Some(true),
            &BTreeSet::new(),
        );
        initial.record_posted_root(
            finished_on_secondary_c.clone(),
            "C-SEC".into(),
            Some("1700000000.000200".into()),
            true,
            Some(true),
            &BTreeSet::new(),
        );
        initial.set_live(&finished_on_secondary_c, false);
        assert_eq!(
            initial.get_thread("C-SEC", "1700000000.000200"),
            Some(&finished_on_secondary_c)
        );
        let correlations = Arc::new(Mutex::new(initial));
        let cstate = Arc::new(Mutex::new(ChannelRunState::default()));

        let rec_task = tokio::spawn({
            let bridge = bridge.clone();
            let correlations = Arc::clone(&correlations);
            let cstate = Arc::clone(&cstate);
            async move { recover_slack_mappings(&bridge, &correlations, &cstate).await }
        });
        list_entered.notified().await;
        // Concurrent post-snapshot resume of B on primary thread `1700000000.000100`:
        correlations.lock().await.record_posted_root(
            stopped_then_resumed_b.clone(),
            "C-SEC".into(),
            Some("1700000000.000100".into()),
            true,
            Some(true),
            &BTreeSet::new(),
        );
        list_release.notify_one();
        rec_task.await.unwrap().unwrap();

        {
            let guard = correlations.lock().await;
            assert_eq!(
                guard.get_thread("C-SEC", "1700000000.000200"),
                Some(&active_a),
                "recovery must revalidate finished collisions on secondary roots and restore active A"
            );
            assert_eq!(
                guard.get_thread("C-SEC", "1700000000.000100"),
                Some(&stopped_then_resumed_b),
                "recovery must not overwrite concurrently resumed newer run B with older active A"
            );
            assert!(
                guard
                    .get_run(&stopped_then_resumed_b)
                    .is_some_and(|r| r.live),
                "concurrently resumed run B must keep live = true after recovery"
            );
        }

        // 3. Derived `thread_index` must bind ONLY roots retained by the run record (capped at
        // `1 + MAX_EXTRA_THREAD_ROOTS_PER_RUN`), never leaving orphaned excess keys on eviction.
        let mut bounded = SlackCorrelationTable::default();
        for idx in 0..(MAX_EXTRA_THREAD_ROOTS_PER_RUN + 3) {
            bounded.record_posted_root(
                active_a.clone(),
                "C-CAP".into(),
                Some(format!("1700000000.00010{idx}")),
                true,
                Some(true),
                &BTreeSet::new(),
            );
        }
        assert_eq!(
            bounded.thread_index.len(),
            1 + MAX_EXTRA_THREAD_ROOTS_PER_RUN,
            "excess roots beyond MAX_EXTRA_THREAD_ROOTS_PER_RUN must not be indexed"
        );
        bounded.remove_run(&active_a);
        assert!(
            bounded.thread_index.is_empty(),
            "evicting a run must remove every thread_index entry it created"
        );

        // 4. Oversized restoration (4,096 live records followed by 1 finished record) must skip
        // the trailing finished record and never evict any live record.
        const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
        let mut oversized = Vec::with_capacity(MAX_SLACK_CACHE_ENTRIES + 1);
        let first_live = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G7000").unwrap();
        oversized.push(PersistedSlackRunRecord {
            channel: "C-AAA".into(),
            thread_ts: "1700000000.000000".into(),
            extra_thread_ts: Vec::new(),
            run_id: first_live.clone(),
            slack_origin: true,
            live: true,
            introduced: false,
        });
        for idx in 1..MAX_SLACK_CACHE_ENTRIES {
            let d2 = CROCKFORD[(idx >> 10) & 31] as char;
            let d1 = CROCKFORD[(idx >> 5) & 31] as char;
            let d0 = CROCKFORD[idx & 31] as char;
            let rid = RunId::parse(format!("01ARZ3NDEKTSV4RRFFQ69G7{d2}{d1}{d0}")).unwrap();
            oversized.push(PersistedSlackRunRecord {
                channel: "C-LIVE".into(),
                thread_ts: format!("1700000000.{idx:06}"),
                extra_thread_ts: Vec::new(),
                run_id: rid,
                slack_origin: true,
                live: true,
                introduced: false,
            });
        }
        let trailing_finished = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G8ZZZ").unwrap();
        oversized.push(PersistedSlackRunRecord {
            channel: "C-FIN".into(),
            thread_ts: "1700000000.999999".into(),
            extra_thread_ts: Vec::new(),
            run_id: trailing_finished.clone(),
            slack_origin: true,
            live: false,
            introduced: false,
        });
        let mut restored = SlackCorrelationTable::default();
        restored.restore_persisted_records(oversized);
        assert_eq!(restored.runs.len(), MAX_SLACK_CACHE_ENTRIES);
        assert!(
            restored.get_run(&first_live).is_some(),
            "oversized restore must never evict a live record in favor of a trailing finished record"
        );
        assert!(
            restored.get_run(&trailing_finished).is_none(),
            "trailing finished record must be skipped when all capacity holds live runs"
        );
        server.abort();
    }

    #[tokio::test]
    async fn slack_recovery_preserves_reval_resume_honors_concurrent_stop_and_unlinks_channel_switch(
    ) {
        let active_a = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FJ1").unwrap();
        let stopped_mid_scan_b = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FJ2").unwrap();
        let reval_resumed_c = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FJ3").unwrap();
        let make_run_json = |id: &RunId, status: RunStatus, fp: &str| {
            serde_json::to_value(RunView {
                target: None,
                id: id.clone(),
                revision: 2,
                workflow: "fix".into(),
                status,
                stop_reason: None,
                outcome: None,
                request: None,
                base_sha: "abc1234".into(),
                head_commit: "def5678".into(),
                branch: None,
                route: yunta_bridge::protocol::views::RouteView::default(),
                tasks: Vec::new(),
                decisions: Vec::new(),
                findings: Vec::new(),
                sessions: Vec::new(),
                usage: yunta_bridge::protocol::views::UsageView {
                    tokens: Default::default(),
                    weighted_tokens: 0,
                    cap: 0,
                    cache_hit_rate: 0.0,
                },
                trees: Vec::new(),
                delivery: Vec::new(),
                pull_request: None,
                receipt: None,
                failures: Vec::new(),
                follows: None,
                worker_recovery: None,
                work_item_fingerprint: Some(fp.into()),
                project: None,
                stopped_on: None,
            })
            .unwrap()
        };
        let run_a_json = make_run_json(
            &active_a,
            RunStatus::Running,
            "slack:T1/C-STOP/1700000000.000100",
        );
        // Snapshot observes B as Running before B stops mid-scan.
        let run_b_running_json = make_run_json(
            &stopped_mid_scan_b,
            RunStatus::Running,
            "slack:T1/C-STOP/1700000000.000100",
        );
        let run_b_stopped_json = make_run_json(
            &stopped_mid_scan_b,
            RunStatus::Stopped,
            "slack:T1/C-STOP/1700000000.000100",
        );
        let run_b_str = stopped_mid_scan_b.to_string();
        // Secondary thread collision candidate C (absent from `run.list`) is observed Stopped by
        // `run.get` while concurrently resuming during that lookup.
        let run_c_stopped_json = make_run_json(
            &reval_resumed_c,
            RunStatus::Stopped,
            "slack:T1/C-STOP/1700000000.000200",
        );
        let run_c_str = reval_resumed_c.to_string();

        let reval_entered = Arc::new(tokio::sync::Notify::new());
        let reval_release = Arc::new(tokio::sync::Notify::new());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/rpc",
            post({
                let reval_entered = Arc::clone(&reval_entered);
                let reval_release = Arc::clone(&reval_release);
                move |Json(body): Json<Value>| {
                    let run_a_json = run_a_json.clone();
                    let run_b_running_json = run_b_running_json.clone();
                    let run_b_stopped_json = run_b_stopped_json.clone();
                    let run_b_str = run_b_str.clone();
                    let run_c_stopped_json = run_c_stopped_json.clone();
                    let run_c_str = run_c_str.clone();
                    let reval_entered = Arc::clone(&reval_entered);
                    let reval_release = Arc::clone(&reval_release);
                    async move {
                        let id = body.get("id").cloned().unwrap_or(json!(1));
                        let method = body.get("method").and_then(Value::as_str).unwrap_or("");
                        match method {
                            "initialize" | "bridge.register" => connected(method, &id),
                            "run.list" => (
                                StatusCode::OK,
                                Json(json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "items": [run_a_json, run_b_running_json],
                                        "next_cursor": null
                                    }
                                })),
                            )
                                .into_response(),
                            "run.get" => {
                                let req_id = body
                                    .get("params")
                                    .and_then(|p| p.get("run_id"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                if req_id == run_c_str {
                                    reval_entered.notify_one();
                                    reval_release.notified().await;
                                    (
                                        StatusCode::OK,
                                        Json(json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": run_c_stopped_json
                                        })),
                                    )
                                        .into_response()
                                } else if req_id == run_b_str {
                                    (
                                        StatusCode::OK,
                                        Json(json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": run_b_stopped_json
                                        })),
                                    )
                                        .into_response()
                                } else {
                                    (
                                        StatusCode::BAD_REQUEST,
                                        format!("unexpected run.get {req_id}"),
                                    )
                                        .into_response()
                                }
                            }
                            other => (StatusCode::BAD_REQUEST, format!("unexpected {other}"))
                                .into_response(),
                        }
                    }
                }
            }),
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let bridge = connect(addr).await;

        let mut initial = SlackCorrelationTable::default();
        // Active A owns primary `1700000000.000100` and secondary `1700000000.000200`.
        initial.record_posted_root(
            active_a.clone(),
            "C-STOP".into(),
            Some("1700000000.000100".into()),
            true,
            Some(true),
            &BTreeSet::new(),
        );
        initial.record_posted_root(
            active_a.clone(),
            "C-STOP".into(),
            Some("1700000000.000200".into()),
            true,
            Some(true),
            &BTreeSet::new(),
        );
        // Newer C (absent from `run.list`) took over `1700000000.000200` while live, then stopped.
        initial.record_posted_root(
            reval_resumed_c.clone(),
            "C-STOP".into(),
            Some("1700000000.000200".into()),
            true,
            Some(true),
            &BTreeSet::new(),
        );
        initial.set_live(&reval_resumed_c, false);
        let correlations = Arc::new(Mutex::new(initial));
        let cstate = Arc::new(Mutex::new(ChannelRunState::default()));

        let rec_task = tokio::spawn({
            let bridge = bridge.clone();
            let correlations = Arc::clone(&correlations);
            let cstate = Arc::clone(&cstate);
            async move { recover_slack_mappings(&bridge, &correlations, &cstate).await }
        });
        reval_entered.notified().await;
        // 1. While `run.get(C)` is in flight, C resumes concurrently (`live = true`, `updated_seq > reval_started_seq`).
        correlations.lock().await.set_live(&reval_resumed_c, true);
        // 2. Simultaneously, uncached snapshot-active B stops via `run_stopped` mid-recovery AND
        // goes through `prepare_slack_public_event` (creating B with `updated_seq = 0` and an
        // existing thread timestamp so root recording is bypassed). Recovery must STILL observe
        // `stopped_seq` independently of record existence and must NOT resurrect B as live.
        let stop_b_ev = PublicEventRecord {
            position: 50,
            kind: "run_stopped".into(),
            run_id: stopped_mid_scan_b.clone(),
            payload: json!({}),
        };
        let (is_final, is_stopped) =
            apply_slack_poller_lifecycle_event(&bridge, &stop_b_ev, &correlations, &cstate)
                .await
                .unwrap();
        assert!(!is_final && is_stopped);
        let stop_post = prepare_slack_public_event(
            &bridge,
            &stop_b_ev,
            "C-STOP",
            &correlations,
            Some(&cstate),
            None,
        )
        .await
        .unwrap()
        .expect("prepared stop notification");
        assert_eq!(stop_post.thread_ts.as_deref(), Some("1700000000.000100"));
        reval_release.notify_one();
        rec_task.await.unwrap().unwrap();

        {
            let guard = correlations.lock().await;
            assert_eq!(
                guard.get_thread("C-STOP", "1700000000.000200"),
                Some(&reval_resumed_c),
                "recovery must not undo a concurrent resume of revalidation candidate C"
            );
            assert!(
                guard.get_run(&reval_resumed_c).is_some_and(|r| r.live),
                "revalidation candidate C resumed mid-lookup must remain live"
            );
            assert_eq!(
                guard.get_thread("C-STOP", "1700000000.000100"),
                Some(&active_a),
                "snapshot-active B stopped mid-recovery must not displace active A"
            );
            assert!(
                !guard.get_run(&stopped_mid_scan_b).is_some_and(|r| r.live),
                "snapshot-active B stopped mid-recovery must not be resurrected as live"
            );
        }

        // Also verify `record_poller_posted_root(..., is_live = false)` for a stop notification
        // root preserves `live = false` and never clears `stopped_seq`.
        record_poller_posted_root(
            &correlations,
            &cstate,
            stopped_mid_scan_b.clone(),
            "C-STOP".into(),
            "1700000000.000150".into(),
            true,
            false,
        )
        .await;
        assert!(
            !correlations
                .lock()
                .await
                .get_run(&stopped_mid_scan_b)
                .is_some_and(|r| r.live),
            "posting a stop notification root must never resurrect a stopped run"
        );

        // 3. Channel replacement in `upsert_run` must unlink the old channel's thread mapping
        // without re-selecting the departing run.
        let mut switch_table = SlackCorrelationTable::default();
        switch_table.record_posted_root(
            active_a.clone(),
            "C-DEFAULT".into(),
            Some("1700000000.555555".into()),
            false,
            Some(true),
            &BTreeSet::new(),
        );
        switch_table.record_posted_root(
            active_a.clone(),
            "C-SLACK".into(),
            Some("1700000000.666666".into()),
            true,
            Some(true),
            &BTreeSet::new(),
        );
        assert_eq!(
            switch_table.get_thread("C-DEFAULT", "1700000000.555555"),
            None,
            "channel switch must unlink the old channel root without re-selecting the departing run"
        );
        assert_eq!(
            switch_table.get_thread("C-SLACK", "1700000000.666666"),
            Some(&active_a)
        );
        switch_table.remove_run(&active_a);
        assert!(
            switch_table.thread_index.is_empty(),
            "evicting the switched run must leave zero orphaned thread_index entries"
        );

        // 4. Overlapping recoveries R1 (observes B stopped) and R2 (observes B resumed) in BOTH
        // commit orders:
        //   - Order A: R1 commits first, then R2 commits (R1 must not advance `write_seq`).
        //   - Order B: R2 commits first, then R1 commits (superseded R1 must not overwrite R2).
        let overlap_list_calls = Arc::new(AtomicU64::new(0));
        let r1_fetched = Arc::new(tokio::sync::Notify::new());
        let r1_release = Arc::new(tokio::sync::Notify::new());
        let r2_fetched = Arc::new(tokio::sync::Notify::new());
        let r2_release = Arc::new(tokio::sync::Notify::new());
        let run_a_ov = make_run_json(
            &active_a,
            RunStatus::Running,
            "slack:T1/C-OV/1700000000.000300",
        );
        let run_b_stopped_ov = make_run_json(
            &stopped_mid_scan_b,
            RunStatus::Stopped,
            "slack:T1/C-OV/1700000000.000300",
        );
        let run_b_running_ov = make_run_json(
            &stopped_mid_scan_b,
            RunStatus::Running,
            "slack:T1/C-OV/1700000000.000300",
        );
        let ov_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ov_addr = ov_listener.local_addr().unwrap();
        let ov_app = Router::new().route(
            "/rpc",
            post({
                let overlap_list_calls = Arc::clone(&overlap_list_calls);
                let r1_fetched = Arc::clone(&r1_fetched);
                let r1_release = Arc::clone(&r1_release);
                let r2_fetched = Arc::clone(&r2_fetched);
                let r2_release = Arc::clone(&r2_release);
                move |Json(body): Json<Value>| {
                    let overlap_list_calls = Arc::clone(&overlap_list_calls);
                    let r1_fetched = Arc::clone(&r1_fetched);
                    let r1_release = Arc::clone(&r1_release);
                    let r2_fetched = Arc::clone(&r2_fetched);
                    let r2_release = Arc::clone(&r2_release);
                    let run_a_ov = run_a_ov.clone();
                    let run_b_stopped_ov = run_b_stopped_ov.clone();
                    let run_b_running_ov = run_b_running_ov.clone();
                    async move {
                        let id = body.get("id").cloned().unwrap_or(json!(1));
                        let method = body.get("method").and_then(Value::as_str).unwrap_or("");
                        match method {
                            "initialize" | "bridge.register" => connected(method, &id),
                            "run.list" => {
                                let call_no = overlap_list_calls.fetch_add(1, Ordering::SeqCst);
                                if call_no.is_multiple_of(2) {
                                    // R1 observes B stopped; gated by `r1_release`.
                                    r1_fetched.notify_one();
                                    r1_release.notified().await;
                                    (
                                        StatusCode::OK,
                                        Json(json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": {
                                                "items": [run_a_ov, run_b_stopped_ov],
                                                "next_cursor": null
                                            }
                                        })),
                                    )
                                        .into_response()
                                } else {
                                    // R2 observes B resumed; gated by `r2_release`.
                                    r2_fetched.notify_one();
                                    r2_release.notified().await;
                                    (
                                        StatusCode::OK,
                                        Json(json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": {
                                                "items": [run_a_ov, run_b_running_ov],
                                                "next_cursor": null
                                            }
                                        })),
                                    )
                                        .into_response()
                                }
                            }
                            other => (StatusCode::BAD_REQUEST, format!("unexpected {other}"))
                                .into_response(),
                        }
                    }
                }
            }),
        );
        let ov_server = tokio::spawn(async move {
            let _ = axum::serve(ov_listener, ov_app).await;
        });
        let ov_bridge = connect(ov_addr).await;
        for r2_commits_first in [false, true] {
            let ov_corr = Arc::new(Mutex::new(SlackCorrelationTable::default()));
            let ov_cstate = Arc::new(Mutex::new(ChannelRunState::default()));
            let r1_task = tokio::spawn({
                let ov_bridge = ov_bridge.clone();
                let ov_corr = Arc::clone(&ov_corr);
                let ov_cstate = Arc::clone(&ov_cstate);
                async move { recover_slack_mappings(&ov_bridge, &ov_corr, &ov_cstate).await }
            });
            r1_fetched.notified().await;
            let r2_task = tokio::spawn({
                let ov_bridge = ov_bridge.clone();
                let ov_corr = Arc::clone(&ov_corr);
                let ov_cstate = Arc::clone(&ov_cstate);
                async move { recover_slack_mappings(&ov_bridge, &ov_corr, &ov_cstate).await }
            });
            r2_fetched.notified().await;
            if r2_commits_first {
                r2_release.notify_one();
                r2_task.await.unwrap().unwrap();
                r1_release.notify_one();
                r1_task.await.unwrap().unwrap();
            } else {
                r1_release.notify_one();
                r1_task.await.unwrap().unwrap();
                r2_release.notify_one();
                r2_task.await.unwrap().unwrap();
            }
            let guard = ov_corr.lock().await;
            assert_eq!(
                guard.get_thread("C-OV", "1700000000.000300"),
                Some(&stopped_mid_scan_b),
                "overlapping recoveries must preserve fresher resumed B regardless of commit order (r2_commits_first={r2_commits_first})"
            );
            assert!(
                guard.get_run(&stopped_mid_scan_b).is_some_and(|r| r.live),
                "resumed B from R2 must stay live regardless of commit order (r2_commits_first={r2_commits_first})"
            );
        }
        ov_server.abort();

        // 5. Overlapping recovery where R1 observes A + newer B active, B finishes, R2 observes
        // only A plus an unrelated revalidation, R1 commits B while R2 awaits revalidation, and
        // R2 commits: R2 must classify stale R1-installed B as absent/inactive so active A wins.
        let r36_unrel_active = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FK1").unwrap();
        let r36_unrel_fin = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FK2").unwrap();
        let r36_calls = Arc::new(AtomicU64::new(0));
        let r36_r1_ready = Arc::new(tokio::sync::Notify::new());
        let r36_r1_release = Arc::new(tokio::sync::Notify::new());
        let r36_r2_reval_entered = Arc::new(tokio::sync::Notify::new());
        let r36_r2_reval_release = Arc::new(tokio::sync::Notify::new());
        let r36_a_json = make_run_json(
            &active_a,
            RunStatus::Running,
            "slack:T1/C-R36/1700000000.000400",
        );
        let r36_b_json = make_run_json(
            &stopped_mid_scan_b,
            RunStatus::Running,
            "slack:T1/C-R36/1700000000.000400",
        );
        let r36_unrel_a_json = make_run_json(
            &r36_unrel_active,
            RunStatus::Running,
            "slack:T1/C-UNREL/1700000000.000401",
        );
        let r36_unrel_fin_json = make_run_json(
            &r36_unrel_fin,
            RunStatus::Finished,
            "slack:T1/C-UNREL/1700000000.000401",
        );
        let r36_unrel_fin_str = r36_unrel_fin.to_string();
        let r36_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let r36_addr = r36_listener.local_addr().unwrap();
        let r36_app = Router::new().route(
            "/rpc",
            post({
                let r36_calls = Arc::clone(&r36_calls);
                let r36_r1_ready = Arc::clone(&r36_r1_ready);
                let r36_r1_release = Arc::clone(&r36_r1_release);
                let r36_r2_reval_entered = Arc::clone(&r36_r2_reval_entered);
                let r36_r2_reval_release = Arc::clone(&r36_r2_reval_release);
                move |Json(body): Json<Value>| {
                    let r36_calls = Arc::clone(&r36_calls);
                    let r36_r1_ready = Arc::clone(&r36_r1_ready);
                    let r36_r1_release = Arc::clone(&r36_r1_release);
                    let r36_r2_reval_entered = Arc::clone(&r36_r2_reval_entered);
                    let r36_r2_reval_release = Arc::clone(&r36_r2_reval_release);
                    let r36_a_json = r36_a_json.clone();
                    let r36_b_json = r36_b_json.clone();
                    let r36_unrel_a_json = r36_unrel_a_json.clone();
                    let r36_unrel_fin_json = r36_unrel_fin_json.clone();
                    let r36_unrel_fin_str = r36_unrel_fin_str.clone();
                    async move {
                        let id = body.get("id").cloned().unwrap_or(json!(1));
                        let method = body.get("method").and_then(Value::as_str).unwrap_or("");
                        match method {
                            "initialize" | "bridge.register" => connected(method, &id),
                            "run.list" => {
                                let n = r36_calls.fetch_add(1, Ordering::SeqCst);
                                if n == 0 {
                                    r36_r1_ready.notify_one();
                                    r36_r1_release.notified().await;
                                    (
                                        StatusCode::OK,
                                        Json(json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": {
                                                "items": [r36_a_json, r36_b_json],
                                                "next_cursor": null
                                            }
                                        })),
                                    )
                                        .into_response()
                                } else {
                                    (
                                        StatusCode::OK,
                                        Json(json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": {
                                                "items": [r36_a_json, r36_unrel_a_json],
                                                "next_cursor": null
                                            }
                                        })),
                                    )
                                        .into_response()
                                }
                            }
                            "run.get" => {
                                let req_id = body
                                    .get("params")
                                    .and_then(|p| p.get("run_id"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                if req_id == r36_unrel_fin_str {
                                    r36_r2_reval_entered.notify_one();
                                    r36_r2_reval_release.notified().await;
                                    (
                                        StatusCode::OK,
                                        Json(json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": r36_unrel_fin_json
                                        })),
                                    )
                                        .into_response()
                                } else {
                                    (
                                        StatusCode::BAD_REQUEST,
                                        format!("unexpected run.get {req_id}"),
                                    )
                                        .into_response()
                                }
                            }
                            other => (StatusCode::BAD_REQUEST, format!("unexpected {other}"))
                                .into_response(),
                        }
                    }
                }
            }),
        );
        let r36_server = tokio::spawn(async move {
            let _ = axum::serve(r36_listener, r36_app).await;
        });
        let r36_bridge = connect(r36_addr).await;
        let mut r36_init = SlackCorrelationTable::default();
        r36_init.record_posted_root(
            r36_unrel_fin,
            "C-UNREL".into(),
            Some("1700000000.000401".into()),
            true,
            Some(false),
            &BTreeSet::new(),
        );
        let r36_corr = Arc::new(Mutex::new(r36_init));
        let r36_cstate = Arc::new(Mutex::new(ChannelRunState::default()));
        let r36_r1 = tokio::spawn({
            let r36_bridge = r36_bridge.clone();
            let r36_corr = Arc::clone(&r36_corr);
            let r36_cstate = Arc::clone(&r36_cstate);
            async move { recover_slack_mappings(&r36_bridge, &r36_corr, &r36_cstate).await }
        });
        r36_r1_ready.notified().await;
        let r36_r2 = tokio::spawn({
            let r36_bridge = r36_bridge.clone();
            let r36_corr = Arc::clone(&r36_corr);
            let r36_cstate = Arc::clone(&r36_cstate);
            async move { recover_slack_mappings(&r36_bridge, &r36_corr, &r36_cstate).await }
        });
        // Wait until R2 enters its unrelated revalidation, then let R1 commit finished B first.
        r36_r2_reval_entered.notified().await;
        r36_r1_release.notify_one();
        r36_r1.await.unwrap().unwrap();
        // Now let R2 finish revalidation and commit its snapshot where B is absent.
        r36_r2_reval_release.notify_one();
        r36_r2.await.unwrap().unwrap();
        {
            let guard = r36_corr.lock().await;
            assert_eq!(
                guard.get_thread("C-R36", "1700000000.000400"),
                Some(&active_a),
                "R2 must replace stale R1-installed B (absent from R2's complete snapshot) with active A"
            );
            assert!(
                !guard.get_run(&stopped_mid_scan_b).is_some_and(|r| r.live),
                "R1-installed B absent from R2's complete snapshot must not stay live"
            );
        }
        r36_server.abort();

        // 6. Delayed slash-command introduction (`attach_posted_thread_root`) completing while
        // recovery is in flight after B already stopped must NOT clear `stopped_seq` or resurrect
        // B as live; recovery and `resolve_slack_thread_run` must return active A instead.
        let r37_list_entered = Arc::new(tokio::sync::Notify::new());
        let r37_list_release = Arc::new(tokio::sync::Notify::new());
        let r37_a_json = make_run_json(
            &active_a,
            RunStatus::Running,
            "slack:T1/C-SLASH/1700000000.000500",
        );
        let r37_b_stopped_json = make_run_json(
            &stopped_mid_scan_b,
            RunStatus::Stopped,
            "slack:T1/C-SLASH/1700000000.000500",
        );
        let r37_b_str = stopped_mid_scan_b.to_string();
        let r37_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let r37_addr = r37_listener.local_addr().unwrap();
        let r37_app = Router::new().route(
            "/rpc",
            post({
                let r37_list_entered = Arc::clone(&r37_list_entered);
                let r37_list_release = Arc::clone(&r37_list_release);
                move |Json(body): Json<Value>| {
                    let r37_list_entered = Arc::clone(&r37_list_entered);
                    let r37_list_release = Arc::clone(&r37_list_release);
                    let r37_a_json = r37_a_json.clone();
                    let r37_b_stopped_json = r37_b_stopped_json.clone();
                    let r37_b_str = r37_b_str.clone();
                    async move {
                        let id = body.get("id").cloned().unwrap_or(json!(1));
                        let method = body.get("method").and_then(Value::as_str).unwrap_or("");
                        match method {
                            "initialize" | "bridge.register" => connected(method, &id),
                            "run.list" => {
                                r37_list_entered.notify_one();
                                r37_list_release.notified().await;
                                (
                                    StatusCode::OK,
                                    Json(json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {
                                            "items": [r37_a_json, r37_b_stopped_json],
                                            "next_cursor": null
                                        }
                                    })),
                                )
                                    .into_response()
                            }
                            "run.get" => {
                                let req_id = body
                                    .get("params")
                                    .and_then(|p| p.get("run_id"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                if req_id == r37_b_str {
                                    (
                                        StatusCode::OK,
                                        Json(json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": r37_b_stopped_json
                                        })),
                                    )
                                        .into_response()
                                } else {
                                    (
                                        StatusCode::BAD_REQUEST,
                                        format!("unexpected run.get {req_id}"),
                                    )
                                        .into_response()
                                }
                            }
                            other => (StatusCode::BAD_REQUEST, format!("unexpected {other}"))
                                .into_response(),
                        }
                    }
                }
            }),
        );
        let r37_server = tokio::spawn(async move {
            let _ = axum::serve(r37_listener, r37_app).await;
        });
        let r37_bridge = connect(r37_addr).await;
        let mut r37_init = SlackCorrelationTable::default();
        r37_init.record_posted_root(
            active_a.clone(),
            "C-SLASH".into(),
            Some("1700000000.000500".into()),
            true,
            Some(true),
            &BTreeSet::new(),
        );
        // Thread currently points to newer B before B stops and command revalidates it.
        r37_init.record_posted_root(
            stopped_mid_scan_b.clone(),
            "C-SLASH".into(),
            Some("1700000000.000500".into()),
            true,
            Some(true),
            &BTreeSet::new(),
        );
        let r37_cstate = ChannelRunState {
            recovery_complete: true,
            ..Default::default()
        };
        let r37_state = Arc::new(state_of(r37_bridge.clone(), r37_init, r37_cstate));
        let resolve_task = tokio::spawn({
            let r37_state = Arc::clone(&r37_state);
            async move { resolve_slack_thread_run(&r37_state, "C-SLASH", "1700000000.000500").await }
        });
        // Wait until the resolver validated B as Stopped and paused inside `run.list`.
        r37_list_entered.notified().await;
        // Delayed slash-command introduction for B completes now: must NOT resurrect B!
        r37_state
            .attach_posted_thread_root(
                "C-SLASH".into(),
                Some("1700000000.000500".into()),
                stopped_mid_scan_b.clone(),
            )
            .await;
        r37_list_release.notify_one();
        let resolved = resolve_task.await.unwrap().unwrap();
        assert_eq!(
            resolved,
            Some(active_a.clone()),
            "delayed slash introduction for already-stopped B must not resurrect B over active A"
        );
        assert!(
            !r37_state
                .correlations
                .lock()
                .await
                .get_run(&stopped_mid_scan_b)
                .is_some_and(|r| r.live),
            "delayed slash introduction must keep stopped B inactive"
        );
        r37_server.abort();

        // 7. Reverse scenario (B resumes after `run.get` observed it stopped, so `run.list`
        // reports B `Running` while the delayed metadata-only `attach_posted_thread_root` for B
        // runs mid-recovery): metadata-only write must NOT advance `updated_seq` or suppress B's
        // fresh `Running` result, AND an older active A's delayed introduction must NOT displace
        // newer active B on their shared thread.
        let r38_list_entered = Arc::new(tokio::sync::Notify::new());
        let r38_list_release = Arc::new(tokio::sync::Notify::new());
        let r38_a_json = make_run_json(
            &active_a,
            RunStatus::Running,
            "slack:T1/C-RES/1700000000.000600",
        );
        let r38_b_stopped_json = make_run_json(
            &stopped_mid_scan_b,
            RunStatus::Stopped,
            "slack:T1/C-RES/1700000000.000600",
        );
        let r38_b_running_json = make_run_json(
            &stopped_mid_scan_b,
            RunStatus::Running,
            "slack:T1/C-RES/1700000000.000600",
        );
        let r38_b_str = stopped_mid_scan_b.to_string();
        let r38_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let r38_addr = r38_listener.local_addr().unwrap();
        let r38_app = Router::new().route(
            "/rpc",
            post({
                let r38_list_entered = Arc::clone(&r38_list_entered);
                let r38_list_release = Arc::clone(&r38_list_release);
                move |Json(body): Json<Value>| {
                    let r38_list_entered = Arc::clone(&r38_list_entered);
                    let r38_list_release = Arc::clone(&r38_list_release);
                    let r38_a_json = r38_a_json.clone();
                    let r38_b_stopped_json = r38_b_stopped_json.clone();
                    let r38_b_running_json = r38_b_running_json.clone();
                    let r38_b_str = r38_b_str.clone();
                    async move {
                        let id = body.get("id").cloned().unwrap_or(json!(1));
                        let method = body.get("method").and_then(Value::as_str).unwrap_or("");
                        match method {
                            "initialize" | "bridge.register" => connected(method, &id),
                            "run.list" => {
                                r38_list_entered.notify_one();
                                r38_list_release.notified().await;
                                (
                                    StatusCode::OK,
                                    Json(json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {
                                            "items": [r38_a_json, r38_b_running_json],
                                            "next_cursor": null
                                        }
                                    })),
                                )
                                    .into_response()
                            }
                            "run.get" => {
                                let req_id = body
                                    .get("params")
                                    .and_then(|p| p.get("run_id"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                if req_id == r38_b_str {
                                    (
                                        StatusCode::OK,
                                        Json(json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": r38_b_stopped_json
                                        })),
                                    )
                                        .into_response()
                                } else {
                                    (
                                        StatusCode::BAD_REQUEST,
                                        format!("unexpected run.get {req_id}"),
                                    )
                                        .into_response()
                                }
                            }
                            other => (StatusCode::BAD_REQUEST, format!("unexpected {other}"))
                                .into_response(),
                        }
                    }
                }
            }),
        );
        let r38_server = tokio::spawn(async move {
            let _ = axum::serve(r38_listener, r38_app).await;
        });
        let r38_bridge = connect(r38_addr).await;
        let mut r38_init = SlackCorrelationTable::default();
        r38_init.record_posted_root(
            active_a.clone(),
            "C-RES".into(),
            Some("1700000000.000600".into()),
            true,
            Some(true),
            &BTreeSet::new(),
        );
        r38_init.record_posted_root(
            stopped_mid_scan_b.clone(),
            "C-RES".into(),
            Some("1700000000.000600".into()),
            true,
            Some(true),
            &BTreeSet::new(),
        );
        let r38_state = Arc::new(state_of(
            r38_bridge.clone(),
            r38_init,
            ChannelRunState {
                recovery_complete: true,
                ..Default::default()
            },
        ));
        let r38_resolve = tokio::spawn({
            let r38_state = Arc::clone(&r38_state);
            async move { resolve_slack_thread_run(&r38_state, "C-RES", "1700000000.000600").await }
        });
        r38_list_entered.notified().await;
        // Delayed slash introduction for B completes mid-recovery while B is already marked
        // stopped from `run.get`: must NOT advance `updated_seq` or override `run.list`'s Running B.
        r38_state
            .attach_posted_thread_root(
                "C-RES".into(),
                Some("1700000000.000600".into()),
                stopped_mid_scan_b.clone(),
            )
            .await;
        r38_list_release.notify_one();
        let r38_resolved = r38_resolve.await.unwrap().unwrap();
        assert_eq!(
            r38_resolved,
            Some(stopped_mid_scan_b.clone()),
            "metadata-only delayed intro must not suppress B's fresh Running status from run.list"
        );
        assert!(
            r38_state
                .correlations
                .lock()
                .await
                .get_run(&stopped_mid_scan_b)
                .is_some_and(|r| r.live),
            "resumed B from run.list must be live"
        );
        // Older active A's delayed introduction arriving after newer active B owns their shared
        // thread must NOT displace newer active B.
        r38_state
            .attach_posted_thread_root(
                "C-RES".into(),
                Some("1700000000.000600".into()),
                active_a.clone(),
            )
            .await;
        assert_eq!(
            r38_state
                .correlations
                .lock()
                .await
                .get_thread("C-RES", "1700000000.000600"),
            Some(&stopped_mid_scan_b),
            "older active A's delayed introduction must not displace newer active B on their shared thread"
        );
        r38_server.abort();

        // 8. Cache-miss delayed introduction before any stop event arrives: start with an EMPTY
        // correlation table while recovery fetches active A and newer stopped B. Completing B's
        // delayed `attach_posted_thread_root` mid-recovery must NOT advance `updated_seq` or
        // resurrect stopped B over active A.
        let miss_list_entered = Arc::new(tokio::sync::Notify::new());
        let miss_list_release = Arc::new(tokio::sync::Notify::new());
        let miss_a_json = make_run_json(
            &active_a,
            RunStatus::Running,
            "slack:T1/C-MISS/1700000000.000700",
        );
        let miss_b_stopped_json = make_run_json(
            &stopped_mid_scan_b,
            RunStatus::Stopped,
            "slack:T1/C-MISS/1700000000.000700",
        );
        let miss_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let miss_addr = miss_listener.local_addr().unwrap();
        let miss_app = Router::new().route(
            "/rpc",
            post({
                let miss_list_entered = Arc::clone(&miss_list_entered);
                let miss_list_release = Arc::clone(&miss_list_release);
                move |Json(body): Json<Value>| {
                    let miss_list_entered = Arc::clone(&miss_list_entered);
                    let miss_list_release = Arc::clone(&miss_list_release);
                    let miss_a_json = miss_a_json.clone();
                    let miss_b_stopped_json = miss_b_stopped_json.clone();
                    async move {
                        let id = body.get("id").cloned().unwrap_or(json!(1));
                        let method = body.get("method").and_then(Value::as_str).unwrap_or("");
                        match method {
                            "initialize" | "bridge.register" => connected(method, &id),
                            "run.list" => {
                                miss_list_entered.notify_one();
                                miss_list_release.notified().await;
                                (
                                    StatusCode::OK,
                                    Json(json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {
                                            "items": [miss_a_json, miss_b_stopped_json],
                                            "next_cursor": null
                                        }
                                    })),
                                )
                                    .into_response()
                            }
                            other => (StatusCode::BAD_REQUEST, format!("unexpected {other}"))
                                .into_response(),
                        }
                    }
                }
            }),
        );
        let miss_server = tokio::spawn(async move {
            let _ = axum::serve(miss_listener, miss_app).await;
        });
        let miss_bridge = connect(miss_addr).await;
        let miss_state = Arc::new(state_of(
            miss_bridge.clone(),
            SlackCorrelationTable::default(),
            ChannelRunState {
                recovery_complete: true,
                ..Default::default()
            },
        ));
        let miss_resolve = tokio::spawn({
            let miss_state = Arc::clone(&miss_state);
            async move { resolve_slack_thread_run(&miss_state, "C-MISS", "1700000000.000700").await }
        });
        miss_list_entered.notified().await;
        // B's delayed intro completes on an empty correlation table before any stop event arrives.
        miss_state
            .attach_posted_thread_root(
                "C-MISS".into(),
                Some("1700000000.000700".into()),
                stopped_mid_scan_b.clone(),
            )
            .await;
        miss_list_release.notify_one();
        let miss_resolved = miss_resolve.await.unwrap().unwrap();
        assert_eq!(
            miss_resolved,
            Some(active_a.clone()),
            "cache-miss delayed intro must not resurrect stopped B over active A"
        );
        assert!(
            !miss_state
                .correlations
                .lock()
                .await
                .get_run(&stopped_mid_scan_b)
                .is_some_and(|r| r.live),
            "stopped B must remain inactive after cache-miss recovery"
        );

        // 9. Retained-owner selection when an indexed owner stops: given shared-thread runs
        // A < B < C with B active and C indexed then stopped, completing A's delayed introduction
        // must promote newer active B rather than binding older A.
        let tri_c = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FJ3").unwrap();
        assert!(active_a < stopped_mid_scan_b && stopped_mid_scan_b < tri_c);
        {
            let mut tbl = miss_state.correlations.lock().await;
            let empty_term = BTreeSet::new();
            tbl.record_posted_root(
                active_a.clone(),
                "C-TRI".into(),
                Some("1700000000.000800".into()),
                true,
                Some(true),
                &empty_term,
            );
            tbl.record_posted_root(
                stopped_mid_scan_b.clone(),
                "C-TRI".into(),
                Some("1700000000.000800".into()),
                true,
                Some(true),
                &empty_term,
            );
            tbl.record_posted_root(
                tri_c.clone(),
                "C-TRI".into(),
                Some("1700000000.000800".into()),
                true,
                Some(true),
                &empty_term,
            );
            assert_eq!(
                tbl.get_thread("C-TRI", "1700000000.000800"),
                Some(&tri_c),
                "newest active run C must own the thread immediately before stopping"
            );
            // C stops while remaining indexed; B stays active in `runs`.
            tbl.set_live(&tri_c, false);
        }
        miss_state
            .attach_posted_thread_root("C-TRI".into(), Some("1700000000.000800".into()), active_a)
            .await;
        assert_eq!(
            miss_state
                .correlations
                .lock()
                .await
                .get_thread("C-TRI", "1700000000.000800"),
            Some(&stopped_mid_scan_b),
            "replacing stopped indexed owner C must select highest-ranked retained active owner B over older A"
        );
        miss_server.abort();
        server.abort();
    }

    #[tokio::test]
    async fn partial_slack_recovery_errors_without_installing_page_one_and_run_started_updates_channel(
    ) {
        let older_a = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FF1").unwrap();
        let newer_b = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FF2").unwrap();
        let non_slack_c = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FF3").unwrap();
        let failing_d = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FF4").unwrap();
        let make_run_json = |id: &RunId, fp: Option<&str>| {
            serde_json::to_value(RunView {
                target: None,
                id: id.clone(),
                revision: 1,
                workflow: "fix".into(),
                status: RunStatus::Running,
                stop_reason: None,
                outcome: None,
                request: None,
                base_sha: "abc1234".into(),
                head_commit: "def5678".into(),
                branch: None,
                route: yunta_bridge::protocol::views::RouteView::default(),
                tasks: Vec::new(),
                decisions: Vec::new(),
                findings: Vec::new(),
                sessions: Vec::new(),
                usage: yunta_bridge::protocol::views::UsageView {
                    tokens: Default::default(),
                    weighted_tokens: 0,
                    cap: 0,
                    cache_hit_rate: 0.0,
                },
                trees: Vec::new(),
                delivery: Vec::new(),
                pull_request: None,
                receipt: None,
                failures: Vec::new(),
                follows: None,
                worker_recovery: None,
                work_item_fingerprint: fp.map(ToString::to_string),
                project: None,
                stopped_on: None,
            })
            .unwrap()
        };
        let run_a_json = make_run_json(&older_a, Some("slack:T1/C-PARTIAL/1700000000.000200"));
        let run_b_json = make_run_json(&newer_b, Some("slack:T1/C-PARTIAL/1700000000.000200"));
        let run_c_json = make_run_json(&non_slack_c, Some("jira:acme:PAY-99"));
        let b_str = newer_b.to_string();
        let c_str = non_slack_c.to_string();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/rpc",
            post(move |Json(body): Json<Value>| {
                let run_a_json = run_a_json.clone();
                let run_b_json = run_b_json.clone();
                let run_c_json = run_c_json.clone();
                let b_str = b_str.clone();
                let c_str = c_str.clone();
                async move {
                    let id = body.get("id").cloned().unwrap_or(json!(1));
                    let method = body.get("method").and_then(Value::as_str).unwrap_or("");
                    match method {
                        "initialize" | "bridge.register" => connected(method, &id),
                        "run.list" => {
                            let include_all = body
                                .pointer("/params/all")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            assert!(
                                !include_all,
                                "Slack recovery must query non-terminal runs (`all: false`) so large terminal history never blocks active routing"
                            );
                            (
                                StatusCode::OK,
                                Json(json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        // Simulate >2,000 live runs truncating the snapshot.
                                        "items": [run_a_json],
                                        "next_cursor": "page-2"
                                    }
                                })),
                            )
                                .into_response()
                        }
                        "run.get" => {
                            let rid = body
                                .pointer("/params/run_id")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if rid == b_str {
                                (
                                    StatusCode::OK,
                                    Json(
                                        json!({ "jsonrpc": "2.0", "id": id, "result": run_b_json }),
                                    ),
                                )
                                    .into_response()
                            } else if rid == c_str {
                                (
                                    StatusCode::OK,
                                    Json(
                                        json!({ "jsonrpc": "2.0", "id": id, "result": run_c_json }),
                                    ),
                                )
                                    .into_response()
                            } else {
                                (StatusCode::SERVICE_UNAVAILABLE, "lookup failed").into_response()
                            }
                        }
                        other => {
                            (StatusCode::BAD_REQUEST, format!("unexpected {other}")).into_response()
                        }
                    }
                }
            }),
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let bridge = connect(addr).await;
        let correlations = Mutex::new(SlackCorrelationTable::default());
        let cstate = Mutex::new(ChannelRunState::default());

        // 1. Page 2 error must fail closed without installing partial page-1 run A.
        let err = recover_slack_mappings(&bridge, &correlations, &cstate)
            .await
            .expect_err("partial pagination failure must propagate");
        assert_eq!(err.code, ErrorCode::Unavailable);
        assert!(!cstate.lock().await.recovery_complete);
        assert_eq!(
            correlations
                .lock()
                .await
                .get_thread("C-PARTIAL", "1700000000.000200"),
            None,
            "partial page-1 run A must not be installed when page 2 fails"
        );

        // 2. Processing `run_started` for newer active B supersedes active A in their thread, independent of Slack API delivery.
        correlations.lock().await.record_posted_root(
            older_a.clone(),
            "C-PARTIAL".into(),
            Some("1700000000.000200".into()),
            true,
            Some(true),
            &BTreeSet::new(),
        );
        let start_ev = PublicEventRecord {
            position: 42,
            kind: "run_started".into(),
            run_id: newer_b.clone(),
            payload: json!({}),
        };
        apply_slack_poller_lifecycle_event(&bridge, &start_ev, &correlations, &cstate)
            .await
            .unwrap();
        assert_eq!(
            correlations
                .lock()
                .await
                .get_thread("C-PARTIAL", "1700000000.000200"),
            Some(&newer_b),
            "run_started must recover B's Slack fingerprint and supersede older active run A"
        );

        // 3. A run that Slack did not start (Jira/CLI) must never enter the table of Slack threads.
        let non_slack_ev = PublicEventRecord {
            position: 43,
            kind: "run_started".into(),
            run_id: non_slack_c.clone(),
            payload: json!({}),
        };
        apply_slack_poller_lifecycle_event(&bridge, &non_slack_ev, &correlations, &cstate)
            .await
            .unwrap();
        assert!(
            correlations.lock().await.get_run(&non_slack_c).is_none(),
            "a non-Slack run must not be taken for a run of a channel"
        );

        // 4. Failed lifecycle `run.get` must invalidate `recovery_complete` so implicit commands
        // reconcile before trusting stale cached targets.
        cstate.lock().await.recovery_complete = true;
        let fail_ev = PublicEventRecord {
            position: 44,
            kind: "run_started".into(),
            run_id: failing_d,
            payload: json!({}),
        };
        let lookup_err =
            apply_slack_poller_lifecycle_event(&bridge, &fail_ev, &correlations, &cstate)
                .await
                .expect_err("failed lifecycle run.get must propagate");
        assert_eq!(lookup_err.code, ErrorCode::Unavailable);
        assert!(
            !cstate.lock().await.recovery_complete,
            "failed lifecycle lookup must mark recovery_complete = false"
        );

        // 5. Persisted thread mapping must not bypass incomplete startup recovery.
        let mut persisted_corr = SlackCorrelationTable::default();
        persisted_corr.record_posted_root(
            older_a,
            "C-PARTIAL".into(),
            Some("1700000000.000200".into()),
            true,
            Some(true),
            &BTreeSet::new(),
        );
        let state = state_of(bridge, persisted_corr, ChannelRunState::default());
        let thread_err = resolve_slack_thread_run(&state, "C-PARTIAL", "1700000000.000200")
            .await
            .expect_err("persisted thread lookup must fail closed when recovery_complete is false and recovery fails");
        assert_eq!(thread_err.code, ErrorCode::Unavailable);
        server.abort();
    }

    #[tokio::test]
    async fn default_channel_broadcast_preserves_non_slack_provenance_and_epoch_guards_concurrent_recovery(
    ) {
        let slack_run_a = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FG1").unwrap();
        let jira_run_b = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FG2").unwrap();
        let failing_run_c = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FG3").unwrap();
        let dec_id = DecisionId::parse("01ARZ3NDEKTSV4RRFFQ69G5FG4").unwrap();

        let make_run_json = |id: &RunId, fp: Option<&str>| {
            serde_json::to_value(RunView {
                target: None,
                id: id.clone(),
                revision: 1,
                workflow: "fix".into(),
                status: RunStatus::Running,
                stop_reason: None,
                outcome: None,
                request: None,
                base_sha: "abc1234".into(),
                head_commit: "def5678".into(),
                branch: None,
                route: yunta_bridge::protocol::views::RouteView::default(),
                tasks: Vec::new(),
                decisions: Vec::new(),
                findings: Vec::new(),
                sessions: Vec::new(),
                usage: yunta_bridge::protocol::views::UsageView {
                    tokens: Default::default(),
                    weighted_tokens: 0,
                    cap: 0,
                    cache_hit_rate: 0.0,
                },
                trees: Vec::new(),
                delivery: Vec::new(),
                pull_request: None,
                receipt: None,
                failures: Vec::new(),
                follows: None,
                worker_recovery: None,
                work_item_fingerprint: fp.map(ToString::to_string),
                project: None,
                stopped_on: None,
            })
            .unwrap()
        };
        let run_a_json = make_run_json(&slack_run_a, Some("slack:T1/C-DEFAULT/1700000000.000100"));
        let mut run_b_json = make_run_json(&jira_run_b, Some("jira:acme:PAY-55"));
        let a_str = slack_run_a.to_string();
        let b_str = jira_run_b.to_string();
        let mut dec_view = yunta_bridge::render::stories::sample_plan_review_decision();
        dec_view.id = dec_id.clone();
        dec_view.run = jira_run_b.clone();
        dec_view.kind = yunta_bridge::domain::event::DecisionKind::Failure;
        let earlier = DecisionId::parse("01ARZ3NDEKTSV4RRFFQ69G5FG5").unwrap();
        run_b_json["failures"] = json!([
            {"node":dec_view.node,"visit":2,"at":1234,"kind":"command","exit_code":7},
            {"node":"other","visit":1,"at":1235,"kind":"command","exit_code":42}
        ]);
        run_b_json["decisions"] = json!([
            {"id":earlier,"kind":"gate","node":"plan","open":false,"note_count":0,"resolved_option":"approve"},
            {"id":dec_id,"kind":"failure","node":dec_view.node,"open":true,"note_count":0}
        ]);
        let dec_json = serde_json::to_value(&dec_view).unwrap();

        let list_entered = Arc::new(tokio::sync::Notify::new());
        let list_release = Arc::new(tokio::sync::Notify::new());
        let list_entered_srv = Arc::clone(&list_entered);
        let list_release_srv = Arc::clone(&list_release);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/rpc",
            post(move |Json(body): Json<Value>| {
                let run_a_json = run_a_json.clone();
                let run_b_json = run_b_json.clone();
                let a_str = a_str.clone();
                let b_str = b_str.clone();
                let dec_json = dec_json.clone();
                let list_entered_srv = Arc::clone(&list_entered_srv);
                let list_release_srv = Arc::clone(&list_release_srv);
                async move {
                    let id = body.get("id").cloned().unwrap_or(json!(1));
                    let method = body.get("method").and_then(Value::as_str).unwrap_or("");
                    match method {
                        "initialize" | "bridge.register" => connected(method, &id),
                        "run.list" => {
                            list_entered_srv.notify_one();
                            list_release_srv.notified().await;
                            (
                                StatusCode::OK,
                                Json(json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "items": [run_a_json],
                                        "next_cursor": null
                                    }
                                })),
                            )
                                .into_response()
                        }
                        "run.get" => {
                            let rid = body
                                .pointer("/params/run_id")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if rid == a_str {
                                (
                                    StatusCode::OK,
                                    Json(
                                        json!({ "jsonrpc": "2.0", "id": id, "result": run_a_json }),
                                    ),
                                )
                                    .into_response()
                            } else if rid == b_str {
                                (
                                    StatusCode::OK,
                                    Json(
                                        json!({ "jsonrpc": "2.0", "id": id, "result": run_b_json }),
                                    ),
                                )
                                    .into_response()
                            } else {
                                (StatusCode::SERVICE_UNAVAILABLE, "lookup failed").into_response()
                            }
                        }
                        "decision.get" => (
                            StatusCode::OK,
                            Json(json!({ "jsonrpc": "2.0", "id": id, "result": dec_json })),
                        )
                            .into_response(),
                        other => {
                            (StatusCode::BAD_REQUEST, format!("unexpected {other}")).into_response()
                        }
                    }
                }
            }),
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let bridge = connect(addr).await;
        let correlations = Arc::new(Mutex::new(SlackCorrelationTable::default()));
        let cstate = Arc::new(Mutex::new(ChannelRunState::default()));

        // 1. Non-Slack Jira run B broadcasts to `default_channel`, caches & persists its thread ts
        // with `slack_origin: false`, then receives follow-up `decision_opened` and `run_resumed`.
        let dec_ev = PublicEventRecord {
            position: 10,
            kind: "decision_opened".into(),
            run_id: jira_run_b.clone(),
            payload: json!({ "decision_id": dec_id }),
        };
        let first_post = prepare_slack_public_event(
            &bridge,
            &dec_ev,
            "C-DEFAULT",
            &correlations,
            Some(&cstate),
            None,
        )
        .await
        .unwrap()
        .expect("default_channel broadcast post");
        assert!(!first_post.has_slack_correlation);
        // Simulate caching + persisting the broadcast root timestamp (as the poller does).
        correlations.lock().await.record_posted_root(
            jira_run_b.clone(),
            first_post.channel.clone(),
            Some("1700000001.000500".into()),
            first_post.has_slack_correlation,
            Some(true),
            &BTreeSet::new(),
        );
        let tmp = tempfile::tempdir().unwrap();
        let store_path = tmp.path().join("threads.json");
        let flush_lock = Mutex::new(());
        persist_slack_thread_store(Some(&store_path), &flush_lock, &correlations).await;
        let reloaded = load_slack_thread_store_async(Some(store_path)).await;
        assert_eq!(reloaded.len(), 1);
        assert!(
            !reloaded[0].slack_origin,
            "persisted broadcast entry must retain slack_origin = false across restarts"
        );

        // Follow-up `decision_opened` and `run_resumed` hit cached `correlations` and STILL must not
        // promote Jira run B to Slack-owned or displace active Slack run A on `C-DEFAULT`.
        let second_post = prepare_slack_public_event(
            &bridge,
            &dec_ev,
            "C-DEFAULT",
            &correlations,
            Some(&cstate),
            None,
        )
        .await
        .unwrap()
        .expect("follow-up post in broadcast thread");
        assert_eq!(second_post.thread_ts.as_deref(), Some("1700000001.000500"));
        assert!(second_post.plain.contains("exit 7"));
        assert!(!second_post.plain.contains("exit 42"));
        assert!(serde_json::to_string(&second_post.blocks)
            .unwrap()
            .contains("exit 7"));
        let resolved = PublicEventRecord {
            position: 11,
            kind: "decision_resolved".into(),
            run_id: jira_run_b.clone(),
            payload: json!({ "decision": earlier, "option": "approve" }),
        };
        let update = prepare_slack_public_event(
            &bridge,
            &resolved,
            "C-DEFAULT",
            &correlations,
            Some(&cstate),
            Some("https://yunta.example"),
        )
        .await
        .unwrap()
        .expect("resolved decision in original thread");
        assert_eq!(update.thread_ts, second_post.thread_ts);
        assert!(update.plain.contains("approve"));
        assert!(update.plain.contains("https://yunta.example/runs/"));
        assert!(!update.plain.contains("verified"));
        assert!(!serde_json::to_string(&update.blocks)
            .unwrap()
            .contains("yunta:decide"));
        assert!(
            !second_post.has_slack_correlation,
            "cached default_channel broadcast must not masquerade as Slack-originated on follow-up events"
        );
        let resume_ev = PublicEventRecord {
            position: 11,
            kind: "run_resumed".into(),
            run_id: jira_run_b.clone(),
            payload: json!({}),
        };
        apply_slack_poller_lifecycle_event(&bridge, &resume_ev, &correlations, &cstate)
            .await
            .unwrap();
        assert!(
            !(correlations.lock().await.get_run(&jira_run_b)).is_some_and(|run| run.slack_origin),
            "follow-up run_resumed on cached broadcast run B must not make it a run of the channel"
        );

        // 2. Concurrent recovery vs lifecycle failure invalidation: an in-flight `recover_slack_mappings`
        // scan (and any resolver awaiting it) must fail closed with `Unavailable` and leave
        // `recovery_complete = false` if a lifecycle lookup failed while it was scanning.
        let state = Arc::new(state_of(
            bridge.clone(),
            std::mem::take(&mut *correlations.lock().await),
            std::mem::take(&mut *cstate.lock().await),
        ));
        let resolve_task = tokio::spawn({
            let state = Arc::clone(&state);
            async move { resolve_slack_thread_run(&state, "C-DEFAULT", "1700000000.000900").await }
        });
        list_entered.notified().await;
        let fail_ev = PublicEventRecord {
            position: 12,
            kind: "run_started".into(),
            run_id: failing_run_c,
            payload: json!({}),
        };
        let err = apply_slack_poller_lifecycle_event(
            &bridge,
            &fail_ev,
            &state.correlations,
            &state.channel_state,
        )
        .await
        .expect_err("failing lifecycle lookup must propagate");
        assert_eq!(err.code, ErrorCode::Unavailable);
        list_release.notify_one();
        let resolve_err = resolve_task.await.unwrap().expect_err(
            "resolver must fail closed with Unavailable when recovery epoch changed mid-scan",
        );
        assert_eq!(resolve_err.code, ErrorCode::Unavailable);
        assert_eq!(
            resolve_err.rule.as_deref(),
            Some("slack_recovery_invalidated"),
            "resolver error must prove epoch mismatch rather than cached run.get failure"
        );
        assert!(
            !state.channel_state.lock().await.recovery_complete,
            "in-flight recovery scan must not overwrite a concurrent lifecycle invalidation"
        );
        server.abort();
    }
}
