//! Unix PTY process lifecycle (`portable-pty`) and VT100 cell parser (`vt100`).
//!
//! Explicitly allowlisted for `portable_pty::CommandBuilder` inside
//! `crates/desktop/src/terminal/`. Spawns the user's shell inside the active
//! run's local worktree, feeds output into a 10,000-line scrollback `vt100::Parser`
//! on a dedicated reader thread, supports live resize and UTF-8/control input,
//! and cleanly kills/reaps the child process on `Drop`.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::JoinHandle;

use nix::sys::signal::{killpg, Signal};
use nix::unistd::{getpgrp, Pid};
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use tokio::sync::watch;

/// Scrollback history capacity in lines retained by the embedded VT100 terminal (`10,000`).
pub const TERMINAL_SCROLLBACK_LINES: usize = 10_000;

/// Default terminal width in character columns (`100`).
pub const DEFAULT_TERMINAL_COLS: u16 = 100;

/// Default terminal height in character rows (`14`).
pub const DEFAULT_TERMINAL_ROWS: u16 = 14;

/// Read buffer size in bytes per PTY read syscall (`4 KiB`).
const PTY_READ_BUF_BYTES: usize = 4096;

/// One styled cell snapshot extracted from the VT100 screen grid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyledCell {
    pub text: String,
    pub fg: CellColor,
    pub bg: CellColor,
    pub bold: bool,
    pub underline: bool,
    pub inverse: bool,
    pub is_wide: bool,
    pub is_wide_continuation: bool,
}

/// Platform-neutral terminal cell color decoded from `vt100::Color`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellColor {
    Default,
    Indexed(u8),
    Rgb(u8, u8, u8),
}

impl From<vt100::Color> for CellColor {
    fn from(value: vt100::Color) -> Self {
        match value {
            vt100::Color::Default => Self::Default,
            vt100::Color::Idx(i) => Self::Indexed(i),
            vt100::Color::Rgb(r, g, b) => Self::Rgb(r, g, b),
        }
    }
}

/// Immutable frame snapshot rendered by the GPUI terminal view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalSnapshot {
    pub rows: u16,
    pub cols: u16,
    pub lines: Vec<Vec<StyledCell>>,
    pub plain_lines: Vec<String>,
    pub cursor: (u16, u16),
    pub hide_cursor: bool,
    pub scrollback_offset: usize,
    pub exited: bool,
    pub cwd: PathBuf,
    pub shell_label: String,
}

/// Plain-English failure from allocating or starting a local Unix PTY session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtySpawnError {
    pub problem: String,
    pub fix: String,
}

impl PtySpawnError {
    /// Formats `problem` and `fix` on a single line.
    #[must_use]
    pub fn inline_text(&self) -> String {
        format!("{} {}", self.problem, self.fix)
    }
}

impl std::fmt::Display for PtySpawnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.problem, self.fix)
    }
}

impl std::error::Error for PtySpawnError {}

/// Live Unix PTY session bound to a local worktree directory.
pub struct UnixPtySession {
    cwd: PathBuf,
    shell_label: String,
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    writer: Mutex<Option<Box<dyn Write + Send>>>,
    child: Mutex<Box<dyn Child + Send + Sync>>,
    child_pgid: Option<i32>,
    parser: Arc<Mutex<vt100::Parser>>,
    exited: Arc<AtomicBool>,
    updates_rx: watch::Receiver<u64>,
    reader_thread: Option<JoinHandle<()>>,
}

/// Returns login-shell arguments (`["-l"]`) for recognized interactive Unix shells.
#[must_use]
pub fn login_shell_args(shell: &str) -> &'static [&'static str] {
    let basename = Path::new(shell)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(shell);
    if matches!(
        basename,
        "zsh" | "bash" | "fish" | "sh" | "dash" | "ksh" | "tcsh" | "csh"
    ) {
        &["-l"]
    } else {
        &[]
    }
}

/// Builds a Finder/Dock-safe `PATH` by preserving existing entries first and appending
/// standard user and package-manager bin directories if absent.
#[must_use]
pub fn enriched_pty_path(current: Option<&str>, home: Option<&Path>) -> String {
    let mut entries: Vec<String> = current
        .unwrap_or("")
        .split(':')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    let mut extras: Vec<String> = Vec::new();
    if let Some(h) = home {
        extras.push(h.join(".local/bin").to_string_lossy().into_owned());
        extras.push(h.join(".cargo/bin").to_string_lossy().into_owned());
    }
    extras.extend(
        [
            "/opt/homebrew/bin",
            "/opt/homebrew/sbin",
            "/usr/local/bin",
            "/usr/bin",
            "/bin",
            "/usr/sbin",
            "/sbin",
        ]
        .into_iter()
        .map(str::to_string),
    );
    for dir in extras {
        if !entries.iter().any(|e| e == &dir) {
            entries.push(dir);
        }
    }
    entries.join(":")
}

fn is_utf8_locale(val: &str) -> bool {
    let upper = val.trim().to_ascii_uppercase();
    upper.contains("UTF-8") || upper.contains("UTF8")
}

/// Computes `(lang_override, lc_ctype_override, lc_all_override)` so the PTY always runs
/// under a UTF-8 character locale even when launched with `LC_ALL=C` or unset `LANG`.
#[must_use]
pub fn normalize_utf8_locale_env(
    lang: Option<&str>,
    lc_ctype: Option<&str>,
    lc_all: Option<&str>,
) -> (
    Option<&'static str>,
    Option<&'static str>,
    Option<&'static str>,
) {
    let lc_all_non_utf8 = lc_all
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|s| !is_utf8_locale(s));
    let lc_all_utf8 = lc_all.is_some_and(is_utf8_locale);
    let lang_utf8 = lang.is_some_and(is_utf8_locale);
    let lc_ctype_utf8 = lc_ctype.is_some_and(is_utf8_locale);

    let set_lc_all = if lc_all_non_utf8 {
        Some("en_US.UTF-8")
    } else {
        None
    };
    let set_lang = if !lang_utf8 {
        Some("en_US.UTF-8")
    } else {
        None
    };
    let set_lc_ctype = if !lc_all_utf8 && !lc_ctype_utf8 {
        Some("en_US.UTF-8")
    } else {
        None
    };
    (set_lang, set_lc_ctype, set_lc_all)
}

impl UnixPtySession {
    /// Spawns the user's `$SHELL` (falling back to `/bin/sh`) as a login shell (`-l`)
    /// inside `cwd` at `(rows, cols)` with UTF-8 locale and enriched `PATH`.
    pub fn spawn(cwd: &Path, rows: u16, cols: u16) -> Result<Self, PtySpawnError> {
        let shell = std::env::var("SHELL")
            .ok()
            .filter(|s| !s.trim().is_empty() && Path::new(s).exists())
            .unwrap_or_else(|| "/bin/sh".to_string());
        let args = login_shell_args(&shell);
        Self::spawn_program(&shell, args, cwd, rows, cols)
    }

    /// Spawns an explicit `program` with `args` inside `cwd` attached to a real Unix PTY.
    pub fn spawn_program(
        program: &str,
        args: &[&str],
        cwd: &Path,
        rows: u16,
        cols: u16,
    ) -> Result<Self, PtySpawnError> {
        if !cwd.is_dir() {
            return Err(PtySpawnError {
                problem: "The local worktree directory is unavailable.".to_string(),
                fix: "Select an existing local project or open the file inspector instead."
                    .to_string(),
            });
        }
        let rows = rows.max(2);
        let cols = cols.max(10);
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|err| {
                eprintln!("yunta-desktop: failed to allocate local PTY: {err}");
                PtySpawnError {
                    problem: "Could not allocate a local terminal session.".to_string(),
                    fix: "Close unused terminal sessions or use the file inspector instead."
                        .to_string(),
                }
            })?;

        let mut cmd = CommandBuilder::new(program);
        for arg in args {
            cmd.arg(arg);
        }
        cmd.cwd(cwd);
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        let cur_lang = std::env::var("LANG").ok();
        let cur_lc_ctype = std::env::var("LC_CTYPE").ok();
        let cur_lc_all = std::env::var("LC_ALL").ok();
        let (set_lang, set_lc_ctype, set_lc_all) = normalize_utf8_locale_env(
            cur_lang.as_deref(),
            cur_lc_ctype.as_deref(),
            cur_lc_all.as_deref(),
        );
        if let Some(v) = set_lang {
            cmd.env("LANG", v);
        }
        if let Some(v) = set_lc_ctype {
            cmd.env("LC_CTYPE", v);
        }
        if let Some(v) = set_lc_all {
            cmd.env("LC_ALL", v);
        }
        let cur_path = std::env::var("PATH").ok();
        let home_dir = std::env::var_os("HOME").map(PathBuf::from);
        cmd.env(
            "PATH",
            enriched_pty_path(cur_path.as_deref(), home_dir.as_deref()),
        );

        let mut child = pair.slave.spawn_command(cmd).map_err(|err| {
            eprintln!("yunta-desktop: failed to spawn `{program}` in PTY: {err}");
            PtySpawnError {
                problem: format!("Could not start `{program}` in the terminal."),
                fix: "Check that the shell or editor is installed, then retry or open the file inspector."
                    .to_string(),
            }
        })?;
        drop(pair.slave);

        let child_pgid = pair
            .master
            .process_group_leader()
            .filter(|&pgid| pgid > 0)
            .or_else(|| child.process_id().and_then(|p| i32::try_from(p).ok()));

        let cleanup_child = |c: &mut Box<dyn portable_pty::Child + Send + Sync>| {
            signal_child_group(child_pgid, Signal::SIGKILL);
            // best-effort: ensure spawned child is terminated and reaped on setup failure.
            let _ = c.kill();
            // best-effort: reap exited child to prevent zombies.
            let _ = c.wait();
        };

        let mut reader = match pair.master.try_clone_reader() {
            Ok(r) => r,
            Err(err) => {
                eprintln!("yunta-desktop: failed to clone PTY reader: {err}");
                cleanup_child(&mut child);
                return Err(PtySpawnError {
                    problem: "Could not attach output to the terminal session.".to_string(),
                    fix: "Retry opening the terminal or use the file inspector instead."
                        .to_string(),
                });
            }
        };
        let writer = match pair.master.take_writer() {
            Ok(w) => w,
            Err(err) => {
                eprintln!("yunta-desktop: failed to take PTY writer: {err}");
                cleanup_child(&mut child);
                return Err(PtySpawnError {
                    problem: "Could not attach input to the terminal session.".to_string(),
                    fix: "Retry opening the terminal or use the file inspector instead."
                        .to_string(),
                });
            }
        };

        let parser = Arc::new(Mutex::new(vt100::Parser::new(
            rows,
            cols,
            TERMINAL_SCROLLBACK_LINES,
        )));
        let exited = Arc::new(AtomicBool::new(false));
        let (updates_tx, updates_rx) = watch::channel(0u64);

        // Reader thread holds only a `Weak` reference so `vt100::Parser` scrollback memory
        // frees immediately on `UnixPtySession::drop` even if EOF lags behind teardown.
        let parser_bg: Weak<Mutex<vt100::Parser>> = Arc::downgrade(&parser);
        let exited_bg = Arc::clone(&exited);
        let reader_thread = match std::thread::Builder::new()
            .name("yunta-pty-reader".to_string())
            .spawn(move || {
                let mut buf = [0u8; PTY_READ_BUF_BYTES];
                let mut seq = 0u64;
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) | Err(_) => {
                            exited_bg.store(true, Ordering::Release);
                            seq = seq.saturating_add(1);
                            // best-effort: UI receiver may already have dropped.
                            let _ = updates_tx.send(seq);
                            break;
                        }
                        Ok(n) => {
                            let Some(parser_arc) = parser_bg.upgrade() else {
                                exited_bg.store(true, Ordering::Release);
                                break;
                            };
                            if let Some(chunk) = buf.get(..n) {
                                if let Ok(mut p) = parser_arc.lock() {
                                    p.process(chunk);
                                }
                            }
                            seq = seq.saturating_add(1);
                            // best-effort: UI receiver may already have dropped.
                            let _ = updates_tx.send(seq);
                        }
                    }
                }
            }) {
            Ok(handle) => handle,
            Err(err) => {
                eprintln!("yunta-desktop: failed to spawn PTY reader thread: {err}");
                cleanup_child(&mut child);
                return Err(PtySpawnError {
                    problem: "Could not start the terminal output reader.".to_string(),
                    fix: "Retry opening the terminal or use the file inspector instead."
                        .to_string(),
                });
            }
        };

        let shell_label = Path::new(program)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(program)
            .to_string();

        Ok(Self {
            cwd: cwd.to_path_buf(),
            shell_label,
            master: Mutex::new(Some(pair.master)),
            writer: Mutex::new(Some(writer)),
            child: Mutex::new(child),
            child_pgid,
            parser,
            exited,
            updates_rx,
            reader_thread: Some(reader_thread),
        })
    }

    /// Returns a watch receiver notified whenever new PTY bytes are parsed.
    #[must_use]
    pub fn subscribe_updates(&self) -> watch::Receiver<u64> {
        self.updates_rx.clone()
    }

    /// Returns the working directory bound to this PTY session.
    #[must_use]
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// Returns the short shell name (for example `"zsh"` or `"sh"`).
    #[must_use]
    pub fn shell_label(&self) -> &str {
        &self.shell_label
    }

    /// Writes raw keyboard or pasted bytes directly into the PTY master.
    pub fn write_bytes(&self, bytes: &[u8]) -> Result<(), String> {
        if bytes.is_empty() {
            return Ok(());
        }
        let mut guard = self.writer.lock().map_err(|err| {
            eprintln!("yunta-desktop: PTY writer mutex failed: {err}");
            "Terminal input is unavailable. Reopen the terminal to continue.".to_string()
        })?;
        let Some(writer) = guard.as_mut() else {
            return Err("The terminal session is closed.".to_string());
        };
        writer.write_all(bytes).map_err(|err| {
            eprintln!("yunta-desktop: PTY write failed: {err}");
            "Could not write to the terminal session. Check whether it exited.".to_string()
        })?;
        writer.flush().map_err(|err| {
            eprintln!("yunta-desktop: PTY flush failed: {err}");
            "Could not flush output to the terminal session.".to_string()
        })?;
        Ok(())
    }

    /// Propagates a pane resize cleanly to both the kernel PTY and the VT100 grid.
    pub fn resize(&self, rows: u16, cols: u16) -> Result<(), String> {
        let rows = rows.max(2);
        let cols = cols.max(10);
        if let Ok(guard) = self.master.lock() {
            if let Some(master) = guard.as_ref() {
                master
                    .resize(PtySize {
                        rows,
                        cols,
                        pixel_width: 0,
                        pixel_height: 0,
                    })
                    .map_err(|err| {
                        eprintln!("yunta-desktop: PTY resize failed: {err}");
                        "Could not resize the terminal session.".to_string()
                    })?;
            }
        }
        if let Ok(mut parser) = self.parser.lock() {
            parser.screen_mut().set_size(rows, cols);
        }
        Ok(())
    }

    /// Adjusts the scrollback viewport offset (`0` = live bottom) and returns the actual
    /// clamped offset retained by the VT100 scrollback buffer.
    #[must_use]
    pub fn set_scrollback(&self, offset: usize) -> usize {
        if let Ok(mut parser) = self.parser.lock() {
            parser.screen_mut().set_scrollback(offset);
            return parser.screen().scrollback();
        }
        0
    }

    /// Captures the visible screen text for copy-to-clipboard and testing.
    #[must_use]
    pub fn contents(&self) -> String {
        self.parser
            .lock()
            .map(|p| p.screen().contents())
            .unwrap_or_default()
    }

    /// Returns `true` after the PTY reader observes EOF.
    #[must_use]
    pub fn has_exited(&self) -> bool {
        self.exited.load(Ordering::Acquire)
    }

    /// Takes a complete styled cell snapshot of the active viewport.
    #[must_use]
    pub fn snapshot(&self) -> TerminalSnapshot {
        let exited = self.has_exited();
        let Ok(parser) = self.parser.lock() else {
            return TerminalSnapshot {
                rows: DEFAULT_TERMINAL_ROWS,
                cols: DEFAULT_TERMINAL_COLS,
                lines: Vec::new(),
                plain_lines: Vec::new(),
                cursor: (0, 0),
                hide_cursor: true,
                scrollback_offset: 0,
                exited,
                cwd: self.cwd.clone(),
                shell_label: self.shell_label.clone(),
            };
        };
        let screen = parser.screen();
        let (rows, cols) = screen.size();
        let mut lines = Vec::with_capacity(usize::from(rows));
        let mut plain_lines = Vec::with_capacity(usize::from(rows));
        for r in 0..rows {
            let mut row_cells = Vec::with_capacity(usize::from(cols));
            let mut plain = String::with_capacity(usize::from(cols));
            for c in 0..cols {
                if let Some(cell) = screen.cell(r, c) {
                    let is_wide = cell.is_wide();
                    let is_wide_continuation = cell.is_wide_continuation();
                    let text = if is_wide_continuation {
                        String::new()
                    } else if cell.has_contents() {
                        cell.contents().to_string()
                    } else {
                        " ".to_string()
                    };
                    if !is_wide_continuation {
                        plain.push_str(&text);
                    }
                    row_cells.push(StyledCell {
                        text,
                        fg: CellColor::from(cell.fgcolor()),
                        bg: CellColor::from(cell.bgcolor()),
                        bold: cell.bold(),
                        underline: cell.underline(),
                        inverse: cell.inverse(),
                        is_wide,
                        is_wide_continuation,
                    });
                }
            }
            plain_lines.push(plain.trim_end().to_string());
            lines.push(row_cells);
        }

        TerminalSnapshot {
            rows,
            cols,
            lines,
            plain_lines,
            cursor: screen.cursor_position(),
            hide_cursor: screen.hide_cursor(),
            scrollback_offset: screen.scrollback(),
            exited,
            cwd: self.cwd.clone(),
            shell_label: self.shell_label.clone(),
        }
    }
}

fn signal_child_group(pgid: Option<i32>, sig: Signal) {
    let Some(raw) = pgid.filter(|&p| p > 1) else {
        return;
    };
    let current = getpgrp().as_raw();
    if raw == current {
        return;
    }
    // best-effort: process group may already have exited.
    let _ = killpg(Pid::from_raw(raw), sig);
}

impl Drop for UnixPtySession {
    fn drop(&mut self) {
        // Capture current foreground process group leader before dropping master,
        // so foreground jobs started inside the shell are also signaled cleanly.
        let active_fg_pgid = self
            .master
            .lock()
            .ok()
            .and_then(|g| g.as_ref().and_then(|m| m.process_group_leader()))
            .filter(|&p| p > 1 && Some(p) != self.child_pgid);

        // Release our master + writer handles before signaling child process groups
        // (the reader thread holds a cloned master fd until EOF or process exit).
        if let Ok(mut w) = self.writer.lock() {
            *w = None;
        }
        if let Ok(mut m) = self.master.lock() {
            *m = None;
        }

        // Terminate the entire PTY process group (and distinct active foreground pgrp)
        // before reaping the child so pgids cannot be reused prior to SIGKILL.
        let pgids = [self.child_pgid, active_fg_pgid];
        for pgid in pgids {
            signal_child_group(pgid, Signal::SIGHUP);
            signal_child_group(pgid, Signal::SIGTERM);
        }
        if let Ok(mut child) = self.child.lock() {
            for pgid in pgids {
                signal_child_group(pgid, Signal::SIGKILL);
            }
            // best-effort: child may already have exited cleanly.
            let _ = child.kill();
            // best-effort: reap child to prevent zombies.
            let _ = child.wait();
        }
        // Drop the reader join handle without blocking UI teardown; reader holds only a
        // `Weak` reference so `vt100::Parser` scrollback frees immediately when `self.parser` drops.
        if let Some(handle) = self.reader_thread.take() {
            drop(handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn unix_pty_drop_terminates_background_grandchild_and_releases_parser() {
        let dir = tempfile::TempDir::new().expect("temp worktree");
        let canonical = std::fs::canonicalize(dir.path()).expect("canonical dir");
        let session = UnixPtySession::spawn_program(
            "/bin/sh",
            &["-c", "sleep 60 & echo GPID=$!; wait"],
            &canonical,
            12,
            80,
        )
        .expect("spawn grandchild script in PTY");
        let weak_parser = Arc::downgrade(&session.parser);
        let mut updates = session.subscribe_updates();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("tokio rt");
        let gpid: i32 = rt
            .block_on(async {
                let deadline = Instant::now() + Duration::from_secs(5);
                while Instant::now() < deadline {
                    let text = session.contents();
                    if let Some((_, rest)) = text.split_once("GPID=") {
                        let digits: String =
                            rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                        if let Ok(pid) = digits.parse::<i32>() {
                            if pid > 0 {
                                return Some(pid);
                            }
                        }
                    }
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    let _ = tokio::time::timeout(
                        remaining.min(Duration::from_millis(50)),
                        updates.changed(),
                    )
                    .await;
                }
                None
            })
            .expect("capture grandchild pid from PTY output");

        assert!(
            weak_parser.upgrade().is_some(),
            "parser must remain alive while UnixPtySession lives"
        );

        drop(session);

        assert!(
            weak_parser.upgrade().is_none(),
            "vt100::Parser scrollback buffer must release immediately when UnixPtySession drops"
        );

        // Confirm the backgrounded grandchild received SIGKILL and exited (no orphan).
        let gone = rt.block_on(async {
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut tick = tokio::time::interval(Duration::from_millis(20));
            while Instant::now() < deadline {
                if nix::sys::signal::kill(Pid::from_raw(gpid), None).is_err() {
                    return true;
                }
                tick.tick().await;
            }
            false
        });
        assert!(
            gone,
            "background grandchild pid {gpid} must not survive UnixPtySession::drop"
        );
    }

    #[test]
    fn unix_pty_runs_pwd_resizes_and_tears_down_cleanly() {
        let dir = tempfile::TempDir::new().expect("temp worktree");
        let canonical = std::fs::canonicalize(dir.path()).expect("canonical dir");
        let session = UnixPtySession::spawn_program("/bin/sh", &[], &canonical, 16, 80)
            .expect("spawn /bin/sh in PTY");
        let mut updates = session.subscribe_updates();

        session.resize(20, 100).expect("resize PTY");
        let snap_after_resize = session.snapshot();
        assert_eq!(snap_after_resize.rows, 20);
        assert_eq!(snap_after_resize.cols, 100);

        session
            .write_bytes(b"pwd && echo YUNTA_PTY_OK\n")
            .expect("write commands");

        let expected_leaf = canonical
            .file_name()
            .and_then(|n| n.to_str())
            .expect("dir leaf");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("tokio rt");
        let found = rt.block_on(async {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                let text = session.contents();
                if text.contains("YUNTA_PTY_OK") && text.contains(expected_leaf) {
                    return true;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                let wait = remaining.min(Duration::from_millis(100));
                if tokio::time::timeout(wait, updates.changed()).await.is_err() {
                    continue;
                }
            }
            false
        });
        assert!(
            found,
            "PTY must output worktree pwd and marker, got:\n{}",
            session.contents()
        );
        drop(session);
    }

    #[test]
    fn login_shell_path_enrichment_wide_cjk_and_scrollback_clamping_hold() {
        assert_eq!(login_shell_args("/bin/zsh"), &["-l"]);
        assert_eq!(login_shell_args("/bin/sh"), &["-l"]);
        assert_eq!(login_shell_args("/usr/local/bin/nu"), &[] as &[&str]);
        assert_eq!(
            normalize_utf8_locale_env(Some("en_US.UTF-8"), None, Some("C")),
            (None, Some("en_US.UTF-8"), Some("en_US.UTF-8"))
        );
        assert_eq!(
            normalize_utf8_locale_env(Some("en_US.UTF-8"), Some("en_US.UTF-8"), None),
            (None, None, None)
        );
        assert_eq!(
            normalize_utf8_locale_env(Some("en_US.ISO8859-1"), None, None),
            (Some("en_US.UTF-8"), Some("en_US.UTF-8"), None)
        );

        let enriched = enriched_pty_path(Some("/custom/bin"), Some(Path::new("/Users/tester")));
        assert!(enriched.starts_with("/custom/bin"));
        assert!(enriched.contains("/Users/tester/.cargo/bin"));
        assert!(enriched.contains("/usr/local/bin"));

        let dir = tempfile::TempDir::new().expect("temp dir");
        let canonical = std::fs::canonicalize(dir.path()).expect("canonical dir");
        let session = UnixPtySession::spawn_program(
            "/bin/sh",
            &["-c", "printf 'A漢字B\\n'"],
            &canonical,
            12,
            40,
        )
        .expect("spawn cjk printer");
        let mut updates = session.subscribe_updates();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("tokio rt");
        let seen = rt.block_on(async {
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if session.contents().contains("A漢字B") {
                    return true;
                }
                if tokio::time::timeout(Duration::from_millis(50), updates.changed())
                    .await
                    .is_err()
                {
                    continue;
                }
            }
            false
        });
        assert!(
            seen,
            "expected wide CJK output, got: {}",
            session.contents()
        );
        let snap = session.snapshot();
        let row = snap.lines.first().expect("first row");
        assert!(row.iter().any(|c| c.is_wide && c.text == "漢"));
        assert!(row
            .iter()
            .any(|c| c.is_wide_continuation && c.text.is_empty()));
        assert_eq!(snap.plain_lines.first().map(String::as_str), Some("A漢字B"));

        // Requesting scrollback far beyond buffer depth returns the clamped depth.
        let clamped = session.set_scrollback(99_999);
        assert_eq!(clamped, 0);
        drop(session);
    }

    #[test]
    fn pty_io_and_poisoned_mutex_errors_hide_internal_diagnostics() {
        struct FailingWriter {
            fail_on_flush: bool,
        }

        impl Write for FailingWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                if self.fail_on_flush {
                    Ok(buf.len())
                } else {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "write failed (os error 32)",
                    ))
                }
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "flush failed (os error 32)",
                ))
            }
        }

        let dir = tempfile::TempDir::new().expect("temp dir");
        let canonical = std::fs::canonicalize(dir.path()).expect("canonical dir");
        let session = std::sync::Arc::new(
            UnixPtySession::spawn_program("/bin/sh", &["-c", "sleep 2"], &canonical, 12, 40)
                .expect("spawn pty"),
        );

        {
            let mut guard = session.writer.lock().expect("writer lock");
            *guard = Some(Box::new(FailingWriter {
                fail_on_flush: false,
            }));
        }
        let write_err = session
            .write_bytes(b"ls\n")
            .expect_err("write failure must return Err");
        assert!(!write_err.contains("os error") && !write_err.contains("PTY write failed:"));

        {
            let mut guard = session.writer.lock().expect("writer lock");
            *guard = Some(Box::new(FailingWriter {
                fail_on_flush: true,
            }));
        }
        let flush_err = session
            .write_bytes(b"ls\n")
            .expect_err("flush failure must return Err");
        assert!(!flush_err.contains("os error") && !flush_err.contains("PTY flush failed:"));

        let poison_target = std::sync::Arc::clone(&session);
        let joined = std::thread::spawn(move || {
            let _held = poison_target.writer.lock().expect("lock before panic");
            panic!("intentional mutex poison for test");
        })
        .join();
        assert!(joined.is_err());

        let poison_err = session
            .write_bytes(b"ls\n")
            .expect_err("poisoned writer lock must return Err");
        assert!(!poison_err.contains("lock poisoned"));
    }
}
