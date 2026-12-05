//! Every test of `yunta-core`, built and linked as one binary. Each file
//! under `tests/` is a module here, so a test's name starts with its file's
//! name (`<file>::<test>`). Cargo's default, a binary per file, links the
//! crate and every dependency once for each file; `autotests = false` in
//! the crate's manifest turns it off.
//!
//! A new test file gets a `mod` line below. Cargo builds nothing else from
//! `tests/`, so a file without one never runs, and
//! `every_test_file_is_a_module_of_the_suite` fails until it has one.

mod ahead;
mod artifact_ledger;
mod artifacts;
mod capabilities;
mod change_code;
mod cli_search_path;
mod config;
mod diagnostic;
mod durable;
mod error;
mod events;
mod execution_environment;
mod expansion;
mod fence;
mod finding_answers;
mod finding_ledger;
mod id_source;
mod ids;
mod integration;
mod node_ledger;
mod node_scope;
mod one_pass;
mod optional_nodes;
mod pack;
mod persisted;
mod plan_specified;
mod port;
mod probe_missing;
mod process_group;
mod process_group_runs;
mod process_kill;
mod process_mark;
mod process_start;
mod process_stdio;
mod process_tail;
mod process_tree;
mod project_commands;
mod schema_json;
mod schema_shape;
mod shape;
mod shape_roundtrip;
mod signal;
mod spec_rules;
mod spec_specified;
mod strict_keys;
mod suspensions;
mod task_ledger;
mod tasks_rules;
mod template;
mod tool_action;
mod vocabulary;
mod workflow;
mod workflow_ranks;
mod workflow_request;
mod yaml;

/// Every file under `tests/` is a module of this binary.
#[test]
fn every_test_file_is_a_module_of_the_suite() {
    yunta_testkit_core::suite::assert_names_every_file(env!("CARGO_MANIFEST_DIR"));
}
