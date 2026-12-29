//! What a person sees while they write in a [`TextInput`] in a window: where the caret stands,
//! how tall the field is and what part of the text is in sight.

use gpui::{
    div, point, prelude::*, px, Context, Entity, Modifiers, Pixels, ScrollDelta, ScrollEvent,
    TestAppContext, VisualTestContext, Window,
};

use super::{
    next_word_boundary, prev_grapheme_boundary, prev_word_boundary, utf16_to_utf8, utf8_to_utf16,
    TextInput,
};
use crate::theme::{DesktopTheme, ThemeMode};

/// The test font paints every letter this wide for each pixel of its size.
const LETTER_WIDTH: f32 = 0.6;

struct Page {
    field: Entity<TextInput>,
    width: Pixels,
}

impl Render for Page {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().flex().items_start().child(
            div()
                .debug_selector(|| "field".to_string())
                .w(self.width)
                .child(self.field.clone()),
        )
    }
}

/// A plain field of ten letters of 10 pixels on rows of 20, from one row to four.
fn page(cx: &mut TestAppContext) -> (Entity<TextInput>, &mut VisualTestContext) {
    let theme = DesktopTheme::new(ThemeMode::Light, gpui::WindowAppearance::Light, 1.0);
    let (page, cx) = cx.add_window_view(|window, cx| {
        let field = cx.new(|cx| {
            let mut field = TextInput::new("Write", true, theme, cx)
                .with_submit_on_enter(false)
                .into_form_field("Text")
                .plain(10., 20.);
            field.set_growing(20., 80.);
            field
        });
        window.focus(&field.read(cx).focus.clone(), cx);
        Page {
            field,
            width: px(10. * 10. * LETTER_WIDTH),
        }
    });
    let field = page.read_with(cx, |page, _| page.field.clone());
    (field, cx)
}

fn write(field: &Entity<TextInput>, text: &str, cx: &mut VisualTestContext) {
    field.update(cx, |field, cx| field.reset_text(text.to_string(), cx));
    cx.run_until_parked();
}

fn height(cx: &mut VisualTestContext) -> Option<Pixels> {
    cx.debug_bounds("field").map(|bounds| bounds.size.height)
}

/// The caret's top left corner within the field, in letters and rows.
fn caret(field: &Entity<TextInput>, cx: &mut VisualTestContext) -> Option<(f32, f32)> {
    let page = cx.debug_bounds("field")?.origin;
    let caret = field.read_with(cx, |field, _| field.painted.as_ref().map(|it| it.caret))?;
    let at = caret.origin - page;
    Some((
        (f32::from(at.x) / (10. * LETTER_WIDTH)).round(),
        (f32::from(at.y) / 20.).floor(),
    ))
}

#[gpui::test]
fn a_field_grows_with_its_wrapped_text_up_to_its_most_and_then_scrolls_to_the_caret(
    cx: &mut TestAppContext,
) {
    let (field, cx) = page(cx);
    assert_eq!(height(cx), Some(px(20.)), "an empty field is its least");

    write(&field, "one two three four", cx);
    assert_eq!(height(cx), Some(px(40.)), "one two / three four");
    assert_eq!(caret(&field, cx), Some((10., 1.)));

    write(&field, "a\nb\nc\nd\ne\nf", cx);
    assert_eq!(height(cx), Some(px(80.)), "four of the six rows");
    assert_eq!(caret(&field, cx), Some((1., 3.)), "the caret is in sight");

    for _ in 0..5 {
        cx.simulate_keystrokes("up");
    }
    assert_eq!(caret(&field, cx), Some((1., 0.)), "the text follows it up");
}

#[gpui::test]
fn the_wheel_scrolls_the_text_and_not_the_caret(cx: &mut TestAppContext) {
    let (field, cx) = page(cx);
    write(&field, "a\nb\nc\nd\ne\nf", cx);
    let middle = point(px(10.), px(40.));
    let wheel = |rows: f32| ScrollEvent {
        position: middle,
        delta: ScrollDelta::Pixels(point(px(0.), px(20. * rows))),
        ..Default::default()
    };
    cx.simulate_mouse_move(middle, None, Modifiers::default());
    cx.simulate_event(wheel(2.));
    assert_eq!(caret(&field, cx), Some((1., 5.)), "below what is in sight");
    assert_eq!(field.read_with(cx, |field, _| field.cursor()), 11);

    cx.simulate_input("!");
    assert_eq!(caret(&field, cx), Some((2., 3.)), "writing shows it again");
}

#[gpui::test]
fn keys_move_the_caret_by_the_rows_a_person_sees(cx: &mut TestAppContext) {
    let (field, cx) = page(cx);
    // "one two / three four / five"
    write(&field, "one two three four\nfive", cx);
    let at = |cx: &mut VisualTestContext| field.read_with(cx, |field, _| field.cursor());

    cx.simulate_keystrokes("up");
    assert_eq!(at(cx), 12, "the fourth letter of the wrapped row");
    cx.simulate_keystrokes("end");
    assert_eq!(at(cx), 18);
    cx.simulate_keystrokes("up");
    assert_eq!(
        caret(&field, cx),
        Some((7., 0.)),
        "a shorter row holds the caret at its last letter"
    );
    cx.simulate_keystrokes("down");
    assert_eq!(at(cx), 18, "and the row after it gives the column back");
    cx.simulate_keystrokes("home");
    assert_eq!(at(cx), 8);
    cx.simulate_keystrokes("up up");
    assert_eq!(at(cx), 0);
}

#[gpui::test]
fn a_press_puts_the_caret_beside_the_letter_pressed_on_its_row(cx: &mut TestAppContext) {
    let (field, cx) = page(cx);
    write(&field, "one two three four\nfive", cx);
    let at = |cx: &mut VisualTestContext| field.read_with(cx, |field, _| field.cursor());

    cx.simulate_click(point(px(6. * 3.2), px(30.)), Modifiers::default());
    assert_eq!(at(cx), 11, "thr|ee, on the second row");
    cx.simulate_click(point(px(55.), px(50.)), Modifiers::default());
    assert_eq!(at(cx), 23, "past the end of a row is its end");
}

#[gpui::test]
fn a_restored_text_shows_where_it_goes_on(cx: &mut TestAppContext) {
    let (field, cx) = page(cx);
    write(&field, "", cx);
    write(&field, "a\nb\nc\nd\ne\nlast", cx);
    assert_eq!(caret(&field, cx), Some((4., 3.)));
}

#[gpui::test]
fn a_text_selected_as_the_focus_comes_is_written_over(cx: &mut TestAppContext) {
    let (field, cx) = page(cx);
    // Only the window in front hears that the focus comes.
    cx.update(|window, _| window.activate_window());
    let focus = field.read_with(cx, |field, _| field.focus.clone());
    let writes_after_the_focus_comes = |cx: &mut VisualTestContext| {
        write(&field, "$25", cx);
        cx.update(|window, cx| window.blur(cx));
        cx.run_until_parked();
        cx.update(|window, cx| window.focus(&focus, cx));
        cx.run_until_parked();
        cx.simulate_input("40");
        field.read_with(cx, |field, _| field.text().to_string())
    };
    assert_eq!(writes_after_the_focus_comes(cx), "$2540");

    field.update(cx, |field, _| field.selects_on_focus = true);
    assert_eq!(writes_after_the_focus_comes(cx), "40");
}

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
