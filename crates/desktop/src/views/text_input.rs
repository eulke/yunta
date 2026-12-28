//! Native GPUI text input implementing [`EntityInputHandler`] with full IME
//! composition, grapheme-safe cursor movement, clipboard editing, and undo/redo.
//!
//! Every field a person writes in is one of these, so a draft, its undo history and its caret
//! survive the updates that repaint the view around it. This module holds what is written and
//! what the keys do; [`painted`] lays it out in rows and paints it.

mod painted;
#[cfg(test)]
mod tests;

use std::ops::Range;

use gpui::{
    div, point, prelude::*, px, Bounds, ClipboardItem, Context, EntityInputHandler, EventEmitter,
    FocusHandle, Focusable, KeyDownEvent, MouseButton, MouseDownEvent, Pixels, Point, Render,
    SharedString, Size, Subscription, UTF16Selection, Window,
};
use unicode_segmentation::UnicodeSegmentation;

use self::painted::{row_of, rows, Aim, Extent, Painted, PaintedText, Row};

use crate::actions::{EditCopy, EditCut, EditPaste, EditRedo, EditSelectAll, EditUndo};
use crate::theme::DesktopTheme;

/// Maximum undo history states retained per text input instance (`128`).
const MAX_UNDO_HISTORY: usize = 128;

/// The letters of a form field are the size of the labels beside them.
const FIELD_LETTER: f32 = 13.0;

/// The rows of a field leave the letters air without parting a paragraph.
const FIELD_LINE: f32 = 18.0;

/// Two rows show a person that the field takes more than one line.
const FIELD_LEAST_HEIGHT: f32 = 38.0;

/// Ten rows read without scrolling. Past them the text scrolls inside its field, so the rest of
/// the form stays where it is.
const FIELD_MOST_HEIGHT: f32 = 192.0;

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
    /// What stands beside the field about its text.
    said: Option<String>,
    /// Whether `said` is what is wrong with the text.
    wrong: bool,
    multiline: bool,
    submit_on_enter: bool,
    disabled: bool,
    text: String,
    cursor: usize,
    anchor: usize,
    marked_range: Option<Range<usize>>,
    /// What up and down keep aiming at until the caret moves another way.
    aim: Option<Aim>,
    undo_stack: Vec<EditSnapshot>,
    redo_stack: Vec<EditSnapshot>,
    extent: Extent,
    /// Whether the field draws its own frame. A field without one is a part of a box that does.
    framed: bool,
    letter: f32,
    line: f32,
    painted: Option<Painted>,
    scroll: Point<Pixels>,
    furthest_scroll: Point<Pixels>,
    /// The caret moved after the last frame that showed it, so the next one scrolls to it.
    caret_to_show: bool,
    theme: DesktopTheme,
    /// Whether the focus selects the whole text, so what is written takes its place.
    selects_on_focus: bool,
    /// Hears the focus come and go, which emits [`TextInputEvent::Left`]. It needs the window, so
    /// the first render registers it.
    focus_listeners: Option<[Subscription; 2]>,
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
            said: None,
            wrong: false,
            multiline,
            submit_on_enter: true,
            disabled: false,
            text: String::new(),
            cursor: 0,
            anchor: 0,
            marked_range: None,
            aim: None,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            extent: if multiline {
                Extent::Text {
                    least: FIELD_LEAST_HEIGHT,
                    most: FIELD_MOST_HEIGHT,
                }
            } else {
                Extent::Line
            },
            framed: true,
            letter: FIELD_LETTER,
            line: FIELD_LINE,
            painted: None,
            scroll: Point::default(),
            furthest_scroll: Point::default(),
            caret_to_show: false,
            theme,
            selects_on_focus: false,
            focus_listeners: None,
        }
    }

    #[must_use]
    pub(crate) fn into_form_field(mut self, label: &str) -> Self {
        self.focus = self.focus.tab_stop(true);
        self.form_label = Some(label.to_string());
        self
    }

    /// Names a form field for someone who does not see it.
    pub(crate) fn set_form_label(&mut self, label: &str, cx: &mut Context<Self>) {
        if self.form_label.as_deref() != Some(label) {
            self.form_label = Some(label.to_string());
            cx.notify();
        }
    }

    /// What the field reads while it is empty.
    pub(crate) fn set_placeholder(&mut self, placeholder: impl Into<String>) {
        self.placeholder = placeholder.into();
    }

    /// Says `said`, which stands beside the field, to who hears it. When it is what is `wrong` with
    /// the text, the frame shows it.
    pub(crate) fn set_said(&mut self, said: Option<String>, wrong: bool) {
        self.said = said;
        self.wrong = wrong;
    }

    /// Shows the text in letters of `letter` pixels on rows of `line`, without a frame of its
    /// own, for a box that draws one around more than this field.
    #[must_use]
    pub(crate) fn plain(mut self, letter: f32, line: f32) -> Self {
        self.framed = false;
        self.letter = letter;
        self.line = line;
        self
    }

    /// Makes the field as tall as its text between `least` and `most`, past which the text
    /// scrolls inside it.
    pub(crate) fn set_growing(&mut self, least: f32, most: f32) {
        self.extent = Extent::Text { least, most };
    }

    /// Fills the container with lines that do not wrap, for source whose indentation is read in
    /// columns.
    #[must_use]
    pub(crate) fn for_source(mut self) -> Self {
        self.extent = Extent::Source;
        self
    }

    /// Configures whether plain `Enter` emits [`TextInputEvent::Submitted`] (`true`)
    /// or inserts a newline (`false`, recommended for multiline YAML/code editors).
    #[must_use]
    pub fn with_submit_on_enter(mut self, submit_on_enter: bool) -> Self {
        self.submit_on_enter = submit_on_enter;
        self
    }

    /// Selects the whole text as the focus comes, for a value that a person writes anew.
    #[must_use]
    pub(crate) fn with_text_selected_on_focus(mut self) -> Self {
        self.selects_on_focus = true;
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
        self.reset_text(value, cx);
    }

    /// Replaces the text and unconditionally resets undo/redo history even when the
    /// new buffer equals the previous text (for explicit tab or scope switches).
    pub fn reset_text(&mut self, value: String, cx: &mut Context<Self>) {
        self.text = value;
        let end = self.text.len();
        self.cursor = end;
        self.anchor = end;
        self.marked_range = None;
        self.aim = None;
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.scroll = Point::default();
        // Source is read from its first line; any other text goes on where it ends.
        self.caret_to_show = self.extent != Extent::Source;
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
        self.aim = None;
        cx.emit(TextInputEvent::Changed(self.text.clone()));
        self.show_caret(cx);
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
        let target = if !extend && self.cursor != self.anchor {
            self.selected_range().start
        } else if by_word {
            prev_word_boundary(&self.text, self.cursor)
        } else {
            prev_grapheme_boundary(&self.text, self.cursor)
        };
        self.place_caret(target, extend, cx);
    }

    /// Moves cursor right by one grapheme (or word when `by_word` is set).
    pub fn move_right(&mut self, extend: bool, by_word: bool, cx: &mut Context<Self>) {
        let target = if !extend && self.cursor != self.anchor {
            self.selected_range().end
        } else if by_word {
            next_word_boundary(&self.text, self.cursor)
        } else {
            next_grapheme_boundary(&self.text, self.cursor)
        };
        self.place_caret(target, extend, cx);
    }

    /// The rows the caret moves over: the painted ones, or one for each line while the text
    /// changed after the last frame.
    fn rows(&self) -> Vec<Row> {
        let painted = self
            .painted
            .as_ref()
            .filter(|painted| !self.text.is_empty() && painted.text == self.text);
        rows(&self.text, painted.map(|painted| painted.lines.as_slice()))
    }

    /// Moves the caret up one row, keeping the column it left across shorter rows. From the
    /// first row it goes to the start of the text.
    pub fn move_up(&mut self, extend: bool, cx: &mut Context<Self>) {
        self.move_by_row(extend, cx, |at| at.checked_sub(1), 0);
    }

    /// Moves the caret down one row, keeping the column it left across shorter rows. From the
    /// last row it goes to the end of the text.
    pub fn move_down(&mut self, extend: bool, cx: &mut Context<Self>) {
        self.move_by_row(extend, cx, |at| at.checked_add(1), self.text.len());
    }

    fn move_by_row(
        &mut self,
        extend: bool,
        cx: &mut Context<Self>,
        next: impl Fn(usize) -> Option<usize>,
        past_the_rows: usize,
    ) {
        let rows = self.rows();
        let cursor = clamp_char_boundary(&self.text, self.cursor);
        let at = row_of(&rows, cursor);
        let Some(aim) = self
            .aim
            .or_else(|| rows.get(at).map(|row| row.aim_of(cursor, &self.text)))
        else {
            return;
        };
        let target = next(at)
            .and_then(|at| rows.get(at))
            .map_or(past_the_rows, |row| row.index_at(aim, &self.text));
        self.place_caret(target, extend, cx);
        self.aim = Some(aim);
    }

    fn place_caret(&mut self, index: usize, extend: bool, cx: &mut Context<Self>) {
        self.aim = None;
        self.cursor = index;
        if !extend {
            self.anchor = index;
        }
        self.show_caret(cx);
    }

    fn show_caret(&mut self, cx: &mut Context<Self>) {
        self.caret_to_show = true;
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
                self.aim = None;
                cx.emit(TextInputEvent::Changed(self.text.clone()));
                self.show_caret(cx);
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

    /// Moves the caret to the start of its row (`Home` / `Cmd+Left`).
    pub fn move_line_start(&mut self, extend: bool, cx: &mut Context<Self>) {
        let rows = self.rows();
        if let Some(row) = rows.get(row_of(&rows, self.cursor)) {
            self.place_caret(row.start(), extend, cx);
        }
    }

    /// Moves the caret to the end of its row (`End` / `Cmd+Right`).
    pub fn move_line_end(&mut self, extend: bool, cx: &mut Context<Self>) {
        let rows = self.rows();
        if let Some(row) = rows.get(row_of(&rows, self.cursor)) {
            self.place_caret(row.end(&self.text), extend, cx);
        }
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
        self.aim = None;
        cx.emit(TextInputEvent::Changed(self.text.clone()));
        self.show_caret(cx);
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
        self.aim = None;
        cx.emit(TextInputEvent::Changed(self.text.clone()));
        self.show_caret(cx);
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

    fn byte_index_for_point(&self, at: Point<Pixels>) -> usize {
        let Some(painted) = &self.painted else {
            return self.cursor;
        };
        let rows = self.rows();
        let down = (at.y - painted.origin.y).max(px(0.));
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let row = (down / painted.line_height).floor() as usize;
        rows.get(row.min(rows.len().saturating_sub(1)))
            .map_or(self.cursor, |row| {
                row.index_at(Aim::Across(at.x - painted.origin.x), &self.text)
            })
    }

    /// Where the text is scrolled to in a frame that shows `visible` of `content`: as the person
    /// left it, or the least away from there that shows a caret that moved.
    fn scroll_to_show(
        &mut self,
        caret: Option<Bounds<Pixels>>,
        content: Size<Pixels>,
        visible: Size<Pixels>,
    ) -> Point<Pixels> {
        let mut to = self.scroll;
        if let Some(caret) = caret.filter(|_| std::mem::take(&mut self.caret_to_show)) {
            to = point(
                to.x.max(caret.right() - visible.width).min(caret.left()),
                to.y.max(caret.bottom() - visible.height).min(caret.top()),
            );
        }
        self.furthest_scroll = point(
            (content.width - visible.width).max(px(0.)),
            (content.height - visible.height).max(px(0.)),
        );
        self.scroll = self.within_text(to);
        self.scroll
    }

    fn within_text(&self, scroll: Point<Pixels>) -> Point<Pixels> {
        point(
            scroll.x.clamp(px(0.), self.furthest_scroll.x),
            scroll.y.clamp(px(0.), self.furthest_scroll.y),
        )
    }

    /// Scrolls the text inside its field, and says whether there was any left to show.
    fn scroll_by(&mut self, delta: Point<Pixels>, cx: &mut Context<Self>) -> bool {
        let to = self.within_text(self.scroll - delta);
        let moved = to != self.scroll;
        if moved {
            self.scroll = to;
            cx.notify();
        }
        moved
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
        self.show_caret(cx);
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        // The list of an input method opens beside this, so it is the caret and not the field.
        Some(
            self.painted
                .as_ref()
                .map_or(element_bounds, |painted| painted.caret),
        )
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let byte_idx = self.byte_index_for_point(point);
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
        self.show_caret(cx);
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
        if self.focus_listeners.is_none() {
            let focus = self.focus.clone();
            let comes = cx.on_focus(&focus, window, |this, _, cx| {
                if this.selects_on_focus {
                    this.select_all(cx);
                }
            });
            let goes = cx.on_blur(&focus, window, |this, _, cx| {
                cx.emit(TextInputEvent::Left(this.text.clone()));
            });
            self.focus_listeners = Some([comes, goes]);
        }
        let is_focused = self.focus.is_focused(window);
        let theme = self.theme;
        let selection = self.selected_range();
        let writes = is_focused && !self.disabled;
        let heights = match self.extent {
            Extent::Text { least, most } => (theme.scaled(least), theme.scaled(most)),
            Extent::Line | Extent::Source => <(Pixels, Pixels)>::default(),
        };
        let text = PaintedText {
            input: cx.entity(),
            text: SharedString::from(self.text.clone()),
            placeholder: SharedString::from(self.placeholder.clone()),
            extent: self.extent,
            letter: theme.scaled(self.letter),
            line_height: theme.scaled(self.line),
            heights,
            ink: if self.disabled && self.framed {
                theme.ink_muted()
            } else {
                theme.ink_primary()
            },
            placeholder_ink: if self.framed {
                theme.ink_disabled()
            } else {
                theme.ink_muted()
            },
            caret_ink: (writes && selection.is_empty()).then(|| theme.ink_primary()),
            cursor: clamp_char_boundary(&self.text, self.cursor),
            selection,
            selection_fill: theme.control_selected(),
            marked: self.marked_range.clone(),
            marked_ink: theme.border_focus(),
        };
        let fills = self.extent == Extent::Source;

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
                    .aria_value(self.text.clone())
                    .aria_placeholder(self.placeholder.clone())
                    .when_some(self.said.clone(), |input, said| {
                        input.aria_description(said)
                    })
            })
            .flex()
            .w_full()
            .when(fills, |field| field.h_full())
            .when(self.framed, |field| {
                field
                    .px(theme.space(surco_tokens::Space::Sm))
                    .py(theme.space(surco_tokens::Space::Sm))
                    .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                    .bg(if self.disabled {
                        theme.surface_subtle()
                    } else {
                        theme.surface_base()
                    })
                    .border_1()
                    .border_color(if self.wrong {
                        theme.tone_danger_fg()
                    } else if writes {
                        theme.border_focus()
                    } else {
                        theme.border_default()
                    })
            })
            .cursor_text()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    window.focus(&this.focus, cx);
                    let index = this.byte_index_for_point(event.position);
                    this.place_caret(index, event.modifiers.shift, cx);
                }),
            )
            .on_key_down(cx.listener(Self::handle_key_down))
            .on_action(cx.listener(|this, _: &EditCut, _, cx| this.cut(cx)))
            .on_action(cx.listener(|this, _: &EditCopy, _, cx| this.copy(cx)))
            .on_action(cx.listener(|this, _: &EditPaste, _, cx| this.paste_clipboard(cx)))
            .on_action(cx.listener(|this, _: &EditSelectAll, _, cx| this.select_all(cx)))
            .on_action(cx.listener(|this, _: &EditUndo, _, cx| this.undo(cx)))
            .on_action(cx.listener(|this, _: &EditRedo, _, cx| this.redo(cx)))
            .child(text)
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
