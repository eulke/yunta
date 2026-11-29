//! A terminal's end: a run whose own process ended while a process it started in the
//! terminal's session still holds the terminal open fails the test, rather than hang it.

use std::path::Path;

use super::{whole_characters, Terminal};
use crate::wait::WAIT_DEADLINE;

#[test]
#[should_panic(expected = "the terminal never closed")]
fn a_terminal_a_process_the_run_started_holds_open_fails_rather_than_hangs() {
    let dir = tempfile::tempdir().unwrap();
    let held_past_the_deadline = format!("sleep {} & exit 0", WAIT_DEADLINE.as_secs() + 5);
    let mut terminal = Terminal::open_with(
        Path::new("/bin/sh"),
        dir.path(),
        dir.path(),
        &["-c", &held_past_the_deadline],
        &[],
    );
    terminal.ended();
}

/// A test that waits on the screen reads it again and again, and the run it watches goes on
/// drawing meanwhile: a drawing far larger than a terminal's buffer, taken whole, stands on
/// the screen well inside the wait a test is given. A reading that kept what was drawn to
/// itself while it worked through it would hold back the thread that collects it, and the
/// run would stall behind the test waiting for it.
#[test]
fn a_run_goes_on_drawing_while_a_test_waits_on_its_screen() {
    let dir = tempfile::tempdir().unwrap();
    // What a run leaves above a prompt, which a reading of the screen works through each
    // time, and then the drawing.
    let a_large_drawing = "i=0; while [ $i -lt 3000 ]; do echo 'a row of the page a run leaves above its prompt, as wide as a terminal'; i=$((i+1)); done; \
                           printf '\\033[?2026h'; head -c 2000000 /dev/zero | tr '\\0' 'x'; \
                           printf '\\nthe end of it\\033[?2026l'";
    let terminal = Terminal::open_with(
        Path::new("/bin/sh"),
        dir.path(),
        dir.path(),
        &["-c", a_large_drawing],
        &[],
    );
    terminal.wait_on_screen("the end of it", "the drawing never stood whole");
}

/// A character the terminal sends across two reads is read as the character it is: the
/// bytes that end partway through one wait for the read that brings the rest.
#[test]
fn a_character_sent_across_two_reads_is_read_whole() {
    let mark = "▸".as_bytes();
    let mut pending = b"the desk ".to_vec();
    pending.extend_from_slice(&mark[..1]);
    assert_eq!(whole_characters(&mut pending), "the desk ");
    pending.extend_from_slice(&mark[1..]);
    pending.extend_from_slice(b" the change");
    assert_eq!(whole_characters(&mut pending), "▸ the change");
    assert!(pending.is_empty());
}
