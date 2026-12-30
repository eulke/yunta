//! How it works once it is done: in words, by its parts, and with a real case followed.

use gpui::{div, prelude::*, AnyElement, Context, Div, FontWeight, Hsla, SharedString, Svg};
use yunta_domain::plan::card::{FollowView, PieceLook, PieceView, TitledParts};

use super::marks::{letters, widest};
use super::{prose, Flow, Heard, RunWindowView, Sheet};
use crate::theme::DesktopTheme;
use crate::views::components::Icon;

/// The parts that stand side by side, each still as wide as its words need.
const PARTS_IN_A_ROW: usize = 5;

/// The least the moments of a case take, and the most: a longer one goes on in a second line.
const MOMENT: (f32, f32) = (66., 120.);

/// From one thing to the next one, which stands under it where there is no room beside.
pub(super) fn arrow(down: bool, size: f32, ink: Hsla, t: &DesktopTheme) -> Svg {
    let arrow = Icon::Arrow.draw(t, size, ink).flex_none();
    if down {
        arrow.with_transformation(gpui::Transformation::rotate(gpui::percentage(0.25)))
    } else {
        arrow
    }
}

impl RunWindowView {
    pub(super) fn how_it_works(
        &mut self,
        sheet: &Sheet<'_>,
        text: Option<&str>,
        changed: bool,
        parts: Option<&TitledParts>,
        follow: Option<&FollowView>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = sheet.t;
        let words = (text.is_some() || changed).then(|| {
            let words = Flow::default().text(text.unwrap_or_default());
            let words = words.changed(changed, sheet, "how");
            prose(t).child(self.says(sheet, "how", Heard::Text, words, cx))
        });
        let has_words = words.is_some();
        let under = |view: &Self, name: &str, title: &str, follows: bool| {
            let title = Flow::default().text(title);
            letters(13.5, 20., t.ink_primary(), t)
                .font_weight(FontWeight::MEDIUM)
                .when(follows, |title| title.pt(t.scaled(18.)))
                .pb(t.scaled(4.))
                .child(view.says(sheet, name, Heard::Heading(4), title, cx))
        };
        let in_parts = parts.map(|parts| {
            div()
                .child(under(self, "parts", &parts.title, has_words))
                .child(self.parts_of(sheet, &parts.parts, cx))
        });
        let has_parts = in_parts.is_some();
        let followed = follow.map(|follow| {
            div()
                .child(under(self, "follow", &follow.title, has_words || has_parts))
                .child(self.followed(sheet, follow, cx))
        });
        div()
            .children(words)
            .children(in_parts)
            .children(followed)
            .into_any_element()
    }

    /// A real case, a line for each moment of it.
    fn followed(&mut self, sheet: &Sheet<'_>, follow: &FollowView, cx: &Context<Self>) -> Div {
        let t = sheet.t;
        let moments = follow.rows.iter().map(|line| line.at.as_str());
        let moments = widest(moments, 13., cx).clamp(MOMENT.0, MOMENT.1);
        let mut all = letters(14., 21., t.ink_body(), t);
        for (nth, line) in follow.rows.iter().enumerate() {
            let scope = format!("then:{nth}/");
            let at = Flow::default().text(&line.at);
            let at = self.says(sheet, &format!("{scope}at"), Heard::Text, at, cx);
            let what = Flow::default().text(&line.what);
            let what = self.with_steps(what, sheet, &scope, &line.steps, cx);
            let what = self.says(sheet, &format!("{scope}what"), Heard::Text, what, cx);
            let row = div()
                .flex()
                .gap(t.scaled(12.))
                .py(t.scaled(6.))
                .border_t_1()
                .border_color(t.border_subtle())
                .child(
                    letters(13., 21., t.ink_muted(), t)
                        .flex_none()
                        .w(t.scaled(moments))
                        .font_weight(FontWeight::MEDIUM)
                        .child(at),
                )
                .child(div().flex_1().min_w_0().child(what));
            all = all.child(self.about(sheet, &scope, &line.steps, row, cx));
        }
        all
    }

    /// The parts of something in the order it goes through them, and what the plan does with each.
    pub(super) fn parts_of(
        &mut self,
        sheet: &Sheet<'_>,
        parts: &[PieceView],
        cx: &Context<Self>,
    ) -> Div {
        let t = sheet.t;
        let stands = !sheet.fold.is_wide() || parts.len() > PARTS_IN_A_ROW;
        let mut all = div().w_full().flex();
        all = if stands {
            all.flex_col().gap(t.scaled(22.))
        } else {
            all.gap(t.scaled(24.))
        };
        for (nth, part) in parts.iter().enumerate() {
            let scope = format!("part:{nth}/");
            let arrow = (nth > 0).then(|| {
                let sign = arrow(stands, 15., t.border_strong(), t);
                let place = div().absolute().flex().items_center();
                if stands {
                    place
                        .top(t.scaled(-19.))
                        .left_0()
                        .right_0()
                        .justify_center()
                        .child(sign)
                } else {
                    place.top_0().bottom_0().left(t.scaled(-20.)).child(sign)
                }
            });
            let shown = self.part(sheet, &scope, part, stands, cx);
            let shown = div()
                .relative()
                .when(!stands, |part| part.flex_1().min_w_0())
                .flex()
                .children(arrow)
                .child(shown);
            all = all.child(self.about(sheet, &scope, &part.steps, shown, cx));
        }
        all
    }

    fn part(
        &mut self,
        sheet: &Sheet<'_>,
        scope: &str,
        part: &PieceView,
        stands: bool,
        cx: &Context<Self>,
    ) -> Div {
        let t = sheet.t;
        let (line, ink) = match part.is {
            PieceLook::New | PieceLook::Changes => (t.data(1.), t.tone_accent_fg()),
            PieceLook::AsToday => (t.border_default(), t.ink_muted()),
        };
        let words = |name: &str, text: &str| {
            let words = Flow::default().text(text);
            self.says(sheet, &format!("{scope}{name}"), Heard::Text, words, cx)
        };
        let says = div().text_color(ink).child(words("says", &part.says));
        let name = letters(13., 18., t.ink_primary(), t)
            .font_weight(FontWeight::SEMIBOLD)
            .child(words("name", &part.name));
        let does = words("does", &part.does);
        let chips = self.chips(sheet, scope, &part.steps, cx);
        let part_box = letters(12.5, 17., t.ink_body(), t)
            .w_full()
            .min_w_0()
            .border_1()
            .border_color(line)
            .when(part.is == PieceLook::Changes, Styled::border_dashed)
            .rounded(t.scaled(8.))
            .bg(t.surface_raised());
        if stands {
            return part_box
                .flex()
                .items_center()
                .gap(t.scaled(16.))
                .py(t.scaled(8.))
                .px(t.scaled(12.))
                .child(div().flex_1().min_w_0().child(name).child(does))
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(t.scaled(4.))
                        .child(says)
                        .children(chips),
                );
        }
        part_box
            .pt(t.scaled(7.))
            .px(t.scaled(9.))
            .pb(t.scaled(9.))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .min_h(t.scaled(20.))
                    .pb(t.scaled(2.))
                    .child(says)
                    .children(chips),
            )
            .child(name)
            .child(does)
    }
}

/// What the numbers alone in a drawing are.
pub(super) fn numbers_key(sheet: &Sheet<'_>, says: &str) -> impl IntoElement {
    let words = SharedString::from(says.to_string());
    let sample = super::marks::number(1, false, sheet.t);
    super::lanes::in_the_key(sheet.id("numbers"), sample, words, sheet.t)
}
