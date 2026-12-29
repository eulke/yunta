//! The runners in Settings, with the identity, model or fallbacks of one of them open over it.
//!
//! What each line says is [`yunta_render::runner_settings`]'s. A wide list has the fallbacks in a
//! column of their own; a narrow one puts them under the model, with the words that head that
//! column. The sign of the cursor goes before the part of a runner the keys are on, so it says
//! what Enter opens without a color.

mod identity;

use ratatui::layout::{Position, Rect};
use ratatui::text::{Line, Span};
use ratatui::Frame;
use surco_tokens::Tone;
use yunta_render::model_picker::{Footer, Row, CHOOSE_A_MODEL, SEARCH_MODELS};
use yunta_render::runner_settings::{
    FallbackKind, FallbackList, FallbackModels, FallbackRow, OpenView, RulePicker, RuleState,
    RunnerRef, RunnerRow, Tab, ANOTHER_MODEL, FALLBACKS_IN_ORDER, IF_IT_CANNOT_RUN,
};

use super::model_picker::{self, Extras, Mark, Sections};
use super::popup::{ends, on_border, paint_with_keys, rule, Popup, Region};
use super::text_box::wrapped;
use crate::geometry::{display_width, pad_to_width, truncate_to_width};
use crate::state::settings::fallbacks::Stop;
use crate::state::settings::runners::{as_open, runner_line, Part, RunnerLine, Runners};
use crate::state::settings::Edit;
use crate::state::TuiApp;
use crate::theme::{with_runner_icon, TuiTheme};

/// The narrowest list with the fallbacks in a column: under it, the widest rule of today and what
/// it runs do not fit beside two names.
const WIDE_CELLS: usize = 80;

/// The cells before a part of a line: the sign of the cursor and a space.
const SIGN_CELLS: usize = 2;

/// The widest a name gets before it is cut, so the models stay in one column.
const NAME_CELLS: usize = 20;

/// The cells of the column of fallbacks: two names of the length a runner has.
const FALLBACK_CELLS: usize = 26;

/// The columns of the table.
pub(super) struct Columns {
    icon: usize,
    name: usize,
    model: usize,
    /// `None` where the fallbacks go under the model.
    fallbacks: Option<usize>,
}

impl Columns {
    pub(super) fn of(rows: &[RunnerRow], width: usize) -> Self {
        let icon = rows
            .iter()
            .filter_map(|row| row.icon)
            .map(|icon| display_width(&with_runner_icon("", Some(icon))))
            .max()
            .unwrap_or(0);
        let names = rows.iter().map(|row| display_width(&row.name));
        let name = (icon + names.max().unwrap_or(0)).min(NAME_CELLS) + 2;
        let fallbacks = (width >= WIDE_CELLS).then_some(FALLBACK_CELLS);
        let used = SIGN_CELLS + name + SIGN_CELLS + fallbacks.map_or(0, |cells| cells + SIGN_CELLS);
        Self {
            icon,
            name,
            model: width.saturating_sub(used).max(1),
            fallbacks,
        }
    }

    /// The heading of the table, which says what each column is where there are columns.
    pub(super) fn heading(&self, section: &str, theme: &TuiTheme) -> Line<'static> {
        let mut spans = vec![Span::styled(
            pad_to_width(section, SIGN_CELLS + self.name, theme.ellipsis()),
            theme.primary(),
        )];
        if self.fallbacks.is_some() {
            let model = pad_to_width("Model", SIGN_CELLS + self.model, theme.ellipsis());
            spans.push(Span::styled(
                format!("{model}{}{IF_IT_CANNOT_RUN}", " ".repeat(SIGN_CELLS)),
                theme.muted(),
            ));
        }
        Line::from(spans)
    }
}

/// The lines of `row`, whose keys are on `on`, or on none when another line has them.
pub(super) fn lines(
    row: &RunnerRow,
    on: Option<Part>,
    columns: &Columns,
    theme: &TuiTheme,
) -> Vec<Line<'static>> {
    let sign = |part: Part| {
        let sign = if on == Some(part) {
            theme.cursor_glyph()
        } else {
            ""
        };
        format!("{sign:<SIGN_CELLS$}")
    };
    let style = |part: Part, plain| {
        if on == Some(part) {
            theme.selected()
        } else {
            plain
        }
    };
    let name = match row.name.as_str() {
        "" => "name",
        name => name,
    };
    let name_style = if row.inherited || row.name.is_empty() {
        theme.muted()
    } else {
        theme.body()
    };
    let icon = with_runner_icon("", row.icon);
    let mut first = vec![
        Span::styled(sign(Part::Name), theme.body()),
        Span::styled(
            format!("{icon:>width$}", width = columns.icon),
            theme.muted(),
        ),
        Span::styled(
            pad_to_width(
                name,
                columns.name.saturating_sub(columns.icon),
                theme.ellipsis(),
            ),
            style(Part::Name, name_style),
        ),
        Span::styled(sign(Part::Model), theme.body()),
    ];

    let (label, state) = match &row.model {
        Some(model) => (model.label.clone(), model.state.as_ref()),
        None => (CHOOSE_A_MODEL.to_owned(), None),
    };
    let label = truncate_to_width(&theme.words(&label), columns.model, theme.ellipsis());
    let (state, state_style) = match state {
        Some(RuleState::Today(words)) => (words.clone(), theme.muted()),
        Some(RuleState::NewerIsOut(words)) => (words.clone(), theme.tone(Tone::Info)),
        None => (String::new(), theme.muted()),
    };
    let state = match (row.inherited, state.is_empty()) {
        (true, true) => "inherited".to_owned(),
        (true, false) => theme.words(&format!("{state} · inherited")),
        (false, _) => theme.words(&state),
    };
    let beside = display_width(&label) + SIGN_CELLS + display_width(&state) <= columns.model;
    let model_style = style(Part::Model, theme.body());
    let mut used = display_width(&label);
    first.push(Span::styled(label, model_style));
    if beside && !state.is_empty() {
        used += SIGN_CELLS + display_width(&state);
        first.push(Span::raw(" ".repeat(SIGN_CELLS)));
        first.push(Span::styled(state.clone(), state_style));
    }

    let under = " ".repeat(SIGN_CELLS + columns.name);
    let mut rest = Vec::new();
    if !beside {
        rest.push(Line::from(vec![
            Span::raw(format!("{under}{}", " ".repeat(SIGN_CELLS))),
            Span::styled(
                truncate_to_width(&state, columns.model, theme.ellipsis()),
                state_style,
            ),
        ]));
    }
    if let Some(fallbacks) = &row.fallbacks {
        let plain = if row.model.is_some() && fallbacks.is_empty() {
            theme.muted()
        } else {
            theme.body()
        };
        let style = style(Part::Fallbacks, plain);
        match columns.fallbacks {
            Some(cells) => {
                first.push(Span::raw(" ".repeat(columns.model.saturating_sub(used))));
                first.push(Span::styled(sign(Part::Fallbacks), theme.body()));
                let words = truncate_to_width(fallbacks, cells, theme.ellipsis());
                first.push(Span::styled(words, style));
            }
            None => {
                let heading = format!("{IF_IT_CANNOT_RUN}: ");
                let room = columns.model.saturating_sub(display_width(&heading));
                rest.push(Line::from(vec![
                    Span::raw(under.clone()),
                    Span::styled(sign(Part::Fallbacks), theme.body()),
                    Span::styled(heading, theme.muted()),
                    Span::styled(truncate_to_width(fallbacks, room, theme.ellipsis()), style),
                ]));
            }
        }
    }
    if let Some(problem) = &row.problem {
        let indent = " ".repeat(SIGN_CELLS);
        let width = SIGN_CELLS + columns.name + columns.model;
        for words in wrapped(problem, width) {
            let words = format!("{indent}{words}");
            rest.push(Line::styled(words, theme.tone(Tone::Danger)));
        }
    }
    let mut lines = vec![Line::from(first)];
    lines.extend(rest);
    lines
}

/// What Enter opens in the line of `row`, and whose model it is.
pub(super) fn about(row: &RunnerRow, on: Part) -> String {
    let opens = match on {
        Part::Name => "Enter writes its name.",
        Part::Fallbacks => "Enter chooses what runs in its place.",
        Part::Model => "Enter chooses its model.",
    };
    let of = match &row.runner {
        RunnerRef::New => "New runner".to_owned(),
        RunnerRef::Named(name) => format!("runners.{name}"),
    };
    let provider = row.model.as_ref();
    let provider = provider.map_or_else(String::new, |model| format!(" · {}", model.provider));
    format!("{of}{provider} · {opens}")
}

/// Paints the open control beside `anchor`, and its keys in the last row of `area`.
pub(super) fn paint_open(
    frame: &mut Frame<'_>,
    app: &TuiApp,
    anchor: Position,
    area: Rect,
    theme: &TuiTheme,
) {
    if let Some(Edit::Identity(edit)) = &app.editing_field {
        identity::paint(frame, app, edit, anchor, area, theme);
        return;
    }
    let Some(mut view) = app.open_runner_view(app.now) else {
        return;
    };
    let fields = &app.config_state(app.settings_scope).fields;
    let runners = &fields.runners;
    if let Some(RunnerLine::Runner(runner)) = fields.selected().and_then(runner_line) {
        if let Some(icon) = runners.row(&runner).and_then(|row| row.icon) {
            let title = match &mut view {
                OpenView::Rule(rule) => &mut rule.title,
                OpenView::Fallbacks(list) => &mut list.title,
            };
            *title = with_runner_icon(title, Some(icon));
        }
    }
    let width = model_picker::model_cells(usize::from(area.width));
    let (popup, mode, hints) = match &view {
        OpenView::Rule(rule) => (
            rule_popup(runners, rule, width, theme),
            "MODEL",
            rule_keys(runners, rule, theme),
        ),
        OpenView::Fallbacks(list) => (
            fallbacks_popup(runners, list, width, theme),
            "FALLBACKS",
            fallback_keys(runners, list, theme),
        ),
    };
    paint_with_keys(frame, app, popup, anchor, area, (mode, &hints), theme);
}

fn rule_keys(
    runners: &Runners,
    rule: &RulePicker,
    theme: &TuiTheme,
) -> Vec<(&'static str, &'static str)> {
    let open = as_open(rule);
    let mut hints = model_picker::keys(&runners.keys, &open, theme);
    let tab = match rule.tab {
        Tab::Latest => "fixed",
        Tab::Fixed => "latest",
    };
    if runners.keys.writes(&open) {
        hints.push(("Tab", tab));
        return hints;
    }
    hints.insert(1, ("Tab", tab));
    if open.follow_latest.is_some() {
        hints.push(("f", "follow"));
    }
    if open.own_effort().is_some() {
        hints.push(("m", "model default"));
    }
    hints.push(("r", "look for new"));
    hints
}

fn rule_popup(runners: &Runners, rule: &RulePicker, width: usize, theme: &TuiTheme) -> Popup {
    let mut tabs = Vec::new();
    for tab in [Tab::Latest, Tab::Fixed] {
        // The sign says it where there is no color.
        let (words, style) = if tab == rule.tab {
            (format!("[{}]", tab.label()), theme.selected())
        } else {
            (format!(" {} ", tab.label()), theme.muted())
        };
        tabs.push(Span::styled(words, style));
        tabs.push(Span::raw(" "));
    }
    let mut yaml: Vec<String> = Vec::new();
    for (key, value) in &rule.yaml {
        let pair = format!("{key}: {value}");
        let fits = |row: &&mut String| {
            display_width(row) + SIGN_CELLS + display_width(&pair) <= Popup::inside(width)
        };
        match yaml.last_mut().filter(fits) {
            Some(row) => row.extend(["  ", &pair]),
            None => yaml.push(pair),
        }
    }
    let yaml = yaml
        .iter()
        .flat_map(|row| wrapped(row, Popup::inside(width)));
    let extras = Extras {
        title: rule.title.clone(),
        head: vec![Line::from(tabs)],
        dock: yaml.map(|row| Line::styled(row, theme.muted())).collect(),
    };
    let footer = Footer {
        scope: "",
        checked: rule.checked.clone(),
        checking: rule.checking,
    };
    let open = as_open(rule);
    model_picker::popup(&runners.keys, &open, &footer, extras, width, theme)
}

fn fallback_keys(
    runners: &Runners,
    list: &FallbackList,
    theme: &TuiTheme,
) -> Vec<(&'static str, &'static str)> {
    let keys = &runners.fallbacks;
    let on = keys.on(list);
    let opens = |is_open: bool| if is_open { "close" } else { "open" };
    if on == Stop::Search {
        let esc = if keys.search.is_empty() {
            "back"
        } else {
            "clear"
        };
        return vec![
            ("Enter", "first match"),
            (theme.down_key(), "list"),
            ("Esc", esc),
        ];
    }
    let mut hints = vec![(theme.up_down_keys(), "select")];
    let enter = match on {
        Stop::Runner(at) if at < list.entries.len() => {
            hints.extend(list.moves.then(|| (theme.left_right_keys(), "move")));
            hints.push(("x", "remove"));
            "done"
        }
        Stop::Runner(_) | Stop::Model(_) => "add",
        Stop::AnotherModel => opens(list.models.is_some()),
        Stop::Older(provider) => {
            let models = list.models.iter().flat_map(|models| &models.sections);
            let mut folds = models.filter(|section| section.provider == provider);
            let fold = folds.next().and_then(|section| section.older.as_ref());
            opens(fold.is_some_and(|older| older.open))
        }
        Stop::Search => "first match",
    };
    hints.push(("Enter", enter));
    if list.models.is_some() {
        hints.push(("/", "search"));
        hints.push(("r", "look for new"));
        hints.push(("Esc", "back"));
    } else if enter != "done" {
        hints.push(("Esc", "done"));
    }
    hints
}

fn fallbacks_popup(
    runners: &Runners,
    fallbacks: &FallbackList,
    width: usize,
    theme: &TuiTheme,
) -> Popup {
    let inside = Popup::inside(width);
    let on = runners.fallbacks.on(fallbacks);
    let mut head = Region::default();
    let heading = on_border(&fallbacks.title, width);
    if heading.is_empty() {
        head.extend(wrapped(&fallbacks.title, inside), theme.primary());
    }
    let mut list = Region::default();
    if let Some(words) = &fallbacks.empty {
        list.extend(wrapped(words, inside), theme.body());
    }
    for (place, entry) in fallbacks.entries.iter().enumerate() {
        let sign = format!("{}", place + 1);
        let on = on == Stop::Runner(place);
        list.append(fallback(&sign, entry, on, inside, theme));
    }
    list.gap();
    list.push(Line::styled(fallbacks.add, theme.muted()));
    for (place, other) in fallbacks.others.iter().enumerate() {
        let on = on == Stop::Runner(fallbacks.entries.len() + place);
        list.append(fallback("+", other, on, inside, theme));
    }
    let opener = list.lines.len();
    list.push(another_model(
        fallbacks.models.is_some(),
        on == Stop::AnotherModel,
        theme,
    ));
    if let Some(models) = &fallbacks.models {
        list.append(models_to_add(runners, models, &on, inside, theme));
    }
    if on == Stop::AnotherModel {
        // What it opens comes into view with it.
        list.focus = Some(opener..list.lines.len());
    }
    let mut foot = Region::default();
    foot.push(rule(inside, theme));
    foot.extend(wrapped(FALLBACKS_IN_ORDER, inside), theme.muted());
    let fixed = 2 + head.lines.len() + foot.lines.len();
    Popup {
        heading,
        head,
        list,
        foot,
        width,
        least: fixed + model_picker::LIST_ROWS,
        covers: true,
    }
}

/// The row that opens the models, and closes them.
fn another_model(is_open: bool, on: bool, theme: &TuiTheme) -> Line<'static> {
    let (cursor, style) = if on {
        (theme.cursor_glyph(), theme.selected())
    } else {
        (" ", theme.body())
    };
    let chevron = if is_open {
        theme.closes_glyph()
    } else {
        theme.opens_glyph()
    };
    Line::from(Span::styled(
        format!("{cursor} {ANOTHER_MODEL} {chevron}"),
        style,
    ))
}

/// The models the list can take, under the row that opens them.
fn models_to_add(
    runners: &Runners,
    models: &FallbackModels,
    on: &Stop,
    width: usize,
    theme: &TuiTheme,
) -> Region {
    let width = width.saturating_sub(SIGN_CELLS);
    let writes = *on == Stop::Search;
    let search = &runners.fallbacks.search;
    let mut region = model_picker::search(search, SEARCH_MODELS, writes, width, theme);
    if writes {
        region.focus = Some(0..1);
    }
    region.gap();
    let marks = |row: &Row| match on {
        Stop::Model(model) if *model == row.picks => Mark::Cursor,
        _ => Mark::None,
    };
    let on_fold = match on {
        Stop::Older(provider) => Some(provider),
        _ => None,
    };
    let sections = Sections {
        marks: &marks,
        on_fold,
        theme,
        width,
    };
    region.append(sections.paint(&models.sections, models.no_match.as_deref()));
    region.indented(SIGN_CELLS)
}

/// A row of the open list: its sign, then a runner with its model at the right, or a model with
/// its provider there. What does not fit in the row goes under the name.
fn fallback(sign: &str, row: &FallbackRow, on: bool, width: usize, theme: &TuiTheme) -> Region {
    let cursor = if on { theme.cursor_glyph() } else { " " };
    let (name, beside) = match (&row.model, row.kind) {
        (None, _) => (row.name.clone(), String::new()),
        (Some(model), FallbackKind::Runner) => (row.name.clone(), theme.words(&model.label)),
        (Some(model), FallbackKind::Model) => (theme.words(&model.label), model.provider.clone()),
    };
    let name = with_runner_icon(&name, row.icon);
    let sign = format!("{cursor} {sign} ");
    let indent = display_width(&sign);
    let width = width.saturating_sub(indent);
    let (name_style, beside_style) = if on {
        (theme.selected(), theme.selected())
    } else {
        (theme.body(), theme.muted())
    };
    let mut region = Region::default();
    region.lines.extend(ends(
        Span::styled(name, name_style),
        Span::styled(beside, beside_style),
        width,
    ));
    if let Some(problem) = &row.problem {
        region.extend(wrapped(problem, width), theme.tone(Tone::Danger));
    }
    if on {
        region.focus = Some(0..region.lines.len());
    }
    let mut region = region.indented(indent);
    let first = region.lines.first_mut();
    if let Some(before) = first.and_then(|line| line.spans.first_mut()) {
        *before = Span::styled(sign, name_style);
    }
    region
}
