//! Verifies that every `yunta ...` CLI command shown in the shell blocks of the manual parses cleanly
//! through `clap`, and its `--note` addresses through `parse_note_address`. What follows the name of a
//! bridge is for its own program, which checks it in a test of its own.

#![cfg(unix)]
#![allow(clippy::unwrap_used)]

use clap::Parser;
use yunta::cli::{Cli, Command};
use yunta::commands::parse_note_address;
use yunta_testkit::manual;

#[test]
fn every_documented_yunta_cli_example_parses_with_clap() {
    let mut checked_commands = 0usize;
    let mut failures = Vec::new();
    let pages = manual::pages().unwrap();
    for shown in pages.iter().flat_map(manual::Page::commands) {
        checked_commands += 1;
        let place = &shown.place;
        let command = shown.words.join(" ");
        match Cli::try_parse_from(&shown.words) {
            Ok(parsed) => {
                let Some(Command::Decide(decide)) = parsed.command else {
                    continue;
                };
                let (pairs, _) = decide.notes.as_chunks::<2>();
                for [address, _body] in pairs {
                    if let Err(err) = parse_note_address(address) {
                        failures.push(format!(
                            "{place}: invalid `--note` address `{address}` in `{command}` -> {err}"
                        ));
                    }
                }
            }
            Err(err) => failures.push(format!("{place}: `{command}` -> {err}")),
        }
    }

    assert!(
        checked_commands >= 30,
        "expected at least 30 documented yunta commands, only found {checked_commands}"
    );
    assert!(
        failures.is_empty(),
        "documented CLI examples failed `clap` parsing:\n{}",
        failures.join("\n")
    );
}
