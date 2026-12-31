//! Pure domain logic for Yunta: identifiers, documents, YAML parsing, expressions,
//! configuration layers, workflows, static checking, events, fold, and scheduling.
//!
//! This crate has zero async runtime or I/O dependencies and compiles cleanly
//! for `wasm32-unknown-unknown`.
//!
//! Its map:
//!
//! - `graph`: Workflow links for editor canvases.
//! - `mark`: The one sign of each state (`Mark`), and the tables that give it to every closed set of states (`marks!`).
//! - `breakdown`: What a total is made of (`Breakdown`), and a count with its noun (`counted`).
//! - `visits`: Each time the run entered a step, a task or a delivery check, why and how it ended (`Visits`), and what a screen says once it had to come back (`VisitsSign`).
//! - `code_folds`: What rests folded of a proof and of a change, and what each line of a plan's code is.
//! - `id`: Validated domain identifiers, sequence numbers, timestamps, durations, and byte sizes.
//! - `document`: Typed workflow documents (`tasks`, `spec`, `findings`, `questions`, `recommendation`, `text`), `Part`, `Passage`, `split_lines`, pack manifests, lock files, and receipts.
//! - `yaml`: Span-preserving YAML loader over `saphyr-parser` with strict unknown-key rejection.
//! - `bridges`: What a bridge says of itself (`BridgeDescription`), the only thing Yunta knows of one.
//! - `cluster`: Active-Passive leader lease, Weighted Fair Queuing, worker fencing, checkpoints, K8s environments, and deployment status.
//! - `initiative`: Multi-repository initiative DAG model, static checking, transitive skip propagation, and abort compensation.
//! - `expr`: Closed typed expression lexer, parser, static type checker, evaluator, and three-valued `fits`.
//! - `config`: Layered configuration parser and ceiling-preserving resolver.
//! - `session_model`: The model of one session as its CLI tells it: its own, a stand-in, and why (`SessionModel`).
//! - `settings`: Field controls, inherited values and edits to a single configuration layer.
//! - `launch`: How a provider CLI launches on this machine (`CliHome`, `CredentialSource`, `SessionLaunch`) and why it cannot (`ProviderIssue`).
//! - `edit`: Span-preserving structural YAML edit operations (`WorkflowEdit`) keeping comments and formatting intact.
//! - `environment`: Ephemeral environment manifest validation, egress-blocked Compose YAML generation, and forwarder env vars.
//! - `flakiness`: JUnit XML (`$YUNTA_REPORT`) parser and deterministic flakiness diagnosis with vacuous-subset rejection.
//! - `ingestion`: Normalized work-item envelopes, server routing rules, Ed25519 pack signature verification, untrusted-input policy modes, and gradual adoption levels.
//! - `knowledge`: Federated knowledge source merging, anti-hijack rules, frontmatter parsing, RBAC filtering, and deterministic byte-budget compilation.
//! - `learning`: Continuous learning signals, deterministic pre-clustering, Draft PR proposals, and anti-weakening guards.
//! - `limit_keys`: The keys a file writes a limit of cost or tokens with (`LimitKeys`), the one reader of their amounts, and the keys that have another name.
//! - `meter`: What was used of a limit as every screen shows it: its words, its bar and how close it is (`Meter`).
//! - `merge_queue`: PR-only merge queue state model, protected-branch direct-push guard, repair re-approval checks, and polling backoff.
//! - `metrics`: Zero-phone-home four-quadrant organization metrics and shared flaky test quarantine rules.
//! - `model`: What a provider offers (`Model`, grouped into families by `models`), what an agent profile's configuration says (`ModelRule`), what a run fixes (`ExactModel`, `RunModels`) and what a person picks for one run (`ModelPick`).
//! - `naming`: Configurable `${...}` workspace branch and worktree naming with 7-step git ref normalization and collision fallbacks.
//! - `network`: What a step may reach ([`network::NetworkSpec`]): its hosts, and this machine's own ports.
//! - `network_address`: Reach classification of IP addresses and loopback host names (global, private, loopback, cloud metadata, forbidden).
//! - `organizations`: Persistent organizations, teams, subject validation, and project ownership invariants.
//! - `outline`: What a run does as a person reads it: one sentence, the stops of its route and the decisions a person can settle before it starts.
//! - `outside_plan`: What a step does with a file its plan does not name (`OutsidePlan`), who said so (`InForce`) and what that gives for a file (`Leeway`).
//! - `path_pattern`: Places of the tree written as patterns (`PathPattern`) and which files are in one.
//! - `plan`: What an agent proposes to do (`PlanDocument`), what is wrong with it (`check`), when its steps happen (`schedule`), what building it takes by what earlier runs took (`forecast`), what moved between two rounds (`rounds`), which tests from before the run it changes (`existing_tests`), what the work did beside it (`difference`) and how a person reads it on every screen (`telling` words the `card`).
//! - `policy`: Organization policy ceilings, ceiling-monotonic clamping, and Ed25519 signed policy bundles.
//! - `prices`: What providers publish for each model (`PriceList`), what one request pays (`Price`) and who prices what a model used (`cost`).
//! - `project_limit`: What the organization lets a project use in a day or a month, once the project used it all (`ProjectLimit`).
//! - `protected`: The files that no wide scope opens: the rules of a run, and the settings that a person's tools run when they open a folder.
//! - `pull_request`: What a connector observes at a revision and which gate conditions it satisfies.
//! - `quota`: What is left of the plan a person has with a provider, by the windows its CLI names (`QuotaWindow`).
//! - `rag`: Federated `kind: rag` source configuration, anti-SSRF validation, deterministic replay keys, and chunk capping.
//! - `relay`: Who answers in a run: its sessions joined into conversations (`conversations`), and the model a person picked beside the one that answers (`Figure`).
//! - `routing`: Declarative workspace automation rules, pure routing matchers, workflow catalog views, and read-only diagnosis.
//! - `shape`: What keeps a JSON document from being the one its type reads, told all at once (`read`).
//! - `shell`: POSIX/bash shell AST analyzer (`brush-parser`) and precompiled command policy matcher (`globset::GlobSet`).
//! - `spend`: Dollars and tokens: what each model used and who prices it (`Spend`), and how much may be used (`SpendLimit`).
//! - `run_change`: Which files a run changed against the commit it started from, without their lines (`RunChange`).
//! - `test_files`: Which files of a tree are tests, by the places the project says or by the usual names (`is_test`).
//! - `workspaces`: Projects, members, rules and operations of a team, and the requests made to it.
//! - `workflow`: Workflow AST and parser for all six node kinds.
//! - `event`: Append-only event log envelope, closed event/public-event enums, typed failures, and JSON Schema registry.
//! - `check`: Static workflow checker (`CheckRule`), pack contents validator, and walk simulator.
//! - `drift`: What a person's configuration says now that differs from what a run froze, as `rebind` applies it (`agent_profile_change`), as a decision names the rest (`frozen_keys`), and the sentences a decision shows about it (`heading`, `kept`).
//! - `grant`: What a grant raises (`GrantScope`) and whether a run holds a limit for it to raise (`CapKind::limited`), how a person writes and reads an amount of a cap (`Notation`), what a cap decision proposes to grant (`GrantProposal`), and the words a cap stop, a grant offered outside a decision and a recorded grant read with.
//! - `fold`: Pure event-log reducer (`RunState`, `fold`) with explicit handling of every event variant.
//! - `resolution`: What the answer to a decision applied to its run, read back from the run's log (`applied`).
//! - `roles`: Which configured agent profile or workflow default a step's role selects.
//! - `scheduler`: Pure deterministic `next` scheduler and in-memory `run_pure_driver`.

pub mod breakdown;
pub mod bridges;
pub mod check;
#[cfg(feature = "full")]
pub mod cluster;
pub mod code_folds;
pub mod config;
pub mod document;
pub mod drift;
pub mod edit;
pub mod environment;
pub mod event;
pub mod expr;
#[cfg(feature = "full")]
pub mod flakiness;
pub mod fold;
pub mod grant;
pub mod graph;
pub mod id;
pub mod ingestion;
pub mod initiative;
pub mod knowledge;
pub mod launch;
pub mod learning;
pub mod limit_keys;
pub mod mark;
pub mod merge_queue;
pub mod meter;
pub mod metrics;
pub mod model;
pub mod naming;
pub mod network;
pub mod network_address;
pub mod organizations;
pub mod outline;
pub mod outside_plan;
pub mod path_pattern;
pub mod plan;
pub mod policy;
pub mod prices;
pub mod project_limit;
pub mod protected;
pub mod pull_request;
pub mod quota;
pub mod rag;
pub mod relay;
pub mod resolution;
pub mod roles;
pub mod routing;
pub mod run_change;
pub mod scheduler;
pub mod session_model;
pub mod settings;
#[cfg(feature = "full")]
pub mod shape;
#[cfg(feature = "full")]
pub mod shell;
pub mod spend;
pub mod test_files;
pub mod visits;
pub mod workflow;
pub mod workspaces;
pub mod yaml;
