//! GPUI view rendering the embedded worktree PTY terminal dock (`Ctrl+\``).
//!
//! Renders styled VT100 cells using `surco_tokens::Theme` ANSI palette colors,
//! supports keyboard input, `Cmd+C`/`Cmd+V` clipboard, scrollback wheel navigation,
//! live resize, and clean remote/Windows read-only fallback with zero local PTY spawns.

#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::time::Duration;

use gpui::{
    div, prelude::*, Context, Entity, FocusHandle, Focusable, Render, SharedString, Window,
};
#[cfg(unix)]
use gpui::{ClipboardItem, KeyDownEvent, MouseButton, ScrollEvent};

#[cfg(unix)]
use crate::geometry::FOCUS_FRAME_BREAKPOINT_PX;
use crate::theme::{mono_font_family, DesktopTheme};
use crate::workspace::DesktopStore;
#[cfg(unix)]
use crate::workspace::FocusedPane;

#[cfg(unix)]
use crate::terminal::pty_unix::{
    CellColor, PtySpawnError, TerminalSnapshot, UnixPtySession, DEFAULT_TERMINAL_COLS,
    DEFAULT_TERMINAL_ROWS,
};

/// Minimum repaint interval in milliseconds for coalescing high-throughput PTY output (`~60fps`).
#[cfg(unix)]
const PTY_REPAINT_COALESCE_MS: u64 = 16;

/// Header height in logical pixels for the terminal dock tab strip (`28px`).
const TERMINAL_HEADER_PX: f32 = 28.0;

/// Scrollback lines moved per mouse-wheel scroll step (`3` lines).
#[cfg(unix)]
const SCROLLBACK_WHEEL_LINES: usize = 3;

/// Approximate monospace cell width-to-font-size ratio used for live PTY column calculation (`0.6`).
#[cfg(unix)]
const MONO_CELL_WIDTH_RATIO: f32 = 0.60;

/// Vertical padding inside the PTY viewport subtracted when computing live row count (`12px`).
#[cfg(unix)]
const TERMINAL_VPAD_PX: f32 = 12.0;

/// Horizontal padding inside the PTY viewport subtracted when computing live column count (`20px`).
#[cfg(unix)]
const TERMINAL_HPAD_PX: f32 = 20.0;

/// Titlebar + status bar chrome height subtracted when the bottom terminal dock is maximized (`62px`).
#[cfg(unix)]
const TERMINAL_MAXIMIZED_CHROME_PX: f32 = 62.0;

/// GPUI entity managing the bottom-dock embedded PTY terminal (or remote/Windows fallback).
pub struct TerminalPane {
    store: Entity<DesktopStore>,
    focus: FocusHandle,
    #[cfg(unix)]
    session: Option<UnixPtySession>,
    #[cfg(unix)]
    session_cwd: Option<PathBuf>,
    #[cfg(unix)]
    session_is_editor: bool,
    #[cfg(unix)]
    saved_shell: Option<(UnixPtySession, PathBuf)>,
    #[cfg(unix)]
    pending_editor_confirm: Option<crate::workspace::TerminalLaunchRequest>,
    #[cfg(unix)]
    spawn_error: Option<PtySpawnError>,
    #[cfg(unix)]
    scrollback_offset: usize,
    #[cfg(unix)]
    rows: u16,
    #[cfg(unix)]
    cols: u16,
    #[cfg(unix)]
    _pump_task: Option<gpui::Task<()>>,
}

impl Focusable for TerminalPane {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl TerminalPane {
    /// Creates a new [`TerminalPane`] observing `store`.
    pub fn new(store: Entity<DesktopStore>, cx: &mut Context<Self>) -> Self {
        let pane = Self {
            store,
            focus: cx.focus_handle(),
            #[cfg(unix)]
            session: None,
            #[cfg(unix)]
            session_cwd: None,
            #[cfg(unix)]
            session_is_editor: false,
            #[cfg(unix)]
            saved_shell: None,
            #[cfg(unix)]
            pending_editor_confirm: None,
            #[cfg(unix)]
            spawn_error: None,
            #[cfg(unix)]
            scrollback_offset: 0,
            #[cfg(unix)]
            rows: DEFAULT_TERMINAL_ROWS,
            #[cfg(unix)]
            cols: DEFAULT_TERMINAL_COLS,
            #[cfg(unix)]
            _pump_task: None,
        };
        cx.observe(&pane.store, |this, _, cx| {
            this.sync_worktree_if_open(cx);
            cx.notify();
        })
        .detach();
        pane
    }

    /// Ensures a live Unix PTY exists when the dock is open on a local worktree, or tears it
    /// down when switching to a remote server.
    ///
    /// Never auto-respawns an exited shell on unrelated store updates so operators can inspect
    /// and copy final output before explicitly pressing `Enter` or clicking `Restart`.
    #[cfg_attr(not(unix), allow(unused_variables))]
    pub fn sync_worktree_if_open(&mut self, cx: &mut Context<Self>) {
        #[cfg(unix)]
        {
            let pending_launch = self
                .store
                .update(cx, |s, _| s.pending_terminal_launch.take());
            if let Some(req) = pending_launch {
                // If an interactive terminal editor is already running, ask before replacing it
                // so unsaved editor buffers are never silently killed.
                let editor_busy = self.session_is_editor
                    && self.session.as_ref().is_some_and(|s| !s.has_exited());
                if editor_busy {
                    self.pending_editor_confirm = Some(req);
                    cx.notify();
                    return;
                }
                self.pending_editor_confirm = None;
                // Stash a live interactive shell rather than killing running jobs inside it.
                if !self.session_is_editor
                    && self.saved_shell.is_none()
                    && self.session.as_ref().is_some_and(|s| !s.has_exited())
                {
                    if let (Some(prev_sess), Some(prev_cwd)) =
                        (self.session.take(), self.session_cwd.take())
                    {
                        self._pump_task = None;
                        self.saved_shell = Some((prev_sess, prev_cwd));
                    }
                }
                let arg_refs: Vec<&str> = req.args.iter().map(String::as_str).collect();
                self.start_program_in_dir(&req.program, &arg_refs, req.cwd, cx);
                return;
            }
            let (is_open, is_remote, is_preview, worktree) = {
                let s = self.store.read(cx);
                (
                    s.bottom_dock_open,
                    s.active_daemon.is_remote,
                    s.active_daemon.is_preview,
                    s.active_local_worktree(),
                )
            };
            if is_remote || !is_open {
                if is_remote {
                    self.stop_session();
                }
                return;
            }
            // Do not disturb an active terminal editor session on unrelated worktree/store syncs.
            if self.session_is_editor || self.saved_shell.is_some() {
                return;
            }
            let target_dir = if is_preview {
                std::env::current_dir().ok()
            } else {
                worktree
            };
            let Some(dir) = target_dir else {
                self.stop_session();
                return;
            };
            let needs_spawn = self.session.is_none() || self.session_cwd.as_ref() != Some(&dir);
            if needs_spawn {
                self.start_in_dir(dir, cx);
            }
        }
    }

    /// Starts (or restarts) a Unix PTY shell inside `dir`.
    #[cfg(unix)]
    pub fn start_in_dir(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        self.stop_session();
        let res = UnixPtySession::spawn(&dir, self.rows, self.cols);
        self.attach_spawn_result(dir, res, false, cx);
    }

    /// Starts an explicit program (such as a terminal `$EDITOR` like `nvim` or `hx`)
    /// directly inside the embedded Unix PTY without discarding any stashed shell session.
    #[cfg(unix)]
    pub fn start_program_in_dir(
        &mut self,
        program: &str,
        args: &[&str],
        dir: PathBuf,
        cx: &mut Context<Self>,
    ) {
        self._pump_task = None;
        self.session = None;
        self.session_cwd = None;
        self.scrollback_offset = 0;
        let res = UnixPtySession::spawn_program(program, args, &dir, self.rows, self.cols);
        match res {
            Ok(session) => {
                self.attach_spawn_result(dir, Ok(session), true, cx);
            }
            Err(err) => {
                self.session_is_editor = false;
                if self.restore_saved_shell(cx) {
                    self.store.update(cx, |s, cx| {
                        s.status_notice = Some(crate::workspace::StatusNotice {
                            message: err.inline_text(),
                            is_error: true,
                        });
                        cx.notify();
                    });
                } else {
                    self.attach_spawn_result(dir, Err(err), false, cx);
                }
            }
        }
    }

    /// Restores a previously stashed interactive shell session after a terminal editor exits.
    #[cfg(unix)]
    fn restore_saved_shell(&mut self, cx: &mut Context<Self>) -> bool {
        let Some((saved_sess, saved_cwd)) = self.saved_shell.take() else {
            return false;
        };
        self.pending_editor_confirm = None;
        self.session_is_editor = false;
        self._pump_task = None;
        self.session = None;
        // best-effort: restored shell may have exited while stashed.
        let _ = saved_sess.resize(self.rows, self.cols);
        self.attach_spawn_result(saved_cwd, Ok(saved_sess), false, cx);
        true
    }

    #[cfg(unix)]
    fn attach_spawn_result(
        &mut self,
        dir: PathBuf,
        res: Result<UnixPtySession, PtySpawnError>,
        is_editor: bool,
        cx: &mut Context<Self>,
    ) {
        match res {
            Ok(session) => {
                let mut rx = session.subscribe_updates();
                self.session_cwd = Some(dir);
                self.session_is_editor = is_editor;
                self.spawn_error = None;
                self.scrollback_offset = 0;
                self.session = Some(session);
                self._pump_task = Some(cx.spawn(async move |entity, cx| {
                    while rx.changed().await.is_ok() {
                        // Notify immediately on leading edge for snappy interactive echo,
                        // then coalesce trailing burst bytes within one 60fps frame window.
                        let keep_going = entity
                            .update(cx, |this, cx| {
                                let exited = this
                                    .session
                                    .as_ref()
                                    .is_some_and(UnixPtySession::has_exited);
                                if exited && this.session_is_editor {
                                    if this.restore_saved_shell(cx) {
                                        return false;
                                    }
                                    this.session_is_editor = false;
                                }
                                cx.notify();
                                true
                            })
                            .unwrap_or(false);
                        if !keep_going {
                            break;
                        }
                        cx.background_executor()
                            .timer(Duration::from_millis(PTY_REPAINT_COALESCE_MS))
                            .await;
                    }
                }));
            }
            Err(err) => {
                self.session_is_editor = false;
                self.spawn_error = Some(err);
            }
        }
        cx.notify();
    }

    /// Stops and drops the active Unix PTY session (and any stashed shell) cleanly.
    #[cfg(unix)]
    pub fn stop_session(&mut self) {
        self._pump_task = None;
        self.session = None;
        self.session_cwd = None;
        self.session_is_editor = false;
        self.saved_shell = None;
        self.pending_editor_confirm = None;
        self.scrollback_offset = 0;
    }

    /// Resizes the active PTY grid cleanly when container geometry changes.
    #[cfg(unix)]
    pub fn resize_grid(&mut self, rows: u16, cols: u16, cx: &mut Context<Self>) {
        if self.apply_grid_dimensions(rows, cols) {
            cx.notify();
        }
    }

    #[cfg(unix)]
    fn apply_grid_dimensions(&mut self, rows: u16, cols: u16) -> bool {
        let rows = rows.max(4);
        let cols = cols.max(20);
        if self.rows == rows && self.cols == cols {
            return false;
        }
        self.rows = rows;
        self.cols = cols;
        if let Some(ref session) = self.session {
            // best-effort: PTY may have already exited.
            let _ = session.resize(rows, cols);
        }
        true
    }

    /// Returns the currently active terminal plain-text contents (for clipboard copy & tests).
    #[must_use]
    pub fn plain_contents(&self) -> String {
        #[cfg(unix)]
        {
            self.session
                .as_ref()
                .map(UnixPtySession::contents)
                .unwrap_or_default()
        }
        #[cfg(not(unix))]
        {
            String::new()
        }
    }

    /// Returns `true` when this pane currently holds a running local PTY process.
    #[must_use]
    pub fn has_live_pty(&self) -> bool {
        #[cfg(unix)]
        {
            self.session.as_ref().is_some_and(|s| !s.has_exited())
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    #[cfg(unix)]
    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ks = &event.keystroke;
        let primary = if cfg!(target_os = "macos") {
            ks.modifiers.platform
        } else {
            ks.modifiers.control && ks.modifiers.shift
        };
        if primary && ks.key.eq_ignore_ascii_case("c") {
            let text = self.plain_contents();
            if !text.is_empty() {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
            cx.stop_propagation();
            return;
        }
        if primary && ks.key.eq_ignore_ascii_case("v") {
            if let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) {
                if let Some(ref session) = self.session {
                    // best-effort: PTY write fails only after shell exit.
                    let _ = session.write_bytes(text.as_bytes());
                }
            }
            cx.stop_propagation();
            return;
        }

        // Preserve global Cmd shortcuts, Ctrl+` toggle, and Shift+Escape maximize for the workstation.
        if ks.modifiers.platform
            || (ks.modifiers.control && ks.key == "`")
            || (ks.modifiers.shift
                && !ks.modifiers.control
                && !ks.modifiers.alt
                && ks.key == "escape")
        {
            return;
        }

        // Explicit respawn or shell restoration on Enter after the previous process exited.
        if self
            .session
            .as_ref()
            .is_some_and(UnixPtySession::has_exited)
        {
            if ks.key == "enter"
                && !ks.modifiers.control
                && !ks.modifiers.alt
                && !ks.modifiers.shift
            {
                if self.restore_saved_shell(cx) {
                    cx.stop_propagation();
                    return;
                }
                let dir = self.session_cwd.clone().or_else(|| {
                    let s = self.store.read(cx);
                    if s.active_daemon.is_preview {
                        s.active_local_worktree()
                            .or_else(|| std::env::current_dir().ok())
                    } else {
                        s.active_local_worktree()
                    }
                });
                if let Some(d) = dir {
                    self.start_in_dir(d, cx);
                }
                cx.stop_propagation();
            }
            return;
        }

        let Some(bytes) = encode_keystroke_for_pty(ks) else {
            return;
        };
        if let Some(ref session) = self.session {
            if self.scrollback_offset > 0 {
                self.scrollback_offset = session.set_scrollback(0);
            }
            // best-effort: PTY write fails only after shell exit.
            let _ = session.write_bytes(&bytes);
            cx.stop_propagation();
        }
    }

    #[cfg(unix)]
    fn handle_scroll_wheel(&mut self, event: &ScrollEvent, cx: &mut Context<Self>) {
        let delta_y = match event.delta {
            gpui::ScrollDelta::Lines(p) => p.y,
            gpui::ScrollDelta::Pixels(p) => f32::from(p.y) / 16.0,
        };
        let requested = if delta_y > 0.0 {
            self.scrollback_offset
                .saturating_add(SCROLLBACK_WHEEL_LINES)
        } else if delta_y < 0.0 {
            self.scrollback_offset
                .saturating_sub(SCROLLBACK_WHEEL_LINES)
        } else {
            self.scrollback_offset
        };
        if let Some(ref session) = self.session {
            self.scrollback_offset = session.set_scrollback(requested);
        } else {
            self.scrollback_offset = 0;
        }
        cx.notify();
    }

    /// Returns the active local PTY spawn failure, if any.
    #[cfg(unix)]
    #[must_use]
    pub const fn spawn_error(&self) -> Option<&PtySpawnError> {
        self.spawn_error.as_ref()
    }

    fn render_remote_or_unsupported_fallback(
        &self,
        theme: &DesktopTheme,
        reason: &str,
        fix: Option<&str>,
        can_retry: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let store = self.store.clone();
        let mut actions = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_center()
            .gap(theme.space(surco_tokens::Space::Sm));
        if can_retry {
            actions = actions.child(
                div()
                    .id("terminal-retry-spawn")
                    .debug_selector(|| "terminal-retry-spawn".to_string())
                    .role(gpui::Role::Button)
                    .cursor_pointer()
                    .px(theme.space(surco_tokens::Space::Md))
                    .py(theme.space(surco_tokens::Space::Xs))
                    .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                    .bg(theme.control_primary_bg())
                    .hover(|s| s.bg(theme.control_primary_highlight()))
                    .text_size(theme.scaled(12.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme.control_primary_ink())
                    .child("Retry terminal")
                    .on_click(cx.listener(
                        |#[cfg_attr(not(unix), allow(unused_variables))] this,
                         _,
                         _,
                         #[cfg_attr(not(unix), allow(unused_variables))] cx| {
                            #[cfg(unix)]
                            {
                                this.spawn_error = None;
                                this.sync_worktree_if_open(cx);
                                cx.notify();
                            }
                        },
                    )),
            );
        }
        actions = actions.child(
            div()
                .id("terminal-open-readonly-inspector")
                .debug_selector(|| "terminal-open-readonly-inspector".to_string())
                .role(gpui::Role::Button)
                .cursor_pointer()
                .px(theme.space(surco_tokens::Space::Md))
                .py(theme.space(surco_tokens::Space::Xs))
                .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                .border_1()
                .border_color(theme.border_default())
                .bg(theme.surface_raised())
                .hover(|s| s.bg(theme.control_highlight()))
                .text_size(theme.scaled(12.0))
                .text_color(theme.tone_accent_fg())
                .child("Open read-only file inspector ->")
                .on_click(move |_, _, cx| {
                    store.update(cx, |s, cx| {
                        let first_file = s
                            .file_trees
                            .get(&s.active_session_id)
                            .and_then(|files| files.first())
                            .map(|f| f.path.clone())
                            .unwrap_or_else(|| "README.md".to_string());
                        s.open_file_tab(first_file, Some(1));
                        s.bottom_dock_open = false;
                        cx.notify();
                    });
                }),
        );
        div()
            .id("terminal-fallback")
            .debug_selector(|| "terminal-fallback".to_string())
            .track_focus(&self.focus)
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(theme.space(surco_tokens::Space::Sm))
            .bg(theme.surface_base())
            .px(theme.space(surco_tokens::Space::Lg))
            .child(
                div()
                    .id("terminal-fallback-problem")
                    .debug_selector(|| "terminal-fallback-problem".to_string())
                    .text_size(theme.scaled(12.5))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme.ink_primary())
                    .child(SharedString::from(reason.to_string())),
            )
            .children(fix.map(|fix_text| {
                div()
                    .id("terminal-fallback-fix")
                    .debug_selector(|| "terminal-fallback-fix".to_string())
                    .text_size(theme.scaled(12.0))
                    .text_color(theme.ink_muted())
                    .child(SharedString::from(fix_text.to_string()))
            }))
            .child(actions)
            .into_any_element()
    }

    #[cfg(unix)]
    fn render_unix_cells(
        &self,
        snap: &TerminalSnapshot,
        theme: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let mono = mono_font_family();
        let line_h = theme.code_line_px();
        let font_sz = theme.code_px();
        let default_fg = theme.ink_body();
        let default_bg = theme.surface_base();

        let mut rows_el = div()
            .id("terminal-pty-viewport")
            .key_context("Terminal")
            .track_focus(&self.focus)
            .flex_1()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(default_bg)
            .px(theme.space(surco_tokens::Space::Md))
            .py(theme.space(surco_tokens::Space::Sm))
            .font_family(mono)
            .text_size(font_sz)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    window.focus(&this.focus, cx);
                    this.store.update(cx, |s, cx| {
                        s.focused_pane = FocusedPane::Terminal;
                        cx.notify();
                    });
                }),
            )
            .on_key_down(cx.listener(Self::handle_key_down))
            .on_scroll(cx.listener(|this, ev, _, cx| {
                this.handle_scroll_wheel(ev, cx);
            }));

        for (row_idx, cells) in snap.lines.iter().enumerate() {
            let mut row_div = div().flex().flex_row().items_center().h(line_h);
            let mut run_text = String::new();
            let mut run_fg = default_fg;
            let mut run_bg: Option<gpui::Hsla> = None;
            let mut run_bold = false;

            let flush = |parent: gpui::Div,
                         text: &mut String,
                         fg: gpui::Hsla,
                         bg: Option<gpui::Hsla>,
                         bold: bool|
             -> gpui::Div {
                if text.is_empty() {
                    return parent;
                }
                let chunk = std::mem::take(text);
                let mut span = div().text_color(fg).child(SharedString::from(chunk));
                if let Some(bg_col) = bg {
                    span = span.bg(bg_col);
                }
                if bold {
                    span = span.font_weight(gpui::FontWeight::SEMIBOLD);
                }
                parent.child(span)
            };

            let cursor_on_row = !snap.hide_cursor
                && snap.scrollback_offset == 0
                && usize::from(snap.cursor.0) == row_idx;
            let cursor_col = usize::from(snap.cursor.1);

            for (col_idx, cell) in cells.iter().enumerate() {
                if cell.is_wide_continuation {
                    continue;
                }
                let is_cursor = cursor_on_row && col_idx == cursor_col;
                let (fg, bg) =
                    resolve_cell_colors(cell.fg, cell.bg, cell.inverse || is_cursor, theme);
                let bg_opt = if bg == default_bg { None } else { Some(bg) };
                if fg != run_fg || bg_opt != run_bg || cell.bold != run_bold {
                    row_div = flush(row_div, &mut run_text, run_fg, run_bg, run_bold);
                    run_fg = fg;
                    run_bg = bg_opt;
                    run_bold = cell.bold;
                }
                run_text.push_str(&cell.text);
            }
            if run_bg.is_none() && !cursor_on_row {
                let trimmed = run_text.trim_end().to_string();
                run_text = if trimmed.is_empty() {
                    " ".to_string()
                } else {
                    trimmed
                };
            }
            row_div = flush(row_div, &mut run_text, run_fg, run_bg, run_bold);
            rows_el = rows_el.child(row_div);
        }

        if snap.exited {
            let has_saved = self.saved_shell.is_some();
            let cwd_for_respawn = snap.cwd.clone();
            rows_el = rows_el.child(
                div()
                    .mt(theme.space(surco_tokens::Space::Xs))
                    .px(theme.space(surco_tokens::Space::Sm))
                    .py(theme.space(surco_tokens::Space::Xxs))
                    .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                    .bg(theme.surface_subtle())
                    .border_1()
                    .border_color(theme.border_subtle())
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                            .text_color(theme.ink_muted())
                            .child(if has_saved {
                                "Editor exited. Press Enter or click Return to Shell."
                            } else {
                                "Process exited. Press Enter or click Restart to start a new shell."
                            }),
                    )
                    .child(
                        div()
                            .id("terminal-exited-respawn-btn")
                            .cursor_pointer()
                            .px(theme.space(surco_tokens::Space::Sm))
                            .py(theme.space(surco_tokens::Space::Xxs))
                            .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                            .bg(theme.surface_base())
                            .border_1()
                            .border_color(theme.border_default())
                            .hover(|st| st.bg(theme.control_highlight()))
                            .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                            .text_color(theme.tone_accent_fg())
                            .child(if has_saved {
                                "Return to Shell"
                            } else {
                                "Restart shell"
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if !this.restore_saved_shell(cx) {
                                    this.start_in_dir(cwd_for_respawn.clone(), cx);
                                }
                                window.focus(&this.focus, cx);
                            })),
                    ),
            );
        }

        rows_el.into_any_element()
    }
}

impl Render for TerminalPane {
    #[cfg_attr(not(unix), allow(unused_variables))]
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (theme, is_remote, maximized, active_label, dock_h, left_w) = {
            let s = self.store.read(cx);
            let short = s
                .active_run()
                .map(|r| format!("r/{}", r.id.short_id()))
                .unwrap_or_else(|| "workspace".to_string());
            let lw = if s.left_dock_open {
                s.left_dock_px
            } else {
                0.0
            };
            (
                s.theme,
                s.active_daemon.is_remote,
                s.bottom_dock_maximized,
                short,
                s.bottom_dock_px,
                lw,
            )
        };

        #[cfg(unix)]
        if !is_remote && self.session.is_some() {
            let vp = window.viewport_size();
            let (target_rows, target_cols) = compute_terminal_grid(
                f32::from(vp.width),
                f32::from(vp.height),
                dock_h,
                maximized,
                left_w,
                &theme,
            );
            self.apply_grid_dimensions(target_rows, target_cols);
        }

        let shell_title = {
            #[cfg(unix)]
            {
                self.session
                    .as_ref()
                    .map(|s| format!("{} - {active_label}", s.shell_label()))
                    .unwrap_or_else(|| format!("shell - {active_label}"))
            }
            #[cfg(not(unix))]
            {
                format!("terminal - {active_label}")
            }
        };

        let store_max = self.store.clone();
        let store_close = self.store.clone();

        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .h(theme.scaled(TERMINAL_HEADER_PX))
            .px(theme.space(surco_tokens::Space::Md))
            .bg(theme.surface_subtle())
            .border_b_1()
            .border_color(theme.border_subtle())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme.space(surco_tokens::Space::Sm))
                    .child(
                        div()
                            .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.ink_muted())
                            .child("TERMINAL"),
                    )
                    .child(
                        div()
                            .font_family(mono_font_family())
                            .text_size(theme.mono_compact_px())
                            .text_color(theme.ink_primary())
                            .child(SharedString::from(shell_title)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme.space(surco_tokens::Space::Xs))
                    .when(cfg!(unix) && !is_remote, |row| {
                        row.child(
                            div()
                                .id("terminal-restart-btn")
                                .cursor_pointer()
                                .px(theme.space(surco_tokens::Space::Sm))
                                .py(theme.space(surco_tokens::Space::Xxs))
                                .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                                .hover(|s| s.bg(theme.control_highlight()))
                                .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                                .text_color(theme.ink_muted())
                                .child("Restart")
                                .on_click(cx.listener(|_this, _, _, _cx| {
                                    #[cfg(unix)]
                                    {
                                        let dir = {
                                            let s = _this.store.read(_cx);
                                            if s.active_daemon.is_preview {
                                                s.active_local_worktree()
                                                    .or_else(|| std::env::current_dir().ok())
                                            } else {
                                                s.active_local_worktree()
                                            }
                                        };
                                        if let Some(dir) = dir {
                                            _this.start_in_dir(dir, _cx);
                                        }
                                    }
                                })),
                        )
                    })
                    .child(
                        div()
                            .id("terminal-maximize-btn")
                            .cursor_pointer()
                            .px(theme.space(surco_tokens::Space::Sm))
                            .py(theme.space(surco_tokens::Space::Xxs))
                            .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                            .hover(|s| s.bg(theme.control_highlight()))
                            .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                            .text_color(theme.ink_muted())
                            .child(if maximized { "Restore" } else { "Max" })
                            .on_click(move |_, _, cx| {
                                store_max.update(cx, |s, cx| {
                                    s.bottom_dock_maximized = !s.bottom_dock_maximized;
                                    cx.notify();
                                });
                            }),
                    )
                    .child(
                        div()
                            .id("terminal-close-btn")
                            .cursor_pointer()
                            .px(theme.space(surco_tokens::Space::Sm))
                            .py(theme.space(surco_tokens::Space::Xxs))
                            .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                            .hover(|s| s.bg(theme.control_highlight()))
                            .text_size(theme.scaled(12.0))
                            .text_color(theme.ink_muted())
                            .child("×")
                            .on_click(move |_, _, cx| {
                                store_close.update(cx, |s, cx| {
                                    s.bottom_dock_open = false;
                                    s.bottom_dock_maximized = false;
                                    s.persist_geometry();
                                    cx.notify();
                                });
                            }),
                    ),
            );

        #[cfg(unix)]
        let editor_busy_banner = self.pending_editor_confirm.as_ref().map(|req| {
            let prog = req.program.clone();
            div()
                .id("terminal-editor-busy-banner")
                .px(theme.space(surco_tokens::Space::Md))
                .py(theme.space(surco_tokens::Space::Xs))
                .bg(theme.tone_warning_bg())
                .border_b_1()
                .border_color(theme.tone_warning_fg())
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(theme.space(surco_tokens::Space::Sm))
                .child(
                    div()
                        .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                        .text_color(theme.tone_warning_fg())
                        .child(SharedString::from(format!(
                            "An editor is already active. Replace with `{prog}`?"
                        ))),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(theme.space(surco_tokens::Space::Xs))
                        .child(
                            div()
                                .id("terminal-editor-replace-confirm")
                                .cursor_pointer()
                                .px(theme.space(surco_tokens::Space::Sm))
                                .py(theme.space(surco_tokens::Space::Xxs))
                                .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                                .bg(theme.surface_base())
                                .border_1()
                                .border_color(theme.tone_warning_fg())
                                .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                                .text_color(theme.tone_warning_fg())
                                .child("Replace")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    if let Some(req) = this.pending_editor_confirm.take() {
                                        let arg_refs: Vec<&str> =
                                            req.args.iter().map(String::as_str).collect();
                                        this.start_program_in_dir(
                                            &req.program,
                                            &arg_refs,
                                            req.cwd,
                                            cx,
                                        );
                                        window.focus(&this.focus, cx);
                                    }
                                })),
                        )
                        .child(
                            div()
                                .id("terminal-editor-replace-cancel")
                                .cursor_pointer()
                                .px(theme.space(surco_tokens::Space::Sm))
                                .py(theme.space(surco_tokens::Space::Xxs))
                                .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                                .bg(theme.surface_base())
                                .border_1()
                                .border_color(theme.border_default())
                                .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                                .text_color(theme.ink_primary())
                                .child("Cancel")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.pending_editor_confirm = None;
                                    cx.notify();
                                })),
                        ),
                )
        });
        #[cfg(not(unix))]
        let editor_busy_banner: Option<gpui::Div> = None;

        let body: gpui::AnyElement = if is_remote {
            self.render_remote_or_unsupported_fallback(
                &theme,
                "Embedded terminal requires a local worktree.",
                Some("You are connected to a remote server; inspect files in the read-only viewer instead."),
                false,
                cx,
            )
        } else {
            #[cfg(unix)]
            {
                if let Some(ref err) = self.spawn_error {
                    self.render_remote_or_unsupported_fallback(
                        &theme,
                        &err.problem,
                        Some(&err.fix),
                        true,
                        cx,
                    )
                } else if let Some(ref session) = self.session {
                    let snap = session.snapshot();
                    self.render_unix_cells(&snap, &theme, cx)
                } else {
                    self.render_remote_or_unsupported_fallback(
                        &theme,
                        "No local worktree available for this session.",
                        Some("Open a local project or inspect files in the read-only viewer."),
                        false,
                        cx,
                    )
                }
            }
            #[cfg(not(unix))]
            {
                self.render_remote_or_unsupported_fallback(
                    &theme,
                    "Embedded local worktree terminal is available on Unix hosts.",
                    Some("Remote file inspection is active in the viewer."),
                    false,
                    cx,
                )
            }
        };

        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(theme.surface_base())
            .border_t_1()
            .border_color(theme.border_subtle())
            .child(header)
            .children(editor_busy_banner)
            .child(body)
    }
}

/// Computes live `(rows, cols)` for the embedded PTY viewport, ignoring the left dock
/// when the window is in compact Focus Frame mode (`< 1024px`), where it floats as an overlay.
#[cfg(unix)]
#[must_use]
pub fn compute_terminal_grid(
    viewport_w: f32,
    viewport_h: f32,
    dock_h: f32,
    maximized: bool,
    left_w: f32,
    theme: &DesktopTheme,
) -> (u16, u16) {
    let inline_left_w = if viewport_w < FOCUS_FRAME_BREAKPOINT_PX {
        0.0
    } else {
        left_w
    };
    let avail_w = (viewport_w - inline_left_w - TERMINAL_HPAD_PX).max(160.0);
    let pane_h = if maximized {
        (viewport_h - TERMINAL_MAXIMIZED_CHROME_PX).max(120.0)
    } else {
        dock_h
    };
    let avail_h =
        (pane_h - f32::from(theme.scaled(TERMINAL_HEADER_PX)) - TERMINAL_VPAD_PX).max(64.0);
    let cell_h = f32::from(theme.code_line_px()).max(12.0);
    let cell_w = (f32::from(theme.code_px()) * MONO_CELL_WIDTH_RATIO).max(6.0);
    let target_rows = (avail_h / cell_h).floor().clamp(4.0, 200.0) as u16;
    let target_cols = (avail_w / cell_w).floor().clamp(20.0, 400.0) as u16;
    (target_rows, target_cols)
}

#[cfg(unix)]
fn resolve_cell_colors(
    fg: CellColor,
    bg: CellColor,
    inverse: bool,
    theme: &DesktopTheme,
) -> (gpui::Hsla, gpui::Hsla) {
    let mut fg_col = match fg {
        CellColor::Default => theme.ink_body(),
        CellColor::Indexed(i) => theme.ansi_color(i),
        CellColor::Rgb(r, g, b) => crate::theme::rgb_to_hsla(surco_tokens::Rgb(r, g, b)),
    };
    let mut bg_col = match bg {
        CellColor::Default => theme.surface_base(),
        CellColor::Indexed(i) => theme.ansi_color(i),
        CellColor::Rgb(r, g, b) => crate::theme::rgb_to_hsla(surco_tokens::Rgb(r, g, b)),
    };
    if inverse {
        std::mem::swap(&mut fg_col, &mut bg_col);
    }
    (fg_col, bg_col)
}

#[cfg(unix)]
fn encode_keystroke_for_pty(ks: &gpui::Keystroke) -> Option<Vec<u8>> {
    if ks.modifiers.control && ks.key.len() == 1 {
        let ch = ks.key.bytes().next()?;
        if ch.is_ascii_alphabetic() {
            let ctrl = ch.to_ascii_lowercase().saturating_sub(b'a') + 1;
            return Some(vec![ctrl]);
        }
        let special = match ch {
            b'[' => Some(0x1b),
            b'\\' => Some(0x1c),
            b']' => Some(0x1d),
            b'^' => Some(0x1e),
            b'_' => Some(0x1f),
            _ => None,
        };
        if let Some(byte) = special {
            return Some(vec![byte]);
        }
    }
    if ks.modifiers.alt && !ks.modifiers.control && !ks.modifiers.platform {
        if let Some(ref ch) = ks.key_char {
            if !ch.is_empty() {
                let mut seq = Vec::with_capacity(1 + ch.len());
                seq.push(0x1b);
                seq.extend_from_slice(ch.as_bytes());
                return Some(seq);
            }
        } else if ks.key.len() == 1 {
            let mut seq = Vec::with_capacity(2);
            seq.push(0x1b);
            seq.extend_from_slice(ks.key.as_bytes());
            return Some(seq);
        }
    }
    let bytes: &[u8] = match ks.key.as_str() {
        "enter" => b"\r",
        "backspace" => b"\x7f",
        "tab" => b"\t",
        "escape" => b"\x1b",
        "up" => b"\x1b[A",
        "down" => b"\x1b[B",
        "right" => b"\x1b[C",
        "left" => b"\x1b[D",
        "home" => b"\x1b[H",
        "end" => b"\x1b[F",
        "delete" => b"\x1b[3~",
        "space" => b" ",
        _ => {
            if let Some(ref ch) = ks.key_char {
                return Some(ch.as_bytes().to_vec());
            }
            if ks.key.len() == 1 {
                return Some(ks.key.as_bytes().to_vec());
            }
            return None;
        }
    };
    Some(bytes.to_vec())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::theme::ThemeMode;

    #[test]
    fn compact_mode_terminal_columns_ignore_overlay_dock_widths() {
        let theme = DesktopTheme::new(ThemeMode::Dark, gpui::WindowAppearance::Dark, 1.0);
        let (_wide_rows, wide_cols) =
            compute_terminal_grid(1440.0, 900.0, 220.0, false, 256.0, &theme);
        let (_narrow_rows, narrow_cols) =
            compute_terminal_grid(800.0, 700.0, 220.0, false, 256.0, &theme);
        // At 800px (< 1024px breakpoint), side docks overlay instead of shrinking center width,
        // so columns match the full 800px center pane rather than collapsing to 160px.
        let (_narrow_closed_rows, narrow_closed_cols) =
            compute_terminal_grid(800.0, 700.0, 220.0, false, 0.0, &theme);
        assert_eq!(narrow_cols, narrow_closed_cols);
        assert!(
            narrow_cols >= 90,
            "expected >=90 cols at 800px, got {narrow_cols}"
        );
        assert!(
            wide_cols >= 90,
            "expected >=90 cols at 1440px, got {wide_cols}"
        );
    }
}
