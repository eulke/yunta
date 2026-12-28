//! How much of the plan of each account is used, what each model costs and where that price comes
//! from, and the form that sets a price of the person's own.
//!
//! The form opens under the row it is about, so the other prices stay in sight while one is
//! written. It gives the focus back to the control that opened it.

use yunta_domain::id::Timestamp;
use yunta_domain::quota::QuotaWindow;
use yunta_domain::spend::{write_tokens, Billing, CostSource, Rate, Usd};
use yunta_protocol::usage::{ModelPriceView, ProviderPricesView, ProviderQuotaView};
use yunta_render::usage::{NO_PRICES, PRICES_HIDDEN, RESETS};

use super::*;
use crate::views::picker::text_link;
use crate::views::usage_meter::{level_words, percent_bar};
use crate::views::when::{day_and_time, when};

/// The width of one window of a plan: `Week, Opus` beside `84% used`, and `Resets on Wednesday at
/// 18:00` under both.
const WINDOW_WIDTH: f32 = 240.;

/// The width of a column of prices, where `$12.50 or $20` fits.
const PRICE_WIDTH: f32 = 94.;

/// The width of the last column, where `Your price · Change price` fits after [`BEFORE_ORIGIN`].
const ORIGIN_WIDTH: f32 = 196.;

/// What sets the last column, which reads from its left, apart from the prices, which end at their
/// right.
const BEFORE_ORIGIN: f32 = 12.;

/// Under this width of the page the prices of a model go under its name, each with its own.
const NARROW: f32 = 860.;

/// A kind of token that has a price.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    NewInput,
    Output,
    CacheRead,
    CacheWrite,
    /// What the cache keeps an hour.
    CacheWriteOneHour,
}

/// The kinds a person writes a price for, the two a price needs first.
const WRITTEN: [Kind; 5] = [
    Kind::NewInput,
    Kind::Output,
    Kind::CacheRead,
    Kind::CacheWrite,
    Kind::CacheWriteOneHour,
];

/// The columns of the table. What the cache keeps an hour is told in the one of the cache.
const COLUMNS: [Kind; 4] = [
    Kind::NewInput,
    Kind::CacheRead,
    Kind::CacheWrite,
    Kind::Output,
];

impl Kind {
    /// Its key in the configuration.
    const fn key(self) -> &'static str {
        match self {
            Self::NewInput => "input",
            Self::Output => "output",
            Self::CacheRead => "cache_read",
            Self::CacheWrite => "cache_write",
            Self::CacheWriteOneHour => "cache_write_1h",
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::NewInput => "New input",
            Self::Output => "Output",
            Self::CacheRead => "Cache read",
            Self::CacheWrite => "Cache write",
            Self::CacheWriteOneHour => "Cache write, one hour",
        }
    }

    /// Whether a price has to say it. The ones of the cache are the one of the input otherwise.
    const fn is_needed(self) -> bool {
        match self {
            Self::NewInput | Self::Output => true,
            Self::CacheRead | Self::CacheWrite | Self::CacheWriteOneHour => false,
        }
    }

    const fn of(self, rate: &Rate) -> Usd {
        match self {
            Self::NewInput => rate.input,
            Self::Output => rate.output,
            Self::CacheRead => rate.cache_read,
            Self::CacheWrite => rate.cache_write,
            Self::CacheWriteOneHour => rate.cache_write_1h,
        }
    }
}

/// What tells a row of the prices from the others.
type PricedModel = (String, String, Option<u64>);

fn key_of(model: &ModelPriceView) -> PricedModel {
    let provider = model.provider.to_string();
    (provider, model.model.clone(), model.over_context)
}

/// A price a person is writing.
struct Writing {
    of: PricedModel,
    model: String,
    fields: [Entity<TextInput>; WRITTEN.len()],
    saving: bool,
    problem: Option<String>,
}

/// The form of a price, while one is open, and what had the focus before it.
pub(super) struct PriceForm {
    writing: Option<Writing>,
    opened_from: Option<PricedModel>,
    control: FocusHandle,
}

impl PriceForm {
    pub(super) fn new(cx: &mut Context<FactoryWorkspaceView>) -> Self {
        Self {
            writing: None,
            opened_from: None,
            control: cx.focus_handle(),
        }
    }

    pub(super) fn set_theme(&mut self, theme: DesktopTheme, cx: &mut App) {
        let Some(writing) = &self.writing else { return };
        for field in &writing.fields {
            field.update(cx, |field, _| field.set_theme(theme));
        }
    }
}

impl Writing {
    /// The price as the configuration takes it. `None` while something in it is missing or cannot
    /// be read.
    fn rate(&self, cx: &App) -> Option<serde_json::Value> {
        let mut rate = serde_json::Map::new();
        for (kind, field) in WRITTEN.into_iter().zip(&self.fields) {
            match field.read(cx).text().trim() {
                "" if kind.is_needed() => return None,
                "" => {}
                text => {
                    rate.insert(kind.key().to_owned(), Usd::parse(text).ok()?.write().into());
                }
            }
        }
        Some(rate.into())
    }
}

/// Why `text` is no amount. Nothing while it is empty.
fn wrong(text: &str) -> Option<&'static str> {
    let text = text.trim();
    let is_wrong = !text.is_empty() && Usd::parse(text).is_err();
    is_wrong.then_some("Write dollars, such as 25 or 0.50.")
}

fn small(t: &DesktopTheme) -> gpui::Div {
    div()
        .text_size(t.scaled(12.))
        .line_height(t.scaled(17.))
        .text_color(t.ink_muted())
}

fn caption(words: impl Into<SharedString>, t: &DesktopTheme) -> gpui::Div {
    small(t).child(words.into())
}

/// Small words a screen reader finds by their own `id`.
fn said(
    id: impl Into<SharedString>,
    words: impl Into<SharedString>,
    t: &DesktopTheme,
) -> gpui::Div {
    small(t).child(gpui::Text::new(id.into().into(), words.into()))
}

/// A name and what goes with it at the other end of the line.
fn head(name: gpui::Div, aside: Option<&'static str>, t: &DesktopTheme) -> gpui::Div {
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap_x(t.scaled(12.))
        .gap_y(t.scaled(4.))
        .child(name)
        .children(aside.map(|aside| caption(aside, t)))
}

fn box_of_lines(t: &DesktopTheme) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .rounded(t.radius(RadiusStep::Sm))
        .border_1()
        .border_color(t.border_subtle())
        .bg(t.surface_raised())
        .text_size(t.scaled(13.))
        .line_height(t.scaled(19.))
        .text_color(t.ink_primary())
}

/// A sentence that stands where the rows would.
fn instead(id: &'static str, words: String, t: &DesktopTheme) -> gpui::Div {
    div()
        .p(t.scaled(16.))
        .text_color(t.ink_muted())
        .child(gpui::Text::new(SharedString::from(id).into(), words.into()))
}

impl FactoryWorkspaceView {
    /// The plan of each account, with how much of each of its windows is used.
    pub(super) fn plans(&self, now: Timestamp, t: &DesktopTheme, cx: &App) -> gpui::Div {
        let plans = &self.store.read(cx).plans_and_prices.plans;
        let known = plans.answer.as_ref().map(|answer| {
            let known = answer.providers.iter();
            known.filter(|plan| {
                plan.billing.is_some() || !plan.windows.is_empty() || plan.note.is_some()
            })
        });
        let known: Option<Vec<&ProviderQuotaView>> = known.map(Iterator::collect);
        let shown = match (&known, &plans.problem) {
            (None, Some(problem)) => {
                instead("plans-problem", problem.clone(), t).text_color(t.tone_danger_fg())
            }
            (None, None) => instead("plans-loading", "Reading your plans…".to_owned(), t),
            (Some(known), _) if known.is_empty() => instead(
                "plans-none",
                "No provider says how much of a plan is used. One does after its first session."
                    .to_owned(),
                t,
            ),
            (Some(known), _) => {
                box_of_lines(t).children(known.iter().enumerate().map(|(at, plan)| {
                    plan_of(plan, now, t).when(at > 0, |line| {
                        line.border_t_1().border_color(t.border_subtle())
                    })
                }))
            }
        };
        div()
            .debug_selector(|| "provider-plans".into())
            .flex()
            .flex_col()
            .gap(t.scaled(10.))
            .child(heading("Your plans", 15., t))
            .child(shown)
    }

    /// What each model costs, where that comes from and the list of the published prices, on a page
    /// `width` wide.
    pub(super) fn prices(
        &self,
        width: f32,
        now: Timestamp,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let store = self.store.read(cx);
        let page = &store.plans_and_prices;
        let can_set = store.active_daemon.is_preview || store.can_edit_config(ConfigScope::Person);
        let shown = match (&page.prices.answer, &page.prices.problem) {
            (None, Some(problem)) => {
                instead("prices-problem", problem.clone(), t).text_color(t.tone_danger_fg())
            }
            (None, None) => instead("prices-loading", "Reading the prices…".to_owned(), t),
            (Some(prices), problem) => {
                let is_narrow = width < NARROW;
                let mut table = box_of_lines(t)
                    .id("provider-prices-table")
                    .role(gpui::Role::Table)
                    .aria_label("Prices of your models");
                if prices.models.is_empty() {
                    table = table.child(instead("prices-none", NO_PRICES.to_owned(), t));
                } else if !is_narrow {
                    table = table.child(columns(t));
                }
                for (at, model) in prices.models.iter().enumerate() {
                    table = table.child(self.price_row(at, model, is_narrow, can_set, t, cx));
                }
                let failed = problem.as_ref().or(prices.problem.as_ref());
                div().child(table.child(self.price_list(prices, failed, now, t, cx)))
            }
        };
        div()
            .debug_selector(|| "provider-prices".into())
            .flex()
            .flex_col()
            .gap(t.scaled(10.))
            .child(head(
                heading("Prices of your models", 15., t),
                Some("per million tokens"),
                t,
            ))
            .child(shown)
    }

    fn price_row(
        &self,
        at: usize,
        model: &ModelPriceView,
        is_narrow: bool,
        can_set: bool,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let name = match model.over_context {
            Some(tokens) => format!("{}, over {}", model.model_name, write_tokens(tokens)),
            None => model.model_name.clone(),
        };
        let prices = prices_of(model.rate.as_ref());
        let named = div()
            .id(("price-model", at))
            .role(gpui::Role::RowHeader)
            .aria_label(name.clone())
            .flex_1()
            .min_w(t.scaled(150.))
            .flex()
            .items_center()
            .gap(t.scaled(8.))
            .font_weight(gpui::FontWeight::MEDIUM)
            .child(agent_mark(model.cli, t, 14., t.ink_primary()))
            .child(div().min_w_0().child(SharedString::from(name.clone())));
        let origin = self.origin_of(at, model, can_set, t, cx);
        let price = |(column, (kind, says)): (usize, (Kind, Option<String>))| {
            let name = kind.name();
            let cell = div()
                .id(SharedString::from(format!("price-{at}-{column}")))
                .role(gpui::Role::Cell)
                .aria_label(match &says {
                    Some(says) => format!("{name}: {says}"),
                    None => format!("{name}: not known"),
                });
            if is_narrow {
                let named = says.is_some().then(|| caption(name, t));
                return cell
                    .flex_1()
                    .min_w_0()
                    .children(named)
                    .child(says.unwrap_or_default());
            }
            cell.w(t.scaled(PRICE_WIDTH))
                .flex_shrink_0()
                .text_right()
                .child(says.unwrap_or_default())
        };
        let cells = COLUMNS.into_iter().zip(prices).enumerate().map(price);
        let line = div()
            .id(("price-row", at))
            .debug_selector(move || format!("price-row-{at}"))
            .role(gpui::Role::Row)
            .aria_label(name)
            .px(t.scaled(16.))
            .py(t.scaled(9.))
            .flex()
            .gap_x(t.scaled(12.));
        let line = if is_narrow {
            line.flex_col()
                .gap_y(t.scaled(6.))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .justify_between()
                        .gap_x(t.scaled(12.))
                        .child(named)
                        .child(origin),
                )
                .when(model.rate.is_some(), |line| {
                    line.child(div().flex().gap(t.scaled(12.)).children(cells))
                })
        } else {
            let origin = origin
                .w(t.scaled(ORIGIN_WIDTH))
                .pl(t.scaled(BEFORE_ORIGIN))
                .flex_shrink_0();
            line.items_center()
                .child(named)
                .children(cells)
                .child(origin)
        };
        let writing = self.price_form.writing.as_ref();
        let writing = writing.filter(|writing| writing.of == key_of(model));
        div()
            .when(at > 0 || !is_narrow, |row| {
                row.border_t_1().border_color(t.border_subtle())
            })
            .child(line)
            .children(writing.map(|writing| self.price_fields(writing, &model.model_name, t, cx)))
    }

    /// Where the cost of a model comes from, and what sets one of the person's own.
    fn origin_of(
        &self,
        at: usize,
        model: &ModelPriceView,
        can_set: bool,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let (says, sets) = match model.source {
            CostSource::Reported => (format!("Reported by {}", model.provider_name), None),
            CostSource::Published => ("Published price".to_owned(), None),
            CostSource::Yours => ("Your price".to_owned(), Some("Change price")),
            CostSource::Unpriced => ("No price".to_owned(), Some("Set price")),
        };
        let ink = match model.source {
            CostSource::Unpriced => t.tone_warning_fg(),
            CostSource::Reported | CostSource::Published | CostSource::Yours => t.ink_body(),
        };
        let link = sets.filter(|_| can_set).map(|label| {
            let of = model.clone();
            let was_here = self.price_form.opened_from.as_ref() == Some(&key_of(model));
            text_link(format!("price-set-{at}"), label, t)
                .aria_label(format!("{label} of {}", model.model_name))
                .underline()
                .tab_index(0)
                .when(was_here, |link| link.track_focus(&self.price_form.control))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.open_price_form(&of, window, cx);
                }))
        });
        div()
            .id(("price-origin", at))
            .role(gpui::Role::Cell)
            .aria_label(says.clone())
            .flex()
            .flex_wrap()
            .gap_x(t.scaled(6.))
            .child(div().text_color(ink).child(SharedString::from(says)))
            .when(link.is_some(), |cell| {
                cell.child(div().text_color(t.ink_muted()).child("·"))
            })
            .children(link)
    }

    fn open_price_form(
        &mut self,
        model: &ModelPriceView,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let theme = self.store.read(cx).theme;
        let own = model.rate.as_ref();
        let own = own.filter(|_| model.source == CostSource::Yours);
        let fields = WRITTEN.map(|kind| {
            let label = kind.name();
            let left_out = if kind.is_needed() { "" } else { "As new input" };
            let field = cx.new(|cx| {
                let mut field = TextInput::new(left_out, false, theme, cx)
                    .into_form_field(&format!("{label}, dollars for a million tokens"));
                if let Some(rate) = own {
                    field.reset_text(kind.of(rate).write(), cx);
                }
                field
            });
            cx.subscribe_in(&field, window, |this, field, event, window, cx| {
                match event {
                    TextInputEvent::Submitted(_) => this.save_price(window, cx),
                    TextInputEvent::Cancelled => this.close_price_form(window, cx),
                    TextInputEvent::Changed(text) => {
                        let wrong = wrong(text).map(str::to_owned);
                        field.update(cx, |field, _| {
                            let is_wrong = wrong.is_some();
                            field.set_said(wrong, is_wrong);
                        });
                    }
                    TextInputEvent::Left(_) => {}
                }
                cx.notify();
            })
            .detach();
            field
        });
        let [first, ..] = &fields;
        first.focus_handle(cx).focus(window, cx);
        self.price_form.opened_from = Some(key_of(model));
        self.price_form.writing = Some(Writing {
            of: key_of(model),
            model: model.model.clone(),
            fields,
            saving: false,
            problem: None,
        });
        cx.notify();
    }

    fn close_price_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let writing = self.price_form.writing.as_ref();
        if writing.is_some_and(|writing| !writing.saving) {
            self.price_form.writing = None;
            self.price_form.control.focus(window, cx);
            cx.notify();
        }
    }

    fn save_price(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(writing) = self.price_form.writing.as_mut().filter(|it| !it.saving) else {
            return;
        };
        let Some(rate) = writing.rate(cx) else {
            return;
        };
        writing.saving = true;
        writing.problem = None;
        let model = writing.model.clone();
        let (this, handle) = (cx.weak_entity(), window.window_handle());
        self.connection.clone().update(cx, |connection, cx| {
            connection.set_price(model, rate, cx, move |answer, cx| {
                // best-effort: nobody waits for the answer once the window is closed.
                let _ = handle.update(cx, |_, window, cx| {
                    this.update(cx, |view, cx| view.price_was_saved(answer, window, cx))
                });
            });
        });
        cx.notify();
    }

    fn price_was_saved(
        &mut self,
        answer: Result<(), String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(writing) = &mut self.price_form.writing else {
            return;
        };
        writing.saving = false;
        match answer {
            Ok(()) => self.close_price_form(window, cx),
            Err(problem) => writing.problem = Some(problem),
        }
        cx.notify();
    }

    fn price_fields(
        &self,
        writing: &Writing,
        model: &str,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let fields = WRITTEN.into_iter().zip(&writing.fields);
        let fields = fields.map(|(kind, field)| {
            let wrong = wrong(field.read(cx).text());
            div()
                .debug_selector(move || format!("price-field-{}", kind.key()))
                .flex_1()
                .min_w(t.scaled(130.))
                .flex()
                .flex_col()
                .gap(t.scaled(4.))
                .child(caption(kind.name(), t))
                .child(field.clone())
                .children(wrong.map(|wrong| caption(wrong, t).text_color(t.tone_danger_fg())))
        });
        let is_ready = !writing.saving && writing.rate(cx).is_some();
        let save = if writing.saving {
            "Saving"
        } else {
            "Save price"
        };
        let problem = writing.problem.clone().map(|problem| {
            div()
                .id("price-problem")
                .role(gpui::Role::Alert)
                .aria_label(problem.clone())
                .text_color(t.tone_danger_fg())
                .child(problem)
        });
        div()
            .id("price-form")
            .debug_selector(|| "price-form".into())
            .role(gpui::Role::Form)
            .aria_label(format!("Price of {model}"))
            .mx(t.scaled(16.))
            .mb(t.scaled(12.))
            .p(t.scaled(14.))
            .rounded(t.radius(RadiusStep::Sm))
            .border_1()
            .border_color(t.border_subtle())
            .bg(t.surface_base())
            .flex()
            .flex_col()
            .gap(t.scaled(12.))
            .child(caption(
                "Dollars for a million tokens. A price of the cache you leave empty is the one of \
                 the input. It is saved in your own configuration, and holds for what runs use \
                 from then on.",
                t,
            ))
            .child(div().flex().flex_wrap().gap(t.scaled(12.)).children(fields))
            .children(problem)
            .child(
                div()
                    .flex()
                    .gap(t.scaled(8.))
                    .child(
                        primary_btn(
                            "price-save",
                            save,
                            is_ready,
                            t,
                            cx.listener(|this, _, window, cx| this.save_price(window, cx)),
                        )
                        .debug_selector(|| "price-save".into()),
                    )
                    .child(small_btn(
                        "price-cancel",
                        "Cancel",
                        !writing.saving,
                        t,
                        cx.listener(|this, _, window, cx| this.close_price_form(window, cx)),
                    )),
            )
    }

    /// Which list the published prices are from, and what brings a newer one.
    fn price_list(
        &self,
        prices: &ProviderPricesView,
        failed: Option<&String>,
        now: Timestamp,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let from = match prices.updated_at {
            Some(at) => format!("Published prices, updated {}", day_and_time(at, now)),
            None => "Published prices, as they come with Yunta".to_owned(),
        };
        let from = if prices.updates {
            from
        } else {
            format!("{from}. The configuration turned updates off.")
        };
        let failed = failed.map(|failed| format!("The last update failed: {failed}"));
        let updating = self.store.read(cx).plans_and_prices.updating;
        let label = if updating { "Updating" } else { "Update now" };
        let update = prices.updates.then(|| {
            small_btn(
                "prices-update",
                label,
                !updating,
                t,
                cx.listener(|this, _, _, cx| {
                    this.connection.update(cx, |c, cx| c.update_prices(cx));
                }),
            )
        });
        let failed =
            failed.map(|failed| said("prices-failed", failed, t).text_color(t.tone_warning_fg()));
        let hidden = (prices.hidden).then(|| said("prices-hidden", PRICES_HIDDEN, t));
        div()
            .border_t_1()
            .border_color(t.border_subtle())
            .px(t.scaled(16.))
            .py(t.scaled(11.))
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(t.scaled(12.))
            .child(
                div()
                    .min_w_0()
                    .children(hidden)
                    .child(said("prices-from", from, t))
                    .children(failed),
            )
            .children(update)
    }
}

/// One account: who it is with, who pays, and its windows side by side.
fn plan_of(plan: &ProviderQuotaView, now: Timestamp, t: &DesktopTheme) -> gpui::Div {
    let name = plan.provider_name.clone();
    let paid = plan.billing.map(|billing| match billing {
        Billing::Plan => "Signed in with a plan",
        Billing::ApiKey => "Billed to your API key",
    });
    let named = div()
        .flex()
        .items_center()
        .gap(t.scaled(8.))
        .child(agent_mark(plan.cli, t, 16., t.ink_primary()))
        .child(heading(name.clone(), 13., t));
    let windows = plan.windows.iter();
    let windows =
        windows.map(|window| window_of(&plan.provider.to_string(), &name, window, now, t));
    let silent = (plan.windows.is_empty() && plan.billing == Some(Billing::Plan))
        .then(|| "It does not say how much is used.".to_owned());
    let note = plan.note.clone().or(silent);
    let note = note.map(|note| said(format!("plan-note-{}", plan.provider), note, t));
    div()
        .p(t.scaled(16.))
        .flex()
        .flex_col()
        .gap(t.scaled(12.))
        .child(head(named, paid, t))
        .when(!plan.windows.is_empty(), |account| {
            account.child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_x(t.scaled(24.))
                    .gap_y(t.scaled(16.))
                    .children(windows),
            )
        })
        .children(note)
}

/// How much of one window of a plan is used, and when it starts again.
fn window_of(
    provider: &str,
    provider_name: &str,
    window: &QuotaWindow,
    now: Timestamp,
    t: &DesktopTheme,
) -> gpui::Div {
    let level = window.level();
    let used = format!("{}% used", window.used_percent);
    let resets = window
        .resets_at
        .map(|at| format!("{RESETS} {}", when(at, now)));
    let says = match &resets {
        Some(resets) => format!("{used}. {resets}"),
        None => used.clone(),
    };
    let id = format!("plan-window-{provider}-{}", window.id);
    let name = format!("{provider_name}, {}", window.name);
    let measured = (window.used_percent, level);
    div()
        .w(t.scaled(WINDOW_WIDTH))
        .max_w_full()
        .flex()
        .flex_col()
        .gap(t.scaled(7.))
        .child(
            div()
                .flex()
                .justify_between()
                .gap(t.scaled(12.))
                .child(div().min_w_0().truncate().child(window.name.clone()))
                .child(level_words(used, level, t.ink_body(), t).flex_shrink_0()),
        )
        .child(percent_bar(id, name, says, measured, t.surface_raised(), t))
        .children(resets.map(|resets| caption(resets, t)))
}

fn columns(t: &DesktopTheme) -> gpui::Stateful<gpui::Div> {
    let column = |name: &'static str| {
        div()
            .id(SharedString::from(format!("prices-column-{name}")))
            .role(gpui::Role::ColumnHeader)
            .aria_label(name)
            .child(name)
    };
    let prices = COLUMNS.map(|kind| {
        let price = column(kind.name()).w(t.scaled(PRICE_WIDTH));
        price.flex_shrink_0().text_right()
    });
    div()
        .id("prices-columns")
        .role(gpui::Role::Row)
        .px(t.scaled(16.))
        .py(t.scaled(9.))
        .flex()
        .gap_x(t.scaled(12.))
        .text_size(t.scaled(12.))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(t.ink_muted())
        .child(column("Model").flex_1().min_w(t.scaled(150.)))
        .children(prices)
        .child(
            column("Cost comes from")
                .w(t.scaled(ORIGIN_WIDTH))
                .pl(t.scaled(BEFORE_ORIGIN))
                .flex_shrink_0(),
        )
}

/// What each of [`COLUMNS`] reads. What the cache keeps an hour is told where it has a price of its
/// own.
fn prices_of(rate: Option<&Rate>) -> [Option<String>; COLUMNS.len()] {
    COLUMNS.map(|kind| {
        let rate = rate?;
        let dollars = |price| rate.in_words(price).unwrap_or_else(|| "None".to_owned());
        let price = dollars(kind.of(rate));
        let is_told_apart = kind == Kind::CacheWrite && rate.cache_write != rate.cache_write_1h;
        Some(if is_told_apart {
            format!("{price} or {}", dollars(rate.cache_write_1h))
        } else {
            price
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_price_tells_the_hour_of_the_cache_apart_when_it_costs_something_else() {
        let dollars = |cents: u64| Usd::from_micros(cents * 10_000);
        let rate = Rate {
            input: dollars(800),
            cache_read: dollars(20),
            cache_write: dollars(1_000),
            cache_write_1h: dollars(1_600),
            output: dollars(4_000),
        };
        let says = |rate: &Rate| prices_of(Some(rate)).map(Option::unwrap);
        assert_eq!(says(&rate), ["$8", "$0.20", "$10 or $16", "$40"]);
        let same = Rate {
            cache_write_1h: rate.cache_write,
            ..rate
        };
        assert_eq!(says(&same), ["$8", "$0.20", "$10", "$40"]);
        let free = Rate {
            cache_write: Usd::ZERO,
            cache_write_1h: Usd::ZERO,
            ..rate
        };
        assert_eq!(says(&free), ["$8", "$0.20", "None", "$40"]);
        assert_eq!(says(&Rate::default()), ["$0"; COLUMNS.len()]);
        assert_eq!(prices_of(None), [None, None, None, None]);
    }
}
