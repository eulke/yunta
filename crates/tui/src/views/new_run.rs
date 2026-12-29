//! The New run screen: the box a person writes in, what the run will do, the runs to start again
//! from, and the list a pill opens over them.
//!
//! Everything it paints comes from [`crate::state::new_run`] in words already. The box is painted
//! as two [`Region`]s, so on a short terminal the fields scroll while the title and the pills
//! stay; what goes under the box is a third one.

use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;
use surco_tokens::Tone;
use yunta_protocol::views::RunTargetView;
use yunta_render::model_picker::Footer;
use yunta_render::new_run::{
    BoxText, Control, FieldView, LimitField, Notice, Pill, PillState, StepModels, TextBox,
    BACK_TO_DEFAULTS, DETAILS, HIDE_DETAILS, IT_RESETS, NO_WORKFLOW_MATCHES, RECENT_RUNS,
};
use yunta_render::views::{run_protected_label, run_scope_label, run_target_label};

use super::model_picker::{self, Extras};
use super::popup::{cells, ends, flow, on_border, rule, Popup, Region};
use super::rail::rail_lines;
use super::text_box::{cut_short, read_text, wrapped, written_text};
use super::{cell_at, error_summary_line, render_key_bar, usage};
use crate::geometry::{display_width, pad_to_width, truncate_to_width};
use crate::state::model_picker::as_open;
use crate::state::new_run::{
    picker_cells, screen_cells, Above, Field, Menu, NewRunScreen, Picker, Place, Row, RowSign,
    AMOUNT_CELLS, BOX_SIDE, LABEL_GAP, PICKER_SIDE, TEXT_ROWS,
};
use crate::state::TuiApp;
use crate::theme::TuiTheme;

/// The fewest rows a text the workflow asks for takes: a box of one row reads as a search field,
/// and a request is a few sentences.
const REQUEST_ROWS: usize = 3;

/// The rows under the box a full box leaves on a short terminal: the summary in two, the first
/// words of a warning or the start of the route, and how much is left out.
const UNDER_ROWS: usize = 4;

/// The cells what goes under the box starts at, so it stands apart from the box and its text.
const UNDER_SIDE: usize = 3;

/// What a problem and a warning start with, so they read as such without color.
const WARNING_SIGN: &str = "!";

/// The width of [`WARNING_SIGN`] and the cell after it, which the rows under it keep.
const WARNING_SIGN_CELLS: usize = 2;

/// The cells between two pills, and between two ways out.
const PILL_GAP: usize = 3;

/// The width of the labels under Details: the longest is `Repository`, and two cells.
const DETAIL_LABEL_CELLS: usize = 12;

/// The rows a list keeps when it opens under what opened it; with less room than this it opens
/// above when there is more there.
const PICKER_ROWS: usize = 10;

/// The width of the labels of the limit: the longer is `Tokens`.
const LIMIT_LABEL_CELLS: usize = 6;

/// The narrowest list: a project or a branch reads as a list and not as a tag.
const PICKER_MIN_CELLS: usize = 34;

/// The rows of a workflow's description in the list, so eight of them fit on a small terminal.
const DESCRIPTION_ROWS: usize = 2;

/// What a frame of the screen reads: the screen, the terminal and the theme.
struct View<'a> {
    app: &'a TuiApp,
    screen: &'a NewRunScreen,
    theme: &'a TuiTheme,
    cols: usize,
}

pub(crate) fn render_new_run(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, theme: &TuiTheme) {
    let view = View {
        app,
        screen: app.new_runs.current(),
        theme,
        cols: screen_cells(usize::from(area.width)),
    };
    let keys = Rect {
        y: area.bottom().saturating_sub(1),
        height: 1,
        ..area
    };
    let (mode, hints) = view.keys();
    render_key_bar(frame, keys, mode, &hints, theme);
    let area = Rect {
        x: area.x + (area.width - cells(view.cols)) / 2,
        width: cells(view.cols),
        ..area
    };

    let above_keys = area.height.saturating_sub(1);
    let body = view.body();
    let pills = view.pills();
    let under = view.under();
    // The border, the pills and the empty row over them.
    let frame_rows = 3 + pills.lines.len();
    let rows = usize::from(above_keys);
    let kept = under.lines.len().min(UNDER_ROWS);
    let box_rows = (body.lines.len() + frame_rows).min(rows.saturating_sub(kept));
    let margin = usize::from(box_rows + under.lines.len() < rows);

    let box_area = Rect {
        x: area.x.saturating_add(1),
        y: area.y.saturating_add(cells(margin)),
        width: area.width.saturating_sub(2),
        height: cells(box_rows),
    };
    let title = view.paint_box(frame, box_area);
    let inside = Rect {
        x: area.x.saturating_add(cells(BOX_SIDE)),
        width: area.width.saturating_sub(cells(2 * BOX_SIDE)),
        ..box_area
    };
    let body_rows = box_rows.saturating_sub(frame_rows);
    let body_area = Rect {
        y: box_area.y + 1,
        height: cells(body_rows),
        ..inside
    };
    let pills_area = Rect {
        y: body_area.bottom() + 1,
        height: cells(pills.lines.len()),
        ..inside
    };
    let under_area = Rect {
        x: area.x.saturating_add(cells(UNDER_SIDE)),
        y: box_area.bottom(),
        width: area.width.saturating_sub(cells(2 * UNDER_SIDE)),
        height: keys.y.saturating_sub(box_area.bottom()),
    };
    let body = body.paint(frame, body_area, theme);
    let pills = pills.paint(frame, pills_area, theme);
    let under = under.paint(frame, under_area, theme);

    if let (Some(at), Place::Field(Field::Input(_))) = (body.focus, &view.screen.place) {
        let gutter = Rect {
            x: inside.x.saturating_sub(2),
            width: 1,
            y: at.y,
            height: 1,
        };
        let sign = Span::styled(theme.cursor_glyph(), theme.border(true));
        frame.render_widget(Paragraph::new(sign), gutter);
    }
    let mut cursor = body.cursor;
    if let Some(picker) = &view.screen.picker {
        let anchor = title.or(body.focus).or(pills.focus).or(under.focus);
        let anchor = anchor.unwrap_or(Position::new(inside.x, body_area.y));
        cursor = view.paint_picker(frame, picker, anchor, area, keys.y);
    }
    let writes = !app.is_covered() && !view.screen.run.is_starting();
    if let Some(cursor) = cursor.filter(|_| writes) {
        frame.set_cursor_position(cursor);
    }
}

impl View<'_> {
    fn on(&self, place: &Place) -> bool {
        !self.screen.run.is_starting() && self.screen.place == *place
    }

    /// The style of something Enter opens or takes. With the focus on it, it keeps the color
    /// that says how it stands.
    fn pick_style(&self, place: &Place, otherwise: Style) -> Style {
        if self.on(place) {
            self.selected_over(otherwise)
        } else {
            otherwise
        }
    }

    /// The focus over `style`, which keeps what `style` says.
    fn selected_over(&self, style: Style) -> Style {
        let selected = self.theme.selected();
        Style {
            fg: style.fg.or(selected.fg),
            ..selected.add_modifier(style.add_modifier)
        }
    }

    /// Something Enter opens, with the sign of a list after its words when it `opens` one.
    fn pick(&self, place: &Place, words: &str, opens: bool, style: Style) -> Vec<Span<'static>> {
        let gap = if words.is_empty() { "" } else { " " };
        let sign = format!("{gap}{}", self.theme.opens_glyph());
        let sign = Span::styled(sign, self.pick_style(place, self.theme.muted()));
        let words = Span::styled(words.to_string(), self.pick_style(place, style));
        std::iter::once(words)
            .chain(opens.then_some(sign))
            .collect()
    }

    /// The width inside the box.
    fn text_cells(&self) -> usize {
        self.cols.saturating_sub(2 * BOX_SIDE)
    }

    fn state_style(&self, state: PillState) -> Style {
        match state {
            PillState::Default => self.theme.body(),
            PillState::Changed => self.theme.changed(),
            PillState::Problem => self.theme.tone(Tone::Warning),
        }
    }

    /// Paints the border with the title on it, and returns where the pick with the focus is.
    fn paint_box(&self, frame: &mut Frame<'_>, area: Rect) -> Option<Position> {
        let theme = self.theme;
        let title = self.screen.run.title();
        let picks = !self.screen.follows() && self.app.new_runs.offers_projects();
        let mut spans = vec![Span::styled(format!(" {}", title.lead), theme.primary())];
        let mut focus = None;
        let mut pick = |place: Place, joined: &str, name: &str, opens: bool, style: Style| {
            spans.push(Span::styled(joined.to_string(), theme.primary()));
            let used = spans.iter().map(Span::width).sum::<usize>();
            if self.on(&place) {
                focus = Some(cell_at(area, 1 + used, 0));
            }
            spans.extend(self.pick(&place, &theme.words(name), opens, style));
        };
        // The words around the picks and the corners stay whole: the names give way.
        let room = usize::from(area.width).saturating_sub(display_width(title.lead) + 18);
        let names = title.project.iter().chain(&title.from).count().max(1);
        let short = |name: &str| truncate_to_width(name, (room / names).max(8), theme.ellipsis());
        if let Some(project) = &title.project {
            let name = short(project);
            pick(Place::Project, " in ", &name, picks, theme.primary());
        } else if picks {
            pick(Place::Project, " in ", "a project", true, theme.primary());
        }
        if let Some(from) = &title.from {
            let style = if title.from_changed {
                theme.changed()
            } else {
                theme.primary()
            };
            pick(Place::StartFrom, "  from ", &short(from), true, style);
        }
        spans.push(Span::raw(" "));
        let writes = self.screen.picker.is_none() && self.screen.written().is_some();
        let block = Block::default()
            .title(Line::from(spans))
            .borders(Borders::ALL)
            .border_set(theme.border_set())
            .border_style(theme.border(writes && !self.screen.run.is_starting()));
        frame.render_widget(block, area);
        focus
    }

    /// What the box holds over its pills.
    fn body(&self) -> Region {
        let theme = self.theme;
        let width = self.text_cells();
        let run = &self.screen.run;
        let mut body = Region::default();
        body.gap();
        if let Some(note) = run.title().note {
            body.extend(wrapped(note, width), theme.muted());
            body.gap();
        }
        let fields = run.fields();
        for field in &fields {
            body.append(self.field(field, width));
        }
        let calm = run.needs_nothing().filter(|_| fields.is_empty());
        if let Some(words) = &calm {
            body.extend(wrapped(&theme.words(words), width), theme.muted());
        }
        let text = run.text_box();
        let asked = fields.is_empty() && calm.is_none();
        if !asked {
            body.gap();
        }
        match text {
            BoxText::Shown(text) => {
                if !asked {
                    body.push(Line::styled(text.label, theme.muted()));
                }
                let rows = if asked { REQUEST_ROWS } else { 1 };
                body.append(self.text(&text, width, rows));
            }
            BoxText::Offered(words) => {
                let place = Place::Offer;
                let style = self.pick_style(&place, theme.tone(Tone::Accent));
                let at = body.lines.len();
                if self.on(&place) {
                    body.focus = Some(at..at + 1);
                }
                body.push(Line::styled(format!("+ {words}"), style));
            }
        }
        self.notice(&mut body, width);
        // The row over the pills is the painter's, so the body does not end with one of its own.
        while body.lines.len() > REQUEST_ROWS && body.lines.last().is_some_and(is_empty) {
            body.lines.pop();
        }
        body
    }

    /// The one text of the run and what it needs, in at least `least` rows.
    fn text(&self, text: &TextBox, width: usize, least: usize) -> Region {
        let place = Place::Field(Field::Text);
        let mut region = self.written(&place, &text.text, &text.placeholder, width, TEXT_ROWS);
        region.extend(
            text.words
                .iter()
                .flat_map(|words| wrapped(&self.theme.said(words), width)),
            self.theme.tone(Tone::Warning),
        );
        while region.lines.len() < least {
            region.gap();
        }
        region
    }

    /// A text a person writes: from the editor while it has the focus, else as the model holds it.
    fn written(
        &self,
        place: &Place,
        held: &str,
        placeholder: &str,
        width: usize,
        rows: usize,
    ) -> Region {
        if !self.on(place) || self.screen.picker.is_some() {
            return Region {
                lines: read_text(held, placeholder, width, rows, self.theme),
                ..Region::default()
            };
        }
        let painted = written_text(&self.screen.editor, placeholder, width, rows, self.theme);
        let (row, _) = painted.cursor;
        Region {
            lines: painted.lines,
            focus: Some(row..row + 1),
            focus_column: 0,
            cursor: Some(painted.cursor),
        }
    }

    /// A field of the box: its label, and its value beside it.
    fn field(&self, field: &FieldView, width: usize) -> Region {
        let theme = self.theme;
        let place = Place::Field(Field::Input(field.input.clone()));
        let on = self.on(&place);
        let label = self.screen.label_cells();
        let column = label + LABEL_GAP;
        let width = width.saturating_sub(column).max(1);
        let placeholder = field.description.as_deref().unwrap_or_default();
        let mut value = match &field.control {
            Control::Choice(choices) => {
                let picked = choices.iter().find(|choice| choice.value == field.text);
                let label = picked.map_or("", |choice| choice.label.as_str());
                let (words, style) = if field.text.is_empty() {
                    // Nothing is chosen, and what the field is for says more than that.
                    (field.description.as_deref().unwrap_or(label), theme.muted())
                } else {
                    (label, theme.body())
                };
                let words = theme.words(words);
                let words = truncate_to_width(&words, width.saturating_sub(2), theme.ellipsis());
                Region {
                    focus: on.then_some(0..1),
                    lines: vec![Line::from(self.pick(&place, &words, true, style))],
                    ..Region::default()
                }
            }
            Control::ShortText | Control::LongText | Control::Checkbox => {
                self.written(&place, &field.text, placeholder, width, TEXT_ROWS)
            }
        };
        value.extend(
            field
                .words
                .iter()
                .flat_map(|words| wrapped(&self.theme.said(words), width)),
            theme.tone(Tone::Warning),
        );
        for (at, line) in value.lines.iter_mut().enumerate() {
            let words = if at == 0 { field.label.as_str() } else { "" };
            let style = if on { theme.primary() } else { theme.muted() };
            let words = pad_to_width(words, label, theme.ellipsis());
            line.spans.insert(0, Span::raw(" ".repeat(LABEL_GAP)));
            line.spans.insert(0, Span::styled(words, style));
        }
        value.focus_column += column;
        value.cursor = value.cursor.map(|(row, at)| (row, column + at));
        value
    }

    /// What stops the start and the ways out of it, and what the terminal has to say.
    fn notice(&self, body: &mut Region, width: usize) {
        let theme = self.theme;
        let warning = theme.tone(Tone::Warning);
        let mut said = Region::default();
        if let Some(error) = &self.app.last_error {
            said.extend(
                wrapped(&error_summary_line(error, false), width),
                theme.tone(Tone::Danger),
            );
        }
        if let Some(notice) = &self.app.notice {
            said.extend(wrapped(&theme.words(notice), width), theme.body());
        }
        let Notice { says, ways_out } = self.app.new_run_notice().unwrap_or(Notice {
            says: Vec::new(),
            ways_out: Vec::new(),
        });
        for says in &says {
            let (lead, text) = (self.theme.said(&says.lead), self.theme.said(&says.text));
            let words = format!("{lead} {text}");
            let lead_cells = display_width(&lead);
            let mut before = 0;
            for row in wrapped(words.trim_end(), width) {
                let bold = lead_cells.saturating_sub(before).min(display_width(&row));
                let start = truncate_to_width(&row, bold, "");
                let rest = row.get(start.len()..).unwrap_or_default().to_string();
                before += display_width(&row) + 1;
                said.push(Line::from(vec![
                    Span::styled(start, warning.add_modifier(Modifier::BOLD)),
                    Span::styled(rest, warning),
                ]));
            }
        }
        let buttons = ways_out.into_iter().map(|way_out| {
            let label = TuiApp::way_out_label(&way_out);
            let words = format!("[ {} ]", theme.words(&label));
            let place = Place::WayOut(way_out);
            let style = self.pick_style(&place, theme.tone(Tone::Accent));
            (vec![Span::styled(words, style)], self.on(&place))
        });
        said.append(flow(buttons, PILL_GAP - 1, width));
        if said.lines.is_empty() {
            return;
        }
        if !body.lines.last().is_some_and(is_empty) {
            body.gap();
        }
        body.append(said);
    }

    fn pills(&self) -> Region {
        let theme = self.theme;
        let pills = self.screen.run.pills();
        if pills.is_empty() && self.screen.run.notice().is_none() {
            let mut region = Region::default();
            region.push(Line::styled(
                theme.words("Loading workflows…"),
                theme.muted(),
            ));
            return region;
        }
        let painted = pills.into_iter().map(|pill| {
            let place = Place::Pill(pill.kind);
            let words = pill_words(&pill, theme);
            let style = self.state_style(pill.state);
            (
                self.pick(&place, &words, pill.opens, style),
                self.on(&place),
            )
        });
        flow(painted, PILL_GAP, self.text_cells())
    }

    /// What the run will do, what to know before it does, its route, and the runs to start again
    /// from. A short terminal cuts it from the end, and a person who does not see a warning starts
    /// the run without it, so the warnings go before the route.
    fn under(&self) -> Region {
        let theme = self.theme;
        let width = self.cols.saturating_sub(2 * UNDER_SIDE);
        let run = &self.screen.run;
        let mut under = Region::default();
        let outline = run.outline();
        let details = outline.map(|outline| self.summary(&mut under, &outline.summary, width));
        self.warnings(&mut under, width);
        if let Some(outline) = outline {
            under.lines.extend(rail_lines(&outline.stops, width, theme));
        }
        if let Some((line, column)) = details.filter(|_| self.on(&Place::Details)) {
            under.focus = Some(line..under.lines.len());
            under.focus_column = column;
        }
        let recent = run.recent_runs();
        if recent.is_empty() {
            return under;
        }
        under.gap();
        under.push(Line::styled(RECENT_RUNS, theme.muted()));
        for (at, run) in recent.into_iter().enumerate() {
            let place = Place::Recent(at);
            let on = self.on(&place);
            let line = under.lines.len();
            if on {
                under.focus = Some(line..line + 1);
            }
            let cursor = if on { theme.cursor_glyph() } else { " " };
            let workflow = truncate_to_width(&run.workflow, width / 2, theme.ellipsis());
            let room = width.saturating_sub(4 + display_width(&workflow));
            let first = run.request.lines().next().unwrap_or_default();
            let request = pad_to_width(first, room, theme.ellipsis());
            under.push(Line::from(vec![
                Span::styled(
                    format!("{cursor} {request}  "),
                    self.pick_style(&place, theme.body()),
                ),
                Span::styled(workflow, self.pick_style(&place, theme.muted())),
            ]));
        }
        under
    }

    /// The sentence that says what the run will do, with the details under it while they are open.
    /// Returns the line and the column of the words that open them.
    fn summary(&self, under: &mut Region, sentence: &str, width: usize) -> (usize, usize) {
        let theme = self.theme;
        let words = if self.screen.details {
            HIDE_DETAILS
        } else {
            DETAILS
        };
        let mut rows = wrapped(&theme.words(sentence), width);
        // The words that open the details follow the sentence when they fit after it.
        let last = rows.pop().unwrap_or_default();
        under.extend(rows, theme.body());
        let used = display_width(&last);
        let style = self.pick_style(&Place::Details, theme.tone(Tone::Accent));
        let open = Span::styled(words, style);
        let column = if used + 1 + display_width(words) <= width {
            let last = Span::styled(format!("{last} "), theme.body());
            under.push(Line::from(vec![last, open]));
            used + 1
        } else {
            under.push(Line::styled(last, theme.body()));
            under.push(Line::from(open));
            0
        };
        let line = under.lines.len() - 1;
        if self.screen.details {
            self.details(under, width);
        }
        (line, column)
    }

    fn warnings(&self, under: &mut Region, width: usize) {
        let now = self.app.now;
        let mut warnings = self.screen.run.warnings(now);
        if let Some(low) = self.screen.run.low_plans(now) {
            let resets = |at| format!(" {IT_RESETS} {}.", usage::starts_again(at, now));
            let plans = low.plans.into_iter();
            warnings.extend(
                plans.map(|plan| plan.says + &plan.resets_at.map_or_else(String::new, resets)),
            );
            // What it means is said once, after the last of them.
            if let Some(last) = warnings.last_mut() {
                *last = format!("{last} {}", low.text);
            }
        }
        for warning in warnings {
            let room = width.saturating_sub(WARNING_SIGN_CELLS);
            let rows = wrapped(&self.theme.said(&warning), room);
            for (at, row) in rows.into_iter().enumerate() {
                let sign = if at == 0 { WARNING_SIGN } else { "" };
                let sign = pad_to_width(sign, WARNING_SIGN_CELLS, "");
                under.push(Line::from(vec![
                    Span::styled(sign, self.theme.tone(Tone::Warning)),
                    Span::styled(row, self.theme.body()),
                ]));
            }
        }
    }

    fn details(&self, under: &mut Region, width: usize) {
        let theme = self.theme;
        let report = self.screen.run.report();
        let Some(target) = report.and_then(|report| report.target.as_ref()) else {
            return;
        };
        // A run that writes nothing has nothing to keep its hands off.
        let protected = if writes_files(target) {
            run_protected_label(target)
        } else {
            None
        };
        let facts = [
            ("Writes", Some(writes(target))),
            ("Protected", protected),
            ("Repository", Some(run_target_label(target))),
        ];
        for (label, fact) in facts {
            let Some(fact) = fact else {
                continue;
            };
            let rows = wrapped(&fact, width.saturating_sub(DETAIL_LABEL_CELLS));
            for (at, row) in rows.into_iter().enumerate() {
                let label = if at == 0 { label } else { "" };
                let label = pad_to_width(label, DETAIL_LABEL_CELLS, "");
                under.push(Line::from(vec![
                    Span::styled(label, theme.muted()),
                    Span::styled(row, theme.body()),
                ]));
            }
        }
    }

    // The list over the screen.

    /// Paints the open list beside `anchor`, over the rows down to `bottom`, and returns where
    /// the text cursor is.
    fn paint_picker(
        &self,
        frame: &mut Frame<'_>,
        picker: &Picker,
        anchor: Position,
        area: Rect,
        bottom: u16,
    ) -> Option<Position> {
        let area = Rect {
            height: bottom.saturating_sub(area.y),
            ..area
        };
        let popup = match self.screen.models_at(self.app.now) {
            Some(models) => {
                let title = if models.goes_back {
                    format!("{} {}", self.theme.back_glyph(), models.title)
                } else {
                    models.title.clone()
                };
                let extras = Extras {
                    title,
                    ..Extras::default()
                };
                let width = model_picker::model_cells(self.cols);
                let (open, footer) = (as_open(&models.models), &models.models.footer);
                model_picker::popup(&picker.models, &open, footer, extras, width, self.theme)
            }
            None => self.menu(picker),
        };
        popup.paint(frame, anchor, area, self.theme)
    }

    fn menu(&self, picker: &Picker) -> Popup {
        let theme = self.theme;
        let rows = self.app.picker_rows();
        let steps = self.screen.steps_at(self.app.now);
        let heading = theme.words(&self.screen.heading(&picker.menu));
        let width = if steps.is_some() {
            model_picker::model_cells(self.cols)
        } else {
            let widest = picker_cells(self.cols);
            picker_width(&rows, &heading, picker, widest, theme)
        };
        let inner = Popup::inside(width);

        let mut head = Region::default();
        let title = on_border(&heading, width);
        // A question longer than the border goes on in the list, whole.
        if title.is_empty() {
            head.extend(wrapped(&heading, inner), theme.primary());
            head.gap();
        }
        let list = match &picker.menu {
            Menu::Text(input) => self.option_text(input, inner),
            Menu::Limit => self.limit(picker, inner),
            menu => {
                if *menu == Menu::Workflows {
                    let search = "Find a workflow";
                    let text = written_text(&picker.search, search, inner, 1, theme);
                    head.append(Region {
                        lines: text.lines,
                        cursor: Some(text.cursor),
                        ..Region::default()
                    });
                    head.gap();
                }
                self.list(&rows, picker.cursor, inner)
            }
        };
        Popup {
            heading: title,
            head,
            list,
            foot: steps.map_or_else(Region::default, |steps| self.under_steps(&steps, inner)),
            width,
            least: PICKER_ROWS,
            covers: false,
        }
    }

    /// Under the rows of a run: how far a pick reaches, and the way back to the defaults while
    /// something differs from them, else when the lists came.
    fn under_steps(&self, steps: &StepModels, width: usize) -> Region {
        let theme = self.theme;
        let Footer { scope, checked, .. } = &steps.footer;
        let right = if steps.back_to_defaults {
            Span::styled(BACK_TO_DEFAULTS, theme.changed())
        } else {
            Span::styled(theme.words(checked), theme.muted())
        };
        let mut foot = Region::default();
        foot.push(rule(width, theme));
        let scope = Span::styled(theme.words(scope), theme.muted());
        foot.lines.extend(ends(scope, right, width));
        foot
    }

    /// The rows of a list, with the cursor on the one at `cursor`.
    fn list(&self, rows: &[Row], cursor: usize, width: usize) -> Region {
        let theme = self.theme;
        let mut list = Region::default();
        if rows.is_empty() {
            list.push(Line::styled(NO_WORKFLOW_MATCHES, theme.muted()));
        }
        let choices = has_choices(rows);
        for (at, row) in rows.iter().enumerate() {
            match row.above {
                Above::Nothing => {}
                Above::Gap => list.gap(),
                Above::Line => list.push(rule(width, theme)),
                Above::Heading(words) => {
                    if at > 0 {
                        list.gap();
                    }
                    list.push(Line::styled(words, theme.muted()));
                }
            }
            let mut painted = self.row(row, at == cursor, choices, width);
            if at == cursor {
                painted.focus = Some(0..painted.lines.len());
            }
            list.append(painted);
        }
        list
    }

    fn row(&self, row: &Row, on: bool, choices: bool, width: usize) -> Region {
        let theme = self.theme;
        let cursor = if on { theme.cursor_glyph() } else { " " };
        let sign = match row.sign {
            RowSign::Choice(true) => theme.in_force_glyph(),
            RowSign::Check(true) => "[x]",
            RowSign::Check(false) => "[ ]",
            RowSign::Choice(false) | RowSign::None => "",
        };
        let sign_cells = sign_cells(row.sign, choices);
        let gutter = format!("{cursor} {}", pad_to_width(sign, sign_cells, ""));
        let indent = display_width(&gutter);
        let taken = row.takes.is_some();
        let mut value = theme.words(&row.value);
        if row.opens() {
            value = format!("{value} {}", theme.opens_glyph());
        }
        let room = width.saturating_sub(indent);
        // Half of the row is the label's, and what a shorter one leaves goes to the value.
        let left = room.saturating_sub(display_width(&theme.words(&row.label)) + 2);
        let value = truncate_to_width(&value, left.max(room / 2), theme.ellipsis());
        let value_cells = display_width(&value);
        let label_cells = room.saturating_sub(value_cells + 2).max(1);

        let mut region = Region::default();
        for (at, label) in wrapped(&theme.words(&row.label), label_cells)
            .into_iter()
            .enumerate()
        {
            let label = pad_to_width(&label, label_cells, "");
            let (gutter, value) = if at == 0 {
                (gutter.clone(), format!("  {value}"))
            } else {
                (" ".repeat(indent), " ".repeat(value_cells + 2))
            };
            let plain = if taken { theme.body() } else { theme.muted() };
            let of_value = match row.state {
                PillState::Default => theme.muted(),
                state => self.state_style(state),
            };
            let (plain, of_value) = match (on, row.state) {
                (false, _) => (plain, of_value),
                (true, PillState::Default) => (theme.selected(), theme.selected()),
                (true, _) => (theme.selected(), self.selected_over(of_value)),
            };
            region.push(Line::from(vec![
                Span::styled(gutter, plain),
                Span::styled(label, plain),
                Span::styled(value, of_value),
            ]));
        }
        let indented = |rows: Vec<String>| {
            let rows = rows.into_iter();
            rows.map(|row| format!("{}{row}", " ".repeat(indent)))
                .collect::<Vec<_>>()
        };
        if !row.detail.is_empty() {
            let mut rows = wrapped(&theme.words(&row.detail), room);
            if rows.len() > DESCRIPTION_ROWS {
                rows.truncate(DESCRIPTION_ROWS);
                if let Some(last) = rows.last_mut() {
                    *last = cut_short(last, room, theme);
                }
            }
            region.extend(indented(rows), theme.muted());
        }
        if let Some(words) = &row.words {
            let rows = wrapped(&self.theme.said(words), room);
            region.extend(indented(rows), theme.tone(Tone::Warning));
        }
        region
    }

    /// The text of one option, written in the list's place.
    fn option_text(&self, input: &str, width: usize) -> Region {
        let theme = self.theme;
        let options = self.screen.run.options().into_iter();
        let Some(option) = options.into_iter().find(|option| option.input == input) else {
            return Region::default();
        };
        let mut region = Region::default();
        if let Some(description) = &option.description {
            region.extend(wrapped(&theme.words(description), width), theme.muted());
            region.gap();
        }
        let text = written_text(&self.screen.editor, "", width, TEXT_ROWS, theme);
        let (row, _) = text.cursor;
        region.append(Region {
            lines: text.lines,
            focus: Some(row..row + 1),
            cursor: Some(text.cursor),
            focus_column: 0,
        });
        region.extend(
            option
                .words
                .iter()
                .flat_map(|words| wrapped(&self.theme.said(words), width)),
            theme.tone(Tone::Warning),
        );
        region
    }

    /// The two amounts of the limit, and under them what the last runs used against it.
    fn limit(&self, picker: &Picker, width: usize) -> Region {
        let theme = self.theme;
        let mut form = Region::default();
        let Some(limit) = self.screen.run.limit_picker() else {
            return form;
        };
        for (at, field) in limit.fields.iter().enumerate() {
            form.append(self.limit_field(field, at == picker.cursor, width));
        }
        let Some(past) = &limit.past else {
            return form;
        };
        form.gap();
        form.extend(wrapped(&theme.words(&past.says), width), theme.muted());
        let value = past.runs.iter().map(|run| display_width(&run.says)).max();
        let value = value.unwrap_or(0);
        let cells = width.saturating_sub(value + usage::GAP);
        let draws = cells >= usage::NARROWEST_BAR;
        let limit = past.limit.as_ref();
        for run in &past.runs {
            let mut row = if draws {
                usage::length(run.amount, limit.map(|it| it.amount), past.of, cells, theme)
            } else {
                Vec::new()
            };
            let gap = width.saturating_sub(usage::cells(&row) + display_width(&run.says));
            row.push(Span::raw(" ".repeat(gap)));
            row.push(Span::styled(run.says.clone(), theme.tone(Tone::Strong)));
            form.push(Line::from(row));
        }
        if let Some(limit) = limit.filter(|_| draws) {
            // The name of the mark stands under it, on the side that has room.
            let at = usage::cell_of(limit.amount, past.of, cells);
            let (mark, name) = (usage::limit_mark(theme), format!("Limit {}", limit.says));
            let taken = display_width(&name) + 1;
            let (before, words) = if at + taken < width {
                (at, format!("{mark} {name}"))
            } else {
                (at.saturating_sub(taken), format!("{name} {mark}"))
            };
            form.push(Line::from(vec![
                Span::raw(" ".repeat(before)),
                Span::styled(words, theme.muted()),
            ]));
        }
        form
    }

    /// One amount of the limit, with who set it beside it and what is wrong with it under both.
    fn limit_field(&self, field: &LimitField, on: bool, width: usize) -> Region {
        let theme = self.theme;
        let cursor = if on { theme.cursor_glyph() } else { " " };
        let ink = if on { theme.primary() } else { theme.muted() };
        let label = pad_to_width(field.label, LIMIT_LABEL_CELLS, "");
        let before = format!("{cursor} {label}{}", " ".repeat(LABEL_GAP));
        let column = display_width(&before);
        let (value, at) = if on {
            let editor = &self.screen.editor;
            let text = written_text(editor, field.placeholder, AMOUNT_CELLS, 1, theme);
            (text.lines, Some((0, column + text.cursor.1)))
        } else {
            (
                read_text(&field.text, field.placeholder, AMOUNT_CELLS, 1, theme),
                None,
            )
        };
        let mut row = vec![Span::styled(before, ink)];
        row.extend(value.into_iter().flat_map(|line| line.spans));
        let set_by = field.set_by.as_deref().unwrap_or_default();
        let room = width.saturating_sub(column + AMOUNT_CELLS + LABEL_GAP);
        let beside = display_width(set_by) <= room;
        if beside && !set_by.is_empty() {
            let blank = (column + AMOUNT_CELLS + LABEL_GAP).saturating_sub(usage::cells(&row));
            row.push(Span::raw(" ".repeat(blank)));
            row.push(Span::styled(set_by.to_string(), theme.muted()));
        }
        let mut region = Region {
            lines: vec![Line::from(row)],
            focus: on.then_some(0..1),
            focus_column: 0,
            cursor: at,
        };
        let mut under = |words: &str, ink: Style| {
            let rows = wrapped(&theme.said(words), width.saturating_sub(column)).into_iter();
            region.extend(rows.map(|row| format!("{}{row}", " ".repeat(column))), ink);
        };
        if !beside {
            under(set_by, theme.muted());
        }
        if let Some(words) = &field.words {
            under(words, theme.tone(Tone::Warning));
        }
        region
    }

    // The key bar.

    /// The mode and what the keys do, the ones a person needs first at the front: a narrow
    /// terminal leaves out the last ones.
    fn keys(&self) -> (&'static str, Vec<(&'static str, &'static str)>) {
        const MODE: &str = "NEW RUN";
        const MODELS: &str = "MODEL";
        let screen = self.screen;
        if screen.run.is_starting() {
            return ("STARTING", vec![("Esc", "back keeps it running")]);
        }
        if let Some(picker) = &screen.picker {
            let start = ("Ctrl+S", "start");
            if let Some(models) = screen.models_at(self.app.now) {
                let open = as_open(&models.models);
                let mut hints = model_picker::keys(&picker.models, &open, self.theme);
                if !picker.models.writes(&open) {
                    hints.extend(models.by_step.then_some(("c", "by step")));
                    hints.push(("Esc", if models.goes_back { "back" } else { "close" }));
                    hints.extend([("r", "look for new"), start]);
                }
                return (MODELS, hints);
            }
            if let Some(steps) = screen.steps_at(self.app.now) {
                let mut hints = vec![(self.theme.up_down_keys(), "step"), ("Enter", "models")];
                hints.extend(steps.back_to_defaults.then_some(("d", "defaults")));
                hints.extend([("Esc", "close"), start]);
                return (MODELS, hints);
            }
            let close = if picker.opened_from_a_list() {
                "back"
            } else {
                "close"
            };
            return (
                MODE,
                match picker.menu {
                    Menu::Workflows => vec![
                        ("Enter", "pick"),
                        ("Arrows", "move"),
                        ("Ctrl+O", "edit YAML"),
                        ("Esc", close),
                    ],
                    Menu::Text(_) => vec![("Enter", "done"), ("Esc", close)],
                    Menu::Limit => vec![
                        ("Enter", "done"),
                        ("Tab", "cost or tokens"),
                        start,
                        ("Esc", close),
                    ],
                    Menu::Decisions | Menu::Options => vec![
                        ("Enter", "choose"),
                        ("Arrows", "move"),
                        start,
                        ("Esc", close),
                    ],
                    _ => vec![("Enter", "pick"), ("Arrows", "move"), ("Esc", close)],
                },
            );
        }
        let start = ("Ctrl+S", "start");
        let back = ("Esc", "back");
        let mut hints = match (&screen.place, screen.written()) {
            (_, Some(Field::Text)) => {
                let mut hints = vec![
                    ("Enter", "start"),
                    ("Ctrl+N", "new line"),
                    ("Tab", "options"),
                ];
                if screen.editor.is_empty() && !screen.follows() {
                    hints.push(("/", "workflows"));
                }
                hints.push(back);
                hints
            }
            (_, Some(Field::Input(_) | Field::Limit(_))) => {
                vec![("Enter", "start"), ("Tab", "next"), back]
            }
            (Place::WayOut(_), None) => vec![("Enter", "take it"), start, ("Tab", "next"), back],
            (Place::Recent(_), None) => vec![("Enter", "use it"), start, ("Tab", "next"), back],
            (Place::Offer, None) => vec![("Enter", "write"), start, ("Tab", "next"), back],
            (Place::Details, None) => {
                let shows = if screen.details { "hide" } else { "show" };
                vec![("Enter", shows), start, ("Tab", "next"), back]
            }
            (_, None) => vec![("Enter", "open"), ("Arrows", "move"), start, back],
        };
        if screen.run.awaits_workflows() {
            hints.retain(|(_, does)| *does != "start");
        }
        (MODE, hints)
    }
}

fn is_empty(line: &Line<'static>) -> bool {
    line.width() == 0
}

fn pill_words(pill: &Pill, theme: &TuiTheme) -> String {
    let provider = pill.provider.iter().map(|name| format!(" · {name}"));
    let words = theme.words(&(pill.label.clone() + &provider.collect::<String>()));
    if pill.state == PillState::Problem {
        format!("{WARNING_SIGN} {words}")
    } else {
        words
    }
}

/// What the run may write, in the words of the box: the engine's pattern for every file says
/// nothing to a person.
fn writes(target: &RunTargetView) -> String {
    if !writes_files(target) {
        "Nothing".to_string()
    } else if target.writable_paths.iter().any(|path| path == "**") {
        "Any file in its worktree".to_string()
    } else {
        run_scope_label(target)
    }
}

const fn writes_files(target: &RunTargetView) -> bool {
    target.dynamic_scope || !target.writable_paths.is_empty()
}

fn has_choices(rows: &[Row]) -> bool {
    rows.iter()
        .any(|row| matches!(row.sign, RowSign::Choice(_)))
}

/// The width of a row's sign. In a list of choices a row without one keeps their column.
const fn sign_cells(sign: RowSign, choices: bool) -> usize {
    match sign {
        RowSign::Check(_) => 4,
        RowSign::Choice(_) => 2,
        RowSign::None => {
            if choices {
                2
            } else {
                0
            }
        }
    }
}

/// The width of a list: what its rows need, between a list that still reads as one and `widest`.
fn picker_width(
    rows: &[Row],
    heading: &str,
    picker: &Picker,
    widest: usize,
    theme: &TuiTheme,
) -> usize {
    let described = rows.iter().any(|row| !row.detail.is_empty());
    if described || matches!(picker.menu, Menu::Workflows | Menu::Text(_) | Menu::Limit) {
        return widest;
    }
    let choices = has_choices(rows);
    let row_cells = |row: &Row| {
        let opens = if row.opens() { 2 } else { 0 };
        let words =
            display_width(&theme.words(&row.label)) + display_width(&theme.words(&row.value));
        sign_cells(row.sign, choices) + words + opens
    };
    // The cursor's column and the gap before the value.
    let around = 2 + 2 + 2 * PICKER_SIDE;
    let needed = rows.iter().map(row_cells).max().unwrap_or(0) + around;
    needed
        .max(display_width(heading) + 4)
        .max(PICKER_MIN_CELLS)
        .min(widest)
}

// The script comes from a crate that builds on Unix alone.
#[cfg(unix)]
#[cfg(test)]
mod tests;
