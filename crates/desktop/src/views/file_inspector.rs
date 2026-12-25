//! A file of the worktree as it is, highlighted, with the line the person is on.
//!
//! All syntax spans map 1:1 to `surco_tokens::SyntaxPalette` via [`crate::syntax`].

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use gpui::{
    div, prelude::*, uniform_list, Context, Entity, MouseButton, Render, SharedString,
    UniformListScrollHandle, Window,
};

use crate::syntax::{highlight_lines, SyntaxSpan};
use crate::theme::{mono_font_family, DesktopTheme};
use crate::workspace::DesktopStore;

/// Stateful virtualized `tree-sitter`-highlighted file inspector view that caches syntax
/// highlighting, scrolls to requested `focus_line` anchors, and tracks cursor continuity
/// strictly against its bound `session_id` (safe across torn-off windows).
pub struct FileInspectorView {
    store: Entity<DesktopStore>,
    session_id: String,
    path: String,
    bound_focus_line: Option<u32>,
    selected_line: Option<usize>,
    scroll: UniformListScrollHandle,
    cached_sig: Option<(String, u64)>,
    cached_lines: Vec<Vec<SyntaxSpan>>,
    last_scrolled_target: Option<(String, usize)>,
}

impl FileInspectorView {
    /// Creates a new [`FileInspectorView`] observing `store`.
    pub fn new(store: Entity<DesktopStore>, cx: &mut Context<Self>) -> Self {
        cx.observe(&store, |_, _, cx| cx.notify()).detach();
        Self {
            store,
            session_id: String::new(),
            path: String::new(),
            bound_focus_line: None,
            selected_line: None,
            scroll: UniformListScrollHandle::new(),
            cached_sig: None,
            cached_lines: Vec::new(),
            last_scrolled_target: None,
        }
    }

    /// Binds this inspector to `(session_id, path, focus_line)` before rendering.
    pub fn bind(&mut self, session_id: String, path: String, focus_line: Option<u32>) {
        if self.session_id != session_id || self.path != path || self.bound_focus_line != focus_line
        {
            self.session_id = session_id;
            self.path = path;
            self.bound_focus_line = focus_line;
            self.selected_line = None;
            self.last_scrolled_target = None;
        }
    }

    fn ensure_highlight_cache(&mut self, path: &str, content: &str) {
        let mut hasher = DefaultHasher::new();
        content.hash(&mut hasher);
        let sig = (path.to_string(), hasher.finish());
        if self.cached_sig.as_ref() == Some(&sig) {
            return;
        }
        self.cached_lines = highlight_lines(path, content);
        self.cached_sig = Some(sig);
    }
}

impl Render for FileInspectorView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.path.is_empty() {
            return div().into_any_element();
        }
        let (theme, content, persisted_cursor) = {
            let s = self.store.read(cx);
            let content = s
                .file_content_for_session(&self.session_id, &self.path)
                .map(str::to_string)
                .unwrap_or_else(|| format!("// File preview unavailable for {}\n", self.path));
            let cursor = s
                .sessions
                .get(&self.session_id)
                .filter(|sess| sess.open_file.as_deref() == Some(self.path.as_str()))
                .map(|sess| sess.cursor_line);
            (s.theme, content, cursor)
        };

        let path = self.path.clone();
        self.ensure_highlight_cache(&path, &content);
        let active_line = self
            .selected_line
            .or(persisted_cursor)
            .or_else(|| self.bound_focus_line.map(|n| n.max(1) as usize))
            .unwrap_or(1);

        let count = self.cached_lines.len();
        if count > 0 {
            let target_sig = (path.clone(), active_line);
            if self.last_scrolled_target.as_ref() != Some(&target_sig) {
                let target_idx = active_line.saturating_sub(1).min(count - 1);
                self.scroll
                    .scroll_to_item(target_idx, gpui::ScrollStrategy::Center);
                self.last_scrolled_target = Some(target_sig);
            }
        }

        let highlighted = self.cached_lines.clone();
        let store_click = self.store.clone();
        let session_click = self.session_id.clone();
        let path_click = path;
        let view_entity = cx.entity().clone();

        uniform_list("file-buffer-uniform-list", count, move |range, _, _| {
            range
                .map(|idx| {
                    let ln = idx + 1;
                    let is_cur = ln == active_line;
                    let spans = highlighted.get(idx).cloned().unwrap_or_default();
                    let st_c = store_click.clone();
                    let sid_c = session_click.clone();
                    let path_c = path_click.clone();
                    let view_c = view_entity.clone();
                    div()
                        .id(("file-buf-line", idx))
                        .cursor_pointer()
                        .flex()
                        .flex_row()
                        .items_center()
                        .h(theme.code_line_px())
                        .font_family(mono_font_family())
                        .text_size(theme.code_px())
                        .bg(if is_cur {
                            theme.control_highlight()
                        } else {
                            gpui::transparent_black()
                        })
                        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                            view_c.update(cx, |v, cx| {
                                v.selected_line = Some(ln);
                                v.last_scrolled_target = Some((path_c.clone(), ln));
                                cx.notify();
                            });
                            st_c.update(cx, |st, cx| {
                                st.set_scroll_and_cursor_for_session(
                                    &sid_c,
                                    Some(path_c.clone()),
                                    ln.saturating_sub(1),
                                    ln,
                                    1,
                                );
                                cx.notify();
                            });
                        })
                        .child(
                            div()
                                .w(theme.scaled(44.0))
                                .pr(theme.space(surco_tokens::Space::Md))
                                .flex()
                                .justify_end()
                                .text_color(if is_cur {
                                    theme.ink_muted()
                                } else {
                                    theme.ink_disabled()
                                })
                                .child(SharedString::from(ln.to_string())),
                        )
                        .child(render_syntax_spans(&spans, &theme))
                        .into_any_element()
                })
                .collect()
        })
        .track_scroll(&self.scroll)
        .flex_1()
        .w_full()
        .bg(theme.surface_base())
        .into_any_element()
    }
}

/// Renders one syntax-highlighted line using `surco_tokens::SyntaxPalette` colors.
fn render_syntax_spans(spans: &[SyntaxSpan], theme: &DesktopTheme) -> gpui::Div {
    let mut row = div().flex().flex_row().items_center().overflow_hidden();
    if spans.is_empty() {
        return row.child(" ");
    }
    for sp in spans {
        let color = sp
            .role
            .map_or_else(|| theme.ink_body(), |role| theme.syntax_color(role));
        row = row.child(
            div()
                .text_color(color)
                .child(SharedString::from(sp.text.clone())),
        );
    }
    row
}
