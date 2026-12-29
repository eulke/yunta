//! How the rows of a plan's card look, and what stands beside it.
//!
//! A row paints its own stretch of the card: its ground, the line where its part starts, and what
//! it says. What a person presses in it is in its [`PlanRow`], by name.
//!
//! Text that has things in it (the number of a step, a link) is a [`Flow`]. What is drawn is
//! boxes where it is words in boxes, and paths where it is lines.

mod choices;
mod drawings;
mod head;
mod image;
mod lanes;
mod marks;
mod parts;
mod place;
mod route;
mod stages;
mod steps;
mod tables;

pub(in crate::views::run_window) use head::Names;
pub(in crate::views::run_window) use image::Images;

use gpui::{div, prelude::*, AnyElement, Context, FontWeight, Hsla, Role, SharedString};
use yunta_domain::plan::card::TouchRow;
use yunta_domain::plan::figures::sentence;
use yunta_domain::plan::Touch;

use super::super::piece::Piece;
use super::super::plan::{control, step_name, Fold, Ground, HeadingLook, PlanRow, PlanSays};
use super::super::roll::{Frame, Row};
use super::super::text::{Flow, Heard};
use super::super::{RunWindowView, Side};
use super::{chevron, round_as_its_card};
use crate::theme::{tinted, DesktopTheme};
use crate::views::components::Icon;
use marks::{letters, named, strong};

/// A row of the card while it is painted.
pub(super) struct Sheet<'a> {
    key: &'a SharedString,
    row: &'a PlanRow,
    frame: Frame,
    fold: Fold,
    /// What the row has from side to side, in pixels of the design.
    width: f32,
    t: &'a DesktopTheme,
}

impl Sheet<'_> {
    fn id(&self, name: &str) -> SharedString {
        control(self.key, name)
    }
}

/// The air at each side of what the card says.
const fn side_air(fold: Fold) -> f32 {
    if fold.is_narrow() {
        14.
    } else {
        16.
    }
}

impl RunWindowView {
    pub(super) fn plan_row(
        &mut self,
        side: Side,
        row: &Row<Piece>,
        plan: &PlanRow,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let across = self.column_width(side) - row.inset;
        let fold = Fold::of(across);
        let in_card = matches!(row.frame, Frame::Card { .. });
        let air = if in_card { side_air(fold) } else { 0. };
        // What paints its row from side to side has all of it.
        let whole = matches!(plan.says, PlanSays::Head(_) | PlanSays::Source { .. });
        let sheet = Sheet {
            key: &row.key,
            row: plan,
            frame: row.frame,
            fold,
            width: if whole {
                across
            } else {
                across - 2. * air - 2.
            },
            t,
        };
        let says = self.plan_says(&sheet, cx);
        if whole {
            return says;
        }
        let line = t.border_subtle();
        let around = plan.air;
        let says = div()
            .w_full()
            .min_w_0()
            .when(around.line, |says| {
                says.border_t_1()
                    .border_color(line)
                    .pt(t.scaled(around.under))
            })
            .child(says);
        let ground = match around.ground {
            Ground::Card => None,
            Ground::Moved => Some(on_the_card(t.tokens.tones.accent.bg, 0.6, t)),
            Ground::First => Some(on_the_card(t.tokens.tones.warning.bg, 0.52, t)),
        };
        let part = div()
            .w_full()
            .pt(t.scaled(around.top))
            .pb(t.scaled(around.bottom))
            .px(t.scaled(air))
            .when(around.rule, |part| part.border_t_1().border_color(line))
            .when(around.closes, |part| part.border_b_1().border_color(line))
            .when_some(ground, |part, ground| {
                round_as_its_card(part.bg(ground), row.frame, t)
            })
            .child(self.with_its_acts(&sheet, says, cx));
        div()
            .w_full()
            .pt(t.scaled(around.before))
            .child(part)
            .into_any_element()
    }

    /// What the column has from side to side, inside its air.
    fn column_width(&self, side: Side) -> f32 {
        let within = match side {
            Side::Thread | Side::Chat => self.shares.talk,
            Side::Evidence => self.shares.evidence_width(),
        };
        let within = within - 2. * self.gutter(side);
        if side == Side::Thread {
            within.min(super::COLUMN_WIDTH)
        } else {
            within
        }
    }

    fn plan_says(&mut self, sheet: &Sheet<'_>, cx: &Context<Self>) -> AnyElement {
        let t = sheet.t;
        match &sheet.row.says {
            PlanSays::Head(head) => self.plan_head(sheet, head, cx),
            PlanSays::Source {
                says,
                missed,
                label,
            } => self.plan_source(sheet, says, missed.as_deref(), label, cx),
            PlanSays::Heading { text, look } => self.plan_heading(sheet, text, *look, cx),
            PlanSays::Since(row) => self.since(sheet, row, cx),
            PlanSays::Differs(row) => self.differs(sheet, row, cx),
            PlanSays::Claim { text, before } => {
                let (letter, line) = if sheet.fold.is_narrow() {
                    (19., 25.)
                } else {
                    (20., 27.)
                };
                let claim = Flow::default().text(text);
                let before = before.as_ref().map(|before| {
                    let before = Flow::default().text(before);
                    letters(13., 20., t.ink_muted(), t)
                        .pt(t.scaled(3.))
                        .child(self.says(sheet, "before", Heard::Text, before, cx))
                });
                div()
                    .child(
                        letters(letter, line, t.ink_primary(), t)
                            .max_w(t.scaled(LONGEST_CLAIM))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(self.says(sheet, "claim", Heard::Heading(3), claim, cx)),
                    )
                    .children(before)
                    .into_any_element()
            }
            PlanSays::Why { text, from } => {
                let why = Flow::default().text(text);
                let from = (!from.is_empty()).then(|| {
                    let from = Flow::default().text(&from.join(" · "));
                    letters(12.5, 19., t.ink_muted(), t)
                        .pt(t.scaled(4.))
                        .child(self.says(sheet, "from", Heard::Text, from, cx))
                });
                div()
                    .child(prose(t).child(self.says(sheet, "why", Heard::Text, why, cx)))
                    .children(from)
                    .into_any_element()
            }
            PlanSays::LanesHead {
                key,
                lanes,
                calendar,
            } => self.lanes_head(sheet, key, lanes.as_ref(), *calendar, cx),
            PlanSays::InSteps(line) => self.in_steps(sheet, line, cx),
            PlanSays::Phase(name) => {
                let name = Flow::default().text(name);
                letters(12.5, 19., t.ink_muted(), t)
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(self.says(sheet, "phase", Heard::Text, name, cx))
                    .into_any_element()
            }
            PlanSays::Line { says, undo } => self.way_back_ends(sheet, says, *undo, cx),
            PlanSays::Facts(facts) => self.facts(sheet, facts, cx),
            PlanSays::First(row) => self.look_first(sheet, row, cx),
            PlanSays::Columns(heads, columns) => self.columns(sheet, heads, *columns, cx),
            PlanSays::Outcome(row, heads) => self.outcome(sheet, row, heads, cx),
            PlanSays::Risk(row, heads) => self.risk(sheet, row, heads, cx),
            PlanSays::How {
                text,
                changed,
                parts,
                follow,
            } => self.how_it_works(
                sheet,
                text.as_deref(),
                *changed,
                parts.as_ref(),
                follow.as_ref(),
                cx,
            ),
            PlanSays::Money(money) => self.money(sheet, money, cx),
            PlanSays::Choice(choice) => self.choice(sheet, choice, cx),
            PlanSays::Limit { name, row } => self.limit_of(sheet, name.as_deref(), row, cx),
            PlanSays::Drawing { drawn, heading } => {
                let drawing = self.drawing(sheet, drawn, cx);
                named(sheet.id("drawing"), Role::Figure, heading.clone())
                    .w_full()
                    .child(drawing)
                    .into_any_element()
            }
            PlanSays::Quiet(says) => {
                let small = sheet.row.air.line;
                let says = Flow::default().text(says);
                letters(if small { 12.5 } else { 13. }, 20., t.ink_muted(), t)
                    .child(self.says(sheet, "quiet", Heard::Text, says, cx))
                    .into_any_element()
            }
            PlanSays::Tags { says, undo } => self.tags(sheet, says, undo, cx),
            PlanSays::Wording(text) => self.wording(sheet, text, cx),
            PlanSays::Path(path) => self.path_of(sheet, path, cx),
            PlanSays::Proof {
                heading,
                first,
                open,
            } => self.proof(sheet, heading, first, *open, cx),
            PlanSays::ProofOf { step, title } => {
                let chip = self.chip(sheet, "", step, cx);
                let title = Flow::default().text(title);
                letters(13.5, 20., t.ink_primary(), t)
                    .font_weight(FontWeight::SEMIBOLD)
                    .flex()
                    .items_start()
                    .gap(t.scaled(8.))
                    .child(div().pt(t.scaled(1.)).child(chip))
                    .child(div().flex_1().min_w_0().child(self.says(
                        sheet,
                        "title",
                        Heard::Heading(3),
                        title,
                        cx,
                    )))
                    .into_any_element()
            }
            PlanSays::Touched(touched) => self.touched(sheet, &touched.row, touched.outside, cx),
            PlanSays::Amount(amount) => self.amount(sheet, "", amount, cx),
        }
    }

    fn plan_heading(
        &self,
        sheet: &Sheet<'_>,
        text: &SharedString,
        look: HeadingLook,
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = sheet.t;
        let letter = if look == HeadingLook::Part { 15. } else { 13.5 };
        let ink = if look == HeadingLook::First {
            t.tone_warning_fg()
        } else {
            t.ink_primary()
        };
        let words = Flow::default().text(text);
        let words = self.says(sheet, "heading", Heard::Heading(3), words, cx);
        let sign = (look == HeadingLook::First).then(|| {
            div()
                .flex_none()
                .pt(t.scaled(2.5))
                .child(Icon::Waiting.draw(t, 15., ink))
        });
        letters(letter, 20., ink, t)
            .font_weight(FontWeight::SEMIBOLD)
            .flex()
            .items_start()
            .gap(t.scaled(7.))
            .children(sign)
            .child(div().flex_1().min_w_0().child(words))
            .into_any_element()
    }

    /// The last line: what its author read and what they could not, which opens all of it.
    fn plan_source(
        &mut self,
        sheet: &Sheet<'_>,
        says: &str,
        missed: Option<&str>,
        label: &str,
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = sheet.t;
        let Some(source) = self.press(sheet, "source", cx) else {
            return div().into_any_element();
        };
        let missing = gpui::HighlightStyle {
            color: Some(t.tone_warning_fg()),
            font_weight: Some(FontWeight::SEMIBOLD),
            ..gpui::HighlightStyle::default()
        };
        let read = match missed {
            Some(missed) => (Flow::default().text(&sentence(says))).styled(missed, missing),
            None => Flow::default().text(says),
        };
        let narrow = sheet.fold.is_narrow();
        let source = round_as_its_card(source.bg(t.surface_subtle()), sheet.frame, t)
            .w_full()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(t.scaled(14.))
            .min_h(t.scaled(40.))
            .px(t.scaled(side_air(sheet.fold)))
            .py(t.scaled(9.))
            .text_size(t.scaled(12.5))
            .line_height(t.scaled(19.))
            .text_color(t.ink_muted())
            .hover(|source| source.text_color(t.ink_primary()))
            .child(
                div()
                    .min_w_0()
                    .child(self.says(sheet, "read", Heard::ByItsControl, read, cx)),
            )
            .child(
                div()
                    .when(!narrow, |label| label.ml_auto())
                    .underline()
                    .text_decoration_color(t.border_default())
                    .child(label.to_string()),
            );
        div()
            .border_t_1()
            .border_color(t.border_subtle())
            .child(source)
            .into_any_element()
    }

    /// Something the plan touches, with what it does there and the steps that do it.
    fn touched(
        &mut self,
        sheet: &Sheet<'_>,
        row: &TouchRow,
        outside: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = sheet.t;
        let ink = if row.touch == Touch::New {
            t.tone_success_fg()
        } else {
            t.ink_muted()
        };
        let what = if outside {
            Flow::default().text(&row.what)
        } else {
            Flow::default().text(&format!("`{}`", row.what))
        };
        let says = Flow::default().text(&row.says);
        let note = row.note.as_ref().map(|note| {
            letters(12.5, 19., t.ink_muted(), t).child(self.says(
                sheet,
                "note",
                Heard::Text,
                Flow::default().text(note),
                cx,
            ))
        });
        let chips = self.chips(sheet, "", &row.steps, cx);
        letters(13., 21., t.ink_body(), t)
            .flex()
            .items_start()
            .gap(t.scaled(10.))
            .child(
                letters(12.5, 21., ink, t)
                    .flex_none()
                    .w(t.scaled(TOUCH_WORD))
                    .font_weight(FontWeight::MEDIUM)
                    .child(self.says(sheet, "does", Heard::Text, says, cx)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(self.says(sheet, "what", Heard::Text, what, cx))
                    .children(note),
            )
            .children(chips.map(|chips| div().flex_none().pt(t.scaled(1.5)).child(chips)))
            .into_any_element()
    }

    /// A file by its path, with the way to its change when the run made one.
    fn path_of(&mut self, sheet: &Sheet<'_>, path: &str, cx: &Context<Self>) -> AnyElement {
        let t = sheet.t;
        let words = Flow::default().text(&format!("`{path}`"));
        let words = self.says(sheet, "path", Heard::Text, words, cx);
        let change = self.link_word(sheet, "change", cx);
        letters(13., 20., t.ink_primary(), t)
            .flex()
            .items_baseline()
            .gap(t.scaled(10.))
            .child(div().min_w_0().child(words))
            .children(change)
            .into_any_element()
    }

    /// The proof of a step in a line, which opens the rest of it.
    fn proof(
        &mut self,
        sheet: &Sheet<'_>,
        heading: &str,
        first: &str,
        open: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = sheet.t;
        let Some(fold) = self.press(sheet, "proof", cx) else {
            return div().into_any_element();
        };
        let words = Flow::default().styled(heading, strong(t)).text(first);
        let label = words.words();
        let words = self.says(sheet, "proof", Heard::ByItsControl, words, cx);
        fold.aria_label(label)
            .aria_expanded(open)
            .w_full()
            .flex()
            .items_start()
            .gap(t.scaled(8.))
            .py(t.scaled(6.))
            .rounded(t.scaled(6.))
            .text_size(t.scaled(13.5))
            .line_height(t.scaled(20.))
            .text_color(t.ink_body())
            .hover(|fold| fold.bg(t.control_highlight()))
            .child(div().flex_none().pt(t.scaled(3.)).child(Icon::Proof.draw(
                t,
                14.,
                t.ink_muted(),
            )))
            .child(div().flex_1().min_w_0().child(words))
            .child(div().flex_none().pt(t.scaled(3.)).child(chevron(open, t)))
            .into_any_element()
    }

    /// What it sends or signs, word for word.
    fn wording(&self, sheet: &Sheet<'_>, text: &str, cx: &Context<Self>) -> AnyElement {
        let t = sheet.t;
        let paragraphs = text.split('\n').enumerate().map(|(at, words)| {
            // One text, so a person selects from one paragraph to the next.
            let spot = super::Spot {
                text: sheet.id(WORDING),
                part: at,
            };
            // Its marks are its own: nothing in it is code of ours.
            let words = super::Words::plain(words.to_string());
            div()
                .min_h(t.scaled(10.))
                .when(!words.plain.is_empty(), |line| {
                    line.child(self.text(&spot, &words, t, cx))
                })
        });
        letters(13.5, 21., t.ink_body(), t)
            .max_w(t.scaled(LONGEST_WORDING))
            .px(t.scaled(14.))
            .py(t.scaled(12.))
            .rounded(t.scaled(8.))
            .border_1()
            .border_color(t.border_subtle())
            .bg(t.surface_subtle())
            .children(paragraphs)
            .into_any_element()
    }
}

/// The name of the text a person reads word for word. Each of its lines is a part of it.
const WORDING: &str = "says:wording";

/// The line `part` of the text `text` where the row `key` says it word for word.
pub(in crate::views::run_window) fn line_of_the_wording<'p>(
    plan: &'p PlanRow,
    (key, text): (&str, &str),
    part: usize,
) -> Option<&'p str> {
    match &plan.says {
        PlanSays::Wording(wording) if *control(key, WORDING) == *text => {
            wording.split('\n').nth(part)
        }
        _ => None,
    }
}

/// The longest line of the claim: about sixty of its letters.
const LONGEST_CLAIM: f32 = 600.;

/// The longest line of what is sent word for word, which reads as a letter does.
const LONGEST_WORDING: f32 = 540.;

/// `added, not in the plan` takes two lines of it.
const TOUCH_WORD: f32 = 74.;

/// `share` of a color of the theme over the ground of the card.
fn on_the_card(color: surco_tokens::Rgb, share: f32, t: &DesktopTheme) -> Hsla {
    tinted(color, share, t.tokens.surfaces.base)
}

/// Words a person reads in lines, no longer than the eye goes back from with ease.
fn prose(t: &DesktopTheme) -> gpui::Div {
    letters(14., 21., t.ink_body(), t).max_w(t.scaled(super::LONGEST_LINE))
}
