//! The lines of code of the evidence, and the other rows a person points at.
//!
//! A line is an option of the page's list and no stop of Tab: a file has thousands. The page has
//! the focus and the arrows move the line that is pointed at.

use gpui::{
    combine_highlights, div, prelude::*, px, AnyElement, BoxShadow, ClickEvent, Context, Div,
    FontWeight, HighlightStyle, MouseButton, MouseDownEvent, Role, SharedString, StyledText,
};

use super::super::evidence::code::{reaching, CodeLine};
use super::super::piece::Does;
use super::super::RunWindowView;
use crate::syntax::DiffLineKind;
use crate::theme::{mono_font_family, DesktopTheme};
use crate::views::components::Icon;

/// Five digits fit: the longest file a page shows has as many lines as that.
const NUMBER_WIDTH: f32 = 38.;

/// `+` or `−`.
const SIGN_WIDTH: f32 = 14.;

/// `+36 −4 · moved from src/old.rs`
pub(super) fn counts(added: usize, removed: usize, beside: &SharedString, t: &DesktopTheme) -> Div {
    div()
        .flex()
        .flex_wrap()
        .gap_x(t.scaled(6.))
        .text_size(t.scaled(13.))
        .text_color(t.ink_muted())
        .child(
            div()
                .text_color(t.tone_success_fg())
                .child(SharedString::from(format!("+{added}"))),
        )
        .child(
            div()
                .text_color(t.tone_danger_fg())
                .child(SharedString::from(format!("−{removed}"))),
        )
        .child(beside.clone())
}

/// The letters of a line, in the colors of its language and with what changed in it marked.
fn letters(line: &CodeLine, t: &DesktopTheme) -> StyledText {
    let mut at = 0;
    let mut colors = Vec::with_capacity(line.spans.len());
    for span in &line.spans {
        let range = at..at + span.text.len();
        at = range.end;
        if let Some(role) = span.role {
            let style = HighlightStyle {
                color: Some(t.syntax_color(role)),
                ..HighlightStyle::default()
            };
            colors.push((range, style));
        }
    }
    // The colors are of the same letters, or of none: a line nobody could read keeps its text.
    if at != line.text.len() {
        colors.clear();
    }
    let ink = if line.kind == DiffLineKind::Removed {
        t.diff_removed_fg()
    } else {
        t.diff_added_fg()
    };
    let mark = line.emphasis.clone().map(|range| {
        let style = HighlightStyle {
            background_color: Some(ink.opacity(0.22)),
            ..HighlightStyle::default()
        };
        (range, style)
    });
    StyledText::new(line.text.clone()).with_highlights(combine_highlights(colors, mark))
}

const fn sign(kind: DiffLineKind) -> (&'static str, &'static str) {
    match kind {
        DiffLineKind::Added => ("+", "added"),
        DiffLineKind::Removed => ("−", "removed"),
        _ => ("", ""),
    }
}

impl RunWindowView {
    fn is_pointed_at(&self, line: &CodeLine, cx: &Context<Self>) -> bool {
        let screen = self.store.read(cx).run_screen(&self.run);
        let pointed = screen.and_then(|screen| screen.pointed());
        pointed.is_some_and(|pointed| line.is_in(pointed))
    }

    /// One line as a person reads it and points at it: its number, its sign and its letters.
    fn line(
        &self,
        id: SharedString,
        line: &CodeLine,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let fill = match line.kind {
            DiffLineKind::Added => Some(t.diff_added_bg()),
            DiffLineKind::Removed => Some(t.diff_removed_bg()),
            _ => None,
        };
        let row = div()
            .id(id.clone())
            .w_full()
            .flex()
            .items_start()
            .pr(t.scaled(12.))
            .font_family(mono_font_family())
            .text_size(t.scaled(12.))
            .line_height(t.scaled(22.))
            .text_color(t.ink_body());
        let Some(place) = line.place() else {
            return row
                .role(Role::Label)
                .aria_label(line.text.clone())
                .pl(t.scaled(12.))
                .text_color(t.ink_muted())
                .child(line.text.clone())
                .into_any_element();
        };
        let chosen = self.is_pointed_at(line, cx);
        let (mark, how) = sign(line.kind);
        let label = format!("{} {how} {}", line.number, line.text.trim());
        let selector = id.to_string();
        let ring = vec![BoxShadow::new(px(0.), px(0.), t.border_focus())
            .spread_radius(px(1.))
            .inset()];
        row.role(Role::ListBoxOption)
            .aria_label(label)
            .aria_selected(chosen)
            .when(chosen && self.reads_code, |row| {
                row.aria_active_descendant()
            })
            .debug_selector(move || selector.clone())
            .cursor_pointer()
            .map(|row| match fill {
                _ if chosen => row.bg(t.tone_accent_bg()),
                Some(fill) => row.bg(fill),
                None => row,
            })
            .hover(|row| row.shadow(ring))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|view, _: &MouseDownEvent, window, cx| {
                    // The arrows go on from here.
                    view.evidence_focus.focus(window, cx);
                    window.prevent_default();
                }),
            )
            .on_click(cx.listener(move |view, event: &ClickEvent, window, cx| {
                let screen = view.store.read(cx).run_screen(&view.run);
                let pointed = screen.and_then(|screen| screen.pointed()).cloned();
                let at = match pointed {
                    Some(pointed) if event.modifiers().shift => Some(reaching(&pointed, &place)),
                    // Pressing the one chosen lets it go.
                    Some(pointed) if pointed == place => None,
                    _ => Some(place.clone()),
                };
                view.does(&Does::Point(at), window, cx);
            }))
            .child(
                div()
                    .flex_shrink_0()
                    .w(t.scaled(NUMBER_WIDTH))
                    .pr(t.scaled(10.))
                    .text_right()
                    .text_color(t.ink_muted())
                    .child(SharedString::from(line.number.to_string())),
            )
            .child(div().flex_shrink_0().w(t.scaled(SIGN_WIDTH)).child(mark))
            .child(div().flex_1().min_w_0().child(letters(line, t)))
            .into_any_element()
    }

    pub(super) fn code_line(
        &self,
        key: &SharedString,
        line: &CodeLine,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        self.line(key.clone(), line, t, cx)
    }

    /// A line as the base has it, and beside it what took its place.
    pub(super) fn split_line(
        &self,
        key: &SharedString,
        (left, right): &(Option<CodeLine>, Option<CodeLine>),
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let side = |line: &Option<CodeLine>, name: &str| {
            let half = div().flex_1().min_w_0();
            match line {
                Some(line) => half.child(self.line(format!("{key}/{name}").into(), line, t, cx)),
                None => half.bg(t.surface_subtle()),
            }
        };
        div()
            .w_full()
            .flex()
            .items_stretch()
            .child(side(left, "base"))
            .child(div().flex_shrink_0().w(px(1.)).bg(t.border_subtle()))
            .child(side(right, "head"))
            .into_any_element()
    }

    /// Lines that rest folded, as one row of the code.
    pub(super) fn folded(
        &mut self,
        key: &SharedString,
        says: &SharedString,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let turn = Does::Turn {
            row: key.clone(),
            open: true,
        };
        self.control(key, Role::Button, format!("Show {says}"), &turn, t, cx)
            .aria_expanded(false)
            .w_full()
            .flex()
            .items_center()
            .gap(t.scaled(8.))
            .min_h(t.scaled(24.))
            .px(t.scaled(14.))
            .bg(t.surface_subtle())
            .font_family(mono_font_family())
            .text_size(t.scaled(12.))
            .text_color(t.ink_muted())
            .hover(|row| row.bg(t.control_highlight()))
            .child(Icon::Next.draw(t, 14., t.ink_muted()))
            .child(div().min_w_0().truncate().child(says.clone()))
            .into_any_element()
    }

    /// One of the risks, or of what a plan leaves out.
    pub(super) fn pointable(
        &mut self,
        key: &SharedString,
        words: &SharedString,
        chosen: bool,
        does: &Does,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        self.control(key, Role::Button, words.clone(), does, t, cx)
            .aria_toggled(chosen.into())
            .w_full()
            .flex()
            .gap(t.scaled(8.))
            .px(t.scaled(6.))
            .mx(t.scaled(-6.))
            .py(t.scaled(3.))
            .rounded(t.scaled(6.))
            .text_size(t.scaled(13.))
            .line_height(t.scaled(20.))
            .text_color(t.ink_body())
            .map(|row| {
                if chosen {
                    row.bg(t.tone_accent_bg())
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(t.ink_primary())
                } else {
                    row.hover(|row| row.bg(t.control_highlight()))
                }
            })
            .child(div().flex_shrink_0().text_color(t.ink_muted()).child("•"))
            .child(div().flex_1().min_w_0().child(words.clone()))
            .into_any_element()
    }
}
