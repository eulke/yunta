//! Every test of `yunta`, built and linked as one binary. Each file
//! under `tests/` is a module here, so a test's name starts with its file's
//! name (`<file>::<test>`). Cargo's default, a binary per file, links the
//! crate and every dependency once for each file; `autotests = false` in
//! the crate's manifest turns it off.
//!
//! A new test file gets a `mod` line below. Cargo builds nothing else from
//! `tests/`, so a file without one never runs, and
//! `every_test_file_is_a_module_of_the_suite` fails until it has one.

mod application;
mod check;
mod check_keys_cmd;
mod close_cmd;
mod command_output;
mod completions_cmd;
mod console_interaction;
mod context_files_cmd;
mod detected_cmd;
mod doc_claims;
mod docs_sync;
mod environment_cmd;
mod factory_packs_cmd;
mod factory_packs_structural;
mod forge_cmd;
mod gate_review_cmd;
mod gate_withheld_cmd;
mod gc_cmd;
mod gc_lock;
mod git_identity_cmd;
mod graph_cmd;
mod help_color;
mod host_suspension_cmd;
mod init_new_cmd;
mod integration;
mod interface;
mod live_motion;
mod mcp_flow;
mod no_engine_in_the_cli;
mod open_cmd;
mod pack_audit_cmd;
mod pack_ceiling_cmd;
mod pack_cmd;
mod pack_policy_cmd;
mod pack_provenance_cmd;
mod pack_requires_doctor_cmd;
mod pack_resolution_cmd;
mod pack_scope_cmd;
mod pack_transports_cmd;
mod parked_runs;
mod plan_desk;
mod plan_implies_cmd;
mod rail_cmd;
mod receipt_cmd;
mod run_checkouts;
mod run_flow;
mod run_inbox_cmd;
mod run_ref_cmd;
mod run_surface;
mod run_words;
mod runner_step_cmd;
mod schema_cmd;
mod session_ends;
mod stalled_runs;
mod stats_cmd;
mod status_cmd;
mod status_follow;
mod status_node_cmd;
mod status_nodes_cmd;
mod status_page_cmd;
mod surface_parity;
mod three_questions;
mod verification_effectiveness_cmd;
mod verify_cmd;

/// Every file under `tests/` is a module of this binary.
#[test]
fn every_test_file_is_a_module_of_the_suite() {
    yunta_testkit_core::suite::assert_names_every_file(env!("CARGO_MANIFEST_DIR"));
}
