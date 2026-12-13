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
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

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

/// Live Unix PTY session bound to a local worktree directory.
pub struct UnixPtySession {
    cwd: PathBuf,
    shell_label: String,
    master: Mutex<Box<dyn MasterPty + Send>>,
    writer: Mutex<Box<dyn Write + Send>>,
    child: Mutex<Box<dyn Child + Send + Sync>>,
    parser: Arc<Mutex<vt100::Parser>>,
    exited: Arc<AtomicBool>,
    updates_rx: watch::Receiver<u64>,
    reader_thread: Option<JoinHandle<()>>,
}

impl UnixPtySession {
    /// Spawns the user's `$SHELL` (falling back to `/bin/sh`) inside `cwd` at `(rows, cols)`.
    pub fn spawn(cwd: &Path, rows: u16, cols: u16) -> Result<Self, String> {
        let shell = std::env::var("SHELL")
            .ok()
            .filter(|s| !s.trim().is_empty() && Path::new(s).exists())
            .unwrap_or_else(|| "/bin/sh".to_string());
        Self::spawn_program(&shell, &[], cwd, rows, cols)
    }

    /// Spawns an explicit `program` with `args` inside `cwd` attached to a real Unix PTY.
    pub fn spawn_program(
        program: &str,
        args: &[&str],
        cwd: &Path,
        rows: u16,
        cols: u16,
    ) -> Result<Self, String> {
        if !cwd.is_dir() {
            return Err(format!(
                "worktree directory does not exist: {}",
                cwd.display()
            ));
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
            .map_err(|err| format!("failed to open PTY: {err}"))?;

        let mut cmd = CommandBuilder::new(program);
        for arg in args {
            cmd.arg(arg);
        }
        cmd.cwd(cwd);
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");

        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|err| format!("failed to spawn `{program}` in PTY: {err}"))?;
        drop(pair.slave);

        let cleanup_child = |c: &mut Box<dyn portable_pty::Child + Send + Sync>| {
            // best-effort: ensure spawned child is terminated and reaped on setup failure.
            let _ = c.kill();
            // best-effort: reap exited child to prevent zombies.
            let _ = c.wait();
        };

        let mut reader = match pair.master.try_clone_reader() {
            Ok(r) => r,
            Err(err) => {
                cleanup_child(&mut child);
                return Err(format!("failed to clone PTY reader: {err}"));
            }
        };
        let writer = match pair.master.take_writer() {
            Ok(w) => w,
            Err(err) => {
                cleanup_child(&mut child);
                return Err(format!("failed to take PTY writer: {err}"));
            }
        };

        let parser = Arc::new(Mutex::new(vt100::Parser::new(
            rows,
            cols,
            TERMINAL_SCROLLBACK_LINES,
        )));
        let exited = Arc::new(AtomicBool::new(false));
        let (updates_tx, updates_rx) = watch::channel(0u64);

        let parser_bg = Arc::clone(&parser);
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
                            if let Some(chunk) = buf.get(..n) {
                                if let Ok(mut p) = parser_bg.lock() {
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
                cleanup_child(&mut child);
                return Err(format!("failed to spawn PTY reader thread: {err}"));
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
            master: Mutex::new(pair.master),
            writer: Mutex::new(writer),
            child: Mutex::new(child),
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
        let mut guard = self
            .writer
            .lock()
            .map_err(|_| "PTY writer lock poisoned".to_string())?;
        guard
            .write_all(bytes)
            .map_err(|err| format!("PTY write failed: {err}"))?;
        guard
            .flush()
            .map_err(|err| format!("PTY flush failed: {err}"))?;
        Ok(())
    }

    /// Propagates a pane resize cleanly to both the kernel PTY and the VT100 grid.
    pub fn resize(&self, rows: u16, cols: u16) -> Result<(), String> {
        let rows = rows.max(2);
        let cols = cols.max(10);
        if let Ok(master) = self.master.lock() {
            master
                .resize(PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .map_err(|err| format!("PTY resize failed: {err}"))?;
        }
        if let Ok(mut parser) = self.parser.lock() {
            parser.screen_mut().set_size(rows, cols);
        }
        Ok(())
    }

    /// Adjusts the scrollback viewport offset (`0` = live bottom).
    pub fn set_scrollback(&self, offset: usize) {
        if let Ok(mut parser) = self.parser.lock() {
            parser.screen_mut().set_scrollback(offset);
        }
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
                    let text = if cell.has_contents() {
                        cell.contents().to_string()
                    } else {
                        " ".to_string()
                    };
                    plain.push_str(&text);
                    row_cells.push(StyledCell {
                        text,
                        fg: CellColor::from(cell.fgcolor()),
                        bg: CellColor::from(cell.bgcolor()),
                        bold: cell.bold(),
                        underline: cell.underline(),
                        inverse: cell.inverse(),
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

impl Drop for UnixPtySession {
    fn drop(&mut self) {
        if let Ok(mut child) = self.child.lock() {
            // best-effort: child may already have exited cleanly.
            let _ = child.kill();
            // best-effort: reap child to prevent zombies.
            let _ = child.wait();
        }
        // Drop the reader join handle without blocking UI teardown if the OS holds EOF briefly.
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
}
