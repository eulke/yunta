//! Native GPUI text input implementing [`EntityInputHandler`] with full IME
//! composition, grapheme-safe cursor movement, clipboard editing, and undo/redo.
//!
//! Used across the Steer Composer, `Cmd+K` continuity search bar, and inline
//! review note composers without ever dropping drafts across live updates.

use std::ops::Range;

use gpui::{
    canvas, div, prelude::*, px, Bounds, ClipboardItem, Context, ElementInputHandler,
    EntityInputHandler, EventEmitter, FocusHandle, Focusable, KeyDownEvent, MouseButton,
    MouseDownEvent, Pixels, Point, Render, SharedString, Subscription, TextRun, UTF16Selection,
    Window,
};
use unicode_segmentation::UnicodeSegmentation;

use crate::actions::{EditCopy, EditCut, EditPaste, EditRedo, EditSelectAll, EditUndo};
use crate::theme::DesktopTheme;

/// Maximum undo history states retained per text input instance (`128`).
const MAX_UNDO_HISTORY: usize = 128;

/// Events emitted by [`TextInput`] to parent workstation views.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextInputEvent {
    Changed(String),
    Submitted(String),
    Cancelled,
    /// The focus left the field, carrying the text it holds: the person is done with it for
    /// now. Not [`Self::Submitted`], which is Enter on a field that submits.
    Left(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EditSnapshot {
    text: String,
    cursor: usize,
    anchor: usize,
}

/// Native GPUI single-line or multiline text field with full IME and editing support.
pub struct TextInput {
    focus: FocusHandle,
    placeholder: String,
    form_label: Option<String>,
    multiline: bool,
    submit_on_enter: bool,
    leave_on_outside_press: bool,
    disabled: bool,
    text: String,
    cursor: usize,
    anchor: usize,
    marked_range: Option<Range<usize>>,
    preferred_col: Option<usize>,
    undo_stack: Vec<EditSnapshot>,
    redo_stack: Vec<EditSnapshot>,
    last_bounds: Option<Bounds<Pixels>>,
    theme: DesktopTheme,
    /// Emits [`TextInputEvent::Left`] when the focus leaves the field. A blur listener needs
    /// the window, so the first render registers it.
    blur_listener: Option<Subscription>,
}

impl EventEmitter<TextInputEvent> for TextInput {}

impl Focusable for TextInput {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl TextInput {
    /// Creates a new [`TextInput`] with `placeholder` and `multiline` behavior.
    pub fn new(
        placeholder: impl Into<String>,
        multiline: bool,
        theme: DesktopTheme,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            focus: cx.focus_handle(),
            placeholder: placeholder.into(),
            form_label: None,
            multiline,
            submit_on_enter: true,
            leave_on_outside_press: false,
            disabled: false,
            text: String::new(),
            cursor: 0,
            anchor: 0,
            marked_range: None,
            preferred_col: None,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            last_bounds: None,
            theme,
            blur_listener: None,
        }
    }

    #[must_use]
    pub(crate) fn into_form_field(mut self, label: &str) -> Self {
        self.focus = self.focus.tab_stop(true);
        self.form_label = Some(label.to_string());
        self
    }

    /// Configures whether plain `Enter` emits [`TextInputEvent::Submitted`] (`true`)
    /// or inserts a newline (`false`, recommended for multiline YAML/code editors).
    #[must_use]
    pub fn with_submit_on_enter(mut self, submit_on_enter: bool) -> Self {
        self.submit_on_enter = submit_on_enter;
        self
    }

    /// Makes a press anywhere outside the focused field take the focus from it, so the parent
    /// hears [`TextInputEvent::Left`] whether the person clicks another field or anything else.
    #[must_use]
    pub fn with_leave_on_outside_press(mut self) -> Self {
        self.leave_on_outside_press = true;
        self
    }

    /// Updates the resolved [`DesktopTheme`] for rendering.
    pub fn set_theme(&mut self, theme: DesktopTheme) {
        self.theme = theme;
    }

    /// Sets whether editing is disabled (for example on finished or read-only sessions).
    pub fn set_disabled(&mut self, disabled: bool, placeholder: Option<String>) {
        self.disabled = disabled;
        if let Some(p) = placeholder {
            self.placeholder = p;
        }
    }

    /// Returns the current buffer text.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Returns the current byte cursor offset within [`Self::text`].
    #[must_use]
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Returns the ordered byte selection range within [`Self::text`].
    #[must_use]
    pub fn selection(&self) -> Range<usize> {
        self.selected_range()
    }

    /// Replaces the text programmatically without clobbering focus when unchanged.
    ///
    /// Clears undo/redo history whenever the buffer changes so programmatic tab or
    /// scope switches never leak prior entries into `Cmd+Z`.
    pub fn set_text(&mut self, value: String, cx: &mut Context<Self>) {
        if self.text == value {
            return;
        }
        self.text = value;
        let end = self.text.len();
        self.cursor = end;
        self.anchor = end;
        self.marked_range = None;
        self.preferred_col = None;
        self.undo_stack.clear();
        self.redo_stack.clear();
        cx.notify();
    }

    /// Replaces the text and unconditionally resets undo/redo history even when the
    /// new buffer equals the previous text (for explicit tab or scope switches).
    pub fn reset_text(&mut self, value: String, cx: &mut Context<Self>) {
        self.text = value;
        let end = self.text.len();
        self.cursor = end;
        self.anchor = end;
        self.marked_range = None;
        self.preferred_col = None;
        self.undo_stack.clear();
        self.redo_stack.clear();
        cx.notify();
    }

    /// Clears the buffer, cursor/selection, and undo/redo history.
    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.reset_text(String::new(), cx);
    }

    fn selected_range(&self) -> Range<usize> {
        let start = self.cursor.min(self.anchor).min(self.text.len());
        let end = self.cursor.max(self.anchor).min(self.text.len());
        start..end
    }

    fn push_undo(&mut self) {
        self.undo_stack.push(EditSnapshot {
            text: self.text.clone(),
            cursor: self.cursor,
            anchor: self.anchor,
        });
        if self.undo_stack.len() > MAX_UNDO_HISTORY {
            self.undo_stack.remove(0);
        }
        self.redo_stack.clear();
    }

    fn apply_edit(&mut self, range: Range<usize>, replacement: &str, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }
        self.push_undo();
        let start = clamp_char_boundary(&self.text, range.start);
        let end = clamp_char_boundary(&self.text, range.end.max(start));
        self.text.replace_range(start..end, replacement);
        let next_pos = start + replacement.len();
        self.cursor = next_pos;
        self.anchor = next_pos;
        self.marked_range = None;
        self.preferred_col = None;
        cx.emit(TextInputEvent::Changed(self.text.clone()));
        cx.notify();
    }

    /// Deletes the active selection or the previous grapheme cluster.
    pub fn backspace(&mut self, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }
        let sel = self.selected_range();
        if sel.start != sel.end {
            self.apply_edit(sel, "", cx);
            return;
        }
        if self.cursor == 0 {
            return;
        }
        let prev = prev_grapheme_boundary(&self.text, self.cursor);
        self.apply_edit(prev..self.cursor, "", cx);
    }

    /// Deletes the active selection or the next grapheme cluster.
    pub fn delete_forward(&mut self, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }
        let sel = self.selected_range();
        if sel.start != sel.end {
            self.apply_edit(sel, "", cx);
            return;
        }
        if self.cursor >= self.text.len() {
            return;
        }
        let next = next_grapheme_boundary(&self.text, self.cursor);
        self.apply_edit(self.cursor..next, "", cx);
    }

    /// Moves cursor left by one grapheme (or word when `by_word` is set).
    pub fn move_left(&mut self, extend: bool, by_word: bool, cx: &mut Context<Self>) {
        self.preferred_col = None;
        if !extend && self.cursor != self.anchor {
            let start = self.selected_range().start;
            self.cursor = start;
            self.anchor = start;
            cx.notify();
            return;
        }
        self.cursor = if by_word {
            prev_word_boundary(&self.text, self.cursor)
        } else {
            prev_grapheme_boundary(&self.text, self.cursor)
        };
        if !extend {
            self.anchor = self.cursor;
        }
        cx.notify();
    }

    /// Moves cursor right by one grapheme (or word when `by_word` is set).
    pub fn move_right(&mut self, extend: bool, by_word: bool, cx: &mut Context<Self>) {
        self.preferred_col = None;
        if !extend && self.cursor != self.anchor {
            let end = self.selected_range().end;
            self.cursor = end;
            self.anchor = end;
            cx.notify();
            return;
        }
        self.cursor = if by_word {
            next_word_boundary(&self.text, self.cursor)
        } else {
            next_grapheme_boundary(&self.text, self.cursor)
        };
        if !extend {
            self.anchor = self.cursor;
        }
        cx.notify();
    }

    /// Moves cursor up one logical line in multiline mode while preserving the preferred column.
    pub fn move_up(&mut self, extend: bool, cx: &mut Context<Self>) {
        let cursor = clamp_char_boundary(&self.text, self.cursor);
        let prefix = self.text.get(..cursor).unwrap_or("");
        let line_start = prefix.rfind('\n').map_or(0, |idx| idx + 1);
        let col = self
            .text
            .get(line_start..cursor)
            .unwrap_or("")
            .graphemes(true)
            .count();
        let target_col = self.preferred_col.unwrap_or(col);
        self.preferred_col = Some(target_col);

        self.cursor = if line_start == 0 {
            0
        } else {
            let prev_end = line_start - 1;
            let prev_start = self
                .text
                .get(..prev_end)
                .and_then(|s| s.rfind('\n'))
                .map_or(0, |idx| idx + 1);
            let prev_line = self.text.get(prev_start..prev_end).unwrap_or("");
            prev_start + byte_offset_for_grapheme_col(prev_line, target_col)
        };
        if !extend {
            self.anchor = self.cursor;
        }
        cx.notify();
    }

    /// Moves cursor down one logical line in multiline mode while preserving the preferred column.
    pub fn move_down(&mut self, extend: bool, cx: &mut Context<Self>) {
        let cursor = clamp_char_boundary(&self.text, self.cursor);
        let prefix = self.text.get(..cursor).unwrap_or("");
        let line_start = prefix.rfind('\n').map_or(0, |idx| idx + 1);
        let col = self
            .text
            .get(line_start..cursor)
            .unwrap_or("")
            .graphemes(true)
            .count();
        let target_col = self.preferred_col.unwrap_or(col);
        self.preferred_col = Some(target_col);

        let suffix = self.text.get(cursor..).unwrap_or("");
        let line_end = suffix
            .find('\n')
            .map_or(self.text.len(), |rel| cursor + rel);
        self.cursor = if line_end >= self.text.len() {
            self.text.len()
        } else {
            let next_start = line_end + 1;
            let next_end = self
                .text
                .get(next_start..)
                .and_then(|s| s.find('\n'))
                .map_or(self.text.len(), |rel| next_start + rel);
            let next_line = self.text.get(next_start..next_end).unwrap_or("");
            next_start + byte_offset_for_grapheme_col(next_line, target_col)
        };
        if !extend {
            self.anchor = self.cursor;
        }
        cx.notify();
    }

    /// Indents (`Tab`) or outdents (`Shift+Tab`) by two spaces in multiline editors.
    ///
    /// When a multiline selection spans more than one line, indents or outdents each
    /// selected line individually rather than replacing the selection with spaces.
    pub fn handle_tab(&mut self, shift: bool, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }
        let sel = self.selected_range();
        let spans_lines = !sel.is_empty()
            && self
                .text
                .get(sel.clone())
                .is_some_and(|slice| slice.contains('\n'));
        if spans_lines {
            let block_start = self
                .text
                .get(..sel.start)
                .and_then(|s| s.rfind('\n'))
                .map_or(0, |idx| idx + 1);
            // If the selection ends right after a newline (for example selecting `"a\n"` in
            // `"a\nb"`), exclude the unselected following line from block indentation while
            // keeping the trailing newline inside the restored selection so repeated `Tab`
            // presses stay in multiline block-indent mode.
            let excluded_trailing_newline =
                sel.end > sel.start && self.text.as_bytes().get(sel.end - 1) == Some(&b'\n');
            let effective_end = if excluded_trailing_newline {
                sel.end - 1
            } else {
                sel.end
            };
            let block_end = self
                .text
                .get(effective_end..)
                .and_then(|s| s.find('\n'))
                .map_or(self.text.len(), |rel| effective_end + rel);
            let block = self.text.get(block_start..block_end).unwrap_or("");
            let transformed: String = block
                .split('\n')
                .map(|line| {
                    if !shift {
                        format!("  {line}")
                    } else if let Some(rest) = line.strip_prefix("  ") {
                        rest.to_string()
                    } else if let Some(rest) =
                        line.strip_prefix(' ').or_else(|| line.strip_prefix('\t'))
                    {
                        rest.to_string()
                    } else {
                        line.to_string()
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            if transformed != block {
                let next_end = block_start + transformed.len();
                self.push_undo();
                self.text
                    .replace_range(block_start..block_end, &transformed);
                self.anchor = block_start;
                self.cursor = if excluded_trailing_newline && next_end < self.text.len() {
                    next_end + 1
                } else {
                    next_end
                };
                self.marked_range = None;
                self.preferred_col = None;
                cx.emit(TextInputEvent::Changed(self.text.clone()));
                cx.notify();
            }
            return;
        }
        if !shift {
            self.apply_edit(sel, "  ", cx);
            return;
        }
        let cursor = clamp_char_boundary(&self.text, self.cursor);
        let prefix = self.text.get(..cursor).unwrap_or("");
        let line_start = prefix.rfind('\n').map_or(0, |idx| idx + 1);
        let rest = self.text.get(line_start..).unwrap_or("");
        let remove_len = if rest.starts_with("  ") {
            2
        } else if rest.starts_with(' ') || rest.starts_with('\t') {
            1
        } else {
            0
        };
        if remove_len > 0 {
            self.apply_edit(line_start..line_start + remove_len, "", cx);
        }
    }

    /// Moves cursor to line start (`Home` / `Cmd+Left`).
    pub fn move_line_start(&mut self, extend: bool, cx: &mut Context<Self>) {
        self.preferred_col = None;
        let prefix = self.text.get(..self.cursor).unwrap_or("");
        self.cursor = prefix.rfind('\n').map_or(0, |idx| idx + 1);
        if !extend {
            self.anchor = self.cursor;
        }
        cx.notify();
    }

    /// Moves cursor to line end (`End` / `Cmd+Right`).
    pub fn move_line_end(&mut self, extend: bool, cx: &mut Context<Self>) {
        self.preferred_col = None;
        let suffix = self.text.get(self.cursor..).unwrap_or("");
        self.cursor = suffix
            .find('\n')
            .map_or(self.text.len(), |rel| self.cursor + rel);
        if !extend {
            self.anchor = self.cursor;
        }
        cx.notify();
    }

    /// Selects the entire text buffer.
    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        self.anchor = 0;
        self.cursor = self.text.len();
        cx.notify();
    }

    /// Copies the selected range (or entire text if nothing is selected) to the clipboard.
    pub fn copy(&mut self, cx: &mut Context<Self>) {
        let sel = self.selected_range();
        let slice = if sel.start != sel.end {
            self.text.get(sel).unwrap_or("")
        } else {
            self.text.as_str()
        };
        if !slice.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(slice.to_string()));
        }
    }

    /// Cuts the selected range to the clipboard.
    pub fn cut(&mut self, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }
        let sel = self.selected_range();
        if sel.start == sel.end {
            return;
        }
        if let Some(slice) = self.text.get(sel.clone()) {
            cx.write_to_clipboard(ClipboardItem::new_string(slice.to_string()));
        }
        self.apply_edit(sel, "", cx);
    }

    /// Pastes plain text from the clipboard at the current selection.
    pub fn paste_clipboard(&mut self, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }
        if let Some(raw) = cx.read_from_clipboard().and_then(|c| c.text()) {
            let cleaned = if self.multiline {
                raw
            } else {
                raw.replace(['\r', '\n'], " ")
            };
            let sel = self.selected_range();
            self.apply_edit(sel, &cleaned, cx);
        }
    }

    /// Reverts the last edit from the undo stack.
    pub fn undo(&mut self, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }
        let Some(prev) = self.undo_stack.pop() else {
            return;
        };
        self.redo_stack.push(EditSnapshot {
            text: self.text.clone(),
            cursor: self.cursor,
            anchor: self.anchor,
        });
        self.text = prev.text;
        self.cursor = prev.cursor.min(self.text.len());
        self.anchor = prev.anchor.min(self.text.len());
        self.marked_range = None;
        self.preferred_col = None;
        cx.emit(TextInputEvent::Changed(self.text.clone()));
        cx.notify();
    }

    /// Reapplies the last undone edit from the redo stack.
    pub fn redo(&mut self, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }
        let Some(next) = self.redo_stack.pop() else {
            return;
        };
        self.undo_stack.push(EditSnapshot {
            text: self.text.clone(),
            cursor: self.cursor,
            anchor: self.anchor,
        });
        self.text = next.text;
        self.cursor = next.cursor.min(self.text.len());
        self.anchor = next.anchor.min(self.text.len());
        self.marked_range = None;
        self.preferred_col = None;
        cx.emit(TextInputEvent::Changed(self.text.clone()));
        cx.notify();
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ks = &event.keystroke;
        let word_mod = if cfg!(target_os = "macos") {
            ks.modifiers.alt
        } else {
            ks.modifiers.control
        };

        // On macOS, Cmd+Left / Cmd+Right jump to line start / end.
        // On Linux/Windows, Ctrl+Left / Ctrl+Right fall through to `word_mod` below.
        if cfg!(target_os = "macos") && ks.modifiers.platform {
            match ks.key.as_str() {
                "left" => {
                    self.move_line_start(ks.modifiers.shift, cx);
                    cx.stop_propagation();
                    return;
                }
                "right" => {
                    self.move_line_end(ks.modifiers.shift, cx);
                    cx.stop_propagation();
                    return;
                }
                _ => return,
            }
        }

        // Let non-editing Ctrl/Cmd shortcuts propagate to workstation keybindings.
        if ks.modifiers.platform
            || (!cfg!(target_os = "macos")
                && ks.modifiers.control
                && !matches!(ks.key.as_str(), "left" | "right" | "backspace" | "delete"))
        {
            return;
        }

        match ks.key.as_str() {
            "backspace" => {
                self.backspace(cx);
                cx.stop_propagation();
            }
            "delete" => {
                self.delete_forward(cx);
                cx.stop_propagation();
            }
            "left" => {
                self.move_left(ks.modifiers.shift, word_mod, cx);
                cx.stop_propagation();
            }
            "right" => {
                self.move_right(ks.modifiers.shift, word_mod, cx);
                cx.stop_propagation();
            }
            "up" if self.multiline => {
                self.move_up(ks.modifiers.shift, cx);
                cx.stop_propagation();
            }
            "down" if self.multiline => {
                self.move_down(ks.modifiers.shift, cx);
                cx.stop_propagation();
            }
            "tab" if self.multiline && !self.disabled && self.form_label.is_none() => {
                self.handle_tab(ks.modifiers.shift, cx);
                cx.stop_propagation();
            }
            "home" => {
                self.move_line_start(ks.modifiers.shift, cx);
                cx.stop_propagation();
            }
            "end" => {
                self.move_line_end(ks.modifiers.shift, cx);
                cx.stop_propagation();
            }
            "enter" => {
                if self.multiline && (!self.submit_on_enter || ks.modifiers.shift) {
                    let sel = self.selected_range();
                    self.apply_edit(sel, "\n", cx);
                } else {
                    cx.emit(TextInputEvent::Submitted(self.text.clone()));
                }
                cx.stop_propagation();
            }
            "escape" => {
                cx.emit(TextInputEvent::Cancelled);
            }
            // Printable text, dead-key accents, and IME compositions flow strictly through
            // `EntityInputHandler::replace_text_in_range` / `replace_and_mark_text_in_range`
            // so Windows never double-types and macOS IME/dead keys work natively.
            _ => {}
        }
    }
    fn byte_index_for_point(&self, point: Point<Pixels>, window: &mut Window) -> usize {
        if self.text.is_empty() {
            return 0;
        }
        let Some(bounds) = self.last_bounds else {
            return self.cursor;
        };
        let pad = self.theme.space(surco_tokens::Space::Sm);
        let rel_x = (point.x - bounds.origin.x - pad).max(px(0.0));
        let rel_y = (point.y - bounds.origin.y - pad).max(px(0.0));

        let mut lines: Vec<(usize, &str)> = Vec::new();
        if self.multiline && self.text.contains('\n') {
            let mut offset = 0usize;
            for raw in self.text.split('\n') {
                lines.push((offset, raw));
                offset = offset.saturating_add(raw.len() + 1);
            }
        } else {
            lines.push((0, self.text.as_str()));
        }

        let line_stride =
            f32::from(self.theme.scaled(16.0) + self.theme.space(surco_tokens::Space::Xxs))
                .max(1.0);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let raw_idx = (f32::from(rel_y) / line_stride).floor().max(0.0) as usize;
        let line_idx = raw_idx.min(lines.len().saturating_sub(1));
        let Some(&(line_offset, line_text)) = lines.get(line_idx) else {
            return self.cursor;
        };
        if line_text.is_empty() {
            return clamp_char_boundary(&self.text, line_offset);
        }

        let font_size = self.theme.scaled(13.0);
        let run = TextRun {
            len: line_text.len(),
            font: window.text_style().font(),
            color: self.theme.ink_primary(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let shaped = window.text_system().shape_line(
            SharedString::from(line_text.to_string()),
            font_size,
            &[run],
            None,
        );
        let local_byte = shaped.closest_index_for_x(rel_x).min(line_text.len());
        clamp_char_boundary(&self.text, line_offset.saturating_add(local_byte))
    }
}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = utf16_range_to_utf8(&self.text, range_utf16);
        *adjusted_range = Some(utf8_range_to_utf16(&self.text, range.clone()));
        self.text.get(range).map(str::to_string)
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let sel = self.selected_range();
        Some(UTF16Selection {
            range: utf8_range_to_utf16(&self.text, sel),
            reversed: self.cursor < self.anchor,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|r| utf8_range_to_utf16(&self.text, r.clone()))
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.marked_range = None;
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = range_utf16
            .map(|r| utf16_range_to_utf8(&self.text, r))
            .or_else(|| self.marked_range.clone())
            .unwrap_or_else(|| self.selected_range());
        let cleaned = if self.multiline {
            text.to_string()
        } else {
            text.replace(['\r', '\n'], " ")
        };
        self.apply_edit(target, &cleaned, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.disabled {
            return;
        }
        let target = range_utf16
            .map(|r| utf16_range_to_utf8(&self.text, r))
            .or_else(|| self.marked_range.clone())
            .unwrap_or_else(|| self.selected_range());
        let start = clamp_char_boundary(&self.text, target.start);
        let end = clamp_char_boundary(&self.text, target.end.max(start));
        self.text.replace_range(start..end, new_text);
        let marked_end = start + new_text.len();
        self.marked_range = if new_text.is_empty() {
            None
        } else {
            Some(start..marked_end)
        };
        if let Some(rel_sel) = new_selected_range_utf16 {
            let local = utf16_range_to_utf8(new_text, rel_sel);
            self.anchor = start + local.start;
            self.cursor = start + local.end;
        } else {
            self.anchor = marked_end;
            self.cursor = marked_end;
        }
        cx.emit(TextInputEvent::Changed(self.text.clone()));
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(element_bounds)
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let byte_idx = self.byte_index_for_point(point, window);
        Some(utf8_to_utf16(&self.text, byte_idx))
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = utf16_range_to_utf8(&self.text, range_utf16);
        self.anchor = range.start;
        self.cursor = range.end;
        cx.notify();
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.text.encode_utf16().count())
    }

    fn accepts_text_input(&self, _window: &mut Window, _cx: &mut Context<Self>) -> bool {
        !self.disabled
    }
}

impl Render for TextInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.blur_listener.is_none() {
            let focus = self.focus.clone();
            self.blur_listener = Some(cx.on_blur(&focus, window, |this, _, cx| {
                cx.emit(TextInputEvent::Left(this.text.clone()));
            }));
        }
        let is_focused = self.focus.is_focused(window);
        let theme = self.theme;
        let entity = cx.entity().clone();
        let focus_handle = self.focus.clone();

        let border_col = if is_focused && !self.disabled {
            theme.border_focus()
        } else {
            theme.border_default()
        };

        let display_content = if self.text.is_empty() {
            div()
                .flex()
                .flex_row()
                .items_center()
                .when(is_focused && !self.disabled, |row| {
                    row.child(
                        div()
                            .w(px(1.5))
                            .h(theme.scaled(14.0))
                            .bg(theme.ink_primary()),
                    )
                })
                .child(
                    div()
                        .text_color(theme.ink_disabled())
                        .child(SharedString::from(self.placeholder.clone())),
                )
        } else {
            let ink = if self.disabled {
                theme.ink_muted()
            } else {
                theme.ink_primary()
            };
            let sel = self.selected_range();
            let marked = self.marked_range.clone();
            let cursor = clamp_char_boundary(&self.text, self.cursor);

            let render_line = |line_start: usize, line_text: &str| -> gpui::Div {
                let line_end = line_start + line_text.len();
                let mut cuts = vec![line_start, line_end];
                if cursor >= line_start && cursor <= line_end {
                    cuts.push(cursor);
                }
                if sel.start > line_start && sel.start < line_end {
                    cuts.push(sel.start);
                }
                if sel.end > line_start && sel.end < line_end {
                    cuts.push(sel.end);
                }
                if let Some(ref mk) = marked {
                    if mk.start > line_start && mk.start < line_end {
                        cuts.push(mk.start);
                    }
                    if mk.end > line_start && mk.end < line_end {
                        cuts.push(mk.end);
                    }
                }
                cuts.sort_unstable();
                cuts.dedup();

                let mut row = div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .overflow_hidden()
                    .h(theme.scaled(16.0));
                for pair in cuts.windows(2) {
                    let Some(&seg_start) = pair.first() else {
                        continue;
                    };
                    let Some(&seg_end) = pair.get(1) else {
                        continue;
                    };
                    if is_focused && !self.disabled && cursor == seg_start && sel.is_empty() {
                        row = row.child(
                            div()
                                .w(px(1.5))
                                .h(theme.scaled(14.0))
                                .bg(theme.ink_primary()),
                        );
                    }
                    if seg_end <= seg_start {
                        continue;
                    }
                    let local_s = seg_start.saturating_sub(line_start);
                    let local_e = seg_end.saturating_sub(line_start);
                    let slice = line_text.get(local_s..local_e).unwrap_or("");
                    if slice.is_empty() {
                        continue;
                    }
                    let in_sel = !sel.is_empty() && seg_start >= sel.start && seg_end <= sel.end;
                    let in_marked = marked
                        .as_ref()
                        .is_some_and(|mk| seg_start >= mk.start && seg_end <= mk.end);
                    let mut span = div()
                        .text_color(ink)
                        .child(SharedString::from(slice.to_string()));
                    if in_sel {
                        span = span.bg(theme.control_selected());
                    }
                    if in_marked {
                        span = span.border_b_1().border_color(theme.border_focus());
                    }
                    row = row.child(span);
                }
                if is_focused && !self.disabled && cursor == line_end && sel.is_empty() {
                    row = row.child(
                        div()
                            .w(px(1.5))
                            .h(theme.scaled(14.0))
                            .bg(theme.ink_primary()),
                    );
                }
                row
            };

            if self.multiline && self.text.contains('\n') {
                let mut col = div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .gap(self.theme.space(surco_tokens::Space::Xxs));
                let mut offset = 0usize;
                for raw_line in self.text.split('\n') {
                    col = col.child(render_line(offset, raw_line));
                    offset = offset.saturating_add(raw_line.len() + 1);
                }
                col
            } else {
                render_line(0, &self.text)
            }
        };

        // Register the GPUI IME input handler during paint.
        let ime_bridge = canvas(
            move |bounds, _, _| bounds,
            move |bounds, _, window, cx| {
                entity.update(cx, |this, _| {
                    this.last_bounds = Some(bounds);
                });
                window.handle_input(
                    &focus_handle,
                    ElementInputHandler::new(bounds, entity.clone()),
                    cx,
                );
            },
        )
        .size_full()
        .absolute()
        .top_0()
        .left_0();

        div()
            .id("yunta-text-input")
            .track_focus(&self.focus)
            .when_some(self.form_label.clone(), |input, label| {
                input
                    .role(if self.multiline {
                        gpui::Role::MultilineTextInput
                    } else {
                        gpui::Role::TextInput
                    })
                    .aria_label(label)
                    .aria_placeholder(self.placeholder.clone())
            })
            .relative()
            .flex()
            .items_start()
            .w_full()
            .min_h(theme.scaled(if self.multiline { 56.0 } else { 28.0 }))
            .px(self.theme.space(surco_tokens::Space::Sm))
            .py(self.theme.space(surco_tokens::Space::Sm))
            .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
            .bg(if self.disabled {
                theme.surface_subtle()
            } else {
                theme.surface_base()
            })
            .border_1()
            .border_color(border_col)
            .text_size(theme.scaled(13.0))
            .cursor_text()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    window.focus(&this.focus, cx);
                    let idx = this.byte_index_for_point(event.position, window);
                    this.cursor = idx;
                    if !event.modifiers.shift {
                        this.anchor = idx;
                    }
                    this.preferred_col = None;
                    cx.notify();
                }),
            )
            .when(self.leave_on_outside_press && is_focused, |field| {
                field.on_mouse_down_out(cx.listener(|this, _: &MouseDownEvent, window, cx| {
                    if this.focus.is_focused(window) {
                        window.blur(cx);
                    }
                }))
            })
            .on_key_down(cx.listener(Self::handle_key_down))
            .on_action(cx.listener(|this, _: &EditCut, _, cx| this.cut(cx)))
            .on_action(cx.listener(|this, _: &EditCopy, _, cx| this.copy(cx)))
            .on_action(cx.listener(|this, _: &EditPaste, _, cx| this.paste_clipboard(cx)))
            .on_action(cx.listener(|this, _: &EditSelectAll, _, cx| this.select_all(cx)))
            .on_action(cx.listener(|this, _: &EditUndo, _, cx| this.undo(cx)))
            .on_action(cx.listener(|this, _: &EditRedo, _, cx| this.redo(cx)))
            .child(ime_bridge)
            .child(display_content)
    }
}

fn clamp_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn byte_offset_for_grapheme_col(line: &str, target_col: usize) -> usize {
    if target_col == 0 {
        return 0;
    }
    for (col, (byte_idx, _)) in line.grapheme_indices(true).enumerate() {
        if col == target_col {
            return byte_idx;
        }
    }
    line.len()
}

fn prev_grapheme_boundary(s: &str, cursor: usize) -> usize {
    let prefix = s.get(..cursor.min(s.len())).unwrap_or("");
    prefix
        .grapheme_indices(true)
        .next_back()
        .map_or(0, |(idx, _)| idx)
}

fn next_grapheme_boundary(s: &str, cursor: usize) -> usize {
    let clamped = cursor.min(s.len());
    let suffix = s.get(clamped..).unwrap_or("");
    suffix
        .graphemes(true)
        .next()
        .map_or(s.len(), |g| clamped + g.len())
}

fn prev_word_boundary(s: &str, cursor: usize) -> usize {
    let clamped = clamp_char_boundary(s, cursor);
    let prefix = s.get(..clamped).unwrap_or("");
    let trimmed = prefix.trim_end();
    if trimmed.is_empty() {
        return 0;
    }
    trimmed
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map_or(0, |(idx, c)| idx + c.len_utf8())
}

fn next_word_boundary(s: &str, cursor: usize) -> usize {
    let clamped = cursor.min(s.len());
    let suffix = s.get(clamped..).unwrap_or("");
    let trimmed_start = suffix.len() - suffix.trim_start().len();
    let rest = suffix.get(trimmed_start..).unwrap_or("");
    rest.find(char::is_whitespace)
        .map_or(s.len(), |rel| clamped + trimmed_start + rel)
}

fn utf8_to_utf16(s: &str, byte_offset: usize) -> usize {
    let clamped = clamp_char_boundary(s, byte_offset);
    s.get(..clamped)
        .map_or(0, |prefix| prefix.encode_utf16().count())
}

fn utf16_to_utf8(s: &str, utf16_offset: usize) -> usize {
    let mut utf16 = 0usize;
    for (byte_idx, ch) in s.char_indices() {
        if utf16 >= utf16_offset {
            return byte_idx;
        }
        utf16 += ch.len_utf16();
    }
    s.len()
}

fn utf8_range_to_utf16(s: &str, range: Range<usize>) -> Range<usize> {
    utf8_to_utf16(s, range.start)..utf8_to_utf16(s, range.end)
}

fn utf16_range_to_utf8(s: &str, range: Range<usize>) -> Range<usize> {
    utf16_to_utf8(s, range.start)..utf16_to_utf8(s, range.end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prev_word_boundary_respects_multibyte_unicode_whitespace() {
        // Non-breaking space (2 bytes) and ideographic space (3 bytes).
        let text = "alpha\u{00A0}beta\u{3000}gamma";
        let end = text.len();
        let before_gamma = prev_word_boundary(text, end);
        assert!(text.is_char_boundary(before_gamma));
        assert_eq!(text.get(before_gamma..), Some("gamma"));

        let before_beta = prev_word_boundary(text, before_gamma);
        assert!(text.is_char_boundary(before_beta));
        assert_eq!(text.get(before_beta..before_gamma), Some("beta\u{3000}"));

        let before_alpha = prev_word_boundary(text, before_beta);
        assert_eq!(before_alpha, 0);
    }

    #[test]
    fn utf16_utf8_roundtrip_handles_emoji_and_cjk() {
        let sample = "a😀中b";
        for (byte_idx, _) in sample.char_indices() {
            let u16_pos = utf8_to_utf16(sample, byte_idx);
            let round = utf16_to_utf8(sample, u16_pos);
            assert_eq!(round, byte_idx);
        }
        let end_u16 = utf8_to_utf16(sample, sample.len());
        assert_eq!(utf16_to_utf8(sample, end_u16), sample.len());
    }

    #[test]
    fn grapheme_and_next_word_boundaries_stay_on_char_boundaries() {
        let sample = "hello\u{00A0}world  test";
        let w1 = next_word_boundary(sample, 0);
        assert_eq!(sample.get(..w1), Some("hello"));
        let w2 = next_word_boundary(sample, w1);
        assert_eq!(sample.get(w1..w2), Some("\u{00A0}world"));
        let g = prev_grapheme_boundary("café", "café".len());
        assert_eq!("café".get(..g), Some("caf"));
    }
}
