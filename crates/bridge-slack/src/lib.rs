//! Slack Events API, Slash Command, Interactive Block Kit, and `events.since` bridge
//! speaking the Yunta daemon protocol (`Surface::Bridge`).
//!
//! Enforces fail-closed `X-Slack-Signature` (`v0=`) HMAC-SHA256 verification with a
//! ±5 minute `X-Slack-Request-Timestamp` replay guard, parses form-encoded slash
//! commands and Block Kit interactions via `serde_urlencoded`, renders validated
//! Block Kit messages with `slack-blocks` + `surco-markdown::chat`,
//! parses `/yunta` commands through the shared `shlex` + `clap` parser, ignores
//! bot-authored events for zero loops, and relays human-triggered mutations with
//! `delegated_actor`.
//!
//! Modules:
//! - [`api`]: Slack Web API client (`chat.postMessage`, `views.open` with jittered retries).
//! - [`blocks`]: validated Block Kit decision card, review-link button, confirmation modal, and receipt builders.

pub mod api;
pub mod blocks;

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use slack_blocks::Block;
use surco_markdown::Limits;
use tokio::net::TcpListener;
use tokio::sync::{watch, Mutex};
use tokio::task::JoinHandle;
use yunta_client::bridge::{
    build_decision_link, compute_hmac_sha256_hex, execute_bridge_command, http_status_for_error,
    parse_bridge_command, parse_bridge_command_args_with_run, primary_decision_anchor,
    resolve_open_decision, run_event_poller, verify_prefixed_hmac_sha256, BridgeCommand,
    MAX_BRIDGE_WEBHOOK_BODY_BYTES,
};
use yunta_client::http::HttpClient;
use yunta_domain::document::Receipt;
use yunta_domain::event::RunStatus;
use yunta_domain::id::{DecisionId, OptionId, RunId};
use yunta_domain::ingestion::{
    ContentTrust, WorkItemCallback, WorkItemEnvelope, WorkItemPayload, WorkItemPriority,
    WorkItemSource, WorkItemTarget, WorkItemTriggerActor,
};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    DecisionGetParams, DecisionResolveParams, DelegatedActor, IngestionSubmitParams,
    IngestionSubmitResult, PublicEventRecord, RunIdParams,
};
use yunta_protocol::views::{DecisionView, Page, RunView};

pub use api::{SlackApiClient, DEFAULT_SLACK_API_URL};
pub use blocks::{
    build_confirmation_modal, build_decision_card, build_receipt_blocks, build_run_status_blocks,
    decision_review_places, markdown_section_block, truncate_slack_label,
    SLACK_CONFIRM_NOTE_ACTION_ID, SLACK_CONFIRM_NOTE_BLOCK_ID, SLACK_LABEL_MAX_CHARS,
};

/// Slack Block Kit section Markdown character limit (matching [`Limits::SLACK`]).
pub const SLACK_TEXT_LIMIT: usize = Limits::SLACK.markdown;

/// Maximum permitted timestamp skew (`300` seconds = ±5 minutes) on `X-Slack-Request-Timestamp`
/// per Slack webhook replay-protection specification.
pub const SLACK_SIGNATURE_MAX_SKEW_SECS: i64 = 300;

/// Minimum elapsed time (`400` ms) required for duplicate-click suppression and
/// 2-step Slack modal confirmation lock before a decision can be committed.
pub const SLACK_CONFIRM_LOCK_MS: i64 = 400;

/// Maximum number of pending Slack confirmation tokens retained in memory before pruning (`1024`).
const MAX_PENDING_SLACK_CONFIRMS: usize = 1_024;

/// Maximum entries retained in bounded in-memory Slack correlation and debounce maps (`4096`).
const MAX_SLACK_CACHE_ENTRIES: usize = 4_096;

/// Single-request snapshot size for non-terminal `run.list(all: false)` Slack recovery (`2000` live runs).
const MAX_SLACK_NONTERMINAL_SNAPSHOT: usize = 2_000;

/// Milliseconds per second used to derive Unix seconds from the bridge millisecond clock (`1000`).
const MILLIS_PER_SECOND: i64 = 1_000;

/// Injected millisecond clock function used by [`SlackBridgeServer`] for deterministic testing.
pub type SlackClock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// Default polling interval between `events.since` requests (`2` seconds).
const DEFAULT_POLL_INTERVAL_SECS: u64 = 2;

/// Computes a Slack `X-Slack-Signature` header (`v0=<hex>`) over `v0:{timestamp}:{body}`.
#[must_use]
pub fn sign_slack_request(signing_secret: &str, timestamp: i64, body: &[u8]) -> String {
    let mut basestring = format!("v0:{timestamp}:").into_bytes();
    basestring.extend_from_slice(body);
    format!(
        "v0={}",
        compute_hmac_sha256_hex(signing_secret, &basestring)
    )
}

/// Verifies a Slack `X-Slack-Signature` (`v0=<hex>`) and ±5 minute `X-Slack-Request-Timestamp`
/// replay guard in constant time. Always fails closed when `signing_secret` is empty.
pub fn verify_slack_signature(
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
    if !verify_prefixed_hmac_sha256(signing_secret, "v0=", &basestring, signature_header) {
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
pub struct SlackButton {
    pub action_id: String,
    pub label: String,
    pub value: String,
}

/// Rendered Slack Block Kit decision payload.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct SlackDecisionCard {
    pub decision_id: DecisionId,
    pub markdown_body: String,
    pub plain_fallback: String,
    pub messages: Vec<String>,
    pub buttons: Vec<SlackButton>,
    pub blocks: Vec<Block<'static>>,
}

/// Configuration for [`SlackBridgeServer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlackBridgeConfig {
    pub listen: SocketAddr,
    pub signing_secret: String,
    pub reader_name: String,
    pub bot_user_id: String,
    pub default_channel: String,
    pub allowed_users: BTreeSet<String>,
    pub default_project_id: String,
    pub default_workflow: String,
    pub public_url: Option<String>,
    pub poll_interval: Duration,
    /// Optional durable file storing `(channel, thread_ts) -> run_id` mappings across restarts
    /// for slash-created runs whose root thread timestamp is assigned after submission.
    pub thread_store_path: Option<PathBuf>,
}

impl Default for SlackBridgeConfig {
    fn default() -> Self {
        Self {
            listen: SocketAddr::from(([127, 0, 0, 1], 8783)),
            signing_secret: String::new(),
            reader_name: "bridge-slack".to_string(),
            bot_user_id: "yunta-bot".to_string(),
            default_channel: String::new(),
            allowed_users: BTreeSet::new(),
            default_project_id: "default".to_string(),
            default_workflow: "yunta/bugfix-repro".to_string(),
            public_url: None,
            poll_interval: Duration::from_secs(DEFAULT_POLL_INTERVAL_SECS),
            thread_store_path: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedSlackThreadEntry {
    channel: String,
    thread_ts: String,
    run_id: RunId,
    #[serde(default)]
    slack_origin: bool,
    /// True for the single established outbound root stored in `run_to_thread` when a run has
    /// multiple inbound thread roots persisted in `thread_to_run`.
    #[serde(default)]
    primary_outbound: bool,
    /// True when the run was tracked as live at flush time so restart restoration preserves
    /// live primary and secondary roots ahead of historical finished entries.
    #[serde(default)]
    live: bool,
}

async fn load_slack_thread_store_async(path: Option<PathBuf>) -> Vec<PersistedSlackThreadEntry> {
    let Some(path) = path else {
        return Vec::new();
    };
    tokio::task::spawn_blocking(move || {
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return Vec::new();
        };
        serde_json::from_str::<Vec<PersistedSlackThreadEntry>>(&raw).unwrap_or_default()
    })
    .await
    .unwrap_or_default()
}

fn flush_slack_thread_store_blocking(
    path: &Path,
    entries: &[PersistedSlackThreadEntry],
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
    run_to_thread: &Mutex<BTreeMap<RunId, RunThreadEntry>>,
    thread_to_run: &Mutex<BTreeMap<(String, String), RunId>>,
    channel_state: &Mutex<ChannelRunState>,
) {
    let Some(path) = path.map(Path::to_path_buf) else {
        return;
    };
    let _guard = flush_lock.lock().await;
    let entries: Vec<PersistedSlackThreadEntry> = {
        let r2t = run_to_thread.lock().await;
        let t2r = thread_to_run.lock().await;
        let cstate = channel_state.lock().await;
        let mut out: Vec<PersistedSlackThreadEntry> = t2r
            .iter()
            .map(|((channel, thread_ts), run_id)| {
                let outbound = r2t.get(run_id);
                PersistedSlackThreadEntry {
                    channel: channel.clone(),
                    thread_ts: thread_ts.clone(),
                    run_id: run_id.clone(),
                    slack_origin: outbound.is_some_and(|entry| entry.slack_origin),
                    primary_outbound: outbound.is_some_and(|entry| {
                        entry.channel == *channel
                            && entry.thread_ts.as_deref() == Some(thread_ts.as_str())
                    }),
                    live: cstate.live_runs.contains(run_id),
                }
            })
            .collect();
        // Also persist any established LIVE primary outbound root still in `run_to_thread` if its
        // inbound slot was displaced from `thread_to_run`, dropping a non-live entry at capacity
        // so persistence never exceeds `MAX_SLACK_CACHE_ENTRIES` or re-adds evicted finished runs.
        for (run_id, entry) in r2t.iter() {
            if !cstate.live_runs.contains(run_id) {
                continue;
            }
            if let Some(ref ts) = entry.thread_ts {
                if !ts.trim().is_empty() && !t2r.contains_key(&(entry.channel.clone(), ts.clone()))
                {
                    if out.len() >= MAX_SLACK_CACHE_ENTRIES {
                        if let Some(pos) = out.iter().position(|e| !e.live) {
                            out.remove(pos);
                        }
                    }
                    out.push(PersistedSlackThreadEntry {
                        channel: entry.channel.clone(),
                        thread_ts: ts.clone(),
                        run_id: run_id.clone(),
                        slack_origin: entry.slack_origin,
                        primary_outbound: true,
                        live: true,
                    });
                }
            }
        }
        out
    };
    if let Ok(Err(err)) =
        tokio::task::spawn_blocking(move || flush_slack_thread_store_blocking(&path, &entries))
            .await
    {
        tracing::warn!(error = %err, "failed to persist Slack thread correlation store");
    }
}

fn restore_persisted_slack_entries(
    entries: Vec<PersistedSlackThreadEntry>,
    thread_to_run: &mut BTreeMap<(String, String), RunId>,
    run_to_thread: &mut BTreeMap<RunId, RunThreadEntry>,
) {
    let live_keys: BTreeSet<(String, String)> = entries
        .iter()
        .filter(|e| e.live)
        .map(|e| (e.channel.clone(), e.thread_ts.clone()))
        .collect();
    let live_runs: BTreeSet<RunId> = entries
        .iter()
        .filter(|e| e.live)
        .map(|e| e.run_id.clone())
        .collect();
    let primary_keys: BTreeSet<(String, String)> = entries
        .iter()
        .filter(|e| e.primary_outbound)
        .map(|e| (e.channel.clone(), e.thread_ts.clone()))
        .collect();
    let mut primary_restored: BTreeSet<RunId> = BTreeSet::new();
    for entry in entries {
        let key = (entry.channel.clone(), entry.thread_ts.clone());
        if !thread_to_run.contains_key(&key) && thread_to_run.len() >= MAX_SLACK_CACHE_ENTRIES {
            let victim = thread_to_run
                .iter()
                .find(|(k, rid)| {
                    !live_keys.contains(*k)
                        && !live_runs.contains(*rid)
                        && !primary_keys.contains(*k)
                })
                .or_else(|| {
                    thread_to_run
                        .iter()
                        .find(|(k, rid)| !live_keys.contains(*k) && !live_runs.contains(*rid))
                })
                .or_else(|| thread_to_run.iter().find(|(k, _)| !live_keys.contains(*k)))
                .map(|(k, _)| k.clone());
            if let Some(evict_key) = victim {
                thread_to_run.remove(&evict_key);
            } else {
                thread_to_run.pop_first();
            }
        }
        thread_to_run.insert(key, entry.run_id.clone());
        if entry.primary_outbound {
            primary_restored.insert(entry.run_id.clone());
            insert_bounded_preserving(
                run_to_thread,
                entry.run_id,
                RunThreadEntry {
                    channel: entry.channel,
                    thread_ts: Some(entry.thread_ts),
                    slack_origin: entry.slack_origin,
                },
                MAX_SLACK_CACHE_ENTRIES,
                &live_runs,
            );
        } else if !primary_restored.contains(&entry.run_id) {
            if let Some(existing) = run_to_thread.get_mut(&entry.run_id) {
                existing.slack_origin |= entry.slack_origin;
            } else {
                insert_bounded_preserving(
                    run_to_thread,
                    entry.run_id,
                    RunThreadEntry {
                        channel: entry.channel,
                        thread_ts: Some(entry.thread_ts),
                        slack_origin: entry.slack_origin,
                    },
                    MAX_SLACK_CACHE_ENTRIES,
                    &live_runs,
                );
            }
        }
    }
}

fn insert_t2r_preferring_live(
    t2r: &mut BTreeMap<(String, String), RunId>,
    key: (String, String),
    run_id: RunId,
    protected: &BTreeSet<(String, String)>,
    live_runs: &BTreeSet<RunId>,
    terminal_runs: &BTreeSet<RunId>,
) {
    if !t2r.contains_key(&key) && t2r.len() >= MAX_SLACK_CACHE_ENTRIES {
        let victim = t2r
            .iter()
            .find(|(k, rid)| !protected.contains(*k) && terminal_runs.contains(*rid))
            .or_else(|| {
                t2r.iter()
                    .find(|(k, rid)| !protected.contains(*k) && !live_runs.contains(*rid))
            })
            .or_else(|| t2r.iter().find(|(k, _)| !protected.contains(*k)))
            .map(|(k, _)| k.clone());
        if let Some(evict_key) = victim {
            t2r.remove(&evict_key);
        } else {
            t2r.pop_first();
        }
    }
    t2r.insert(key, run_id);
}

fn insert_inbound_thread_roots(
    t2r: &mut BTreeMap<(String, String), RunId>,
    run_id: &RunId,
    primary_key: Option<(String, String)>,
    secondary_key: Option<(String, String)>,
    live_runs: &BTreeSet<RunId>,
    terminal_runs: &BTreeSet<RunId>,
) -> bool {
    let mut protected = BTreeSet::new();
    if let Some(ref k) = primary_key {
        protected.insert(k.clone());
    }
    if let Some(ref k) = secondary_key {
        protected.insert(k.clone());
    }
    let mut inserted = false;
    if let Some(k) = primary_key {
        insert_t2r_preferring_live(t2r, k, run_id.clone(), &protected, live_runs, terminal_runs);
        inserted = true;
    }
    if let Some(k) = secondary_key {
        if !t2r.contains_key(&k) {
            insert_t2r_preferring_live(
                t2r,
                k,
                run_id.clone(),
                &protected,
                live_runs,
                terminal_runs,
            );
            inserted = true;
        }
    }
    inserted
}

fn insert_bounded<K: Ord, V>(map: &mut BTreeMap<K, V>, key: K, value: V, max: usize) {
    if !map.contains_key(&key) && map.len() >= max {
        map.pop_first();
    }
    map.insert(key, value);
}

fn insert_bounded_preserving<K: Ord + Clone, V>(
    map: &mut BTreeMap<K, V>,
    key: K,
    value: V,
    max: usize,
    protected: &BTreeSet<K>,
) {
    if !map.contains_key(&key) && map.len() >= max {
        if let Some(evict_key) = map.keys().find(|k| !protected.contains(*k)).cloned() {
            map.remove(&evict_key);
        } else {
            map.pop_first();
        }
    }
    map.insert(key, value);
}

fn upsert_run_to_thread(
    r2t: &mut BTreeMap<RunId, RunThreadEntry>,
    run_id: RunId,
    channel: String,
    thread_ts: Option<String>,
    slack_origin: bool,
    protected_runs: Option<&BTreeSet<RunId>>,
    live_and_terminal: Option<(&BTreeSet<RunId>, &BTreeSet<RunId>)>,
) -> RunThreadEntry {
    let incoming_ts = thread_ts.filter(|ts| !ts.trim().is_empty());
    if let Some(existing) = r2t.get_mut(&run_id) {
        existing.slack_origin |= slack_origin;
        if existing.channel == channel {
            if existing.thread_ts.is_none() {
                existing.thread_ts = incoming_ts;
            }
        } else if slack_origin || !existing.slack_origin {
            existing.channel = channel;
            existing.thread_ts = incoming_ts;
        }
        return existing.clone();
    }
    let entry = RunThreadEntry {
        channel,
        thread_ts: incoming_ts,
        slack_origin,
    };
    if !r2t.contains_key(&run_id) && r2t.len() >= MAX_SLACK_CACHE_ENTRIES {
        let is_protected = |k: &RunId| protected_runs.is_some_and(|p| p.contains(k));
        let victim = if let Some((live_runs, terminal_runs)) = live_and_terminal {
            r2t.keys()
                .find(|k| !is_protected(k) && terminal_runs.contains(*k))
                .or_else(|| {
                    r2t.keys()
                        .find(|k| !is_protected(k) && !live_runs.contains(*k))
                })
                .or_else(|| r2t.keys().find(|k| !is_protected(k)))
                .cloned()
        } else {
            r2t.keys().find(|k| !is_protected(k)).cloned()
        };
        if let Some(evict_key) = victim {
            r2t.remove(&evict_key);
        } else {
            r2t.pop_first();
        }
    }
    r2t.insert(run_id, entry.clone());
    entry
}

fn is_slack_thread_ts(raw: &str) -> bool {
    let Some((secs, frac)) = raw.split_once('.') else {
        return false;
    };
    !secs.is_empty()
        && !frac.is_empty()
        && secs.bytes().all(|b| b.is_ascii_digit())
        && frac.bytes().all(|b| b.is_ascii_digit())
}

/// Parses a durable `slack:<channel>:<key>` fingerprint into `(channel, Option<thread_ts>)`.
fn parse_slack_fingerprint(fp: &str) -> Option<(String, Option<String>)> {
    let rest = fp.trim().strip_prefix("slack:")?;
    let (channel, key) = rest.split_once(':')?;
    let ch = channel.trim();
    if ch.is_empty() {
        return None;
    }
    let key = key.trim();
    let thread_ts = (!key.is_empty() && is_slack_thread_ts(key)).then(|| key.to_string());
    Some((ch.to_string(), thread_ts))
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct RunThreadEntry {
    channel: String,
    thread_ts: Option<String>,
    /// True only when the run originated from or carries an explicit Slack correlation,
    /// never for `default_channel` broadcasts of CLI/Jira/GitHub runs.
    slack_origin: bool,
}

async fn prepare_slack_public_event(
    client: &HttpClient,
    ev: &PublicEventRecord,
    default_channel: &str,
    run_to_thread: &Mutex<BTreeMap<RunId, RunThreadEntry>>,
    channel_state: Option<&Mutex<ChannelRunState>>,
    public_url: Option<&str>,
) -> Result<Option<PreparedSlackPost>, ProtocolError> {
    let mut target = run_to_thread.lock().await.get(&ev.run_id).cloned();
    if target.is_none() {
        let run_res = client
            .call::<_, RunView>(
                "run.get",
                &RunIdParams {
                    run_id: ev.run_id.clone(),
                },
            )
            .await;
        match run_res {
            Ok(run) => {
                if let Some((ch, ts)) = run
                    .work_item_fingerprint
                    .as_deref()
                    .and_then(parse_slack_fingerprint)
                {
                    let merged = {
                        let mut r2t = run_to_thread.lock().await;
                        if let Some(cstate) = channel_state {
                            let st = cstate.lock().await;
                            upsert_run_to_thread(
                                &mut r2t,
                                ev.run_id.clone(),
                                ch,
                                ts,
                                true,
                                None,
                                Some((&st.live_runs, &st.terminal_runs)),
                            )
                        } else {
                            upsert_run_to_thread(
                                &mut r2t,
                                ev.run_id.clone(),
                                ch,
                                ts,
                                true,
                                None,
                                None,
                            )
                        }
                    };
                    target = Some(merged);
                }
            }
            Err(err) => {
                return Err(err);
            }
        }
    }
    let has_slack_correlation = target.as_ref().is_some_and(|entry| entry.slack_origin);
    let target = target.or_else(|| {
        (!default_channel.trim().is_empty()).then(|| RunThreadEntry {
            channel: default_channel.to_string(),
            thread_ts: None,
            slack_origin: false,
        })
    });
    let Some(RunThreadEntry {
        channel, thread_ts, ..
    }) = target
    else {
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
            let dec: DecisionView = client
                .call(
                    "decision.get",
                    &DecisionGetParams {
                        run_id: ev.run_id.clone(),
                        decision_id: dec_id.clone(),
                    },
                )
                .await?;
            let (anchor_place, anchor_lines) = primary_decision_anchor(&dec);
            let review_link = match public_url {
                Some(base) if !base.trim().is_empty() => build_decision_link(
                    base,
                    &ev.run_id,
                    &dec_id,
                    anchor_place.as_deref(),
                    anchor_lines.as_deref(),
                )
                .ok(),
                _ => None,
            };
            let card = build_decision_card(&dec, review_link.as_deref());
            Ok(Some(PreparedSlackPost {
                channel,
                thread_ts,
                plain: card.plain_fallback,
                blocks: card.blocks,
                has_slack_correlation,
            }))
        }
        "run_finished" | "run_stopped" | "run_closed" => {
            let (plain, blocks) = if ev.kind == "run_finished" {
                match client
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
                        let run: RunView = client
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
                let run: RunView = client
                    .call(
                        "run.get",
                        &RunIdParams {
                            run_id: ev.run_id.clone(),
                        },
                    )
                    .await?;
                build_run_status_blocks(&run)
            };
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

type RunThreadMap = Arc<Mutex<BTreeMap<RunId, RunThreadEntry>>>;
type OpenedPlacesMap = Arc<Mutex<BTreeMap<(String, DecisionId), BTreeSet<String>>>>;

#[derive(Debug, Clone)]
struct PendingSlackConfirm {
    actor_id: String,
    run_id: RunId,
    decision_id: DecisionId,
    option: OptionId,
    text: Option<String>,
    review_rev: u64,
    note_count: usize,
    opened_at_ms: i64,
    daemon_instance_id: Option<String>,
    daemon_build_id: Option<String>,
    daemon_uptime_secs: u64,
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
    latest_active: BTreeMap<String, RunId>,
    live_runs: BTreeSet<RunId>,
    terminal_runs: BTreeSet<RunId>,
    /// True once a full paginated `recover_slack_mappings` scan completed at the current
    /// `recovery_epoch` without an intervening lifecycle invalidation.
    recovery_complete: bool,
    /// Monotonic invalidation epoch bumped whenever a lifecycle lookup fails so an already
    /// running recovery scan cannot overwrite a newer invalidation.
    recovery_epoch: u64,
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

    fn record_active(&mut self, channel: String, run_id: RunId) {
        if self.terminal_runs.contains(&run_id) {
            return;
        }
        if !self.live_runs.contains(&run_id) && self.live_runs.len() >= MAX_SLACK_CACHE_ENTRIES {
            if let Some(oldest) = self.live_runs.iter().next().cloned() {
                self.live_runs.remove(&oldest);
            }
        }
        self.live_runs.insert(run_id.clone());
        // RunId is a monotonic ULID: never let replay of an older active run overwrite a newer
        // active run already selected as the channel's latest.
        if self
            .latest_active
            .get(&channel)
            .is_some_and(|existing| existing > &run_id)
        {
            return;
        }
        insert_bounded(
            &mut self.latest_active,
            channel,
            run_id,
            MAX_SLACK_CACHE_ENTRIES,
        );
    }

    fn mark_terminal(&mut self, run_id: RunId) {
        if !self.terminal_runs.contains(&run_id)
            && self.terminal_runs.len() >= MAX_SLACK_CACHE_ENTRIES
        {
            if let Some(oldest) = self.terminal_runs.iter().next().cloned() {
                self.terminal_runs.remove(&oldest);
            }
        }
        self.live_runs.remove(&run_id);
        self.terminal_runs.insert(run_id.clone());
        self.latest_active.retain(|_, rid| rid != &run_id);
    }

    fn mark_inactive(&mut self, run_id: &RunId) {
        self.live_runs.remove(run_id);
        self.latest_active.retain(|_, rid| rid != run_id);
    }

    fn clear_terminal(&mut self, run_id: &RunId) {
        self.terminal_runs.remove(run_id);
    }

    fn remove_if_matches(&mut self, channel: &str, run_id: &RunId) {
        self.live_runs.remove(run_id);
        if self.latest_active.get(channel) == Some(run_id) {
            self.latest_active.remove(channel);
        }
    }

    fn get_latest(&self, channel: &str) -> Option<RunId> {
        self.latest_active.get(channel).cloned()
    }
}

type ChannelRunStateMap = Arc<Mutex<ChannelRunState>>;

struct SlackServerState {
    config: SlackBridgeConfig,
    client: Arc<HttpClient>,
    api: Option<SlackApiClient>,
    now_ms: SlackClock,
    /// Wall-clock Unix seconds used solely for `X-Slack-Request-Timestamp` freshness checks
    /// so monotonic sleep drift never rejects legitimate Slack webhooks.
    wall_now_secs: SlackClock,
    /// Maps `(channel_id, thread_ts)` -> `RunId`.
    thread_to_run: Arc<Mutex<BTreeMap<(String, String), RunId>>>,
    /// Maps `RunId` -> `(channel_id, Option<thread_ts>)`.
    run_to_thread: RunThreadMap,
    /// Synchronized latest-active channel mapping and bounded terminal-run set so
    /// terminal invalidation never races with cache writes or recovery.
    channel_state: ChannelRunStateMap,
    /// Serializes async persistence of the Slack thread correlation store.
    thread_store_flush_lock: Arc<Mutex<()>>,
    /// Shared per-actor `openedPlaces` state synced from review links and Web sessions.
    opened_places: OpenedPlacesMap,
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
    async fn record_thread_mapping(
        &self,
        channel: String,
        thread_ts: Option<String>,
        run_id: RunId,
    ) {
        if !channel.trim().is_empty() {
            let incoming_ts = thread_ts.filter(|ts| !ts.trim().is_empty());
            let recorded_thread = {
                let mut r2t = self.run_to_thread.lock().await;
                let mut t2r = self.thread_to_run.lock().await;
                let mut st = self.channel_state.lock().await;
                st.record_active(channel.clone(), run_id.clone());
                // Preserve any concurrently established matching-channel root timestamp (e.g. from
                // a poller decision card) when a slash-command introduction post fails (`None`),
                // and evict finished runs ahead of live runs at capacity.
                let merged = upsert_run_to_thread(
                    &mut r2t,
                    run_id.clone(),
                    channel.clone(),
                    incoming_ts.clone(),
                    true,
                    None,
                    Some((&st.live_runs, &st.terminal_runs)),
                );
                let primary_key = incoming_ts.map(|ts| (channel, ts));
                let secondary_key = merged
                    .thread_ts
                    .filter(|ts| !ts.trim().is_empty())
                    .map(|ts| (merged.channel, ts));
                insert_inbound_thread_roots(
                    &mut t2r,
                    &run_id,
                    primary_key,
                    secondary_key,
                    &st.live_runs,
                    &st.terminal_runs,
                )
            };
            if recorded_thread {
                persist_slack_thread_store(
                    self.config.thread_store_path.as_deref(),
                    &self.thread_store_flush_lock,
                    &self.run_to_thread,
                    &self.thread_to_run,
                    &self.channel_state,
                )
                .await;
            }
        }
    }

    async fn recover_mappings(&self) -> Result<(), ProtocolError> {
        recover_slack_mappings(
            &self.client,
            &self.thread_to_run,
            &self.run_to_thread,
            &self.channel_state,
        )
        .await
    }
}

async fn recover_slack_mappings(
    client: &HttpClient,
    thread_to_run: &Mutex<BTreeMap<(String, String), RunId>>,
    run_to_thread: &Mutex<BTreeMap<RunId, RunThreadEntry>>,
    channel_state: &Mutex<ChannelRunState>,
) -> Result<(), ProtocolError> {
    let started_epoch = { channel_state.lock().await.recovery_epoch };
    // Fetch live non-terminal runs (`all: false`) in a single bounded snapshot so large terminal
    // history (>2,000 finished runs) never blocks active Slack channel or thread recovery.
    let page = client
        .call::<_, Page<RunView>>(
            "run.list",
            &json!({
                "cursor": Value::Null,
                "limit": MAX_SLACK_NONTERMINAL_SNAPSHOT,
                "all": false,
            }),
        )
        .await?;
    if page.next_cursor.is_some() {
        return Err(ProtocolError::new(
            ErrorCode::Unavailable,
            Some("slack_recovery_truncated"),
            format!(
                "Slack non-terminal run recovery exceeded {MAX_SLACK_NONTERMINAL_SNAPSHOT} live runs"
            ),
        ));
    }
    let mut discovered: Vec<(String, Option<String>, RunId, bool)> = Vec::new();
    let mut nonterminal_ids = BTreeSet::new();
    for run in page.items {
        nonterminal_ids.insert(run.id.clone());
        if let Some((ch, ts)) = run
            .work_item_fingerprint
            .as_deref()
            .and_then(parse_slack_fingerprint)
        {
            let is_active = matches!(run.status, RunStatus::Running | RunStatus::Waiting);
            discovered.push((ch, ts, run.id, is_active));
        }
    }
    // Channel-level `/yunta run` fingerprints have `ts = None`, while their established root
    // timestamp lives in `run_to_thread`. Merge cached matching-channel Slack roots before
    // stale-thread checks, live-key protection, and `thread_to_run` routing.
    {
        let r2t_guard = run_to_thread.lock().await;
        for (ch, ts, run_id, _) in &mut discovered {
            if ts.is_none() {
                if let Some(cached) = r2t_guard.get(run_id) {
                    if cached.slack_origin && cached.channel == *ch {
                        *ts = cached.thread_ts.clone();
                    }
                }
            }
        }
    }
    // Check if any non-terminal thread candidate collides with a persisted `thread_to_run`
    // entry that was absent from `all: false` (e.g. a persisted finished run on disk).
    // Revalidate those candidates via `run.get` outside the lock so active or resumable
    // stopped runs replace finished entries without clobbering concurrent active runs.
    let stale_thread_candidates: Vec<RunId> = {
        let t2r_guard = thread_to_run.lock().await;
        let mut to_check = BTreeSet::new();
        for (ch, ts, run_id, is_active) in &discovered {
            if let Some(ref thread_ts) = ts {
                if let Some(existing) = t2r_guard.get(&(ch.clone(), thread_ts.clone())) {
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
        to_check.into_iter().collect()
    };
    let mut confirmed_inactive_threads = BTreeSet::new();
    let mut confirmed_terminal_threads = BTreeSet::new();
    for rid in stale_thread_candidates {
        match client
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
    let mut r2t = run_to_thread.lock().await;
    let mut t2r = thread_to_run.lock().await;
    let mut cstate = channel_state.lock().await;
    if cstate.recovery_epoch != started_epoch {
        return Err(ProtocolError::new(
            ErrorCode::Unavailable,
            Some("slack_recovery_invalidated"),
            "Slack run recovery was invalidated by a concurrent lifecycle lookup error; retry",
        ));
    }
    for term_id in &confirmed_terminal_threads {
        cstate.mark_terminal(term_id.clone());
    }
    // Re-merge any matching-channel cached root timestamps recorded concurrently during `run.get`.
    for (ch, ts, run_id, _) in &mut discovered {
        if ts.is_none() {
            if let Some(cached) = r2t.get(run_id) {
                if cached.slack_origin && cached.channel == *ch {
                    *ts = cached.thread_ts.clone();
                }
            }
        }
    }
    // `run.list` orders by `updated_at_ms DESC, run_id DESC`, so an older recently-updated active
    // run A can appear before newer active run B. Feed every active candidate through monotonic
    // ULID selection so the newest active run B always wins.
    // Protect every live snapshot run and thread key (including cached roots for channel-level
    // trigger fingerprints) so inserting another live thread at a full cache evicts a non-live
    // entry instead of an earlier live replacement or slash-created root.
    let protected_runs: BTreeSet<RunId> = discovered
        .iter()
        .map(|(_, _, rid, _)| rid.clone())
        .collect();
    let mut protected_threads: BTreeSet<(String, String)> = discovered
        .iter()
        .filter_map(|(ch, ts, _, _)| ts.as_ref().map(|t| (ch.clone(), t.clone())))
        .collect();
    for (key, rid) in t2r.iter() {
        if protected_runs.contains(rid) {
            protected_threads.insert(key.clone());
        }
    }
    let mut inactive_runs: BTreeSet<RunId> = discovered
        .iter()
        .filter(|(_, _, _, is_active)| !*is_active)
        .map(|(_, _, rid, _)| rid.clone())
        .collect();
    inactive_runs.extend(confirmed_inactive_threads);
    for (ch, ts, run_id, is_active) in discovered {
        let merged = upsert_run_to_thread(
            &mut r2t,
            run_id.clone(),
            ch.clone(),
            ts,
            true,
            Some(&protected_runs),
            Some((&cstate.live_runs, &cstate.terminal_runs)),
        );
        if let Some(ref thread_ts) = merged.thread_ts {
            let key = (ch.clone(), thread_ts.clone());
            if is_active {
                let should_update = match t2r.get(&key) {
                    None => true,
                    Some(existing) => existing < &run_id || inactive_runs.contains(existing),
                };
                if should_update {
                    insert_bounded_preserving(
                        &mut t2r,
                        key,
                        run_id.clone(),
                        MAX_SLACK_CACHE_ENTRIES,
                        &protected_threads,
                    );
                }
            } else {
                let should_update = match t2r.get(&key) {
                    None => true,
                    Some(existing) => {
                        confirmed_terminal_threads.contains(existing)
                            || (inactive_runs.contains(existing) && existing < &run_id)
                    }
                };
                if should_update {
                    insert_bounded_preserving(
                        &mut t2r,
                        key,
                        run_id.clone(),
                        MAX_SLACK_CACHE_ENTRIES,
                        &protected_threads,
                    );
                }
            }
        }
        if is_active {
            cstate.record_active(ch, run_id);
        }
    }
    cstate.mark_recovery_complete_if_epoch(started_epoch);
    Ok(())
}

async fn apply_slack_poller_lifecycle_event(
    client: &HttpClient,
    ev: &PublicEventRecord,
    run_to_thread: &Mutex<BTreeMap<RunId, RunThreadEntry>>,
    thread_to_run: &Mutex<BTreeMap<(String, String), RunId>>,
    channel_state: &Mutex<ChannelRunState>,
) -> Result<(bool, bool), ProtocolError> {
    let is_final = matches!(ev.kind.as_str(), "run_finished" | "run_closed");
    let is_stopped = ev.kind == "run_stopped";
    if is_final {
        // Irreversible final states permanently exclude the run from implicit
        // channel selection, independent of outbound Slack API delivery.
        channel_state.lock().await.mark_terminal(ev.run_id.clone());
    } else if is_stopped {
        // Stopped runs can be resumed later, so evict from `latest_active`
        // without permanently blacklisting in `terminal_runs`.
        channel_state.lock().await.mark_inactive(&ev.run_id);
    } else if matches!(ev.kind.as_str(), "run_started" | "run_resumed") {
        let cached_entry = run_to_thread.lock().await.get(&ev.run_id).cloned();
        if let Some(ref entry) = cached_entry {
            if !entry.slack_origin {
                // Known `default_channel` broadcast for a non-Slack run: never treat as Slack-owned.
                return Ok((is_final, is_stopped));
            }
        }
        let run: RunView = match client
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
        let resolved_origin = match run
            .work_item_fingerprint
            .as_deref()
            .and_then(parse_slack_fingerprint)
        {
            Some((fp_ch, fp_ts)) => {
                // Channel-level `/yunta run` uses a trigger-based fingerprint whose `thread_ts`
                // is `None`, while the posted root message timestamp is recorded in `run_to_thread`.
                // Preserve that established thread timestamp when the channel matches.
                let merged_ts = fp_ts.or_else(|| {
                    cached_entry
                        .as_ref()
                        .filter(|e| e.slack_origin && e.channel == fp_ch)
                        .and_then(|e| e.thread_ts.clone())
                });
                Some((fp_ch, merged_ts))
            }
            None => cached_entry
                .as_ref()
                .filter(|e| e.slack_origin)
                .map(|e| (e.channel.clone(), e.thread_ts.clone())),
        };
        // Only runs with an established Slack correlation update implicit Slack command
        // routing; non-Slack CLI/Jira/GitHub runs must never hijack `default_channel`.
        if let Some((ch, ts)) = resolved_origin {
            let run_is_active = matches!(run.status, RunStatus::Running | RunStatus::Waiting);
            let run_is_final = run.status.is_final();
            let merged = {
                let mut r2t = run_to_thread.lock().await;
                let st = channel_state.lock().await;
                upsert_run_to_thread(
                    &mut r2t,
                    ev.run_id.clone(),
                    ch.clone(),
                    ts,
                    true,
                    None,
                    Some((&st.live_runs, &st.terminal_runs)),
                )
            };
            let effective_ts = merged.thread_ts;
            // Revalidate any colliding cached thread target outside locks so lifecycle replays
            // enforce the same priority rules (`Active > Stopped > Terminal`, tie-broken by newer
            // `RunId`) as startup recovery and never let a finished replay overwrite an active run.
            let mut confirmed_inactive_id: Option<RunId> = None;
            let mut confirmed_terminal_id: Option<RunId> = None;
            if let Some(ref thread_ts) = effective_ts {
                let key = (ch.clone(), thread_ts.clone());
                let existing = thread_to_run.lock().await.get(&key).cloned();
                if let Some(existing_id) = existing {
                    let needs_check = if run_is_active {
                        existing_id > ev.run_id
                    } else if !run_is_final {
                        existing_id != ev.run_id
                    } else {
                        false
                    };
                    if needs_check {
                        match client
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
            let mut t2r = thread_to_run.lock().await;
            let mut st = channel_state.lock().await;
            if let Some(ref term_id) = confirmed_terminal_id {
                st.mark_terminal(term_id.clone());
            }
            if run_is_final {
                st.mark_terminal(ev.run_id.clone());
            } else if run_is_active {
                if ev.kind == "run_resumed" {
                    st.clear_terminal(&ev.run_id);
                }
                st.record_active(ch.clone(), ev.run_id.clone());
            } else {
                st.mark_inactive(&ev.run_id);
            }
            if let Some(thread_ts) = effective_ts {
                let key = (ch, thread_ts);
                let should_update = match t2r.get(&key) {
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
                    let protected = BTreeSet::from([key.clone()]);
                    insert_t2r_preferring_live(
                        &mut t2r,
                        key,
                        ev.run_id.clone(),
                        &protected,
                        &st.live_runs,
                        &st.terminal_runs,
                    );
                }
            }
        }
    }
    Ok((is_final, is_stopped))
}

async fn record_poller_posted_root(
    run_to_thread: &Mutex<BTreeMap<RunId, RunThreadEntry>>,
    thread_to_run: &Mutex<BTreeMap<(String, String), RunId>>,
    channel_state: &Mutex<ChannelRunState>,
    run_id: RunId,
    channel: String,
    posted_ts: String,
    slack_origin: bool,
) {
    let mut r2t = run_to_thread.lock().await;
    let mut t2r = thread_to_run.lock().await;
    let st = channel_state.lock().await;
    let merged = upsert_run_to_thread(
        &mut r2t,
        run_id.clone(),
        channel.clone(),
        Some(posted_ts.clone()),
        slack_origin,
        None,
        Some((&st.live_runs, &st.terminal_runs)),
    );
    // Always register each successfully posted visible root for inbound routing while
    // protecting both the posted root and the established outbound root (and preferring to evict
    // terminal/non-live entries over active roots) at full cache capacity.
    let secondary_key = merged
        .thread_ts
        .filter(|ts| !ts.trim().is_empty())
        .map(|ts| (merged.channel, ts));
    insert_inbound_thread_roots(
        &mut t2r,
        &run_id,
        Some((channel, posted_ts)),
        secondary_key,
        &st.live_runs,
        &st.terminal_runs,
    );
}

/// Running Slack bridge daemon (`axum` HTTP endpoints + background `events.since` poller).
pub struct SlackBridgeServer {
    addr: SocketAddr,
    opened_places: OpenedPlacesMap,
    shutdown_tx: watch::Sender<bool>,
    http_task: Option<JoinHandle<()>>,
    poll_task: Option<JoinHandle<()>>,
}

impl SlackBridgeServer {
    /// Binds and starts the Slack HTTP receiver (`/slack/events`, `/slack/commands`,
    /// `/slack/interactions`) and background `events.since` poller.
    ///
    /// Fails closed immediately if `config.signing_secret` is empty.
    pub async fn bind(
        config: SlackBridgeConfig,
        client: HttpClient,
        api: Option<SlackApiClient>,
    ) -> Result<Self, ProtocolError> {
        let epoch_anchor_ms = jiff::Timestamp::now().as_millisecond();
        let mono_anchor = Instant::now();
        let monotonic_clock: SlackClock = Arc::new(move || {
            let elapsed = i64::try_from(mono_anchor.elapsed().as_millis()).unwrap_or(i64::MAX);
            epoch_anchor_ms.saturating_add(elapsed)
        });
        let wall_clock_secs: SlackClock = Arc::new(|| jiff::Timestamp::now().as_second());
        Self::bind_with_clocks(config, client, api, monotonic_clock, wall_clock_secs).await
    }

    /// Binds and starts the Slack HTTP receiver using an injected millisecond clock
    /// for deterministic confirm-lock and duplicate-click testing.
    pub async fn bind_with_clock(
        config: SlackBridgeConfig,
        client: HttpClient,
        api: Option<SlackApiClient>,
        now_ms: SlackClock,
    ) -> Result<Self, ProtocolError> {
        let clock_for_sig = Arc::clone(&now_ms);
        let wall_now_secs: SlackClock = Arc::new(move || (clock_for_sig)() / MILLIS_PER_SECOND);
        Self::bind_with_clocks(config, client, api, now_ms, wall_now_secs).await
    }

    async fn bind_with_clocks(
        config: SlackBridgeConfig,
        client: HttpClient,
        api: Option<SlackApiClient>,
        now_ms: SlackClock,
        wall_now_secs: SlackClock,
    ) -> Result<Self, ProtocolError> {
        if config.signing_secret.trim().is_empty() {
            return Err(ProtocolError::invalid(
                "missing_slack_signing_secret",
                "Slack bridge requires a non-empty signing secret (`--signing-secret` or `YUNTA_SLACK_SIGNING_SECRET`)",
            ));
        }

        let listener = TcpListener::bind(config.listen).await.map_err(|e| {
            ProtocolError::internal(format!(
                "failed to bind Slack bridge listener on {}: {e}",
                config.listen
            ))
        })?;
        let addr = listener.local_addr().map_err(|e| {
            ProtocolError::internal(format!("failed to read Slack bridge local addr: {e}"))
        })?;

        let client_arc = Arc::new(client);
        let thread_to_run = Arc::new(Mutex::new(BTreeMap::new()));
        let run_to_thread = Arc::new(Mutex::new(BTreeMap::new()));
        let channel_state = Arc::new(Mutex::new(ChannelRunState::default()));
        let thread_store_flush_lock = Arc::new(Mutex::new(()));
        let opened_places = Arc::new(Mutex::new(BTreeMap::new()));

        {
            let entries = load_slack_thread_store_async(config.thread_store_path.clone()).await;
            let mut t2r = thread_to_run.lock().await;
            let mut r2t = run_to_thread.lock().await;
            restore_persisted_slack_entries(entries, &mut t2r, &mut r2t);
        }

        // Recover durable Slack channel/thread correlations once at startup. If startup recovery
        // fails, `recovery_complete` remains false so the first implicit command retries cleanly.
        if let Err(err) =
            recover_slack_mappings(&client_arc, &thread_to_run, &run_to_thread, &channel_state)
                .await
        {
            tracing::warn!(error = %err, "initial Slack run mapping recovery failed; will retry on command");
        }

        let state = Arc::new(SlackServerState {
            config: config.clone(),
            client: Arc::clone(&client_arc),
            api: api.clone(),
            now_ms,
            wall_now_secs,
            thread_to_run: Arc::clone(&thread_to_run),
            run_to_thread: Arc::clone(&run_to_thread),
            channel_state: Arc::clone(&channel_state),
            thread_store_flush_lock: Arc::clone(&thread_store_flush_lock),
            opened_places: Arc::clone(&opened_places),
            last_action_ms: Mutex::new(BTreeMap::new()),
            in_flight_opens: Mutex::new(BTreeSet::new()),
            pending_confirms: Mutex::new(BTreeMap::new()),
            confirm_seq: AtomicU64::new(1),
        });

        let app = Router::new()
            .route("/healthz", get(handle_healthz))
            .route("/slack/events", post(handle_slack_events))
            .route("/slack/commands", post(handle_slack_commands))
            .route("/slack/interactions", post(handle_slack_interactions))
            .layer(DefaultBodyLimit::max(MAX_BRIDGE_WEBHOOK_BODY_BYTES))
            .with_state(state);

        let (shutdown_tx, mut http_shutdown_rx) = watch::channel(false);
        let poll_shutdown_rx = shutdown_tx.subscribe();

        let http_task = tokio::spawn(async move {
            let serve = axum::serve(listener, app).with_graceful_shutdown(async move {
                loop {
                    if *http_shutdown_rx.borrow() || http_shutdown_rx.changed().await.is_err() {
                        break;
                    }
                }
            });
            if let Err(err) = serve.await {
                tracing::warn!(error = %err, "slack bridge HTTP server exited with error");
            }
        });

        let poll_client = Arc::clone(&client_arc);
        let poll_cfg = config.clone();
        let poll_task = tokio::spawn(async move {
            run_event_poller(
                Arc::clone(&poll_client),
                poll_cfg.reader_name.clone(),
                poll_cfg.poll_interval,
                poll_shutdown_rx,
                move |ev| {
                    let c = Arc::clone(&poll_client);
                    let api_c = api.clone();
                    let cfg = poll_cfg.clone();
                    let r2t = Arc::clone(&run_to_thread);
                    let t2r = Arc::clone(&thread_to_run);
                    let cstate = Arc::clone(&channel_state);
                    let flush_lock = Arc::clone(&thread_store_flush_lock);
                    async move {
                        let (is_final, is_stopped) =
                            apply_slack_poller_lifecycle_event(&c, &ev, &r2t, &t2r, &cstate)
                                .await?;
                        let Some(api_client) = api_c.as_ref() else {
                            return Ok(());
                        };
                        let prepared = prepare_slack_public_event(
                            &c,
                            &ev,
                            &cfg.default_channel,
                            &r2t,
                            Some(&cstate),
                            cfg.public_url.as_deref(),
                        )
                        .await?;
                        if let Some(post) = prepared {
                            let ts = api_client
                                .post_message(
                                    &post.channel,
                                    post.thread_ts.as_deref(),
                                    &post.plain,
                                    &post.blocks,
                                )
                                .await?;
                            if !is_final && !is_stopped && post.has_slack_correlation {
                                cstate
                                    .lock()
                                    .await
                                    .record_active(post.channel.clone(), ev.run_id.clone());
                            }
                            if post.thread_ts.is_none() && !ts.is_empty() {
                                record_poller_posted_root(
                                    &r2t,
                                    &t2r,
                                    &cstate,
                                    ev.run_id.clone(),
                                    post.channel,
                                    ts,
                                    post.has_slack_correlation,
                                )
                                .await;
                                persist_slack_thread_store(
                                    cfg.thread_store_path.as_deref(),
                                    &flush_lock,
                                    &r2t,
                                    &t2r,
                                    &cstate,
                                )
                                .await;
                            }
                        }
                        Ok(())
                    }
                },
                |stage, pos, err| {
                    tracing::warn!(
                        stage = ?stage,
                        position = ?pos,
                        error = %err,
                        "slack bridge event poller error"
                    );
                },
            )
            .await;
        });

        Ok(Self {
            addr,
            opened_places,
            shutdown_tx,
            http_task: Some(http_task),
            poll_task: Some(poll_task),
        })
    }

    /// Returns the bound HTTP socket address.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Records a review place opened by `actor_id` for `decision_id` (shared with Web sessions).
    pub async fn record_opened_place(
        &self,
        actor_id: &str,
        decision_id: &DecisionId,
        place: impl Into<String>,
    ) {
        let mut guard = self.opened_places.lock().await;
        let key = (actor_id.to_string(), decision_id.clone());
        if !guard.contains_key(&key) && guard.len() >= MAX_SLACK_CACHE_ENTRIES {
            if let Some(oldest) = guard.keys().next().cloned() {
                guard.remove(&oldest);
            }
        }
        guard.entry(key).or_default().insert(place.into());
    }

    /// Returns the number of tracked `openedPlaces` recorded for `(actor_id, decision_id)`.
    pub async fn opened_places_count(&self, actor_id: &str, decision_id: &DecisionId) -> usize {
        self.opened_places
            .lock()
            .await
            .get(&(actor_id.to_string(), decision_id.clone()))
            .map_or(0, BTreeSet::len)
    }

    /// Gracefully stops both the HTTP webhook listener and the background event poller.
    pub async fn stop(mut self) {
        // best-effort: signal background tasks to exit cleanly.
        let _ = self.shutdown_tx.send(true);
        if let Some(h) = self.http_task.take() {
            // best-effort: wait for webhook server drain.
            let _ = h.await;
        }
        if let Some(h) = self.poll_task.take() {
            // best-effort: wait for poller exit.
            let _ = h.await;
        }
    }
}

impl Drop for SlackBridgeServer {
    fn drop(&mut self) {
        // best-effort: notify background tasks on drop.
        let _ = self.shutdown_tx.send(true);
        if let Some(h) = self.http_task.take() {
            h.abort();
        }
        if let Some(h) = self.poll_task.take() {
            h.abort();
        }
    }
}

/// Runs the Slack bridge server until `shutdown_rx` signals `true`.
pub async fn run_slack_bridge_server(
    config: SlackBridgeConfig,
    client: HttpClient,
    api: Option<SlackApiClient>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<(), ProtocolError> {
    let srv = SlackBridgeServer::bind(config, client, api).await?;
    tracing::info!(listen = %srv.local_addr(), "yunta Slack bridge started");
    loop {
        if *shutdown_rx.borrow() || shutdown_rx.changed().await.is_err() {
            break;
        }
    }
    srv.stop().await;
    Ok(())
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
    let status = http_status_for_error(err.code);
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

async fn resolve_slack_target_run(
    state: &SlackServerState,
    explicit_run: Option<&str>,
    channel_id: &str,
    thread_ts: Option<&str>,
) -> Result<Option<RunId>, ProtocolError> {
    if let Some(raw_ref) = explicit_run.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(full) = RunId::parse(raw_ref) {
            return Ok(Some(full));
        }
        let view: RunView = state
            .client
            .call("run.get", &json!({ "run_id": raw_ref }))
            .await?;
        return Ok(Some(view.id));
    }
    if let Some(ts) = thread_ts.map(str::trim).filter(|s| !s.is_empty()) {
        return resolve_slack_thread_run(state, channel_id, ts).await;
    }
    if !channel_id.trim().is_empty() {
        let recovery_complete = { state.channel_state.lock().await.recovery_complete };
        if !recovery_complete {
            state.recover_mappings().await?;
        }
        let cached = { state.channel_state.lock().await.get_latest(channel_id) };
        if let Some(rid) = cached {
            if let Some(active_id) = validate_active_channel_run(state, channel_id, &rid).await? {
                return Ok(Some(active_id));
            }
        }
        state.recover_mappings().await?;
        let recovered = { state.channel_state.lock().await.get_latest(channel_id) };
        if let Some(rid) = recovered {
            return validate_active_channel_run(state, channel_id, &rid).await;
        }
    }
    Ok(None)
}

async fn resolve_slack_thread_run(
    state: &SlackServerState,
    channel_id: &str,
    thread_ts: &str,
) -> Result<Option<RunId>, ProtocolError> {
    let key = (channel_id.to_string(), thread_ts.to_string());
    let recovery_complete = { state.channel_state.lock().await.recovery_complete };
    if !recovery_complete {
        state.recover_mappings().await?;
    }
    let cached = state.thread_to_run.lock().await.get(&key).cloned();
    if let Some(rid) = cached {
        match state
            .client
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
                if view.status.is_final() {
                    state.channel_state.lock().await.mark_terminal(rid.clone());
                }
                state.recover_mappings().await?;
                return Ok(state
                    .thread_to_run
                    .lock()
                    .await
                    .get(&key)
                    .cloned()
                    .or(Some(rid)));
            }
            Err(err) if err.code == ErrorCode::NotFound => {
                {
                    let mut t2r = state.thread_to_run.lock().await;
                    if t2r.get(&key) == Some(&rid) {
                        t2r.remove(&key);
                    }
                }
                state.recover_mappings().await?;
                return Ok(state.thread_to_run.lock().await.get(&key).cloned());
            }
            Err(err) => return Err(err),
        }
    }
    state.recover_mappings().await?;
    Ok(state.thread_to_run.lock().await.get(&key).cloned())
}

async fn validate_active_channel_run(
    state: &SlackServerState,
    channel_id: &str,
    rid: &RunId,
) -> Result<Option<RunId>, ProtocolError> {
    match state
        .client
        .call::<_, RunView>(
            "run.get",
            &RunIdParams {
                run_id: rid.clone(),
            },
        )
        .await
    {
        Ok(view) if matches!(view.status, RunStatus::Running | RunStatus::Waiting) => {
            Ok(Some(rid.clone()))
        }
        Ok(view) if view.status == RunStatus::Stopped => {
            state.channel_state.lock().await.mark_inactive(rid);
            Ok(None)
        }
        Ok(_) => {
            state.channel_state.lock().await.mark_terminal(rid.clone());
            Ok(None)
        }
        Err(err) if err.code == ErrorCode::NotFound => {
            state
                .channel_state
                .lock()
                .await
                .remove_if_matches(channel_id, rid);
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

async fn handle_healthz() -> impl IntoResponse {
    (
        StatusCode::OK,
        Json(json!({ "ok": true, "bridge": "slack" })),
    )
}

#[derive(Debug, Deserialize)]
struct SlackEventEnvelope {
    #[serde(rename = "type")]
    kind: String,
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
        || ev.user.as_deref() == Some(state.config.bot_user_id.as_str())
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
    let (Some(user), Some(channel)) = (ev.user, ev.channel) else {
        return (StatusCode::OK, Json(json!({ "ok": true }))).into_response();
    };
    let Some(thread_ts) = ev.thread_ts else {
        return (
            StatusCode::OK,
            Json(json!({ "ok": true, "ignored": "non_thread" })),
        )
            .into_response();
    };
    let maybe_run = match resolve_slack_thread_run(&state, &channel, &thread_ts).await {
        Ok(rid) => rid,
        Err(err) => return map_err_response(err),
    };
    let Some(run_id) = maybe_run else {
        return (
            StatusCode::OK,
            Json(json!({ "ok": true, "ignored": "untracked_thread" })),
        )
            .into_response();
    };

    if let Err(err) = check_allowed_slack_user(&state.config, &user) {
        return map_err_response(err);
    }

    let event_id = env
        .event_id
        .or(ev.ts)
        .unwrap_or_else(|| format!("slack-{channel}-{thread_ts}"));
    let delegated = DelegatedActor {
        provider: "slack".to_string(),
        external_account_id: user,
        webhook_event_id: format!("slack:{event_id}"),
    };

    let cmd = match parse_bridge_command(&ev.text) {
        Ok(Some(c)) => c,
        Ok(None) => {
            // Plain reply in a run's thread translates to `say`, preserving multi-session disambiguation.
            let trimmed = ev.text.trim();
            if trimmed.is_empty() {
                return (StatusCode::OK, Json(json!({ "ok": true }))).into_response();
            }
            return match execute_bridge_command(
                &state.client,
                &run_id,
                BridgeCommand::Say {
                    message: Some(trimmed.to_string()),
                    interrupt: false,
                    session: None,
                },
                Some(delegated),
                None,
            )
            .await
            {
                Ok(_) => (
                    StatusCode::OK,
                    Json(json!({ "ok": true, "steered": true, "run_id": run_id })),
                )
                    .into_response(),
                Err(err) => map_err_response(err),
            };
        }
        Err(err) => return map_err_response(err),
    };

    if matches!(cmd, BridgeCommand::Decide { .. }) {
        return map_err_response(ProtocolError::refused(
            "confirmation_modal_required",
            "Slack decisions require the 2-step confirmation modal; click the decision card button or run `/yunta decide`",
        ));
    }

    match execute_bridge_command(&state.client, &run_id, cmd, Some(delegated), None).await {
        Ok(_) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "relayed": true, "run_id": run_id })),
        )
            .into_response(),
        Err(err) => map_err_response(err),
    }
}

#[derive(Debug, Deserialize)]
struct SlackSlashForm {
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
    let has_thread_ts = form
        .thread_ts
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    let (explicit_run, cmd) = if has_thread_ts {
        match yunta_client::bridge::parse_bridge_command_args(&form.text) {
            Ok(cmd) => (None, cmd),
            Err(err) => return map_err_response(err),
        }
    } else {
        match parse_bridge_command_args_with_run(&form.text) {
            Ok(parsed) => parsed,
            Err(err) => return map_err_response(err),
        }
    };

    match cmd {
        BridgeCommand::Run { workflow, prompt } => {
            let wf = workflow.unwrap_or_else(|| state.config.default_workflow.clone());
            let title = prompt
                .clone()
                .unwrap_or_else(|| format!("Slack run ({wf})"));
            let now_secs = (state.now_ms)() / MILLIS_PER_SECOND;
            let trigger_key = if form.trigger_id.trim().is_empty() {
                format!("{}-{now_secs}", form.channel_id)
            } else {
                form.trigger_id.clone()
            };
            let target_channel = if form.channel_id.trim().is_empty() {
                state.config.default_channel.clone()
            } else {
                form.channel_id.clone()
            };
            let fp_key = form
                .thread_ts
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&trigger_key);
            let external_id = format!("slack:{target_channel}:{trigger_key}");
            let content_trust = if !state.config.allowed_users.is_empty()
                && state.config.allowed_users.contains(&form.user_id)
            {
                ContentTrust::Internal
            } else {
                ContentTrust::ExternalUntrusted
            };
            let envelope = WorkItemEnvelope {
                source: WorkItemSource::Schedule,
                external_id: external_id.clone(),
                fingerprint: format!("slack:{target_channel}:{fp_key}"),
                idempotency_key: format!("slack:{external_id}"),
                target: WorkItemTarget {
                    project_id: state.config.default_project_id.clone(),
                    workflow: wf.clone(),
                    priority: WorkItemPriority::default(),
                },
                trigger_actor: WorkItemTriggerActor {
                    external_account_id: form.user_id.clone(),
                },
                content_trust,
                payload: WorkItemPayload {
                    title: title.clone(),
                    body_markdown: prompt.unwrap_or_default(),
                    issue_type: Some("SlackCommand".to_string()),
                    labels: Vec::new(),
                    acceptance_criteria: Vec::new(),
                    artifacts: Vec::new(),
                },
                callback: Some(WorkItemCallback {
                    bridge: state.config.reader_name.clone(),
                    thread_ref: target_channel.clone(),
                }),
            };
            let res: Result<IngestionSubmitResult, ProtocolError> = state
                .client
                .call(
                    "ingestion.submit",
                    &IngestionSubmitParams {
                        envelope,
                        cooldown_ms: None,
                    },
                )
                .await;
            match res {
                Ok(ingested) => {
                    if let Some(ref rid) = ingested.run_id {
                        let posted_ts = if let Some(ref api) = state.api {
                            if !target_channel.is_empty() {
                                let intro = format!(
                                    "Started Yunta run `{}` (`{wf}`): {title}",
                                    rid.as_str()
                                );
                                let blocks = vec![markdown_section_block(intro.clone())];
                                api.post_message(
                                    &target_channel,
                                    form.thread_ts.as_deref(),
                                    &intro,
                                    &blocks,
                                )
                                .await
                                .ok()
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        let thread_ts = form
                            .thread_ts
                            .filter(|s| !s.is_empty())
                            .or_else(|| posted_ts.filter(|s| !s.is_empty()));
                        state
                            .record_thread_mapping(target_channel, thread_ts, rid.clone())
                            .await;
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "response_type": "ephemeral",
                            "text": format!(
                                "Run submitted ({}).",
                                ingested
                                    .run_id
                                    .as_ref()
                                    .map_or("queued", RunId::as_str)
                            ),
                            "run_id": ingested.run_id
                        })),
                    )
                        .into_response()
                }
                Err(err) => map_err_response(err),
            }
        }
        BridgeCommand::Decide {
            option,
            text,
            decision,
        } => {
            let run_id = match resolve_slack_target_run(
                &state,
                explicit_run.as_deref(),
                &form.channel_id,
                form.thread_ts.as_deref(),
            )
            .await
            {
                Ok(Some(id)) => id,
                Ok(None) => {
                    return map_err_response(ProtocolError::not_found(
                        "run_not_found",
                        "no active Yunta run found for this Slack channel or thread; pass `--run <id>` or reply inside a run thread",
                    ));
                }
                Err(err) => return map_err_response(err),
            };
            let trigger_id = form.trigger_id.trim();
            if trigger_id.is_empty() {
                return map_err_response(ProtocolError::refused(
                    "confirmation_modal_required",
                    "Slack `/yunta decide` requires a `trigger_id` to open the 2-step confirmation modal; click a decision button instead",
                ));
            }
            let decision_id = match resolve_open_decision(&state.client, &run_id, decision).await {
                Ok(did) => did,
                Err(err) => return map_err_response(err),
            };
            open_slack_confirmation_modal(
                &state,
                form.user_id,
                run_id,
                decision_id,
                option,
                text,
                Some(trigger_id.to_string()),
                "slash",
            )
            .await
        }
        live_cmd => {
            let run_id = match resolve_slack_target_run(
                &state,
                explicit_run.as_deref(),
                &form.channel_id,
                form.thread_ts.as_deref(),
            )
            .await
            {
                Ok(Some(id)) => id,
                Ok(None) => {
                    return map_err_response(ProtocolError::not_found(
                        "run_not_found",
                        "no active Yunta run found for this Slack channel or thread; pass `--run <id>` or reply inside a run thread",
                    ));
                }
                Err(err) => return map_err_response(err),
            };
            let req_ts = headers
                .get("x-slack-request-timestamp")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("0");
            let event_suffix = if !form.trigger_id.trim().is_empty() {
                form.trigger_id.clone()
            } else {
                format!("{}-{}-{}", req_ts.trim(), form.channel_id, form.user_id)
            };
            let delegated = DelegatedActor {
                provider: "slack".to_string(),
                external_account_id: form.user_id,
                webhook_event_id: format!("slack:cmd:{event_suffix}"),
            };
            match execute_bridge_command(&state.client, &run_id, live_cmd, Some(delegated), None)
                .await
            {
                Ok(_) => (
                    StatusCode::OK,
                    Json(json!({
                        "response_type": "ephemeral",
                        "text": format!("Relayed command for run `{}`.", run_id.as_str())
                    })),
                )
                    .into_response(),
                Err(err) => map_err_response(err),
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct SlackInteractionForm {
    payload: String,
}

#[derive(Debug, Deserialize)]
struct SlackInteractionPayload {
    #[serde(rename = "type", default)]
    kind: String,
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

#[derive(Debug, Deserialize)]
struct SlackInteractionUser {
    id: String,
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

    match payload.kind.as_str() {
        "block_actions" => handle_slack_block_action(&state, payload).await,
        "message_action" => handle_slack_message_shortcut(&state, payload).await,
        "view_submission" => handle_slack_view_submission(&state, payload).await,
        _ => (StatusCode::OK, Json(json!({ "ok": true }))).into_response(),
    }
}

async fn handle_slack_message_shortcut(
    state: &SlackServerState,
    payload: SlackInteractionPayload,
) -> Response {
    let channel_id = payload
        .channel
        .as_ref()
        .map(|c| c.id.as_str())
        .unwrap_or("");
    let thread_ts = payload
        .message
        .as_ref()
        .and_then(|m| m.thread_ts.as_deref().or(m.ts.as_deref()));
    let run_id = match resolve_slack_target_run(state, None, channel_id, thread_ts).await {
        Ok(Some(id)) => id,
        Ok(None) => {
            return map_err_response(ProtocolError::not_found(
                "run_not_found",
                "no active Yunta run associated with this Slack message thread",
            ));
        }
        Err(err) => return map_err_response(err),
    };
    let trigger_id = payload
        .trigger_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let Some(trigger_id) = trigger_id else {
        return map_err_response(ProtocolError::refused(
            "confirmation_modal_required",
            "Slack message shortcut requires a `trigger_id` to open the 2-step confirmation modal",
        ));
    };
    let decision_id = match resolve_open_decision(&state.client, &run_id, None).await {
        Ok(did) => did,
        Err(err) => return map_err_response(err),
    };
    let dec: DecisionView = match state
        .client
        .call(
            "decision.get",
            &DecisionGetParams {
                run_id: run_id.clone(),
                decision_id: decision_id.clone(),
            },
        )
        .await
    {
        Ok(d) => d,
        Err(err) => return map_err_response(err),
    };
    let requested_opt = payload
        .callback_id
        .as_deref()
        .and_then(|cid| cid.strip_prefix("yunta:decide:"))
        .and_then(|opt| OptionId::parse(opt).ok());
    let option = requested_opt
        .or_else(|| {
            dec.menu
                .iter()
                .find(|e| e.offered && e.recommended)
                .map(|e| e.option.clone())
        })
        .or_else(|| {
            dec.menu
                .iter()
                .find(|e| e.offered)
                .map(|e| e.option.clone())
        });
    let Some(option) = option else {
        return map_err_response(ProtocolError::invalid(
            "no_offered_option",
            format!("decision `{decision_id}` has no offered options"),
        ));
    };
    open_slack_confirmation_modal(
        state,
        payload.user.id,
        run_id,
        decision_id,
        option,
        None,
        Some(trigger_id.to_string()),
        "shortcut",
    )
    .await
}

async fn handle_slack_block_action(
    state: &SlackServerState,
    payload: SlackInteractionPayload,
) -> Response {
    let Some(action) = payload.actions.into_iter().next() else {
        return (StatusCode::OK, Json(json!({ "ok": true }))).into_response();
    };
    if let Some(dec_str) = action.action_id.strip_prefix("yunta:gate_link:") {
        let count = if let Ok(dec_id) = DecisionId::parse(dec_str) {
            let place = action
                .value
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("overview")
                .to_string();
            let mut merged = {
                let mut guard = state.opened_places.lock().await;
                let key = (payload.user.id.clone(), dec_id.clone());
                if !guard.contains_key(&key) && guard.len() >= MAX_SLACK_CACHE_ENTRIES {
                    if let Some(oldest) = guard.keys().next().cloned() {
                        guard.remove(&oldest);
                    }
                }
                let entry = guard.entry(key).or_default();
                entry.insert(place.clone());
                entry.clone()
            };
            let daemon_places = state
                .client
                .record_opened_place(&dec_id, &place, Some("slack"), Some(&payload.user.id))
                .await
                .unwrap_or_default();
            merged.extend(daemon_places);
            merged.len()
        } else {
            0
        };
        return (
            StatusCode::OK,
            Json(json!({ "ok": true, "opened_places_count": count })),
        )
            .into_response();
    }

    let Some(rest) = action.action_id.strip_prefix("yunta:decide:") else {
        return map_err_response(ProtocolError::invalid(
            "unknown_slack_action",
            format!("unsupported Slack action_id `{}`", action.action_id),
        ));
    };
    let Some(raw_val) = action.value.as_deref() else {
        return map_err_response(ProtocolError::invalid(
            "invalid_slack_action_value",
            "missing action value (`<run_id>:<decision_id>:<option>`)",
        ));
    };
    let mut parts = raw_val.splitn(3, ':');
    let (Some(run_str), Some(dec_str), Some(opt_str)) = (parts.next(), parts.next(), parts.next())
    else {
        return map_err_response(ProtocolError::invalid(
            "invalid_slack_action_value",
            format!("invalid action value `{raw_val}` (action `{rest}`)"),
        ));
    };
    let (Ok(run_id), Ok(decision_id), Ok(option)) = (
        RunId::parse(run_str),
        DecisionId::parse(dec_str),
        OptionId::parse(opt_str),
    ) else {
        return map_err_response(ProtocolError::invalid(
            "invalid_slack_action_value",
            "action value carries invalid run_id, decision_id, or option",
        ));
    };

    let action_suffix = action
        .action_ts
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("click");
    open_slack_confirmation_modal(
        state,
        payload.user.id,
        run_id,
        decision_id,
        option,
        None,
        payload.trigger_id,
        action_suffix,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn open_slack_confirmation_modal(
    state: &SlackServerState,
    user_id: String,
    run_id: RunId,
    decision_id: DecisionId,
    option: OptionId,
    text: Option<String>,
    trigger_id: Option<String>,
    action_suffix: &str,
) -> Response {
    let click_ms = (state.now_ms)();
    let debounce_key = (user_id.clone(), decision_id.clone(), option.clone());
    {
        let mut in_flight = state.in_flight_opens.lock().await;
        if in_flight.contains(&debounce_key) {
            return map_err_response(ProtocolError::new(
                ErrorCode::Conflict,
                Some("duplicate_slack_action"),
                "duplicate Slack click suppressed while confirmation modal is opening",
            ));
        }
        let clicks = state.last_action_ms.lock().await;
        if let Some(&prev_ms) = clicks.get(&debounce_key) {
            if click_ms.saturating_sub(prev_ms) < SLACK_CONFIRM_LOCK_MS {
                return map_err_response(ProtocolError::new(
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
        .client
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
            return map_err_response(err);
        }
    };
    let decision: DecisionView = match state
        .client
        .call(
            "decision.get",
            &DecisionGetParams {
                run_id: run_id.clone(),
                decision_id: decision_id.clone(),
            },
        )
        .await
    {
        Ok(d) => d,
        Err(err) => {
            state.in_flight_opens.lock().await.remove(&debounce_key);
            return map_err_response(err);
        }
    };
    let daemon_opened = state
        .client
        .get_opened_places(&decision_id, Some("slack"), Some(&user_id))
        .await
        .unwrap_or_default();
    let daemon_status: yunta_protocol::views::DaemonStatusView =
        match state.client.call("daemon.status", &json!({})).await {
            Ok(status) => status,
            Err(err) => {
                state.in_flight_opens.lock().await.remove(&debounce_key);
                return map_err_response(err);
            }
        };

    if !decision.open {
        state.in_flight_opens.lock().await.remove(&debounce_key);
        return map_err_response(ProtocolError::new(
            ErrorCode::Conflict,
            Some("decision_already_resolved"),
            format!("decision `{decision_id}` is already closed"),
        ));
    }
    if !decision
        .menu
        .iter()
        .any(|entry| entry.offered && entry.option == option)
    {
        state.in_flight_opens.lock().await.remove(&debounce_key);
        return map_err_response(ProtocolError::invalid(
            "option_not_offered",
            format!("option `{option}` is not offered for decision `{decision_id}`"),
        ));
    }

    let mut actor_opened = state
        .opened_places
        .lock()
        .await
        .get(&(user_id.clone(), decision_id.clone()))
        .cloned()
        .unwrap_or_default();
    actor_opened.extend(daemon_opened);
    let canonical_places = crate::blocks::decision_review_places(&decision);
    let opened_places_count = canonical_places
        .iter()
        .filter(|place| actor_opened.contains(place.as_str()))
        .count();

    let seq = state.confirm_seq.fetch_add(1, Ordering::Relaxed);
    let confirm_id = format!("slack-confirm-{seq:020}-{}-{action_suffix}", run.revision);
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
            return map_err_response(ProtocolError::internal(format!(
                "failed to encode Slack modal metadata: {err}"
            )));
        }
    };
    let modal = build_confirmation_modal(
        &decision,
        &option,
        run.revision,
        &actor_opened,
        &private_metadata,
    );

    if let (Some(api), Some(trig)) = (
        state.api.as_ref(),
        trigger_id.as_deref().filter(|t| !t.trim().is_empty()),
    ) {
        if let Err(err) = api.open_view(trig, &modal).await {
            state.in_flight_opens.lock().await.remove(&debounce_key);
            return map_err_response(err);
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
                actor_id: user_id,
                run_id: run_id.clone(),
                decision_id: decision_id.clone(),
                option: option.clone(),
                text,
                review_rev: run.revision,
                note_count: decision.notes.len(),
                opened_at_ms: lock_start_ms,
                daemon_instance_id: daemon_status.instance_id.clone(),
                daemon_build_id: daemon_status.build_id.clone(),
                daemon_uptime_secs: daemon_status.uptime_secs,
            },
            MAX_PENDING_SLACK_CONFIRMS,
        );
    }

    (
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
        .into_response()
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
    let Some(view) = payload.view else {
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
    let modal_note = extract_modal_note_text(&view);

    let pending = {
        let guard = state.pending_confirms.lock().await;
        guard.get(&meta.confirm_id).cloned()
    };
    let Some(pending) = pending else {
        return view_submission_error_response(
            "Confirmation modal is unknown, expired, or already submitted (invalid_or_replayed_confirmation).",
        );
    };
    if pending.actor_id != payload.user.id
        || pending.run_id != meta.run_id
        || pending.decision_id != meta.decision_id
        || pending.option != meta.option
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
        .client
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
    let live_dec: DecisionView = match state
        .client
        .call(
            "decision.get",
            &DecisionGetParams {
                run_id: pending.run_id.clone(),
                decision_id: pending.decision_id.clone(),
            },
        )
        .await
    {
        Ok(d) => d,
        Err(err) => return view_submission_error_response(err.to_string()),
    };
    let live_status: yunta_protocol::views::DaemonStatusView =
        match state.client.call("daemon.status", &json!({})).await {
            Ok(status) => status,
            Err(err) => return view_submission_error_response(err.to_string()),
        };

    let daemon_restarted = match (&pending.daemon_instance_id, &live_status.instance_id) {
        (Some(prev_id), Some(cur_id)) if prev_id != cur_id => true,
        _ => {
            live_status.uptime_secs < pending.daemon_uptime_secs
                || live_status.build_id != pending.daemon_build_id
        }
    };

    if daemon_restarted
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

    let delegated = DelegatedActor {
        provider: "slack".to_string(),
        external_account_id: payload.user.id,
        webhook_event_id: format!("slack:confirm:{}", meta.confirm_id),
    };
    let resolve_params = DecisionResolveParams {
        run_id: pending.run_id.clone(),
        decision_id: pending.decision_id.clone(),
        option: pending.option.clone(),
        text: modal_note.or(pending.text.clone()),
        answers: BTreeMap::new(),
        delegated_actor: Some(delegated),
        expected_revision: Some(pending.review_rev),
    };
    let res: Result<RunView, ProtocolError> =
        state.client.call("decision.resolve", &resolve_params).await;
    match res {
        Ok(_) => (StatusCode::OK, Json(json!({ "response_action": "clear" }))).into_response(),
        Err(err) => view_submission_error_response(err.to_string()),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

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

    #[test]
    fn parses_slack_fingerprints_with_and_without_thread_ts() {
        assert_eq!(
            parse_slack_fingerprint("slack:C123:1700000000.000100"),
            Some(("C123".to_string(), Some("1700000000.000100".to_string())))
        );
        assert_eq!(
            parse_slack_fingerprint("slack:C123:trigger-abc"),
            Some(("C123".to_string(), None))
        );
        assert_eq!(parse_slack_fingerprint("github:a/b#1"), None);
    }

    #[test]
    fn channel_run_state_allows_resumed_stopped_runs_while_excluding_final_runs() {
        let mut st = ChannelRunState::default();
        let run1 = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FA1").unwrap();
        let run2 = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FA2").unwrap();

        st.record_active("C1".into(), run1.clone());
        assert_eq!(st.get_latest("C1"), Some(run1.clone()));

        // Stopping removes from latest_active without permanently excluding on resume.
        st.mark_inactive(&run1);
        assert_eq!(st.get_latest("C1"), None);
        st.record_active("C1".into(), run1.clone());
        assert_eq!(st.get_latest("C1"), Some(run1.clone()));

        // Finalizing permanently excludes the run from implicit channel selection.
        st.mark_terminal(run2.clone());
        st.record_active("C2".into(), run2);
        assert_eq!(st.get_latest("C2"), None);

        // Two-active-run recency guard: replaying an event for older active run A must not
        // overwrite newer active run B as the channel's latest target.
        let run_a = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FB1").unwrap();
        let run_b = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FB2").unwrap();
        st.record_active("C-MULTI".into(), run_b.clone());
        st.record_active("C-MULTI".into(), run_a.clone());
        assert_eq!(
            st.get_latest("C-MULTI"),
            Some(run_b.clone()),
            "replaying older active run A must not displace newer active run B"
        );
        // Once B finishes, older active run A can take over cleanly.
        st.mark_terminal(run_b);
        st.record_active("C-MULTI".into(), run_a.clone());
        assert_eq!(st.get_latest("C-MULTI"), Some(run_a));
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
                if method == "initialize" {
                    return (
                        StatusCode::OK,
                        Json(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocol_version": 1,
                                "server_version": "0.1.0",
                                "capabilities": [],
                                "actor_id": "test",
                                "role": "admin"
                            }
                        })),
                    )
                        .into_response();
                }
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "daemon temporarily unavailable",
                )
                    .into_response()
            }),
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = HttpClient::connect(
            &format!("http://{addr}"),
            "test-token",
            "slack-test",
            "0.1.0",
            yunta_domain::event::Surface::Bridge,
        )
        .await
        .unwrap();
        let run_id = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FA3").unwrap();
        let ev = PublicEventRecord {
            position: 1,
            kind: "run_completed".into(),
            run_id,
            payload: json!({}),
        };
        let run_to_thread = Mutex::new(BTreeMap::new());
        let err = prepare_slack_public_event(&client, &ev, "C-DEFAULT", &run_to_thread, None, None)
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
                route: yunta_protocol::views::RouteView { nodes: Vec::new() },
                tasks: Vec::new(),
                decisions: Vec::new(),
                findings: Vec::new(),
                sessions: Vec::new(),
                usage: yunta_protocol::views::UsageView {
                    tokens: Default::default(),
                    weighted_tokens: 0,
                    cap: 0,
                    cache_hit_rate: 0.0,
                },
                trees: Vec::new(),
                delivery: Vec::new(),
                pull_request: None,
                receipt: None,
                worker_recovery: None,
                work_item_fingerprint: Some("slack:C-REC:1700000000.000100".into()),
                project: None,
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
                        "initialize" => (
                            StatusCode::OK,
                            Json(json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "protocol_version": 1,
                                    "server_version": "0.1.0",
                                    "capabilities": [],
                                    "actor_id": "slack-test",
                                    "role": "admin"
                                }
                            })),
                        )
                            .into_response(),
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

        let client = HttpClient::connect(
            &format!("http://{addr}"),
            "test-token",
            "slack-test",
            "0.1.0",
            yunta_domain::event::Surface::Bridge,
        )
        .await
        .unwrap();
        let r2t = Mutex::new(BTreeMap::new());
        // Seed a persisted thread mapping pointing to newer finished run C on the same thread.
        let mut initial_t2r = BTreeMap::new();
        initial_t2r.insert(
            ("C-REC".to_string(), "1700000000.000100".to_string()),
            persisted_finished_c.clone(),
        );
        let t2r = Mutex::new(initial_t2r);
        let cstate = Mutex::new(ChannelRunState::default());

        recover_slack_mappings(&client, &t2r, &r2t, &cstate)
            .await
            .unwrap();

        assert!(cstate.lock().await.recovery_complete);
        assert_eq!(
            cstate.lock().await.get_latest("C-REC"),
            Some(newer_b.clone()),
            "restart recovery must select newer active run B even when older active run A appears first in run.list"
        );
        assert_eq!(
            t2r.lock()
                .await
                .get(&("C-REC".to_string(), "1700000000.000100".to_string())),
            Some(&newer_b),
            "thread recovery must replace persisted newer finished run C with active run B"
        );

        // Replaying `run_started` for newer finished run C (absent from `r2t`) must not undo
        // recovery or displace active run B in either `thread_to_run` or `channel_state`.
        let replay_start_c = PublicEventRecord {
            position: 99,
            kind: "run_started".into(),
            run_id: persisted_finished_c.clone(),
            payload: json!({}),
        };
        apply_slack_poller_lifecycle_event(&client, &replay_start_c, &r2t, &t2r, &cstate)
            .await
            .unwrap();
        assert_eq!(
            t2r.lock()
                .await
                .get(&("C-REC".to_string(), "1700000000.000100".to_string())),
            Some(&newer_b),
            "replayed run_started for newer finished run C must not overwrite active thread target B"
        );
        assert_eq!(
            cstate.lock().await.get_latest("C-REC"),
            Some(newer_b),
            "replayed run_started for newer finished run C must not overwrite active channel target B"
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
                route: yunta_protocol::views::RouteView { nodes: Vec::new() },
                tasks: Vec::new(),
                decisions: Vec::new(),
                findings: Vec::new(),
                sessions: Vec::new(),
                usage: yunta_protocol::views::UsageView {
                    tokens: Default::default(),
                    weighted_tokens: 0,
                    cap: 0,
                    cache_hit_rate: 0.0,
                },
                trees: Vec::new(),
                delivery: Vec::new(),
                pull_request: None,
                receipt: None,
                worker_recovery: None,
                work_item_fingerprint: Some(fp.into()),
                project: None,
            })
            .unwrap()
        };
        let active_first_json = make_run_json(
            &active_first,
            RunStatus::Running,
            "slack:C-AAA:1700000000.000001",
        );
        let active_other_json = make_run_json(
            &active_other,
            RunStatus::Running,
            "slack:C-ZZZ:1700000000.999999",
        );
        let finished_first_json = make_run_json(
            &finished_first,
            RunStatus::Finished,
            "slack:C-AAA:1700000000.000001",
        );
        // Channel-level `/yunta run` produces a trigger-based fingerprint whose `thread_ts` is `None`.
        let channel_run_json =
            make_run_json(&channel_run, RunStatus::Running, "slack:C-CHAN:trigger-99");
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
                        "initialize" => (
                            StatusCode::OK,
                            Json(json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "protocol_version": 1,
                                    "server_version": "0.1.0",
                                    "capabilities": [],
                                    "actor_id": "slack-test",
                                    "role": "admin"
                                }
                            })),
                        )
                            .into_response(),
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

        let client = HttpClient::connect(
            &format!("http://{addr}"),
            "test-token",
            "slack-test",
            "0.1.0",
            yunta_domain::event::Surface::Bridge,
        )
        .await
        .unwrap();

        // 1. Channel-level `/yunta run` stores its Slack root message timestamp in `run_to_thread`;
        // processing `run_started` / `run_resumed` with a trigger-based fingerprint `(channel, None)`
        // must preserve that established `thread_ts` instead of overwriting it with `None`.
        let r2t = Mutex::new(BTreeMap::new());
        r2t.lock().await.insert(
            channel_run.clone(),
            RunThreadEntry {
                channel: "C-CHAN".into(),
                thread_ts: Some("1700000000.777777".into()),
                slack_origin: true,
            },
        );
        let t2r = Mutex::new(BTreeMap::new());
        let cstate = Mutex::new(ChannelRunState::default());
        let start_ev = PublicEventRecord {
            position: 10,
            kind: "run_started".into(),
            run_id: channel_run.clone(),
            payload: json!({}),
        };
        apply_slack_poller_lifecycle_event(&client, &start_ev, &r2t, &t2r, &cstate)
            .await
            .unwrap();
        assert_eq!(
            r2t.lock()
                .await
                .get(&channel_run)
                .and_then(|e| e.thread_ts.as_deref()),
            Some("1700000000.777777"),
            "run_started with a channel-only trigger fingerprint must preserve cached root thread_ts"
        );
        assert_eq!(
            t2r.lock()
                .await
                .get(&("C-CHAN".to_string(), "1700000000.777777".to_string())),
            Some(&channel_run),
            "run_started must keep thread_to_run linked to the preserved root thread_ts"
        );

        // 2. Full-cache recovery (`MAX_SLACK_CACHE_ENTRIES`): replacing the lexicographically first
        // finished thread `("C-AAA", "1700000000.000001")` with active `active_first`, protecting a
        // live slash-created root `("C-CHAN", "1700000000.777777")` whose trigger fingerprint has
        // `ts = None`, and inserting a brand-new live thread `("C-ZZZ", "1700000000.999999")` must
        // evict a non-live `C-MMM` entry instead of either live root.
        let mut full_t2r = BTreeMap::new();
        full_t2r.insert(
            ("C-AAA".to_string(), "1700000000.000001".to_string()),
            finished_first.clone(),
        );
        full_t2r.insert(
            ("C-CHAN".to_string(), "1700000000.777777".to_string()),
            channel_run.clone(),
        );
        for idx in 2..MAX_SLACK_CACHE_ENTRIES {
            full_t2r.insert(
                ("C-MMM".to_string(), format!("1700000000.{idx:06}")),
                finished_first.clone(),
            );
        }
        assert_eq!(full_t2r.len(), MAX_SLACK_CACHE_ENTRIES);
        let full_t2r = Mutex::new(full_t2r);
        let mut initial_full_r2t = BTreeMap::new();
        initial_full_r2t.insert(
            channel_run.clone(),
            RunThreadEntry {
                channel: "C-CHAN".into(),
                thread_ts: Some("1700000000.777777".into()),
                slack_origin: true,
            },
        );
        let full_r2t = Mutex::new(initial_full_r2t);
        let full_cstate = Mutex::new(ChannelRunState::default());

        recover_slack_mappings(&client, &full_t2r, &full_r2t, &full_cstate)
            .await
            .unwrap();

        let guard = full_t2r.lock().await;
        assert_eq!(guard.len(), MAX_SLACK_CACHE_ENTRIES);
        assert_eq!(
            guard.get(&("C-AAA".to_string(), "1700000000.000001".to_string())),
            Some(&active_first),
            "full-cache Slack recovery must protect its live replacement for C-AAA from eviction"
        );
        assert_eq!(
            guard.get(&("C-CHAN".to_string(), "1700000000.777777".to_string())),
            Some(&channel_run),
            "full-cache Slack recovery must protect cached slash-created roots with ts = None fingerprints"
        );
        assert_eq!(
            guard.get(&("C-ZZZ".to_string(), "1700000000.999999".to_string())),
            Some(&active_other),
            "full-cache Slack recovery must install additional live threads by evicting non-live entries"
        );
        drop(guard);

        // 3. Failed slash-command introduction (`record_thread_mapping(..., None, ...)`) must not
        // erase a concurrently established decision-card root timestamp in `run_to_thread`.
        let mut racing_r2t = BTreeMap::new();
        racing_r2t.insert(
            channel_run.clone(),
            RunThreadEntry {
                channel: "C-CHAN".into(),
                thread_ts: Some("1700000000.888888".into()),
                slack_origin: false,
            },
        );
        let state = SlackServerState {
            config: SlackBridgeConfig::default(),
            client: Arc::new(client),
            api: None,
            now_ms: Arc::new(|| 0),
            wall_now_secs: Arc::new(|| 0),
            thread_to_run: Arc::new(Mutex::new(BTreeMap::new())),
            run_to_thread: Arc::new(Mutex::new(racing_r2t)),
            channel_state: Arc::new(Mutex::new(ChannelRunState::default())),
            thread_store_flush_lock: Arc::new(Mutex::new(())),
            opened_places: Arc::new(Mutex::new(BTreeMap::new())),
            last_action_ms: Mutex::new(BTreeMap::new()),
            in_flight_opens: Mutex::new(BTreeSet::new()),
            pending_confirms: Mutex::new(BTreeMap::new()),
            confirm_seq: AtomicU64::new(1),
        };
        state
            .record_thread_mapping("C-CHAN".into(), None, channel_run.clone())
            .await;
        let stored = state
            .run_to_thread
            .lock()
            .await
            .get(&channel_run)
            .cloned()
            .expect("run_to_thread entry preserved");
        assert!(stored.slack_origin);
        assert_eq!(
            stored.thread_ts.as_deref(),
            Some("1700000000.888888"),
            "record_thread_mapping with None must preserve a concurrently established matching-channel root"
        );
        assert_eq!(
            state
                .thread_to_run
                .lock()
                .await
                .get(&("C-CHAN".to_string(), "1700000000.888888".to_string())),
            Some(&channel_run),
            "record_thread_mapping must ensure thread_to_run points to the preserved root"
        );

        // 4. Concurrent slash-command intro and poller decision-card roots: in BOTH completion
        // orders, the winning outbound root stays stable in `run_to_thread` while BOTH visible
        // roots are registered in `thread_to_run` for inbound replies.
        // Order A: poller posts root first, then slash intro finishes with a second root.
        state
            .record_thread_mapping(
                "C-CHAN".into(),
                Some("1700000000.888889".into()),
                channel_run.clone(),
            )
            .await;
        assert_eq!(
            state
                .run_to_thread
                .lock()
                .await
                .get(&channel_run)
                .and_then(|e| e.thread_ts.as_deref()),
            Some("1700000000.888888"),
            "order A must keep the first established outbound root stable"
        );
        {
            let t2r_guard = state.thread_to_run.lock().await;
            assert_eq!(
                t2r_guard.get(&("C-CHAN".to_string(), "1700000000.888888".to_string())),
                Some(&channel_run)
            );
            assert_eq!(
                t2r_guard.get(&("C-CHAN".to_string(), "1700000000.888889".to_string())),
                Some(&channel_run),
                "order A must also register the concurrent slash root for inbound routing"
            );
        }

        // Order B: slash intro posts root first, then poller finishes with a second root.
        let run_order_b = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FG6").unwrap();
        state
            .record_thread_mapping(
                "C-CHAN".into(),
                Some("1700000000.999901".into()),
                run_order_b.clone(),
            )
            .await;
        record_poller_posted_root(
            &state.run_to_thread,
            &state.thread_to_run,
            &state.channel_state,
            run_order_b.clone(),
            "C-CHAN".into(),
            "1700000000.999902".into(),
            true,
        )
        .await;
        assert_eq!(
            state
                .run_to_thread
                .lock()
                .await
                .get(&run_order_b)
                .and_then(|e| e.thread_ts.as_deref()),
            Some("1700000000.999901"),
            "order B must keep the first established outbound root stable"
        );
        {
            let t2r_guard = state.thread_to_run.lock().await;
            assert_eq!(
                t2r_guard.get(&("C-CHAN".to_string(), "1700000000.999901".to_string())),
                Some(&run_order_b)
            );
            assert_eq!(
                t2r_guard.get(&("C-CHAN".to_string(), "1700000000.999902".to_string())),
                Some(&run_order_b),
                "order B must also register the concurrent poller root for inbound routing"
            );
        }

        // 5. Persisting and restoring dual-root entries across restart must preserve the
        // established outbound root for BOTH completion orders (earlier root wins vs later root wins).
        let run_later_first = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FG7").unwrap();
        state
            .record_thread_mapping(
                "C-CHAN".into(),
                Some("1700000000.999920".into()),
                run_later_first.clone(),
            )
            .await;
        record_poller_posted_root(
            &state.run_to_thread,
            &state.thread_to_run,
            &state.channel_state,
            run_later_first.clone(),
            "C-CHAN".into(),
            "1700000000.999910".into(),
            true,
        )
        .await;
        let tmp_dir = tempfile::tempdir().unwrap();
        let store_path = tmp_dir.path().join("slack-threads.json");
        persist_slack_thread_store(
            Some(&store_path),
            &state.thread_store_flush_lock,
            &state.run_to_thread,
            &state.thread_to_run,
            &state.channel_state,
        )
        .await;
        let loaded = load_slack_thread_store_async(Some(store_path)).await;
        let mut restored_t2r = BTreeMap::new();
        let mut restored_r2t = BTreeMap::new();
        restore_persisted_slack_entries(loaded, &mut restored_t2r, &mut restored_r2t);
        assert_eq!(
            restored_r2t
                .get(&channel_run)
                .and_then(|e| e.thread_ts.as_deref()),
            Some("1700000000.888888"),
            "restart must preserve earlier established outbound root when later root also exists"
        );
        assert_eq!(
            restored_r2t
                .get(&run_order_b)
                .and_then(|e| e.thread_ts.as_deref()),
            Some("1700000000.999901"),
            "restart must preserve slash-first earlier outbound root"
        );
        assert_eq!(
            restored_r2t
                .get(&run_later_first)
                .and_then(|e| e.thread_ts.as_deref()),
            Some("1700000000.999920"),
            "restart must preserve later established outbound root when an earlier inbound root also exists"
        );
        assert_eq!(
            restored_t2r.get(&("C-CHAN".to_string(), "1700000000.888889".to_string())),
            Some(&channel_run)
        );
        assert_eq!(
            restored_t2r.get(&("C-CHAN".to_string(), "1700000000.999910".to_string())),
            Some(&run_later_first)
        );

        // 6. Full-cache dual-root insertion with 4,095 DISTINCT finished RunIds filling BOTH
        // `thread_to_run` AND `run_to_thread` alongside the oldest live run `active_first`:
        // inserting `active_first`'s secondary root plus an unrelated live run `active_other`
        // must evict finished runs from BOTH maps rather than `active_first`, keep persisted
        // entries `<= MAX_SLACK_CACHE_ENTRIES`, and restore both `C-AAA` roots + primary outbound.
        const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
        let mut full_dual_t2r = BTreeMap::new();
        let mut full_dual_r2t = BTreeMap::new();
        let mut initial_dual_cstate = ChannelRunState::default();
        full_dual_t2r.insert(
            ("C-AAA".to_string(), "1700000000.000001".to_string()),
            active_first.clone(),
        );
        full_dual_r2t.insert(
            active_first.clone(),
            RunThreadEntry {
                channel: "C-AAA".into(),
                thread_ts: Some("1700000000.000001".into()),
                slack_origin: true,
            },
        );
        initial_dual_cstate.record_active("C-AAA".into(), active_first.clone());
        initial_dual_cstate.record_active("C-ZZZ".into(), active_other.clone());
        for idx in 1..MAX_SLACK_CACHE_ENTRIES {
            let d2 = CROCKFORD[(idx >> 10) & 31] as char;
            let d1 = CROCKFORD[(idx >> 5) & 31] as char;
            let d0 = CROCKFORD[idx & 31] as char;
            let fin_id = RunId::parse(format!("01ARZ3NDEKTSV4RRFFQ69G6{d2}{d1}{d0}")).unwrap();
            let fin_ts = format!("1700000000.{idx:06}");
            full_dual_t2r.insert(("C-MMM".to_string(), fin_ts.clone()), fin_id.clone());
            full_dual_r2t.insert(
                fin_id.clone(),
                RunThreadEntry {
                    channel: "C-MMM".into(),
                    thread_ts: Some(fin_ts),
                    slack_origin: true,
                },
            );
            initial_dual_cstate.mark_terminal(fin_id);
        }
        assert_eq!(full_dual_t2r.len(), MAX_SLACK_CACHE_ENTRIES);
        assert_eq!(full_dual_r2t.len(), MAX_SLACK_CACHE_ENTRIES);
        let full_dual_t2r = Mutex::new(full_dual_t2r);
        let full_dual_r2t = Mutex::new(full_dual_r2t);
        let full_dual_cstate = Mutex::new(initial_dual_cstate);
        record_poller_posted_root(
            &full_dual_r2t,
            &full_dual_t2r,
            &full_dual_cstate,
            active_first.clone(),
            "C-AAA".into(),
            "1700000000.000002".into(),
            true,
        )
        .await;
        // A subsequent unrelated live root insertion at full capacity must evict a finished
        // `C-MMM` entry from BOTH `run_to_thread` and `thread_to_run` rather than live
        // `active_first`, and persistence + restoration must preserve both `C-AAA` roots and its
        // primary outbound selection without exceeding `MAX_SLACK_CACHE_ENTRIES`.
        record_poller_posted_root(
            &full_dual_r2t,
            &full_dual_t2r,
            &full_dual_cstate,
            active_other.clone(),
            "C-ZZZ".into(),
            "1700000000.999999".into(),
            true,
        )
        .await;
        {
            let dual_r2t_guard = full_dual_r2t.lock().await;
            assert_eq!(dual_r2t_guard.len(), MAX_SLACK_CACHE_ENTRIES);
            assert_eq!(
                dual_r2t_guard
                    .get(&active_first)
                    .and_then(|e| e.thread_ts.as_deref()),
                Some("1700000000.000001"),
                "full-cache outbound insert must evict finished runs rather than oldest live run active_first"
            );
            assert_eq!(
                dual_r2t_guard
                    .get(&active_other)
                    .and_then(|e| e.thread_ts.as_deref()),
                Some("1700000000.999999"),
                "full-cache outbound insert must retain new live run active_other"
            );
            let dual_guard = full_dual_t2r.lock().await;
            assert_eq!(dual_guard.len(), MAX_SLACK_CACHE_ENTRIES);
            assert_eq!(
                dual_guard.get(&("C-AAA".to_string(), "1700000000.000001".to_string())),
                Some(&active_first),
                "full-cache unrelated root insert must evict finished entries rather than live C-AAA primary"
            );
            assert_eq!(
                dual_guard.get(&("C-AAA".to_string(), "1700000000.000002".to_string())),
                Some(&active_first),
                "full-cache unrelated root insert must retain the concurrent C-AAA secondary root"
            );
            assert_eq!(
                dual_guard.get(&("C-ZZZ".to_string(), "1700000000.999999".to_string())),
                Some(&active_other),
                "full-cache unrelated root insert must install the new live C-ZZZ root"
            );
        }
        let dual_store_path = tmp_dir.path().join("slack-threads-full.json");
        let dual_flush_lock = Mutex::new(());
        persist_slack_thread_store(
            Some(&dual_store_path),
            &dual_flush_lock,
            &full_dual_r2t,
            &full_dual_t2r,
            &full_dual_cstate,
        )
        .await;
        let dual_loaded = load_slack_thread_store_async(Some(dual_store_path)).await;
        assert_eq!(
            dual_loaded.len(),
            MAX_SLACK_CACHE_ENTRIES,
            "persistence must not re-add evicted finished runs or exceed MAX_SLACK_CACHE_ENTRIES"
        );
        let mut dual_restored_t2r = BTreeMap::new();
        let mut dual_restored_r2t = BTreeMap::new();
        restore_persisted_slack_entries(
            dual_loaded,
            &mut dual_restored_t2r,
            &mut dual_restored_r2t,
        );
        assert_eq!(
            dual_restored_r2t
                .get(&active_first)
                .and_then(|e| e.thread_ts.as_deref()),
            Some("1700000000.000001"),
            "restart after full-cache unrelated insert must keep C-AAA primary outbound root intact"
        );
        assert_eq!(
            dual_restored_t2r.get(&("C-AAA".to_string(), "1700000000.000001".to_string())),
            Some(&active_first)
        );
        assert_eq!(
            dual_restored_t2r.get(&("C-AAA".to_string(), "1700000000.000002".to_string())),
            Some(&active_first),
            "restart with both maps at capacity must not evict live secondary C-AAA root"
        );
        assert_eq!(
            dual_restored_t2r.get(&("C-ZZZ".to_string(), "1700000000.999999".to_string())),
            Some(&active_other)
        );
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
                route: yunta_protocol::views::RouteView { nodes: Vec::new() },
                tasks: Vec::new(),
                decisions: Vec::new(),
                findings: Vec::new(),
                sessions: Vec::new(),
                usage: yunta_protocol::views::UsageView {
                    tokens: Default::default(),
                    weighted_tokens: 0,
                    cap: 0,
                    cache_hit_rate: 0.0,
                },
                trees: Vec::new(),
                delivery: Vec::new(),
                pull_request: None,
                receipt: None,
                worker_recovery: None,
                work_item_fingerprint: fp.map(ToString::to_string),
                project: None,
            })
            .unwrap()
        };
        let run_a_json = make_run_json(&older_a, Some("slack:C-PARTIAL:1700000000.000200"));
        let run_b_json = make_run_json(&newer_b, Some("slack:C-PARTIAL:1700000000.000200"));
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
                        "initialize" => (
                            StatusCode::OK,
                            Json(json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "protocol_version": 1,
                                    "server_version": "0.1.0",
                                    "capabilities": [],
                                    "actor_id": "slack-test",
                                    "role": "admin"
                                }
                            })),
                        )
                            .into_response(),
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

        let client = HttpClient::connect(
            &format!("http://{addr}"),
            "test-token",
            "slack-test",
            "0.1.0",
            yunta_domain::event::Surface::Bridge,
        )
        .await
        .unwrap();
        let r2t = Mutex::new(BTreeMap::new());
        let t2r = Mutex::new(BTreeMap::new());
        let cstate = Mutex::new(ChannelRunState::default());

        // 1. Page 2 error must fail closed without installing partial page-1 run A.
        let err = recover_slack_mappings(&client, &t2r, &r2t, &cstate)
            .await
            .expect_err("partial pagination failure must propagate");
        assert_eq!(err.code, ErrorCode::Unavailable);
        assert!(!cstate.lock().await.recovery_complete);
        assert_eq!(
            cstate.lock().await.get_latest("C-PARTIAL"),
            None,
            "partial page-1 run A must not be installed when page 2 fails"
        );

        // 2. Processing `run_started` for newer active B supersedes cached active A independent of Slack API delivery.
        cstate
            .lock()
            .await
            .record_active("C-PARTIAL".into(), older_a.clone());
        let start_ev = PublicEventRecord {
            position: 42,
            kind: "run_started".into(),
            run_id: newer_b.clone(),
            payload: json!({}),
        };
        apply_slack_poller_lifecycle_event(&client, &start_ev, &r2t, &t2r, &cstate)
            .await
            .unwrap();
        assert_eq!(
            cstate.lock().await.get_latest("C-PARTIAL"),
            Some(newer_b.clone()),
            "run_started must recover B's Slack fingerprint and supersede older active run A"
        );

        // 3. Non-Slack run (Jira/CLI) must NEVER hijack Slack channel command routing.
        let non_slack_ev = PublicEventRecord {
            position: 43,
            kind: "run_started".into(),
            run_id: non_slack_c,
            payload: json!({}),
        };
        apply_slack_poller_lifecycle_event(&client, &non_slack_ev, &r2t, &t2r, &cstate)
            .await
            .unwrap();
        assert_eq!(
            cstate.lock().await.get_latest("C-PARTIAL"),
            Some(newer_b),
            "non-Slack runs must never displace Slack channel command routing"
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
        let lookup_err = apply_slack_poller_lifecycle_event(&client, &fail_ev, &r2t, &t2r, &cstate)
            .await
            .expect_err("failed lifecycle run.get must propagate");
        assert_eq!(lookup_err.code, ErrorCode::Unavailable);
        assert!(
            !cstate.lock().await.recovery_complete,
            "failed lifecycle lookup must mark recovery_complete = false"
        );

        // 5. Persisted thread mapping must not bypass incomplete startup recovery.
        let mut persisted_t2r = BTreeMap::new();
        persisted_t2r.insert(
            ("C-PARTIAL".to_string(), "1700000000.000200".to_string()),
            older_a,
        );
        let state = SlackServerState {
            config: SlackBridgeConfig::default(),
            client: Arc::new(client),
            api: None,
            now_ms: Arc::new(|| 0),
            wall_now_secs: Arc::new(|| 0),
            thread_to_run: Arc::new(Mutex::new(persisted_t2r)),
            run_to_thread: Arc::new(Mutex::new(BTreeMap::new())),
            channel_state: Arc::new(Mutex::new(ChannelRunState::default())),
            thread_store_flush_lock: Arc::new(Mutex::new(())),
            opened_places: Arc::new(Mutex::new(BTreeMap::new())),
            last_action_ms: Mutex::new(BTreeMap::new()),
            in_flight_opens: Mutex::new(BTreeSet::new()),
            pending_confirms: Mutex::new(BTreeMap::new()),
            confirm_seq: AtomicU64::new(1),
        };
        let thread_err = resolve_slack_target_run(
            &state,
            None,
            "C-PARTIAL",
            Some("1700000000.000200"),
        )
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
                route: yunta_protocol::views::RouteView { nodes: Vec::new() },
                tasks: Vec::new(),
                decisions: Vec::new(),
                findings: Vec::new(),
                sessions: Vec::new(),
                usage: yunta_protocol::views::UsageView {
                    tokens: Default::default(),
                    weighted_tokens: 0,
                    cap: 0,
                    cache_hit_rate: 0.0,
                },
                trees: Vec::new(),
                delivery: Vec::new(),
                pull_request: None,
                receipt: None,
                worker_recovery: None,
                work_item_fingerprint: fp.map(ToString::to_string),
                project: None,
            })
            .unwrap()
        };
        let run_a_json = make_run_json(&slack_run_a, Some("slack:C-DEFAULT:1700000000.000100"));
        let run_b_json = make_run_json(&jira_run_b, Some("jira:acme:PAY-55"));
        let a_str = slack_run_a.to_string();
        let b_str = jira_run_b.to_string();
        let mut dec_view = yunta_render::stories::sample_plan_review_decision();
        dec_view.id = dec_id.clone();
        dec_view.run = jira_run_b.clone();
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
                        "initialize" => (
                            StatusCode::OK,
                            Json(json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "protocol_version": 1,
                                    "server_version": "0.1.0",
                                    "capabilities": [],
                                    "actor_id": "slack-test",
                                    "role": "admin"
                                }
                            })),
                        )
                            .into_response(),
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

        let client = Arc::new(
            HttpClient::connect(
                &format!("http://{addr}"),
                "test-token",
                "slack-test",
                "0.1.0",
                yunta_domain::event::Surface::Bridge,
            )
            .await
            .unwrap(),
        );
        let r2t = Arc::new(Mutex::new(BTreeMap::<RunId, RunThreadEntry>::new()));
        let t2r = Arc::new(Mutex::new(BTreeMap::<(String, String), RunId>::new()));
        let cstate = Arc::new(Mutex::new(ChannelRunState::default()));
        cstate
            .lock()
            .await
            .record_active("C-DEFAULT".into(), slack_run_a.clone());

        // 1. Non-Slack Jira run B broadcasts to `default_channel`, caches & persists its thread ts
        // with `slack_origin: false`, then receives follow-up `decision_opened` and `run_resumed`.
        let dec_ev = PublicEventRecord {
            position: 10,
            kind: "decision_opened".into(),
            run_id: jira_run_b.clone(),
            payload: json!({ "decision_id": dec_id }),
        };
        let first_post =
            prepare_slack_public_event(&client, &dec_ev, "C-DEFAULT", &r2t, Some(&cstate), None)
                .await
                .unwrap()
                .expect("default_channel broadcast post");
        assert!(!first_post.has_slack_correlation);
        // Simulate caching + persisting the broadcast root timestamp (as the poller does).
        r2t.lock().await.insert(
            jira_run_b.clone(),
            RunThreadEntry {
                channel: first_post.channel.clone(),
                thread_ts: Some("1700000001.000500".into()),
                slack_origin: first_post.has_slack_correlation,
            },
        );
        t2r.lock().await.insert(
            (first_post.channel.clone(), "1700000001.000500".into()),
            jira_run_b.clone(),
        );
        let tmp = tempfile::tempdir().unwrap();
        let store_path = tmp.path().join("threads.json");
        let flush_lock = Mutex::new(());
        persist_slack_thread_store(Some(&store_path), &flush_lock, &r2t, &t2r, &cstate).await;
        let reloaded = load_slack_thread_store_async(Some(store_path)).await;
        assert_eq!(reloaded.len(), 1);
        assert!(
            !reloaded[0].slack_origin,
            "persisted broadcast entry must retain slack_origin = false across restarts"
        );

        // Follow-up `decision_opened` and `run_resumed` hit cached `r2t` and STILL must not
        // promote Jira run B to Slack-owned or displace active Slack run A on `C-DEFAULT`.
        let second_post =
            prepare_slack_public_event(&client, &dec_ev, "C-DEFAULT", &r2t, Some(&cstate), None)
                .await
                .unwrap()
                .expect("follow-up post in broadcast thread");
        assert_eq!(second_post.thread_ts.as_deref(), Some("1700000001.000500"));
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
        apply_slack_poller_lifecycle_event(&client, &resume_ev, &r2t, &t2r, &cstate)
            .await
            .unwrap();
        assert_eq!(
            cstate.lock().await.get_latest("C-DEFAULT"),
            Some(slack_run_a),
            "follow-up run_resumed on cached broadcast run B must not displace active Slack run A"
        );

        // 2. Concurrent recovery vs lifecycle failure invalidation: an in-flight `recover_slack_mappings`
        // scan (and any resolver awaiting it) must fail closed with `Unavailable` and leave
        // `recovery_complete = false` if a lifecycle lookup failed while it was scanning.
        let state = Arc::new(SlackServerState {
            config: SlackBridgeConfig::default(),
            client: Arc::clone(&client),
            api: None,
            now_ms: Arc::new(|| 0),
            wall_now_secs: Arc::new(|| 0),
            thread_to_run: Arc::clone(&t2r),
            run_to_thread: Arc::clone(&r2t),
            channel_state: Arc::clone(&cstate),
            thread_store_flush_lock: Arc::new(Mutex::new(())),
            opened_places: Arc::new(Mutex::new(BTreeMap::new())),
            last_action_ms: Mutex::new(BTreeMap::new()),
            in_flight_opens: Mutex::new(BTreeSet::new()),
            pending_confirms: Mutex::new(BTreeMap::new()),
            confirm_seq: AtomicU64::new(1),
        });
        let resolve_task = tokio::spawn({
            let state = Arc::clone(&state);
            async move { resolve_slack_target_run(&state, None, "C-DEFAULT", None).await }
        });
        list_entered.notified().await;
        let fail_ev = PublicEventRecord {
            position: 12,
            kind: "run_started".into(),
            run_id: failing_run_c,
            payload: json!({}),
        };
        let err = apply_slack_poller_lifecycle_event(&client, &fail_ev, &r2t, &t2r, &cstate)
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
            !cstate.lock().await.recovery_complete,
            "in-flight recovery scan must not overwrite a concurrent lifecycle invalidation"
        );
        server.abort();
    }
}
