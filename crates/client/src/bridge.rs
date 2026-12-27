//! Shared bridge runtime primitives: `/yunta` command parser (`clap`),
//! canonical `Passage::parse_address` wrapper, fail-closed HMAC-SHA256 verification
//! (`hmac` + `sha2` + `subtle` + `const-hex`), single-use `gate_link` minting,
//! multi-decision/session command dispatch, and idempotent `events.since`/`events.ack`
//! polling with jittered `backon` retry and graceful shutdown.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use backon::{BackoffBuilder, ExponentialBuilder};
use clap::{Parser, Subcommand};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use tokio::sync::watch;
use url::Url;
use yunta_domain::document::{Part, Passage};
use yunta_domain::event::CapKind;
use yunta_domain::id::{DecisionId, NodePath, OptionId, RunId, RunnerName, SessionId};
use yunta_domain::ingestion::AskedWork;
use yunta_domain::model::{ModelPick, NotAPick};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    AckResult, Applied, DecisionNoteParams, DecisionResolveParams, DecisionResolveResult,
    DecisionSubmission, DelegatedActor, EventsAckParams, EventsSincePage, EventsSinceParams,
    PublicEventRecord, ResumeSubmission, Role, RunActionParams, RunGrantParams, RunGrantResult,
    RunIdParams, RunListParams, RunResumeParams, RunResumeResult, SessionMessageParams,
    TokenCreateParams, TokenCreatedView, TokenPurpose,
};
use yunta_protocol::views::{DecisionView, Page, RunView};

use crate::command_words;
use crate::http::HttpClient;
use crate::written_command::{RunChoice, WrittenCommand};

/// Expected byte length of a SHA-256 HMAC digest.
const SHA256_DIGEST_BYTES: usize = 32;

/// Default page size requested per `events.since` bridge poll cycle.
pub const DEFAULT_BRIDGE_POLL_LIMIT: usize = 50;

/// Minimum backoff delay between transient bridge polling errors (`500` ms).
const POLL_RETRY_MIN_MS: u64 = 500;

/// Maximum backoff delay between transient bridge polling errors (`30` seconds).
const POLL_RETRY_MAX_SECS: u64 = 30;

/// Maximum consecutive transient delivery attempts before an event is dead-lettered (`5`).
pub const MAX_EVENT_DELIVERY_RETRIES: u32 = 5;

/// Maximum webhook HTTP request body size accepted by bridge listeners (`4` MiB).
pub const MAX_BRIDGE_WEBHOOK_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Parses an HTTP `Retry-After` delta-seconds header value, clamped to `max_wait`.
#[must_use]
pub fn parse_retry_after_header(value: Option<&str>, max_wait: Duration) -> Option<Duration> {
    let raw = value?.trim();
    let secs = raw.parse::<u64>().ok()?;
    Some(Duration::from_secs(secs).min(max_wait))
}

/// Maps a [`yunta_protocol::error::ErrorCode`] to the corresponding HTTP status code
/// returned by bridge webhook handlers.
#[must_use]
pub fn http_status_for_error(code: yunta_protocol::error::ErrorCode) -> axum::http::StatusCode {
    use axum::http::StatusCode;
    use yunta_protocol::error::ErrorCode;
    match code {
        ErrorCode::Unauthenticated => StatusCode::UNAUTHORIZED,
        ErrorCode::Forbidden => StatusCode::FORBIDDEN,
        ErrorCode::Conflict => StatusCode::CONFLICT,
        ErrorCode::NotFound => StatusCode::NOT_FOUND,
        ErrorCode::Invalid | ErrorCode::Refused | ErrorCode::Incompatible => {
            StatusCode::BAD_REQUEST
        }
        ErrorCode::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        ErrorCode::Internal => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// Parses a `--note` or `/yunta note` address such as `task:global-flag` or
/// `4-6@task:global-flag:crates/cli/src/pack.rs` into `(Part, Option<Passage>)`
/// using the canonical domain parser [`Passage::parse_address`].
pub fn parse_note_address(raw: &str) -> Result<(Part, Option<Passage>), ProtocolError> {
    let (passage, part) = Passage::parse_address(raw).map_err(|e| {
        ProtocolError::invalid(
            "invalid_note_address",
            format!("invalid note address `{raw}`: {e}"),
        )
    })?;
    Ok((part, passage))
}

/// Computes a lowercase hex HMAC-SHA256 digest over `payload` using `secret`.
#[must_use]
pub fn compute_hmac_sha256_hex(secret: &str, payload: &[u8]) -> String {
    type HmacSha256 = Hmac<Sha256>;
    // HMAC accepts any key length; `new_from_slice` cannot fail for `Hmac<Sha256>`.
    let mut mac = match HmacSha256::new_from_slice(secret.as_bytes()) {
        Ok(m) => m,
        Err(_) => unreachable!("HMAC-SHA256 accepts keys of any length"),
    };
    mac.update(payload);
    const_hex::encode(mac.finalize().into_bytes())
}

/// Verifies a hex-encoded HMAC-SHA256 digest in constant time.
///
/// Always fails closed (`false`) when `secret` or `provided_hex` is empty,
/// non-hex, or not 32 bytes.
#[must_use]
pub fn verify_hmac_sha256_hex(secret: &str, payload: &[u8], provided_hex: &str) -> bool {
    if secret.is_empty() || provided_hex.is_empty() {
        return false;
    }
    let Ok(provided_bytes) = const_hex::decode(provided_hex.trim()) else {
        return false;
    };
    if provided_bytes.len() != SHA256_DIGEST_BYTES {
        return false;
    }
    type HmacSha256 = Hmac<Sha256>;
    let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(payload);
    let expected = mac.finalize().into_bytes();
    bool::from(expected.as_slice().ct_eq(provided_bytes.as_slice()))
}

/// Verifies a prefixed HMAC-SHA256 header such as `sha256=<hex>` (GitHub/Jira)
/// or `v0=<hex>` (Slack) in constant time. Always fails closed on empty secret.
#[must_use]
pub fn verify_prefixed_hmac_sha256(
    secret: &str,
    prefix: &str,
    payload: &[u8],
    header_value: &str,
) -> bool {
    let Some(hex_sig) = header_value.trim().strip_prefix(prefix) else {
        return false;
    };
    verify_hmac_sha256_hex(secret, payload, hex_sig)
}

/// Canonical `/yunta` slash command parsed identically across GitHub, Jira, and Slack bridges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeCommand {
    /// `/yunta run [workflow] [--project <name>] [--workspace <id>] [--prompt <text>] [words...]`
    Run(AskedWork),
    /// `/yunta say [--interrupt] [--session <node_or_id>] <message...>`
    Say {
        message: Option<String>,
        interrupt: bool,
        session: Option<String>,
    },
    /// `/yunta decide [--decision <id>] <option> [--model <pick>] [text...]`
    Decide {
        option: OptionId,
        text: Option<String>,
        decision: Option<DecisionId>,
        /// The model a `retry` goes on with. The engine refuses it with any other option.
        model: Option<ModelPick>,
    },
    /// `/yunta note [--decision <id>] <address> <text...>`
    Note {
        part: Part,
        passage: Option<Passage>,
        text: String,
        decision: Option<DecisionId>,
    },
    /// `/yunta stop`
    Stop,
    /// `/yunta resume [--runner <name>] [--model <pick>]`
    ///
    /// The engine refuses both at once, as it does for every other client.
    Resume {
        runner: Option<RunnerName>,
        model: Option<ModelPick>,
    },
    /// `/yunta close`
    Close,
    /// `/yunta grant <amount> [--cap <cap>] [--node <path>]`
    Grant {
        /// As the person wrote it, in the cap's notation; the engine reads it.
        amount: String,
        cap: CapKind,
        node: Option<NodePath>,
    },
}

/// What [`command_words::arguments`] gives, which puts the flags of a command before its words.
#[derive(Debug, Parser)]
#[command(
    bin_name = "/yunta",
    no_binary_name = true,
    disable_help_flag = true,
    disable_help_subcommand = true,
    disable_version_flag = true
)]
struct RawBridgeCli {
    #[arg(long, global = true)]
    run: Option<String>,
    #[command(subcommand)]
    cmd: RawBridgeSubcommand,
}

#[derive(Debug, Subcommand)]
enum RawBridgeSubcommand {
    Run {
        #[arg(long)]
        workspace: Option<String>,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        prompt: Option<String>,
        workflow: Option<String>,
        words: Vec<String>,
    },
    Say {
        #[arg(long)]
        interrupt: bool,
        #[arg(long)]
        session: Option<String>,
        message: Vec<String>,
    },
    Decide {
        #[arg(long)]
        decision: Option<String>,
        #[arg(long)]
        model: Option<String>,
        option: String,
        text: Vec<String>,
    },
    Note {
        #[arg(long)]
        decision: Option<String>,
        address: String,
        text: Vec<String>,
    },
    Stop,
    Resume {
        #[arg(long)]
        runner: Option<String>,
        #[arg(long)]
        model: Option<String>,
    },
    Close,
    Grant {
        amount: String,
        #[arg(long, default_value = "tokens")]
        cap: String,
        #[arg(long)]
        node: Option<String>,
    },
}

/// Where Markdown ends a line, also at a carriage return by itself.
pub(crate) const LINE_BREAKS: [char; 2] = ['\n', '\r'];

/// The command `body` gives, as the person wrote it: the first line outside a code fence that is
/// `/yunta` or starts with it. `None` when there is none. Not whether anybody can read it, which
/// [`parse_bridge_command`] says.
///
/// A line ends where Markdown ends it: an answer repeats the command inside inline code, and what
/// comes after a line break would be the bridge's own words.
#[must_use]
pub fn written_command(body: &str) -> Option<&str> {
    let mut in_fence = false;
    body.split(LINE_BREAKS).map(str::trim).find(|line| {
        if line.starts_with("```") || line.starts_with("~~~") {
            in_fence = !in_fence;
            return false;
        }
        let rest = line.strip_prefix("/yunta");
        !in_fence && rest.is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '\t']))
    })
}

/// What follows `/yunta` in a line that [`written_command`] found.
pub(crate) fn after_yunta(written: &str) -> &str {
    written.strip_prefix("/yunta").unwrap_or(written)
}

/// Whether `written`, a line that [`written_command`] found, asks for a new run, also when the rest
/// of it cannot be read.
#[must_use]
pub fn asks_for_a_run(written: &str) -> bool {
    after_yunta(written).split_whitespace().next() == Some("run")
}

/// Parses the [`written_command`] of `body`, a comment of one run, via `clap`
/// (`no_binary_name = true`).
///
/// Returns `Ok(None)` when no `/yunta` command line is present.
pub fn parse_bridge_command(body: &str) -> Result<Option<BridgeCommand>, ProtocolError> {
    written_command(body).map(parse_written_command).transpose()
}

/// Parses a line that [`written_command`] found, of a comment that belongs to one run.
pub fn parse_written_command(written: &str) -> Result<BridgeCommand, ProtocolError> {
    parse_bridge_command_args(after_yunta(written))
}

/// Parses the argument string following `/yunta` in a Slack thread, which belongs to one run, and
/// refuses `--run <ref>` there so a command cannot silently hit another one. A ticket can have
/// several runs, so its commands are read by [`WrittenCommand`].
pub fn parse_bridge_command_args(args_str: &str) -> Result<BridgeCommand, ProtocolError> {
    let (explicit_run, cmd) = parse_bridge_command_args_with_run(args_str)?;
    if explicit_run.is_some() {
        return Err(ProtocolError::invalid(
            "unsupported_run_flag",
            "a thread belongs to one run, so its commands take no `--run`; reply in the thread of the run you mean, or send `/yunta` in the channel",
        ));
    }
    Ok(cmd)
}

/// `written` without the spaces around it, or `None` when it says nothing.
fn said(written: &str) -> Option<String> {
    Some(written.trim().to_owned()).filter(|written| !written.is_empty())
}

/// The place a flag of `/yunta run` names. A flag that names none is refused: without it the run
/// would start somewhere the person did not mean.
fn read_place(flag: &str, written: Option<String>) -> Result<Option<String>, ProtocolError> {
    let Some(written) = written else {
        return Ok(None);
    };
    said(&written).map(Some).ok_or_else(|| {
        ProtocolError::invalid("invalid_bridge_command", format!("`{flag}` needs a name"))
    })
}

fn read_model(written: Option<String>) -> Result<Option<ModelPick>, ProtocolError> {
    let model = written.map(|text| text.parse()).transpose();
    model.map_err(|why: NotAPick| ProtocolError::invalid("invalid_model", why.to_string()))
}

/// Parses the argument string following `/yunta` alongside an optional global `--run <ref>`
/// selector, for a Slack channel, where Slack omits `thread_ts`, and for a ticket.
pub fn parse_bridge_command_args_with_run(
    args_str: &str,
) -> Result<(Option<String>, BridgeCommand), ProtocolError> {
    let trimmed = args_str.trim();
    if trimmed.is_empty() {
        return Err(ProtocolError::invalid(
            "invalid_bridge_command",
            "missing subcommand after `/yunta` (expected run, say, decide, note, stop, resume, close, or grant)",
        ));
    }
    let tokens = command_words::arguments(trimmed, &[]).ok_or_else(|| {
        ProtocolError::invalid(
            "invalid_bridge_command",
            "unclosed quote in `/yunta` command arguments",
        )
    })?;
    let parsed = RawBridgeCli::try_parse_from(tokens).map_err(|err| {
        ProtocolError::invalid(
            "invalid_bridge_command",
            err.render().to_string().trim().to_string(),
        )
    })?;
    let explicit_run = parsed.run.map(|named| named.trim().to_owned());

    let cmd = match parsed.cmd {
        RawBridgeSubcommand::Run {
            workspace,
            project,
            prompt,
            workflow,
            words,
        } => {
            let words: Vec<String> = prompt.into_iter().chain(words).collect();
            Ok(BridgeCommand::Run(AskedWork {
                workspace: read_place("--workspace", workspace)?,
                project: read_place("--project", project)?,
                workflow: workflow.as_deref().and_then(said),
                words: said(&words.join(" ")),
            }))
        }
        RawBridgeSubcommand::Say {
            interrupt,
            session,
            message,
        } => {
            let joined = message.join(" ");
            let msg = joined.trim().to_string();
            if msg.is_empty() && !interrupt {
                return Err(ProtocolError::invalid(
                    "invalid_bridge_command",
                    "`/yunta say` requires a non-empty message (or `--interrupt`)",
                ));
            }
            Ok(BridgeCommand::Say {
                message: (!msg.is_empty()).then_some(msg),
                interrupt,
                session: session
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty()),
            })
        }
        RawBridgeSubcommand::Decide {
            decision,
            model,
            option,
            text,
        } => {
            let option_id = OptionId::parse(&option).map_err(|e| {
                ProtocolError::invalid("invalid_option", format!("invalid option `{option}`: {e}"))
            })?;
            let decision_id = match decision {
                Some(raw) => Some(DecisionId::parse(&raw).map_err(|e| {
                    ProtocolError::invalid(
                        "invalid_decision_id",
                        format!("invalid decision id `{raw}`: {e}"),
                    )
                })?),
                None => None,
            };
            let joined = text.join(" ");
            let trimmed_text = joined.trim();
            Ok(BridgeCommand::Decide {
                option: option_id,
                text: (!trimmed_text.is_empty()).then(|| trimmed_text.to_string()),
                decision: decision_id,
                model: read_model(model)?,
            })
        }
        RawBridgeSubcommand::Note {
            decision,
            address,
            text,
        } => {
            let (part, passage) = parse_note_address(&address)?;
            let is_explicit_retract = text.len() == 1 && text.first().is_some_and(String::is_empty);
            let trimmed_text = if is_explicit_retract {
                String::new()
            } else {
                let joined = text.join(" ");
                let t = joined.trim().to_string();
                if t.is_empty() {
                    return Err(ProtocolError::invalid(
                        "invalid_bridge_command",
                        "`/yunta note` requires note text (or explicit `\"\"` to retract) after the address",
                    ));
                }
                t
            };
            let decision_id = match decision {
                Some(raw) => Some(DecisionId::parse(&raw).map_err(|e| {
                    ProtocolError::invalid(
                        "invalid_decision_id",
                        format!("invalid decision id `{raw}`: {e}"),
                    )
                })?),
                None => None,
            };
            Ok(BridgeCommand::Note {
                part,
                passage,
                text: trimmed_text,
                decision: decision_id,
            })
        }
        RawBridgeSubcommand::Stop => Ok(BridgeCommand::Stop),
        RawBridgeSubcommand::Resume { runner, model } => {
            let runner_name = match runner {
                Some(raw) => Some(RunnerName::parse(&raw).map_err(|e| {
                    ProtocolError::invalid(
                        "invalid_runner",
                        format!("invalid runner name `{raw}`: {e}"),
                    )
                })?),
                None => None,
            };
            Ok(BridgeCommand::Resume {
                runner: runner_name,
                model: read_model(model)?,
            })
        }
        RawBridgeSubcommand::Close => Ok(BridgeCommand::Close),
        RawBridgeSubcommand::Grant { amount, cap, node } => {
            let cap = cap
                .parse::<CapKind>()
                .map_err(|message| ProtocolError::invalid("invalid_cap", message))?;
            let node = node
                .map(|raw| {
                    NodePath::parse(&raw).map_err(|err| {
                        ProtocolError::invalid("invalid_node", format!("`{raw}`: {err}"))
                    })
                })
                .transpose()?;
            Ok(BridgeCommand::Grant { amount, cap, node })
        }
    }?;
    Ok((explicit_run, cmd))
}

/// `lines` as a Markdown list of code, for a comment. Code keeps a name in them from calling a
/// person or opening a link.
#[must_use]
pub fn code_items(lines: &[String]) -> String {
    lines
        .iter()
        .map(|line| format!("- `{}`\n", line.replace('`', "'")))
        .collect()
}

/// The runs of the ticket named by `fingerprint`, over or not. A connector asks each time instead
/// of keeping them: the daemon's log says it, also after a restart and for a run another surface
/// started.
///
/// `person` is who wrote the command the runs are looked up for. The daemon refuses the lookup when
/// it would refuse their command.
pub async fn runs_of_ticket(
    client: &HttpClient,
    fingerprint: String,
    person: Option<DelegatedActor>,
) -> Result<Vec<RunView>, ProtocolError> {
    let of_ticket = RunListParams {
        all: true,
        ticket: Some(fingerprint),
        delegated_actor: person,
        ..RunListParams::default()
    };
    let runs: Page<RunView> = client.call("run.list", &of_ticket).await?;
    Ok(runs.items)
}

/// Where `command` of `person` goes among the runs of the ticket named by `fingerprint`. `None` when
/// it has none.
///
/// A question is the last word about its command, so it spends the delivery. Sent again when fewer
/// runs are left, the command would fit one of them, which its writer did not choose.
pub async fn choose_run_of_ticket(
    client: &HttpClient,
    fingerprint: String,
    command: &WrittenCommand,
    person: &DelegatedActor,
) -> Result<Option<RunChoice>, ProtocolError> {
    let runs = runs_of_ticket(client, fingerprint, Some(person.clone())).await?;
    let choice = command.choose_run(&runs);
    if matches!(choice, Some(RunChoice::Ask(_))) {
        claim_delivery(client, person).await?;
    }
    Ok(choice)
}

/// Resolves the target open decision on `run_id`, refusing with a clear listing
/// when more than one decision is open and neither `explicit` nor `--decision` was provided.
pub async fn resolve_open_decision(
    client: &HttpClient,
    run_id: &RunId,
    explicit: Option<DecisionId>,
) -> Result<DecisionId, ProtocolError> {
    if let Some(id) = explicit {
        return Ok(id);
    }
    let run: RunView = client
        .call(
            "run.get",
            &RunIdParams {
                run_id: run_id.clone(),
            },
        )
        .await?;
    let open: Vec<DecisionId> = run
        .decisions
        .into_iter()
        .filter(|d| d.open)
        .map(|d| d.id)
        .collect();
    match open.as_slice() {
        [] => Err(ProtocolError::invalid(
            "no_open_decision",
            format!("run `{}` has no open decision", run_id.as_str()),
        )),
        [only] => Ok(only.clone()),
        many => {
            let list = many
                .iter()
                .map(DecisionId::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            Err(ProtocolError::invalid(
                "ambiguous_decision",
                format!(
                    "run `{}` has multiple open decisions; specify `--decision <id>`: {list}",
                    run_id.as_str()
                ),
            ))
        }
    }
}

/// Resolves the target live session on `run_id`, refusing with a clear listing
/// when more than one live session is active and `--session` was omitted.
pub async fn resolve_live_session(
    client: &HttpClient,
    run_id: &RunId,
    selector: Option<&str>,
) -> Result<Option<SessionId>, ProtocolError> {
    let run: RunView = client
        .call(
            "run.get",
            &RunIdParams {
                run_id: run_id.clone(),
            },
        )
        .await?;
    let active: Vec<_> = run.sessions.iter().filter(|s| s.active).collect();
    if let Some(sel) = selector {
        if let Some(found) = active.iter().find(|s| s.id.as_str() == sel) {
            return Ok(Some(found.id.clone()));
        }
        let by_node: Vec<_> = active.iter().filter(|s| s.node.as_str() == sel).collect();
        match by_node.as_slice() {
            [only] => return Ok(Some(only.id.clone())),
            many if many.len() > 1 => {
                let list = many
                    .iter()
                    .map(|s| format!("{} ({})", s.node.as_str(), s.id.as_str()))
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(ProtocolError::invalid(
                    "ambiguous_session",
                    format!(
                        "multiple live sessions match `{sel}` on run `{}`; specify `--session <session_id>`: {list}",
                        run_id.as_str()
                    ),
                ));
            }
            _ => {}
        }
        let available = active
            .iter()
            .map(|s| format!("{} ({})", s.node.as_str(), s.id.as_str()))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(ProtocolError::invalid(
            "unknown_session",
            format!(
                "no live session matching `{sel}` on run `{}` (active: {available})",
                run_id.as_str()
            ),
        ));
    }
    match active.as_slice() {
        [] => Ok(None),
        [only] => Ok(Some(only.id.clone())),
        many => {
            let list = many
                .iter()
                .map(|s| format!("{} ({})", s.node.as_str(), s.id.as_str()))
                .collect::<Vec<_>>()
                .join(", ");
            Err(ProtocolError::invalid(
                "ambiguous_session",
                format!(
                    "run `{}` has multiple live sessions; specify `--session <node>`: {list}",
                    run_id.as_str()
                ),
            ))
        }
    }
}

/// Executes any live-run [`BridgeCommand`] against `run_id` over `client`,
/// attaching `delegated_actor` and enforcing single-decision / single-session disambiguation.
pub async fn execute_bridge_command(
    client: &HttpClient,
    run_id: &RunId,
    cmd: BridgeCommand,
    delegated_actor: Option<DelegatedActor>,
    explicit_decision_id: Option<DecisionId>,
) -> Result<Applied, ProtocolError> {
    match cmd {
        BridgeCommand::Run(_) => Err(ProtocolError::invalid(
            "run_command_requires_ingestion",
            "`/yunta run` starts a new run through bridge ingestion rather than mutating an existing run",
        )),
        BridgeCommand::Decide {
            option,
            text,
            decision,
            model,
        } => {
            let decision_id =
                resolve_open_decision(client, run_id, decision.or(explicit_decision_id)).await?;
            let answer = DecisionResolveParams {
                run_id: run_id.clone(),
                decision_id,
                option,
                text,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model,
                delegated_actor,
                expected_revision: None,
            };
            let DecisionResolveResult {
                rebound,
                granted,
                picked: model,
                warnings,
                ..
            } = client
                .call(
                    "decision.resolve",
                    &DecisionSubmission {
                        // A webhook gives a bridge seconds to answer, and a run takes minutes.
                        return_after_commit: true,
                        ..DecisionSubmission::scoped(answer)
                    },
                )
                .await?;
            Ok(Applied {
                rebound,
                granted,
                model,
                warnings,
            })
        }
        BridgeCommand::Note {
            part,
            passage,
            text,
            decision,
        } => {
            let decision_id =
                resolve_open_decision(client, run_id, decision.or(explicit_decision_id)).await?;
            let _: serde_json::Value = client
                .call(
                    "decision.note",
                    &DecisionNoteParams {
                        run_id: run_id.clone(),
                        decision_id,
                        part,
                        passage,
                        text,
                        delegated_actor,
                    },
                )
                .await?;
            Ok(Applied::default())
        }
        BridgeCommand::Say {
            message,
            interrupt,
            session,
        } => {
            let session_id = resolve_live_session(client, run_id, session.as_deref()).await?;
            let method = if interrupt {
                "session.interrupt"
            } else {
                "session.steer"
            };
            let _: AckResult = client
                .call(
                    method,
                    &SessionMessageParams {
                        run_id: run_id.clone(),
                        session_id,
                        message,
                        idempotency_key: None,
                        delegated_actor,
                    },
                )
                .await?;
            Ok(Applied::default())
        }
        BridgeCommand::Stop => {
            let _: RunView = client
                .call(
                    "run.stop",
                    &RunActionParams {
                        run_id: run_id.clone(),
                        delegated_actor,
                    },
                )
                .await?;
            Ok(Applied::default())
        }
        BridgeCommand::Resume { runner, model } => {
            let RunResumeResult {
                model, warnings, ..
            } = client
                .call(
                    "run.resume",
                    &ResumeSubmission {
                        resume: RunResumeParams {
                            run_id: run_id.clone(),
                            grant_tokens: None,
                            runner_override: runner,
                            model,
                            delegated_actor,
                        },
                        // A webhook gives a bridge seconds to answer, and a run takes minutes.
                        return_after_commit: true,
                    },
                )
                .await?;
            Ok(Applied {
                model,
                warnings,
                ..Applied::default()
            })
        }
        BridgeCommand::Close => {
            let _: RunView = client
                .call(
                    "run.close",
                    &RunActionParams {
                        run_id: run_id.clone(),
                        delegated_actor,
                    },
                )
                .await?;
            Ok(Applied::default())
        }
        BridgeCommand::Grant { amount, cap, node } => {
            let RunGrantResult { granted, .. } = client
                .call(
                    "run.grant",
                    &RunGrantParams {
                        run_id: run_id.clone(),
                        cap,
                        amount,
                        node,
                        delegated_actor,
                    },
                )
                .await?;
            Ok(Applied {
                granted: Some(granted),
                ..Applied::default()
            })
        }
    }
}

/// Who wrote a command, as its bridge knows them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commander {
    pub person: DelegatedActor,
    /// Whether the word of the bridge is enough to tell them what became of the command: it knows
    /// them as one of the organization's own, and they ask for a new run, which needs no account in
    /// Yunta. The server can know somebody the bridge does not.
    pub vouched: bool,
}

/// Whether the person who gave a command is told that it is refused, and with what the bridge
/// answers the service: `Ok` with the refusal to tell, which makes the delivery a handled one, or
/// the error to answer with when nobody is told.
///
/// A bridge reads a command, and looks for its run, its decision and its session, before the
/// server judges who wrote it. So the server is asked here, with `delegation.claim`: it refuses a
/// person it does not know, who is told nothing unless the bridge vouches for them, and a delivery
/// it has seen, which was answered. A claimed delivery runs no command from then on. A person who
/// may not give the command is told nothing either, and what fails in Yunta itself stays an error,
/// for a service to send it again. So does what passes by itself when nobody is told of it.
///
/// Trap: a command that spends its delivery and is refused afterwards reads here as one sent
/// again. So the server spends a delivery with what the command records, or after its last check.
pub async fn refusal_to_tell(
    client: &HttpClient,
    commander: &Commander,
    refused: ProtocolError,
) -> Result<ProtocolError, ProtocolError> {
    if !is_about_the_command(&refused) {
        return Err(refused);
    }
    let is_told = match claim_delivery(client, &commander.person).await {
        Ok(()) => true,
        Err(unknown) if unknown.code == ErrorCode::Forbidden => {
            commander.vouched && !has_workspaces(client).await.map_err(or_unavailable)?
        }
        Err(unclaimed) => return Err(unclaimed),
    };
    if is_told {
        Ok(refused)
    } else {
        Err(or_unavailable(refused))
    }
}

/// Spends the delivery that brought a command of `person`, who is about to get an answer in its
/// place. The server refuses one it has seen, and runs no command from it later.
async fn claim_delivery(client: &HttpClient, person: &DelegatedActor) -> Result<(), ProtocolError> {
    let claimed = client.call::<_, AckResult>("delegation.claim", person);
    claimed.await.map(drop).map_err(or_unavailable)
}

/// Whether the server sends work to teams, whose runs a ticket does not tell of.
pub async fn has_workspaces(client: &HttpClient) -> Result<bool, ProtocolError> {
    client
        .call("workspace.enabled", &serde_json::json!({}))
        .await
}

/// `refused` as a service is answered that sends an event again: `unavailable` when the reason
/// passes by itself, because too many runs are at work or started just now. Any other as it is.
pub(crate) fn or_unavailable(refused: ProtocolError) -> ProtocolError {
    let passes = refused.code == ErrorCode::Refused
        && matches!(
            refused.rule.as_deref(),
            Some("parallel_runs" | "rate_limited")
        );
    let code = if passes {
        ErrorCode::Unavailable
    } else {
        refused.code
    };
    ProtocolError { code, ..refused }
}

/// Whether `refused` says what is wrong with the command or its run. Not a refusal of the person,
/// nor a failure of Yunta itself.
///
/// `forbidden` is the code of a person who may not, and also of the two rules an organization has
/// for the packs a run comes from, which refuse the run whoever continues it.
pub(crate) fn is_about_the_command(refused: &ProtocolError) -> bool {
    match refused.code {
        ErrorCode::Invalid | ErrorCode::NotFound | ErrorCode::Conflict | ErrorCode::Refused => true,
        ErrorCode::Forbidden => matches!(
            refused.rule.as_deref(),
            Some("packs_publisher_denied" | "packs_require_signature")
        ),
        ErrorCode::Unauthenticated
        | ErrorCode::Unavailable
        | ErrorCode::Incompatible
        | ErrorCode::Internal => false,
    }
}

/// Maps a domain [`Part`] to the canonical web Desk `place` identifier
/// (`overview`, `task:<id>`, `file:<path>`, `choices`, `out_of_scope`, `risks`, `findings`)
/// so GateLink deep-links and bridge `openedPlaces` tracking match the Web Desk 1:1.
#[must_use]
pub fn canonical_place_id_for_part(part: &Part) -> String {
    match part {
        Part::Decision | Part::Plan | Part::Shape { .. } | Part::Shown { .. } => {
            "overview".to_string()
        }
        Part::Task { task }
        | Part::Change { task, .. }
        | Part::Proof { task }
        | Part::ProofFile { task, .. } => format!("task:{}", task.as_str()),
        Part::ChangedFile { path } => format!("file:{path}"),
        Part::Choices | Part::Choice { .. } => "choices".to_string(),
        Part::OutOfScope => "out_of_scope".to_string(),
        Part::Risks => "risks".to_string(),
        Part::Findings | Part::Finding { .. } => "findings".to_string(),
        Part::QualifiedShown { inner, .. } => canonical_place_id_for_part(inner),
    }
}

/// Derives the primary `(place, lines)` deep-link anchor for a decision card or
/// comment using Web Desk canonical `place` IDs so GateLink handoffs land on the
/// exact actionable pane in the Desk.
#[must_use]
pub fn primary_decision_anchor(decision: &DecisionView) -> (Option<String>, Option<String>) {
    if let Some(note) = decision.notes.last() {
        let place = Some(canonical_place_id_for_part(&note.part));
        let lines = note.passage.map(|p| format!("{}-{}", p.start, p.end));
        return (place, lines);
    }
    if let Some(finding) = decision
        .findings
        .iter()
        .find(|f| !f.settled && f.location.as_deref().is_some_and(|l| !l.trim().is_empty()))
    {
        if let Some(loc) = finding.location.as_deref().map(str::trim) {
            let (raw_path, lines) = match loc.rsplit_once(':') {
                Some((path, range))
                    if !path.is_empty()
                        && !range.is_empty()
                        && range.chars().all(|c| c.is_ascii_digit() || c == '-') =>
                {
                    (path, Some(range.to_string()))
                }
                _ => (loc, None),
            };
            if decision.diff_files.contains_key(raw_path) {
                return (Some(format!("file:{raw_path}")), lines);
            }
            return (Some("findings".to_string()), lines);
        }
    }
    if !decision.findings.is_empty() {
        return (Some("findings".to_string()), None);
    }
    if decision.plan.is_some() {
        return (Some("overview".to_string()), None);
    }
    if let Some(first_diff) = decision.diff_files.keys().next() {
        return (Some(format!("file:{first_diff}")), None);
    }
    if decision.questions.is_some() {
        return (Some("questions".to_string()), None);
    }
    (None, None)
}

fn public_run_url(public_url: &str, run_id: &RunId) -> Result<Url, ProtocolError> {
    let mut url = Url::parse(public_url.trim()).map_err(|_| {
        ProtocolError::invalid(
            "invalid_public_url",
            "Set an HTTP or HTTPS public URL for the bridge.",
        )
    })?;
    if !matches!(url.scheme(), "https" | "http")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(ProtocolError::invalid(
            "invalid_public_url",
            "Use an HTTP or HTTPS public URL without credentials.",
        ));
    }
    url.set_path(&format!("/runs/{run_id}"));
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

/// Opens the live run or its receipt without forwarding bootstrap state.
pub fn build_run_link(
    public_url: &str,
    run_id: &RunId,
    receipt: bool,
) -> Result<String, ProtocolError> {
    let mut url = public_run_url(public_url, run_id)?;
    if receipt {
        url.set_query(Some("tab=receipt"));
    }
    Ok(url.to_string())
}

/// Builds a bookmarkable, OIDC-authenticated decision deep-link URL targeting
/// `run_id` and `decision_id` on `public_url` with optional `place` and `lines`
/// query anchors (omitting single-use query tokens).
pub fn build_decision_link(
    public_url: &str,
    run_id: &RunId,
    decision_id: &DecisionId,
    place: Option<&str>,
    lines: Option<&str>,
) -> Result<String, ProtocolError> {
    let mut url = public_run_url(public_url, run_id)?;
    url.set_path(&format!("{}/decisions/{decision_id}", url.path()));
    {
        let mut qp = url.query_pairs_mut();
        if let Some(p) = place.map(str::trim).filter(|s| !s.is_empty()) {
            qp.append_pair("place", p);
        }
        if let Some(l) = lines.map(str::trim).filter(|s| !s.is_empty()) {
            qp.append_pair("lines", l);
        }
    }
    if url.query().is_some_and(str::is_empty) {
        url.set_query(None);
    }
    Ok(url.to_string())
}

/// Mints a short-lived single-use `gate_link` token (`Role::Viewer`, 15m TTL) and
/// builds an encoded deep-link URL targeting `run_id` and `decision_id` on `public_url`.
pub async fn mint_gate_link(
    client: &HttpClient,
    public_url: &str,
    run_id: &RunId,
    decision_id: &DecisionId,
    project: Option<String>,
) -> Result<String, ProtocolError> {
    mint_gate_link_with_anchor(client, public_url, run_id, decision_id, project, None, None).await
}

/// Mints a short-lived single-use `gate_link` token (`Role::Viewer`, 15m TTL) and
/// builds an encoded deep-link URL targeting `run_id` and `decision_id` while
/// preserving optional `place` and `lines` deep-link anchor query parameters.
pub async fn mint_gate_link_with_anchor(
    client: &HttpClient,
    public_url: &str,
    run_id: &RunId,
    decision_id: &DecisionId,
    project: Option<String>,
    place: Option<&str>,
    lines: Option<&str>,
) -> Result<String, ProtocolError> {
    let mut url = Url::parse(public_url.trim()).map_err(|e| {
        ProtocolError::invalid(
            "invalid_public_url",
            format!("invalid bridge public_url `{public_url}`: {e}"),
        )
    })?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(ProtocolError::invalid(
            "invalid_public_url",
            "bridge public_url must use http:// or https://",
        ));
    }
    let created: TokenCreatedView = client
        .call(
            "token.create",
            &TokenCreateParams {
                name: format!("gate-{}", decision_id.as_str()),
                role: Role::Viewer,
                project,
                purpose: TokenPurpose::GateLink,
                expires_at_ms: None,
            },
        )
        .await?;
    let next_path = format!(
        "/runs/{}/decisions/{}",
        run_id.as_str(),
        decision_id.as_str()
    );
    url.set_path(&next_path);
    {
        let mut qp = url.query_pairs_mut();
        qp.clear().append_pair("t", &created.token);
        if let Some(p) = place.map(str::trim).filter(|s| !s.is_empty()) {
            qp.append_pair("place", p);
        }
        if let Some(l) = lines.map(str::trim).filter(|s| !s.is_empty()) {
            qp.append_pair("lines", l);
        }
    }
    Ok(url.to_string())
}

/// Stage reported when [`run_event_poller`] encounters a fetch, delivery, dead-letter, or ack error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollErrorStage {
    Fetch,
    Deliver,
    DeadLetter,
    Ack,
}

fn is_permanent_delivery_error(code: ErrorCode) -> bool {
    matches!(
        code,
        ErrorCode::Invalid
            | ErrorCode::NotFound
            | ErrorCode::Forbidden
            | ErrorCode::Refused
            | ErrorCode::Conflict
            | ErrorCode::Incompatible
    )
}

/// Runs a resilient `events.since` / `events.ack` polling loop until `shutdown_rx`
/// signals `true`.
///
/// Discards already-handled positions to keep redeliveries idempotent across restarts,
/// dead-letters permanent 4xx/`NotFound` or repeatedly failing poison-pill events after
/// [`MAX_EVENT_DELIVERY_RETRIES`] attempts so delivery never stalls indefinitely,
/// reports every failure via `on_error`, and backs off with jittered exponential retries.
pub async fn run_event_poller<F, Fut, E>(
    client: Arc<HttpClient>,
    reader: String,
    poll_interval: Duration,
    mut shutdown_rx: watch::Receiver<bool>,
    mut on_event: F,
    mut on_error: E,
) where
    F: FnMut(PublicEventRecord) -> Fut,
    Fut: Future<Output = Result<(), ProtocolError>>,
    E: FnMut(PollErrorStage, Option<u64>, &ProtocolError),
{
    let mut cursor: Option<u64> = None;
    let mut last_handled: u64 = 0;
    let mut failing_event: Option<(u64, u32)> = None;
    let mut backoff = ExponentialBuilder::default()
        .with_min_delay(Duration::from_millis(POLL_RETRY_MIN_MS))
        .with_max_delay(Duration::from_secs(POLL_RETRY_MAX_SECS))
        .with_jitter()
        .without_max_times()
        .build();

    loop {
        if *shutdown_rx.borrow() {
            return;
        }
        let page_res: Result<EventsSincePage, ProtocolError> = client
            .call(
                "events.since",
                &EventsSinceParams {
                    since: cursor,
                    reader: Some(reader.clone()),
                    limit: Some(DEFAULT_BRIDGE_POLL_LIMIT),
                },
            )
            .await;

        let mut had_error = false;
        match page_res {
            Ok(page) => {
                let mut batch_failed = false;
                for ev in page.events {
                    if ev.position <= last_handled {
                        continue;
                    }
                    match on_event(ev.clone()).await {
                        Ok(()) => {
                            last_handled = ev.position;
                            if failing_event.is_some_and(|(p, _)| p == ev.position) {
                                failing_event = None;
                            }
                        }
                        Err(err) => {
                            if is_permanent_delivery_error(err.code) {
                                on_error(PollErrorStage::DeadLetter, Some(ev.position), &err);
                                last_handled = ev.position;
                                failing_event = None;
                                continue;
                            }
                            let attempts = match failing_event {
                                Some((p, count)) if p == ev.position => count.saturating_add(1),
                                _ => 1,
                            };
                            if attempts >= MAX_EVENT_DELIVERY_RETRIES {
                                on_error(PollErrorStage::DeadLetter, Some(ev.position), &err);
                                last_handled = ev.position;
                                failing_event = None;
                                continue;
                            }
                            failing_event = Some((ev.position, attempts));
                            on_error(PollErrorStage::Deliver, Some(ev.position), &err);
                            batch_failed = true;
                            had_error = true;
                            break;
                        }
                    }
                }
                let ack_target = if batch_failed {
                    last_handled
                } else {
                    page.next_cursor.max(last_handled)
                };
                if ack_target > cursor.unwrap_or(0) {
                    let ack_res: Result<AckResult, ProtocolError> = client
                        .call(
                            "events.ack",
                            &EventsAckParams {
                                reader: reader.clone(),
                                cursor: ack_target,
                            },
                        )
                        .await;
                    match ack_res {
                        Ok(_) => {
                            cursor = Some(ack_target);
                        }
                        Err(err) => {
                            on_error(PollErrorStage::Ack, Some(ack_target), &err);
                            had_error = true;
                        }
                    }
                }
                if !had_error {
                    backoff = ExponentialBuilder::default()
                        .with_min_delay(Duration::from_millis(POLL_RETRY_MIN_MS))
                        .with_max_delay(Duration::from_secs(POLL_RETRY_MAX_SECS))
                        .with_jitter()
                        .without_max_times()
                        .build();
                }
            }
            Err(err) => {
                on_error(PollErrorStage::Fetch, cursor, &err);
                had_error = true;
            }
        }

        let wait_dur = if had_error {
            backoff.next().unwrap_or(poll_interval)
        } else {
            poll_interval
        };
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    return;
                }
            }
            () = tokio::time::sleep(wait_dur) => {}
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// Shared messages carry no credentials or inherited query or fragment.
    /// Reached by: `crates/bridge-github/src/lib.rs`, `crates/bridge-jira/src/lib.rs`, `crates/bridge-slack/src/lib.rs`
    #[test]
    fn public_review_links_discard_bootstrap_state() {
        let run = RunId::example();
        let decision = DecisionId::example();
        let base = "https://review.example/entry?t=temporary#temporary";
        let prefix = format!("https://review.example/runs/{run}");
        assert_eq!(
            build_decision_link(base, &run, &decision, Some("plan"), None).unwrap(),
            format!("{prefix}/decisions/{decision}?place=plan")
        );
        assert_eq!(build_run_link(base, &run, false).unwrap(), prefix);
        assert_eq!(
            build_run_link(base, &run, true).unwrap(),
            format!("{prefix}?tab=receipt")
        );
        assert!(build_run_link("file:///home/reviewer", &run, false).is_err());
        assert!(build_decision_link(
            "https://user:key@review.example",
            &run,
            &decision,
            None,
            None
        )
        .is_err());
    }

    #[test]
    fn only_a_refusal_of_the_command_or_of_its_run_is_told() {
        let told = |code, rule| is_about_the_command(&ProtocolError::new(code, Some(rule), ""));
        for (code, rule) in [
            (ErrorCode::Invalid, "unknown_provider"),
            (ErrorCode::NotFound, "run_not_found"),
            (ErrorCode::Conflict, "decision_already_resolved"),
            (ErrorCode::Refused, "parallel_runs"),
            (ErrorCode::Forbidden, "packs_publisher_denied"),
            (ErrorCode::Forbidden, "packs_require_signature"),
        ] {
            assert!(told(code, rule), "{rule} says what is wrong with the run");
        }
        for (code, rule) in [
            (ErrorCode::Forbidden, "role_denied"),
            (ErrorCode::Forbidden, "gate_approver_denied"),
            (ErrorCode::Forbidden, "unmapped_bridge_actor"),
            (ErrorCode::Unauthenticated, "token_expired"),
            (ErrorCode::Unavailable, "store_busy"),
            (ErrorCode::Incompatible, "store_version"),
            (ErrorCode::Internal, "store"),
        ] {
            assert!(!told(code, rule), "{rule} is not about the command");
        }
    }

    #[test]
    fn parse_bridge_command_supports_all_commands_quotes_and_flags() {
        assert_eq!(
            parse_bridge_command("/yunta run").unwrap(),
            Some(BridgeCommand::Run(AskedWork::default()))
        );
        assert_eq!(
            parse_bridge_command("/yunta run yunta/bugfix-repro fix timeout on login").unwrap(),
            Some(BridgeCommand::Run(AskedWork {
                workflow: Some("yunta/bugfix-repro".into()),
                words: Some("fix timeout on login".into()),
                ..AskedWork::default()
            }))
        );
        assert_eq!(
            parse_bridge_command("/yunta say --interrupt --session build hold everything").unwrap(),
            Some(BridgeCommand::Say {
                message: Some("hold everything".into()),
                interrupt: true,
                session: Some("build".into()),
            })
        );
        assert_eq!(
            parse_bridge_command("/yunta say --interrupt").unwrap(),
            Some(BridgeCommand::Say {
                message: None,
                interrupt: true,
                session: None,
            })
        );
        assert_eq!(
            parse_bridge_command(
                "/yunta decide --decision 01ARZ3NDEKTSV4RRFFQ69G5FAV approve \"ship it cleanly\""
            )
            .unwrap(),
            Some(BridgeCommand::Decide {
                option: OptionId::parse("approve").unwrap(),
                text: Some("ship it cleanly".into()),
                decision: Some(DecisionId::parse("01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap()),
                model: None,
            })
        );
        for written in [
            "/yunta decide retry --model codex/gpt-6.3-astra:high the quota is out",
            "/yunta decide --model codex/gpt-6.3-astra:high retry the quota is out",
            "/yunta decide retry the quota is out --model codex/gpt-6.3-astra:high",
        ] {
            assert_eq!(
                parse_bridge_command(written).unwrap(),
                Some(BridgeCommand::Decide {
                    option: OptionId::parse("retry").unwrap(),
                    text: Some("the quota is out".into()),
                    decision: None,
                    model: Some("codex/gpt-6.3-astra:high".parse().unwrap()),
                }),
                "{written}"
            );
        }
        assert_eq!(
            parse_bridge_command("/yunta note 4-6@task:t1:src/lib.rs tighten error handling")
                .unwrap(),
            Some(BridgeCommand::Note {
                part: Part::Change {
                    task: yunta_domain::id::TaskId::parse("t1").unwrap(),
                    path: "src/lib.rs".into(),
                },
                passage: Some(Passage { start: 4, end: 6 }),
                text: "tighten error handling".into(),
                decision: None,
            })
        );
        assert_eq!(
            parse_bridge_command("/yunta stop").unwrap(),
            Some(BridgeCommand::Stop)
        );
        assert_eq!(
            parse_bridge_command("/yunta resume --runner backup").unwrap(),
            Some(BridgeCommand::Resume {
                runner: Some(RunnerName::parse("backup").unwrap()),
                model: None,
            })
        );
        assert_eq!(
            parse_bridge_command("/yunta resume --model codex/gpt-6.3-astra:high").unwrap(),
            Some(BridgeCommand::Resume {
                runner: None,
                model: Some("codex/gpt-6.3-astra:high".parse().unwrap()),
            })
        );
        for written in [
            "/yunta resume --model codex/",
            "/yunta decide retry --model codex/",
        ] {
            let refused = parse_bridge_command(written).unwrap_err();
            assert_eq!(refused.rule.as_deref(), Some("invalid_model"));
            assert!(
                refused.fix.contains("opus:high"),
                "a refusal shows the form: {}",
                refused.fix
            );
        }
        assert_eq!(
            parse_bridge_command("/yunta close").unwrap(),
            Some(BridgeCommand::Close)
        );
        assert_eq!(
            parse_bridge_command("/yunta grant 50000 --cap visits").unwrap(),
            Some(BridgeCommand::Grant {
                amount: "50000".into(),
                cap: CapKind::Visits,
                node: None,
            })
        );
        assert_eq!(
            parse_bridge_command("/yunta grant 10m --cap wall_time --node build").unwrap(),
            Some(BridgeCommand::Grant {
                amount: "10m".into(),
                cap: CapKind::WallTime,
                node: Some(NodePath::parse("build").unwrap()),
            })
        );
        assert_eq!(
            parse_bridge_command("/yunta grant '1h 30m' --cap wall-time").unwrap(),
            Some(BridgeCommand::Grant {
                amount: "1h 30m".into(),
                cap: CapKind::WallTime,
                node: None,
            })
        );
        assert_eq!(
            parse_bridge_command("/yunta grant 0").unwrap(),
            Some(BridgeCommand::Grant {
                amount: "0".into(),
                cap: CapKind::Tokens,
                node: None,
            }),
            "the engine reads the amount with its cap, so the bridge forwards what was written"
        );
        assert_eq!(
            parse_bridge_command("/yunta say fix --strict mode").unwrap(),
            Some(BridgeCommand::Say {
                message: Some("fix --strict mode".into()),
                interrupt: false,
                session: None,
            })
        );
        assert_eq!(
            parse_bridge_command("/yunta say --interrupt --session dev fix --strict").unwrap(),
            Some(BridgeCommand::Say {
                message: Some("fix --strict".into()),
                interrupt: true,
                session: Some("dev".into()),
            })
        );
        assert_eq!(
            parse_bridge_command("/yunta note 4-6@task:t1:src/lib.rs \"\"").unwrap(),
            Some(BridgeCommand::Note {
                part: Part::Change {
                    task: yunta_domain::id::TaskId::parse("t1").unwrap(),
                    path: "src/lib.rs".into(),
                },
                passage: Some(Passage { start: 4, end: 6 }),
                text: String::new(),
                decision: None,
            })
        );
    }

    /// People name a ticket with `#`, so it is a character of a command like any other.
    /// Reached by: `crates/client/src/command_words.rs`, `crates/client/src/written_command.rs`
    #[test]
    fn a_ticket_named_with_a_hash_stays_in_the_words() {
        for (line, message) in [
            ("/yunta say look at #42 first", "look at #42 first"),
            ("/yunta say #42", "#42"),
            ("/yunta say '#42' and \"#43\"", "#42 and #43"),
        ] {
            assert_eq!(
                parse_bridge_command(line).unwrap(),
                Some(BridgeCommand::Say {
                    message: Some(message.into()),
                    interrupt: false,
                    session: None,
                }),
                "{line}"
            );
        }
    }

    /// A flag that says where the words go is read wherever it stands. As a word it would leave the
    /// command a good one, for the decision or the agent that happens to be there.
    /// Reached by: `crates/client/src/command_words.rs`
    #[test]
    fn a_decision_and_a_session_are_named_anywhere() {
        let first = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let named = Some(DecisionId::parse(first).unwrap());
        for line in [
            format!("/yunta decide --decision {first} approve ship it"),
            format!("/yunta decide approve ship --decision={first} it"),
            format!("/yunta decide approve ship it --decision {first}"),
        ] {
            let decide = BridgeCommand::Decide {
                option: OptionId::parse("approve").unwrap(),
                text: Some("ship it".into()),
                decision: named.clone(),
                model: None,
            };
            assert_eq!(parse_bridge_command(&line).unwrap(), Some(decide), "{line}");
        }
        for line in [
            format!("/yunta note --decision {first} plan Keep it small"),
            format!("/yunta note plan Keep it small --decision {first}"),
        ] {
            let note = BridgeCommand::Note {
                part: Part::Plan,
                passage: None,
                text: "Keep it small".into(),
                decision: named.clone(),
            };
            assert_eq!(parse_bridge_command(&line).unwrap(), Some(note), "{line}");
        }
        let say = |line: &str| match parse_bridge_command(line) {
            Ok(Some(BridgeCommand::Say {
                message, session, ..
            })) => (message.unwrap(), session),
            other => panic!("not a message: {line}: {other:?}"),
        };
        let build = Some("build".to_owned());
        assert_eq!(
            say("/yunta say hold on --session build"),
            ("hold on".into(), build)
        );
        for (line, words) in [
            (
                "/yunta say explain '--session' to me",
                "explain --session to me",
            ),
            ("/yunta say -- --session is a word", "--session is a word"),
            (
                "/yunta say add --interrupt to the help",
                "add --interrupt to the help",
            ),
        ] {
            assert_eq!(say(line), (words.into(), None), "{line}");
        }
        for line in [
            "/yunta decide approve ship it --decision",
            "/yunta decide approve ship it --decision O1ARZ3",
            "/yunta say hold on --session",
        ] {
            assert!(parse_bridge_command(line).is_err(), "{line}");
        }
    }

    /// `/yunta run` takes `--project` and `--workspace` wherever a person writes them. Everything else
    /// among the words is a word, also what looks like a flag of another program.
    /// Reached by: `crates/client/src/command_words.rs`
    #[test]
    fn a_run_reads_its_flags_anywhere_and_keeps_the_rest_as_words() {
        let run = |line: &str| match parse_bridge_command(&format!("/yunta run {line}")) {
            Ok(Some(BridgeCommand::Run(asked))) => asked,
            other => panic!("not a run: {line}: {other:?}"),
        };
        let asked = |place: [Option<&str>; 2], workflow: Option<&str>, words: Option<&str>| {
            let [workspace, project] = place.map(|name| name.map(str::to_owned));
            let (workflow, words) = (workflow.map(str::to_owned), words.map(str::to_owned));
            AskedWork {
                workspace,
                project,
                workflow,
                words,
            }
        };

        let everything = asked(
            [Some("checkout"), Some("mobile")],
            Some("fix"),
            Some("Fix the cart"),
        );
        for line in [
            "--workspace checkout --project mobile fix Fix the cart",
            "fix --workspace checkout --project mobile Fix the cart",
            "fix Fix --project mobile the --workspace checkout cart",
            "fix Fix the cart --project mobile --workspace checkout",
            "fix Fix the cart --project=mobile --workspace=checkout",
            "fix --prompt 'Fix the cart' --project 'mobile' --workspace=\"checkout\"",
            "--prompt 'Fix the' fix cart --project mobile --workspace checkout",
            "--project mobile --workspace checkout -- fix Fix the cart",
        ] {
            assert_eq!(run(line), everything, "{line}");
        }

        for (line, words) in [
            (
                "fix Use '--project mobile' in the help",
                "Use --project mobile in the help",
            ),
            (
                "fix Name it with \"--project\" mobile",
                "Name it with --project mobile",
            ),
            (
                "fix Name it with \\--project mobile",
                "Name it with --project mobile",
            ),
            ("fix -- --project is a flag", "--project is a flag"),
            (
                "fix Name it -- with --project mobile",
                "Name it -- with --project mobile",
            ),
            (
                "fix Fail on --strict and -v too",
                "Fail on --strict and -v too",
            ),
            ("fix --strict is ignored", "--strict is ignored"),
            ("fix Add --projects mobile", "Add --projects mobile"),
            (
                "fix Add --prompt and --run to the help",
                "Add --prompt and --run to the help",
            ),
            ("fix -1 is not a price", "-1 is not a price"),
        ] {
            let expected = asked([None, None], Some("fix"), Some(words));
            assert_eq!(run(line), expected, "{line}");
        }
        assert_eq!(
            run("--project mobile"),
            asked([None, Some("mobile")], None, None)
        );

        for line in [
            "fix Fix the cart --project",
            "fix --project --workspace checkout Fix the cart",
            "fix Fix the cart --workspace --project mobile",
            "fix --project= Fix the cart",
            "fix --project ' ' Fix the cart",
            "fix --project shop --project mobile Fix the cart",
        ] {
            let refused = parse_bridge_command(&format!("/yunta run {line}")).unwrap_err();
            let rule = refused.rule.as_deref();
            assert_eq!(rule, Some("invalid_bridge_command"), "{line}");
            assert!(refused.fix.contains("--"), "{line}: {}", refused.fix);
        }
    }

    #[test]
    fn parse_bridge_command_ignores_code_fences_and_rejects_malformed_input() {
        let fenced = "Example:\n```\n/yunta stop\n```\nNormal discussion.";
        assert_eq!(parse_bridge_command(fenced).unwrap(), None);
        assert!(parse_bridge_command("/yunta say \"unclosed quote").is_err());
        assert!(parse_bridge_command("/yunta grant 10 --cap cost").is_err());
        assert!(parse_bridge_command("/yunta grant 10 --cap time").is_err());
        assert!(parse_bridge_command("/yunta grant 10 --cap bananas").is_err());
        assert!(parse_bridge_command("/yunta note plan").is_err());
        assert!(
            parse_bridge_command("/yunta --run 01ARZ3NDEKTSV4RRFFQ69G5FAV stop").is_err(),
            "a thread must refuse --run instead of silently discarding it"
        );
        let (run_ref, cmd) =
            parse_bridge_command_args_with_run("--run 01ARZ3NDEKTSV4RRFFQ69G5FAV stop").unwrap();
        assert_eq!(run_ref.as_deref(), Some("01ARZ3NDEKTSV4RRFFQ69G5FAV"));
        assert_eq!(cmd, BridgeCommand::Stop);
    }

    #[test]
    fn hmac_verification_is_constant_time_and_fails_closed_on_empty_secret() {
        let body = br#"{"event":"opened"}"#;
        let hex = compute_hmac_sha256_hex("top-secret", body);
        let header = format!("sha256={hex}");
        assert!(verify_prefixed_hmac_sha256(
            "top-secret",
            "sha256=",
            body,
            &header
        ));
        assert!(!verify_prefixed_hmac_sha256(
            "wrong-secret",
            "sha256=",
            body,
            &header
        ));
        assert!(!verify_prefixed_hmac_sha256("", "sha256=", body, &header));
        let empty_hex = compute_hmac_sha256_hex("", body);
        assert!(!verify_prefixed_hmac_sha256(
            "",
            "sha256=",
            body,
            &format!("sha256={empty_hex}")
        ));
        assert!(!verify_prefixed_hmac_sha256(
            "top-secret",
            "sha256=",
            body,
            &hex
        ));
    }
}
