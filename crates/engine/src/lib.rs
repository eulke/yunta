//! Core workflow execution engine, notes subsystem, workflow CAS storage,
//! pack management, per-session run-tool socket server, and snapshot projections.
//!
//! Its map:
//!
//! - `answers`: What an answer to an agent's questions is kept as, and how it reads.
//! - `notes`: Passage validation, line extraction, four-row note routing, round diffs, and answer checks.
//! - `backup`: Compressed, checksummed backup creation and atomic offline restore.
//! - `workflows`: Project/person workflow discovery, SHA-256 revisions, CAS saving, checking, and graph building.
//! - `packs`: Pack installation, `packs.lock` management, auditing, removal, and scaffolding.
//! - `knowledge`: Local and Git federated knowledge registry, symlink/binary-safe scanner, mirror pinning, search, and line-range reads.
//! - `rag`: Control-Plane-only federated `kind: rag` broker with anti-SSRF validation, redaction, and crash-safe deterministic replay.
//! - `learning`: Automatic learning signal capture, bounded `learning-proposer` synthesis, real Git branch commits, and Draft PR opening.
//! - `merge_queue`: PR-only merge queue coordinator, `RejudgmentReceipt` persistence/verification, and guarded `merge_repair`.
//! - `changes`: What a run changed against its base, file by file, from git or from what a gate stored, and which of those files its log keeps.
//! - `cli_answers`: What the CLIs of this machine answer without a turn of a model, how one is asked and how long an answer serves.
//! - `cluster`: Active-Passive leader election and Kubernetes ephemeral environment controller.
//! - `environments`: Per-run ephemeral environment lifecycle, confined `seed_command`, and virgin delivery environments.
//! - `tools`: Per-session Unix-socket MCP run-tool server (`session-bridge` endpoint).
//! - `execution`: What each session of a request runs with, for a person to change before it starts, and recent quota refusals.
//! - `model_lists`: What the providers of a project offer, as this engine last heard it.
//! - `quotas`: What is left of each plan, as its CLI last said it, and who pays for the turns of a session.
//! - `model_picks`: What people pick for a run, read against its sessions and those lists, and what stops a run from going with it.
//! - `model_prices`: What the models of a project cost and who says so, for `provider.prices`.
//! - `model_views`: What a run's screens say about its models: what each session ran, what took over from it and why, and what a step that failed starts on again.
//! - `session_links`: Which session goes on with the work of which, as the log says it.
//! - `live_models`: Another model for a run that already started, on a retry or a resume.
//! - `launches`: What a run's sessions launch with, for a server's own policy, and the providers a start asks for their models first.
//! - `reach`: The workflows a run reaches through its calls, the sessions their steps open and what each can launch with.
//! - `exec_loop`: Real run execution loop (confinement, proxy, workspace leasing, 4-phase delivery judgment, live provider sessions, fallback handover, and parallel task integration).
//! - `projection`: Pure event-log folding into [`yunta_protocol::views::RunView`], [`yunta_protocol::views::DecisionView`], and receipt verification.
//! - `outside`: What one session may do with the files its plan does not name, for the tool it asks with and for its closing.
//! - `follow`: Where a run that follows an earlier one starts: the project's base, or the change that run leaves.
//! - `grants`: What people may add to a limit of a run: the amounts they are offered, whether one may be granted, and what it leaves.
//! - `limit_stops`: Which limits stopped the steps of a run, as its lists say it.
//! - `pull_request`: What became of a pull request after its run ended, by the forge's last word.
//! - `recent`: What the views of a run read again and again, kept in memory up to a size.
//! - `run_wake`: Tells whoever waits for a run that its log may hold something new, written here or by another daemon.
//! - `gap`: Named places between a read and the write that follows, where a test stands to have a race happen every time.
//! - `thread`: A run told from top to bottom, for `run.thread`: its rows, its words, and what is kept of them.
//! - `left_out`: What a run did not do as its plans say, for whoever decides on the change it made.
//! - `owed_tests`: What a review owes for the tests that were there before the run: an answer for each one that changed.
//! - `working_time`: How long a run has been at work, with the time it waited or was stopped left out, and what the times of a plan count from.
//! - `next_steps`: What a run goes on with after each answer to one of its gates.
//! - `tasks_at_work`: How the tasks of a plan go while a step builds it, for `thread` and `projection`.
//! - `target`: Repository identity and write scope shared by preflight, launch and ingestion.
//! - `refusal`: How an issue that stops a launch refuses a request, with the issue's own code, message and fix.
//! - `launch_check`: What stops a provider launch, said before one starts by the launch value a session builds: the preflight, `config.check` and `provider.status` report its issues.
//! - `provider_probe`: `provider.probe`: how one provider would launch on this machine, what its managed settings impose, and the proof of each step, as one typed value.
//! - `side_chat`: What a person asks about a run on the side, and what answers without touching it.
//! - `trust`: The daemon's side of the one trust store: the CA bundle a launch or the daemon trusts, and the one constructor of the daemon's HTTP clients.
//! - `past_usage`: What past runs used, added up for `run.stats` and side by side for `workflow.usage`.
//! - `prices`: The daemon's prices of models: the published list, how it stays fresh, and the copy it starts from.
//! - `turn_spend`: What a turn used, by model and price, from what its CLI says of it.
//! - `voice`: What agents say and do, joined into rows as a turn runs and read back in pages for `run.voice`.
//! - `engine`: [`engine::Engine`] orchestrating runs, decisions, notes, forge sync, and recovery.

mod answers;
pub mod backup;
mod changes;
mod cli_answers;
pub mod cluster;
pub mod engine;
pub mod environments;
pub mod exec_loop;
mod execution;
pub mod follow;
pub mod gap;
mod grants;
pub mod knowledge;
pub mod launch_check;
mod launches;
pub mod learning;
mod left_out;
pub mod limit_stops;
mod live_models;
pub mod merge_queue;
mod model_lists;
mod model_picks;
mod model_prices;
mod model_views;
mod next_steps;
pub mod notes;
pub mod outside;
mod owed_tests;
pub mod packs;
mod past_usage;
pub mod prices;
pub mod projection;
pub mod provider_probe;
mod pull_request;
mod quotas;
pub mod rag;
mod reach;
mod recent;
pub mod refusal;
mod run_wake;
mod session_links;
pub mod side_chat;
mod target;
mod tasks_at_work;
pub mod thread;
pub mod tools;
pub mod trust;
mod turn_spend;
mod voice;
pub mod workflows;
mod working_time;
