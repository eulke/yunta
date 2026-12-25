//! What the box says before anything is signed, and the one button that signs it.
//!
//! What does not fit scrolls, and it is signed only once its last line was in front of the
//! person: pressing the button before that goes on reading, see [`Signing`].

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    canvas, div, point, prelude::*, px, AnyElement, App, Context, Div, FontWeight, Pixels, Role,
    ScrollHandle, SharedString, Stateful,
};
use yunta_domain::id::Timestamp;
use yunta_render::run_window::{
    Acknowledge, Action, Confirmation, LimitForm, LineTone, NoteGoing, TonedLine, READ_AGAIN,
};

use super::choose::Value;
use super::fields::Field;
use super::piece::Does;
use super::writing::{faced, lines, place, unchecked, Weight};
use super::{RunWindowView, NARROW_TALK};
use crate::run_window::Evidence;
use crate::theme::{mono_font_family, DesktopTheme};
use crate::views::picker::{checkbox_row, focus_ring};
use crate::views::writing_box::SEND_KEYS;

/// The confirmation, which takes the focus when it opens.
pub(super) const CONFIRMATION: &str = "run-confirmation";

/// The most of the window its text takes.
const TEXT_SHARE: f32 = 0.44;

/// Its text counts as read this close to its end: zoom leaves fractions of a pixel.
const READ_TO_THE_END: Pixels = px(4.);

/// How much of what is in sight one step forward leaves behind: a line stays, so the person finds
/// where they were.
const STEP: f32 = 0.9;

/// How far an arrow scrolls: two lines.
const LINE_STEP: f32 = 40.;

/// Says to go on before the button signs.
const READ_ON: &str = "Read to the last line before you sign.";

/// The text of a confirmation, and whether the person had the whole of it in front of them.
pub(super) struct Signing {
    /// Other words, like the ones that come once what follows is known, start over.
    words: Vec<String>,
    scroll: ScrollHandle,
    read: Rc<Cell<bool>>,
}

impl Signing {
    fn of(words: Vec<String>) -> Self {
        Self {
            words,
            scroll: ScrollHandle::new(),
            read: Rc::default(),
        }
    }

    /// Whether it is laid out with its end in sight.
    fn shows_its_end(scroll: &ScrollHandle) -> bool {
        let laid_out = scroll.bounds().size.height > px(0.);
        laid_out && scroll.max_offset().y + scroll.offset().y <= READ_TO_THE_END
    }

    fn scroll_by(&self, down: Pixels) {
        let at = self.scroll.offset();
        let y = (at.y - down).clamp(-self.scroll.max_offset().y, px(0.));
        self.scroll.set_offset(point(at.x, y));
    }

    fn page(&self) -> Pixels {
        self.scroll.bounds().size.height * STEP
    }

    /// Scrolls as `key` says. `false` for a key that scrolls nothing.
    pub(super) fn walk(&self, key: &str) -> bool {
        let whole = self.scroll.max_offset().y;
        self.scroll_by(match key {
            "down" => px(LINE_STEP),
            "up" => px(-LINE_STEP),
            "pagedown" | "space" => self.page(),
            "pageup" => -self.page(),
            "end" => whole,
            "home" => -whole,
            _ => return false,
        });
        true
    }
}

/// Everything a person has to read before they sign, to tell a text from another.
fn words_of(it: &Confirmation) -> Vec<String> {
    let toned = |line: &TonedLine| line.text.clone();
    let mut words: Vec<String> = it.lines.iter().map(toned).collect();
    words.extend((it.unchecked_inputs.iter()).map(|(name, value)| format!("{name}: {value}")));
    words.extend(it.answers.iter().map(toned));
    for note in &it.notes {
        words.push(format!("{}: {}", note.place, note.words));
        words.push(note.goes.text.clone());
        words.extend(note.warning.map(str::to_string));
    }
    words.extend(it.acknowledge.iter().map(|asks| asks.heading.clone()));
    words
}

impl RunWindowView {
    pub(super) fn confirming(
        &mut self,
        it: &Confirmation,
        height: f32,
        t: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.arms(it.armed_at, cx);
        let words = words_of(it);
        let says = SharedString::from(words.join("\n"));
        if self.signing.as_ref().is_none_or(|held| held.words != words) {
            self.signing = Some(Signing::of(words));
        }
        let Some(signing) = &self.signing else {
            return div().into_any_element();
        };
        let (scroll, read) = (signing.scroll.clone(), Rc::clone(&signing.read));
        let view = cx.entity();
        let looks = {
            let scroll = scroll.clone();
            canvas(
                move |_, window, cx| {
                    if read.get() || !Signing::shows_its_end(&scroll) {
                        return;
                    }
                    read.set(true);
                    // The button is painted by then.
                    window.defer(cx, move |_, cx| view.update(cx, |_, cx| cx.notify()));
                },
                |_, (), _, _| {},
            )
        };
        let title = SharedString::from(it.title.clone());
        let notes = it
            .notes
            .iter()
            .enumerate()
            .map(|(at, note)| going(at, note, t));
        let limit = it.limit.as_ref().map(|limit| self.limit(limit, t, cx));
        let unopened = (it.acknowledge.as_ref()).map(|asks| self.unopened(asks, t, cx));
        let text = div()
            .id("run-to-sign")
            .debug_selector(|| "run-to-sign".to_string())
            .min_h_0()
            .max_h(t.scaled(height * TEXT_SHARE))
            .track_scroll(&scroll)
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(t.scaled(6.))
            .px(t.scaled(15.))
            .pt(t.scaled(13.))
            .pb(t.scaled(6.))
            .child(
                div()
                    .id("run-confirmation-title")
                    .role(Role::Heading)
                    .aria_level(2)
                    .aria_label(title.clone())
                    .flex_shrink_0()
                    .text_size(t.scaled(14.))
                    .line_height(t.scaled(21.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.ink_primary())
                    .child(title.clone()),
            )
            .children(whole(lines("run-confirms", &it.lines, 14., t)))
            .children(unchecked("run-confirms-inputs", &it.unchecked_inputs, t))
            .children(whole(lines("run-confirms-answer", &it.answers, 14., t)))
            .children(whole(notes))
            .children(whole(limit))
            .children(whole(unopened));

        let handle = self.handle(&CONFIRMATION.into(), cx);
        let signs = self.signs(it, t, cx);
        let bar = self.signing_bar(it, t, cx);
        div()
            .id(CONFIRMATION)
            .role(Role::Group)
            .aria_label(title)
            .aria_description(says)
            .debug_selector(|| CONFIRMATION.to_string())
            .track_focus(&handle)
            .tab_group()
            .relative()
            .w_full()
            .min_h(self.box_height.get())
            .flex_shrink_1()
            .flex()
            .flex_col()
            .child(text)
            // Painted after the text, so it reads where the text is in this frame.
            .child(looks.absolute().size_0())
            .child(div().flex_1())
            .child(signs)
            .child(bar)
            .into_any_element()
    }

    /// Paints again when the button can be pressed.
    fn arms(&mut self, armed_at: Timestamp, cx: &Context<Self>) {
        let now = self.store.read(cx).clock.now();
        let left = armed_at.as_millis().saturating_sub(now.as_millis());
        let Some(left) = u64::try_from(left).ok().filter(|left| *left > 0) else {
            self.waits.arming = None;
            return;
        };
        if self.waits.arming.is_some() {
            return;
        }
        self.waits.arming = Some(cx.spawn(async move |view, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(left))
                .await;
            // best-effort: a window that closed signs nothing.
            let _ = view.update(cx, |view, cx| {
                view.waits.arming = None;
                cx.notify();
            });
        }));
    }

    /// Whether the window says `why` under its title.
    fn is_told_above(&self, why: &str, cx: &App) -> bool {
        let now = self.store.read(cx).clock.now();
        let header = self.screen(cx).and_then(|screen| screen.window.header(now));
        let lines = header.map(|header| header.lines).unwrap_or_default();
        self.shows_its_title() && lines.iter().any(|line| line.text == why)
    }

    /// What it stands for, and why it cannot be signed.
    fn signs(&self, it: &Confirmation, t: &DesktopTheme, cx: &App) -> Div {
        let now_it_arms = self.waits.arming.is_some();
        let why = match &it.blocked {
            // It arms before anybody could read why it is off.
            Some(_) if now_it_arms => None,
            Some(blocked) if self.is_told_above(blocked, cx) => None,
            Some(blocked) => Some(blocked.clone()),
            None => (!self.has_read()).then(|| READ_ON.to_string()),
        };
        let alert = it.refused.as_ref().map(|refused| {
            let refused = SharedString::from(refused.clone());
            div()
                .id("run-refused")
                .role(Role::Alert)
                .aria_label(refused.clone())
                .debug_selector(|| "run-refused".to_string())
                .text_size(t.scaled(13.))
                .text_color(t.tone_danger_fg())
                .child(refused)
        });
        let why = why.map(|why| {
            let why = SharedString::from(why);
            div()
                .id("run-why-not")
                .role(Role::Status)
                .aria_label(why.clone())
                .debug_selector(|| "run-why-not".to_string())
                .text_size(t.scaled(13.))
                .text_color(t.ink_body())
                .child(why)
        });
        let signs = SharedString::from(it.signs.clone());
        div()
            .flex_shrink_0()
            .px(t.scaled(15.))
            .py(t.scaled(2.))
            .text_size(t.scaled(12.))
            .line_height(t.scaled(18.))
            .text_color(t.ink_muted())
            .child(
                div()
                    .id("run-signs")
                    .role(Role::Label)
                    .aria_label(signs.clone())
                    .font_family(mono_font_family())
                    .child(signs),
            )
            .children(alert)
            .children(why)
    }

    fn has_read(&self) -> bool {
        self.signing.as_ref().is_some_and(|text| text.read.get())
    }

    /// Signs, or goes on reading what was not read yet.
    pub(super) fn sign(&self, cx: &mut Context<Self>) {
        match &self.signing {
            Some(signing) if !signing.read.get() => {
                signing.scroll_by(signing.page());
                cx.notify();
            }
            _ => self.act(Action::Confirm, cx),
        }
    }

    fn signing_bar(&mut self, it: &Confirmation, t: &DesktopTheme, cx: &Context<Self>) -> Div {
        let grows = self.shares.talk < NARROW_TALK;
        let back = self.signing_button("run-back", "Back", t, cx);
        let back = back.on_click(cx.listener(|view, _, _, cx| view.act(Action::Back, cx)));
        let main = if it.reads_again {
            let main = self.signing_button("run-read-again", READ_AGAIN, t, cx);
            let main = main.when_some(it.blocked.clone(), |button, why| {
                button.aria_description(why)
            });
            let main = main.on_click(cx.listener(|view, _, _, cx| {
                view.act(Action::ReadAgain, cx);
            }));
            faced(main, Weight::Main, false, grows, t).child(READ_AGAIN)
        } else {
            let confirm = SharedString::from(it.confirm.clone());
            let why = match &it.blocked {
                Some(blocked) => Some(blocked.clone()),
                None => (!self.has_read()).then(|| READ_ON.to_string()),
            };
            let main = self
                .signing_button("run-confirm", confirm.clone(), t, cx)
                .aria_keyshortcuts(SEND_KEYS)
                .when_some(why.clone(), |button, why| button.aria_description(why))
                .on_click(cx.listener(|view, _, _, cx| view.sign(cx)));
            faced(main, Weight::Main, why.is_some(), grows, t).child(confirm)
        };
        div()
            .flex_shrink_0()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(t.scaled(6.))
            .min_h(t.scaled(52.))
            .px(t.scaled(10.))
            .pt(t.scaled(6.))
            .pb(t.scaled(10.))
            .child(faced(back, Weight::Quiet, it.sending, grows, t).child("Back"))
            .when(!grows, |bar| bar.child(div().flex_1()))
            .child(main)
    }

    fn signing_button(
        &mut self,
        id: &'static str,
        label: impl Into<SharedString>,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let handle = self.handle(&id.into(), cx);
        div()
            .id(id)
            .role(Role::Button)
            .aria_label(label)
            .debug_selector(move || id.to_string())
            .track_focus(&handle)
            .cursor_pointer()
            .focus_visible(|button| button.shadow(focus_ring(t)))
    }

    /// The places nobody opened. Each opens from here, and the check goes on without them.
    fn unopened(&mut self, asks: &Acknowledge, t: &DesktopTheme, cx: &Context<Self>) -> AnyElement {
        let window = self.screen(cx).map(|screen| &screen.window);
        let decision = window
            .and_then(|window| window.decision_in_the_box())
            .cloned();
        let heading = TonedLine {
            tone: LineTone::Caution,
            text: asks.heading.clone(),
        };
        let mut places = Vec::new();
        for (at, left) in asks.places.iter().filter(|place| !place.opened).enumerate() {
            let label = SharedString::from(left.label.clone());
            let evidence = decision
                .as_ref()
                .and_then(|decision| Evidence::of_place(decision, &left.id, self.entries(cx)));
            let id = SharedString::from(format!("run-unopened-{at}"));
            places.push(match evidence {
                Some(evidence) => {
                    let opens = Does::Show(evidence, None);
                    let link = self.link(&id, &label, &opens, 13., t, cx);
                    div().flex().child(link).into_any_element()
                }
                None => div()
                    .id(id)
                    .role(Role::Label)
                    .aria_label(label.clone())
                    .text_size(t.scaled(13.))
                    .child(label)
                    .into_any_element(),
            });
        }
        let id = SharedString::from("run-accept");
        let handle = self.handle(&id, cx);
        let accepted = asks.accepted;
        let check = checkbox_row(id, asks.words.into(), None, accepted, t)
            .track_focus(&handle)
            .mx(t.scaled(-8.))
            .text_size(t.scaled(13.))
            .line_height(t.scaled(21.))
            .on_click(cx.listener(move |view, _, _, cx| {
                view.act(Action::Accept(!accepted), cx);
            }));
        div()
            .flex()
            .flex_col()
            .gap(t.scaled(4.))
            .px(t.scaled(12.))
            .py(t.scaled(9.))
            .rounded(t.scaled(8.))
            .bg(t.tone_warning_bg())
            .children(lines("run-unopened-heading", &[heading], 13., t))
            .children(places)
            .child(check)
            .into_any_element()
    }

    /// What `Raise a limit…` asks for.
    fn limit(&mut self, form: &LimitForm, t: &DesktopTheme, cx: &Context<Self>) -> AnyElement {
        let caps = form.caps.iter().map(|(cap, label)| Value {
            label: (*label).into(),
            picked: *cap == form.cap,
            does: Does::Act(Action::SetLimit {
                cap: *cap,
                node: form.node.clone(),
            }),
        });
        let caps = self.select("run-limit-cap", "Limit", caps.collect(), t, cx);
        let steps = (!form.nodes.is_empty()).then(|| {
            let whole = [None].into_iter();
            let nodes = whole.chain(form.nodes.iter().cloned().map(Some));
            let nodes = nodes.map(|node| Value {
                label: match &node {
                    None => "The whole run".into(),
                    Some(node) => node.to_string().into(),
                },
                picked: node == form.node,
                does: Does::Act(Action::SetLimit {
                    cap: form.cap,
                    node,
                }),
            });
            self.select("run-limit-node", "For", nodes.collect(), t, cx)
        });
        let amount = self.input(&Field::Amount).map(|input| {
            let amount = div().debug_selector(|| "run-amount".to_string());
            amount.child(input).into_any_element()
        });
        let named = |name: &'static str, control: AnyElement| {
            div()
                .flex()
                .items_center()
                .gap(t.scaled(12.))
                .child(
                    div()
                        .w(t.scaled(44.))
                        .flex_shrink_0()
                        .text_color(t.ink_muted())
                        .child(name),
                )
                .child(div().flex_1().min_w_0().child(control))
        };
        div()
            .flex()
            .flex_col()
            .gap(t.scaled(6.))
            .text_size(t.scaled(13.))
            .child(named("Limit", caps))
            .children(steps.map(|steps| named("For", steps)))
            .children(amount.map(|amount| named("Add", amount)))
            .into_any_element()
    }
}

/// Keeps the height of each part of a text that scrolls.
fn whole(parts: impl IntoIterator<Item = AnyElement>) -> impl Iterator<Item = Div> {
    parts
        .into_iter()
        .map(|part| div().flex_shrink_0().child(part))
}

fn going(at: usize, note: &NoteGoing, t: &DesktopTheme) -> AnyElement {
    let id = format!("run-going-{at}");
    let warning = note.warning.map(|words| TonedLine {
        tone: LineTone::Caution,
        text: words.to_string(),
    });
    let mut said = vec![note.goes.clone()];
    said.extend(warning);
    div()
        .id(SharedString::from(id.clone()))
        .role(Role::Note)
        .aria_label(format!("Note on {}: {}", note.place, note.words))
        .pl(t.scaled(10.))
        .border_l_2()
        .border_color(t.tone_accent_border())
        .text_size(t.scaled(13.))
        .line_height(t.scaled(20.))
        .child(place(&note.place, t))
        .child(
            div()
                .text_color(t.ink_primary())
                .child(SharedString::from(note.words.clone())),
        )
        .children(lines(&id, &said, 13., t))
        .into_any_element()
}
