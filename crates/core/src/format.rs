//! Formatter notes surfaced to an agent session between turns.
//!
//! [`FormatNote`] is the structured outcome of running a project formatter
//! on files written by a session, and its [`fmt::Display`] implementation
//! formats the exact message handed to the session on the next turn.

use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::CommandName;

/// Structured outcome of a formatter run on files touched by a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "note", rename_all = "snake_case")]
pub enum FormatNote {
    /// The formatter changed these files.
    Changed {
        run: CommandName,
        paths: Vec<PathBuf>,
    },
    /// The formatter exited with `exit_code`; `printed` holds the last
    /// lines it wrote, redacted.
    Failed {
        run: CommandName,
        exit_code: i32,
        printed: Vec<String>,
    },
    /// The formatter ran past its bound and was stopped after `after_ms`.
    TimedOut { run: CommandName, after_ms: u64 },
}

impl fmt::Display for FormatNote {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FormatNote::Changed { run, paths } => {
                let names = paths
                    .iter()
                    .map(|path| format!("`{}`", path.display()))
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(
                    f,
                    "yunta: `{run}` formatted {names} after your write; \
                     read it again before you edit it."
                )
            }
            FormatNote::Failed {
                run,
                exit_code,
                printed,
            } => write!(
                f,
                "yunta: `{run}` could not format what you wrote (exit {exit_code}):\n{}",
                printed.join("\n")
            ),
            FormatNote::TimedOut { run, after_ms } => write!(
                f,
                "yunta: `{run}` did not finish formatting what you wrote within {after_ms} ms, \
                 so it was stopped."
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_format_note_reads_as_the_session_is_told_it() {
        let run = CommandName::from_static("fmt");
        let changed = FormatNote::Changed {
            run: run.clone(),
            paths: vec![PathBuf::from("a.rs"), PathBuf::from("b.rs")],
        };
        assert_eq!(
            changed.to_string(),
            "yunta: `fmt` formatted `a.rs`, `b.rs` after your write; read it again before you edit it."
        );
        let failed = FormatNote::Failed {
            run: run.clone(),
            exit_code: 2,
            printed: vec!["bad line".to_string(), "worse line".to_string()],
        };
        assert_eq!(
            failed.to_string(),
            "yunta: `fmt` could not format what you wrote (exit 2):\nbad line\nworse line"
        );
        let timed_out = FormatNote::TimedOut {
            run,
            after_ms: 5_000,
        };
        assert_eq!(
            timed_out.to_string(),
            "yunta: `fmt` did not finish formatting what you wrote within 5000 ms, so it was stopped."
        );
    }
}
