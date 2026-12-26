//! Core workflow execution engine, notes subsystem, workflow CAS storage,
//! pack management, per-session run-tool socket server, and snapshot projections.
//!
//! Its map:
//!
//! - `notes`: Passage validation, line extraction, four-row note routing, round diffs, and answer checks.
//! - `backup`: Compressed, checksummed backup creation and atomic offline restore.
//! - `workflows`: Project/person workflow discovery, SHA-256 revisions, CAS saving, checking, and graph building.
//! - `packs`: Pack installation, `packs.lock` management, auditing, removal, and scaffolding.
//! - `knowledge`: Local and Git federated knowledge registry, symlink/binary-safe scanner, mirror pinning, search, and line-range reads.
//! - `rag`: Control-Plane-only federated `kind: rag` broker with anti-SSRF validation, redaction, and crash-safe deterministic replay.
//! - `learning`: Automatic learning signal capture, bounded `learning-proposer` synthesis, real Git branch commits, and Draft PR opening.
//! - `merge_queue`: PR-only merge queue coordinator, `RejudgmentReceipt` persistence/verification, and guarded `merge_repair`.
//! - `cluster`: Active-Passive leader election and Kubernetes ephemeral environment controller.
//! - `environments`: Per-run ephemeral environment lifecycle, confined `seed_command`, and virgin delivery environments.
//! - `tools`: Per-session Unix-socket MCP run-tool server (`session-bridge` endpoint).
//! - `execution`: What each session of a request runs with, for a person to change before it starts, and recent quota refusals.
//! - `model_lists`: What the providers of a project offer, as this engine last heard it.
//! - `model_picks`: What people pick for a run, read against its sessions and those lists, and what stops a run from going with it.
//! - `model_views`: What a run's screens say about its models: what each session ran, what took over from it and why, and what a step that failed starts on again.
//! - `session_links`: Which session goes on with the work of which, as the log says it.
//! - `live_models`: Another model for a run that already started, on a retry or a resume.
//! - `launches`: What a run's sessions launch with, for a server's own policy, and the providers a start asks for their models first.
//! - `reach`: The workflows a run reaches through its calls, the sessions their steps open and what each can launch with.
//! - `exec_loop`: Real run execution loop (confinement, proxy, workspace leasing, 4-phase delivery judgment, live provider sessions, fallback handover, and parallel task integration).
//! - `projection`: Pure event-log folding into [`yunta_protocol::views::RunView`], [`yunta_protocol::views::DecisionView`], stats, and receipt verification.
//! - `target`: Repository identity and write scope shared by preflight, launch and ingestion.
//! - `refusal`: How an issue that stops a launch refuses a request, with the issue's own code, message and fix.
//! - `launch_check`: What stops a provider launch, said before one starts by the launch value a session builds: the preflight, `config.check` and `provider.status` report its issues.
//! - `provider_probe`: `provider.probe`: how one provider would launch on this machine, what its managed settings impose, and the proof of each step, as one typed value.
//! - `trust`: The daemon's side of the one trust store: the CA bundle a launch or the daemon trusts, and the one constructor of the daemon's HTTP clients.
//! - `engine`: [`engine::Engine`] orchestrating runs, decisions, notes, forge sync, and recovery.

pub mod backup;
pub mod cluster;
pub mod engine;
pub mod environments;
pub mod exec_loop;
mod execution;
pub mod knowledge;
pub mod launch_check;
mod launches;
pub mod learning;
mod live_models;
pub mod merge_queue;
mod model_lists;
mod model_picks;
mod model_views;
pub mod notes;
pub mod packs;
pub mod projection;
pub mod provider_probe;
pub mod rag;
mod reach;
pub mod refusal;
mod session_links;
mod target;
pub mod tools;
pub mod trust;
pub mod workflows;
