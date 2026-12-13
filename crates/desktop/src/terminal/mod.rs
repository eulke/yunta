//! Embedded worktree PTY terminal dock (`Ctrl+\``).
//!
//! On Unix (`cfg(unix)`) with a local worktree, spawns the user's `$SHELL` via
//! `portable-pty` inside the active run's git worktree and parses terminal output
//! through `vt100` into GPUI-rendered styled cells mapped to `surco_tokens::Theme`.
//! On remote server connections or Windows (`cfg(not(unix))`), renders a calm
//! read-only worktree fallback with a one-click button to inspect files in-window
//! and spawns zero local processes.

#[cfg(unix)]
pub mod pty_unix;
pub mod view;

pub use view::TerminalPane;
