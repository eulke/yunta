//! `cargo xtask smells [--check]`: the source and prose smell ratchet.
//!
//! Counts code, boundary, and prose patterns against `xtask/smells.baseline`
//! and fails on any rise (including against the merge base in git).

mod baseline;
mod boundaries;
mod corpus;
mod prose;
mod references;
mod shape;
mod thresholds;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::workspace_root;
use corpus::{crate_src_dirs, is_test_source, rs_files, Corpus};

pub(crate) use references::names_an_agent_doc;

/// Where the committed baseline lives, next to the `xtask` manifest.
fn baseline_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("smells.baseline")
}

/// Reads a corpus file; a file that cannot be read returns an error instead of
/// reading silently clean.
pub(super) fn read_corpus(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read `{}`: {error}", path.display()))
}

/// Measures every counter fresh from `root`.
pub(crate) fn measure(root: &Path) -> Result<BTreeMap<String, usize>, String> {
    let corpus = Corpus::of(root)?;
    let mut counts = BTreeMap::new();

    // Code and string smells over production code.
    let mut let_under = 0usize;
    let mut space_runs = 0usize;
    let mut paren_plurals = 0usize;
    let mut dashes = 0usize;
    let mut debug_fmt = 0usize;
    let mut sync_fs = 0usize;
    let mut numeric_consts = 0usize;

    for (path, text) in &corpus.prod {
        let is_testkit = path.to_string_lossy().contains("crates/testkit");
        let is_cli_cmd = path.to_string_lossy().contains("crates/cli/src/cli/");
        let_under += boundaries::discarded_results(text);
        sync_fs += shape::sync_fs_in_async(text);
        if !is_testkit {
            numeric_consts += thresholds::numeric_consts_without_reason(text);
        }
        for line in text.lines() {
            if shape::has_inner_space_run(line) {
                space_runs += 1;
            }
            if shape::has_parenthesized_plural(line) {
                paren_plurals += 1;
            }
            if !is_testkit && shape::has_debug_format(line) {
                debug_fmt += 1;
            }
            if shape::has_dash(line) || (is_cli_cmd && shape::has_doc_dash(line)) {
                dashes += 1;
            }
        }
    }

    counts.insert("let_underscore_in_prod".to_string(), let_under);
    counts.insert("space_runs_in_prod_strings".to_string(), space_runs);
    counts.insert(
        "parenthesized_plural_in_prod_strings".to_string(),
        paren_plurals,
    );
    counts.insert("dash_in_prod_strings".to_string(), dashes);
    counts.insert("debug_format_reaching_reader".to_string(), debug_fmt);
    counts.insert("sync_fs_in_async".to_string(), sync_fs);
    counts.insert("numeric_const_without_reason".to_string(), numeric_consts);

    // Architectural boundary smells.
    counts.insert(
        "command_new_outside_owner".to_string(),
        boundaries::command_new_outside_owner(root)?,
    );
    counts.insert(
        "bridge_tool_outside_bridge".to_string(),
        boundaries::bridge_tool_outside_bridge(root)?,
    );
    counts.insert(
        "http_client_outside_owner".to_string(),
        boundaries::http_client_outside_owner(root)?,
    );
    counts.insert(
        "home_lookup_outside_owner".to_string(),
        boundaries::home_lookup_outside_owner(root)?,
    );
    counts.insert(
        "ui_names_run_state".to_string(),
        boundaries::ui_names_run_state(root)?,
    );
    counts.insert(
        "surco_shadow_type".to_string(),
        boundaries::surco_shadow_type(root)?,
    );
    counts.insert(
        "sleep_in_tests".to_string(),
        boundaries::sleep_in_tests(root)?,
    );
    counts.insert(
        "real_home_in_tests".to_string(),
        boundaries::real_home_in_tests(root)?,
    );
    counts.insert(
        "wildcard_in_fold".to_string(),
        boundaries::wildcard_in_fold(root)?,
    );

    // Prose and documentation reference smells.
    counts.insert(
        "doc_reference".to_string(),
        references::count_doc_references(root)?,
    );
    counts.insert(
        "spanish_prose_lines".to_string(),
        prose::spanish_prose_lines(root)?,
    );
    counts.insert("tense_markers".to_string(), prose::tense_markers(root)?);
    counts.insert("version_words".to_string(), prose::version_words(root)?);

    // Sanity ensure every crate src dir is readable.
    for dir in crate_src_dirs(root) {
        for path in rs_files(&dir) {
            if !is_test_source(&path) {
                drop(read_corpus(&path)?);
            }
        }
    }

    Ok(counts)
}

/// `cargo xtask smells --check`: refuses any rise above the baseline or merge base.
pub fn check() -> Result<(), String> {
    let root = workspace_root()?;
    let current = measure(&root)?;
    let committed = baseline::read(&baseline_path())?;
    let mut failures = baseline::compare(&current, &committed, "xtask/smells.baseline");

    if let Some(merge_base) = baseline::read_merge_base(&root) {
        failures.extend(baseline::compare(
            &current,
            &merge_base,
            "merge-base baseline",
        ));
    }

    if !failures.is_empty() {
        return Err(format!(
            "smell counts rose:\n{}",
            failures
                .iter()
                .map(|line| format!("  {line}"))
                .collect::<Vec<_>>()
                .join("\n")
        ));
    }
    println!("smells: all {} counters hold", current.len());
    Ok(())
}

/// `cargo xtask smells`: lowers the baseline file to current counts, refusing any rise.
pub fn write() -> Result<(), String> {
    let root = workspace_root()?;
    let current = measure(&root)?;
    let path = baseline_path();
    let existing = baseline::read(&path).unwrap_or_default();
    let risen = baseline::compare(&current, &existing, "xtask/smells.baseline");
    if !risen.is_empty() {
        return Err(format!(
            "refusing to raise baseline; fix these rises first:\n{}",
            risen
                .iter()
                .map(|line| format!("  {line}"))
                .collect::<Vec<_>>()
                .join("\n")
        ));
    }
    baseline::write(&path, &current)?;
    println!("wrote {}", path.display());
    Ok(())
}
