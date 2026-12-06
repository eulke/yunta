//! Every test of `yunta-engine`, built and linked as one binary. Each file
//! under `tests/` is a module here, so a test's name starts with its file's
//! name (`<file>::<test>`). Cargo's default, a binary per file, links the
//! crate and every dependency once for each file; `autotests = false` in
//! the crate's manifest turns it off.
//!
//! `common` and `pool_world` are what several files share: a file reaches one
//! with `use crate::common;`.
//!
//! A new test file gets a `mod` line below. Cargo builds nothing else from
//! `tests/`, so a file without one never runs, and
//! `every_test_file_is_a_module_of_the_suite` fails until it has one.

mod acp_integration;
mod artifact_store;
mod artifacts;
mod artifacts_audit;
mod asking;
mod blackboard;
mod cancel;
mod catalog;
mod check;
mod check_commands;
mod check_pointer;
mod check_retry;
mod check_scope_expansion;
mod checkout_choice;
mod checkout_drift;
mod checkout_drift_smudge;
mod checkout_pool;
mod checkout_pool_shared;
mod claude_integration;
mod codex_integration;
mod commit_trailers;
mod commit_tree;
mod common;
mod context_files;
mod coverage_command;
mod criteria_extend_the_suite;
mod criteria_order;
mod degradation;
mod departure_accepted;
mod derived_scope;
mod deviation;
mod disk_room;
mod drift_attribution;
mod escalation;
mod events_export;
mod evidence_scope;
mod external_gate;
mod factory_packs;
mod failed_node_retry;
mod fence_breach;
mod finding_answers;
mod finding_proofs;
mod follow_build;
mod format_on_write;
mod found_tree;
mod gate_findings;
mod gate_review;
mod git;
mod held_guard;
mod host_suspension;
mod inputs;
mod left_tree;
mod live_prompt;
mod log_words;
mod manifest;
mod mcp_context;
mod mcp_skills;
mod measure_aside;
mod measure_beside_loop;
mod memo_across_wakes;
mod memo_turns;
mod modes;
mod multi_turn_session;
mod no_adapter_crate_in_engine;
mod no_sql_dependency;
mod node_scope;
mod observer;
mod optional_nodes;
mod optional_questions;
mod owed_scope;
mod pack_audit;
mod pack_permissions_ceiling;
mod pack_provenance;
mod pack_requires;
mod pack_stores;
mod parked_answers;
mod paths_deny;
mod paths_deny_shared_tree;
mod permissions;
mod persisted;
mod plan_answered;
mod pool_world;
mod pooled_bench;
mod process;
mod process_drain;
mod project_commands;
mod promote_knowledge;
mod promotion;
mod properties;
mod protected_give_back;
mod pull_request;
mod receipt;
mod red_output_kept;
mod reroute_gates;
mod reset_wait;
mod respecify;
mod resume_integrity;
mod resume_worktree;
mod retry_asks_again;
mod reverify;
mod reverify_run;
mod run;
mod run_abort;
mod run_checks;
mod run_concurrency;
mod run_context;
mod run_dir;
mod run_gates_limits;
mod run_guard;
mod run_questions;
mod run_questions_close;
mod run_scope;
mod run_sessions;
mod run_tool_refusal;
mod run_tools;
mod run_words;
mod runner;
mod schedule;
mod schedule_baseline;
mod scope;
mod scope_audit;
mod scope_expansion;
mod scope_run;
mod service_unreachable;
mod session_budget;
mod shapes_read;
mod shared_tree;
mod spans;
mod spec;
mod spec_denied;
mod spec_governs_gate;
mod stop_judgment;
mod submit;
mod suite_guard;
mod task_answers;
mod task_cycle;
mod tool_names;
mod tree_moved;
mod unpassable_repeat;
mod workflow_compose;
#[path = "worktree/main.rs"]
mod worktree;

/// Every file under `tests/` is a module of this binary.
#[test]
fn every_test_file_is_a_module_of_the_suite() {
    yunta_testkit_core::suite::assert_names_every_file(env!("CARGO_MANIFEST_DIR"));
}
