//! A program a test writes and then runs.
//!
//! A file this process writes is open for writing here while it is written,
//! and so in every child another thread forks in that time, until the child
//! runs a program of its own. Linux refuses to run a file any process holds
//! open for writing (`Text file busy`), and the tests of one binary under
//! `cargo test` are threads of one process that start processes at any
//! moment, so a test that runs what it has just written fails now and then.
//! [`write()`] has `sh` write the file: no descriptor of it is ever open here.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// Writes `content` as the program at `path`, which its owner may read,
/// write and run, and everyone else may read and run.
pub fn write(path: &Path, content: &str) {
    let mut sh = Command::new("/bin/sh")
        .args(["-c", r#"cat > "$1" && chmod 755 "$1""#, "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap_or_else(|error| panic!("start sh to write `{}`: {error}", path.display()));
    // Dropped once written, so `cat` reads to its end.
    sh.stdin
        .take()
        .expect("sh's input, piped")
        .write_all(content.as_bytes())
        .unwrap_or_else(|error| panic!("hand sh `{}`: {error}", path.display()));
    let status = sh
        .wait()
        .unwrap_or_else(|error| panic!("wait for sh to write `{}`: {error}", path.display()));
    assert!(
        status.success(),
        "sh did not write `{}`: {status}",
        path.display()
    );
}
