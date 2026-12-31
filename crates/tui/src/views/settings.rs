//! Scoped Settings renderer for shared defaults, project exceptions and host files with
//! clamped vertical scrolling, Admin RBAC gating, empty-config initialization,
//! and advisory YAML migration diff previews.

mod owners;

use crate::settings_calls::Target;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;
use surco_tokens::Tone;
use yunta_domain::breakdown::counted;

use crate::geometry::{hard_wrap_tokens, truncate_to_width};
use crate::intent::SettingsScope;
use crate::settings::{display_value, field_choices, readable, rule_hints};
use crate::state::settings::agent_profiles::{agent_profile_line, AgentProfileLine};
use crate::state::settings::{
    can_reset, line_at, local_value, resolved, switch_of, value_text, Edit, Selection,
};
use crate::state::{InitPreview, TuiApp};
use crate::theme::TuiTheme;
use crate::views::amount_lines::{self, Amount};
use crate::views::popup::flow;
use crate::views::text_box::wrapped;
use crate::views::{
    agent_profiles, cell_at, leeway, render_cockpit_header, render_status_bar, usage,
};
use yunta_domain::settings::{policy_fields, ConfigField, ConfigForm, ConfigQuantity};
use yunta_domain::spend::Prices;
use yunta_protocol::methods::{PolicyStatusView, ProjectUsageView};
use yunta_render::agent_profile_settings::{
    AgentProfileRef, AgentProfileRow, AgentProfileSettings, FROM_OTHER_LAYERS,
};
use yunta_render::settings_navigation::section;
use yunta_render::usage::{parts, PartName, PRICES_HIDDEN};

/// Renders the Settings editor screen with clamped viewport scrolling.
pub(crate) fn render_settings(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &mut TuiApp,
    theme: &TuiTheme,
) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(6),
            Constraint::Length(1),
        ])
        .split(area);
    let Some(&header_area) = chunks.first() else {
        return;
    };
    let Some(&body_area) = chunks.get(1) else {
        return;
    };
    let Some(&status_area) = chunks.get(2) else {
        return;
    };

    render_cockpit_header(frame, header_area, app, theme);

    if app.owners.menu.is_some() {
        owners::render(frame, body_area, status_area, app, theme);
        return;
    }
    let scope = app.settings_scope;
    let is_admin = app.can_edit_settings();
    let cfg = app.config_state(scope).clone();
    let advisory_items: Vec<_> = app
        .advisory_config_migrations_for(scope)
        .into_iter()
        .cloned()
        .collect();
    let has_advisory = !advisory_items.is_empty();
    let structured = scope != SettingsScope::Organization
        && cfg.loaded
        && !cfg.fields.advanced
        && cfg
            .fields
            .form
            .as_ref()
            .is_some_and(|f| f.source == cfg.source);
    let is_uninit_project = scope == SettingsScope::Project && cfg.loaded && cfg.revision.is_none();

    let inner_w = usize::from(body_area.width.saturating_sub(2)).max(1);
    let inner_h = usize::from(body_area.height.saturating_sub(2)).max(1);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut selected = None;
    let scopes = [
        SettingsScope::Person,
        SettingsScope::Project,
        SettingsScope::Organization,
    ];
    let mut scope_spans: Vec<Span<'static>> = scopes
        .iter()
        .flat_map(|s| {
            let label = format!(" {} ", s.as_str());
            let st = if *s == scope {
                theme.selected()
            } else {
                theme.muted()
            };
            [Span::styled(label, st), Span::raw(" ")]
        })
        .collect();
    if scope.named() {
        let what = match &cfg.target {
            Some(Target::Owner(_)) => {
                format!(
                    " Shared defaults · {}",
                    counted(app.owners.impact.len(), "project", "projects")
                )
            }
            _ => " Project exceptions".into(),
        };
        scope_spans = vec![Span::styled(theme.words(&what), theme.primary())];
    }
    if structured && !app.editing_settings {
        scope_spans.push(Span::styled("  / find or jump", theme.tone(Tone::Accent)));
    }
    lines.push(Line::from(scope_spans));
    if scope == SettingsScope::Organization {
        lines.push(Line::default());
    } else {
        lines.push(Line::styled(owners::SHORTCUTS, theme.tone(Tone::Accent)));
    }

    if scope != SettingsScope::Organization && !is_admin {
        for chunk in hard_wrap_tokens(
            "Read-only access: Admin role is required to initialize or modify configuration.",
            inner_w,
        ) {
            lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Warning))));
        }
        lines.push(Line::default());
    }

    if structured {
        if is_uninit_project && is_admin {
            lines.push(Line::styled(
                "No project file · I initialize or edit fields",
                theme.tone(Tone::Info),
            ));
        }
        if has_advisory {
            lines.push(Line::styled(
                "Advisory migration · M review",
                theme.tone(Tone::Warning),
            ));
        }
        selected = render_fields(&mut lines, app, inner_w, inner_h, theme);
    } else {
        let is_shown = scope == SettingsScope::Organization && cfg.loaded;
        if let Some(status) = app.org_policy.as_deref().filter(|_| is_shown) {
            organization_limits(&mut lines, status, inner_w, theme);
        }
        if is_uninit_project {
            for chunk in hard_wrap_tokens(
                "Project config (.yunta/config.yaml) is not initialized.",
                inner_w,
            ) {
                lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Warning))));
            }
            if is_admin {
                let starter = app.init_previews.get(&None);
                if let Some(InitPreview::Ready(preview)) = starter {
                    let providers = if preview.detected_providers.is_empty() {
                        preview.primary_provider.clone()
                    } else {
                        preview.detected_providers.join(", ")
                    };
                    for chunk in hard_wrap_tokens(
                        &format!(
                            "Starter providers [{providers}] | test {}",
                            preview.test_command
                        ),
                        inner_w,
                    ) {
                        lines.push(Line::from(Span::styled(chunk, theme.body())));
                    }
                } else if starter.is_some() {
                    lines.push(Line::from(Span::styled(
                        truncate_to_width(
                            "Loading starter config preview...",
                            inner_w,
                            theme.ellipsis(),
                        ),
                        theme.muted(),
                    )));
                }
                lines.push(Line::from(Span::styled(
                    truncate_to_width(
                        "[I] Initialize starter config (or use e / i to author YAML manually)",
                        inner_w,
                        theme.ellipsis(),
                    ),
                    theme.tone(Tone::Accent),
                )));
            } else {
                for chunk in hard_wrap_tokens(
                    "Ask a project Admin to initialize .yunta/config.yaml.",
                    inner_w,
                ) {
                    lines.push(Line::from(Span::styled(chunk, theme.muted())));
                }
            }
            lines.push(Line::default());
        }

        if has_advisory {
            for item in &advisory_items {
                lines.push(Line::from(Span::styled(
                    truncate_to_width(
                        &format!("Advisory migration: {} ({})", item.id, item.target),
                        inner_w,
                        theme.ellipsis(),
                    ),
                    theme.tone(Tone::Info),
                )));
                for chunk in hard_wrap_tokens(&item.summary, inner_w) {
                    lines.push(Line::from(Span::styled(chunk, theme.body())));
                }
                for diff_line in item.preview.lines() {
                    let style = if diff_line.starts_with("@@") {
                        theme.tone(Tone::Accent)
                    } else if diff_line.starts_with('+') && !diff_line.starts_with("+++") {
                        theme.tone(Tone::Success)
                    } else if diff_line.starts_with('-') && !diff_line.starts_with("---") {
                        theme.tone(Tone::Danger)
                    } else {
                        theme.muted()
                    };
                    lines.push(Line::from(Span::styled(
                        truncate_to_width(&format!("  {diff_line}"), inner_w, theme.ellipsis()),
                        style,
                    )));
                }
                let cta = if is_admin {
                    "[M] Open Migrations to review and apply (CAS-safe)"
                } else {
                    "[M] View Migrations (Admin role required to apply)"
                };
                lines.push(Line::from(Span::styled(
                    truncate_to_width(cta, inner_w, theme.ellipsis()),
                    theme.tone(Tone::Accent),
                )));
                lines.push(Line::default());
            }
        }

        if let Some(error) = &cfg.fields.error {
            let action = if cfg.loaded {
                "Advanced YAML · e to repair"
            } else {
                "Cannot load settings · r to retry"
            };
            lines.push(Line::styled(theme.words(action), theme.tone(Tone::Warning)));
            for chunk in hard_wrap_tokens(error, inner_w) {
                lines.push(Line::styled(chunk, theme.tone(Tone::Danger)));
            }
        }
        if !cfg.loaded && cfg.fields.error.is_none() {
            lines.push(Line::from(Span::styled(
                truncate_to_width("Loading configuration scope...", inner_w, theme.ellipsis()),
                theme.muted(),
            )));
        } else if cfg.loaded && cfg.source.trim().is_empty() {
            let empty_msg = if scope == SettingsScope::Organization || !is_admin {
                "(empty layer)"
            } else {
                "(empty layer; press i to append a YAML line, w to save)"
            };
            lines.push(Line::from(Span::styled(
                truncate_to_width(empty_msg, inner_w, theme.ellipsis()),
                theme.muted(),
            )));
        } else if cfg.loaded {
            for (i, raw_line) in cfg.source.lines().enumerate() {
                let formatted = format!("{:>3} | {raw_line}", i + 1);
                lines.push(Line::from(Span::styled(
                    truncate_to_width(&formatted, inner_w, theme.ellipsis()),
                    theme.body(),
                )));
            }
        }

        if app.editing_settings {
            lines.push(Line::default());
            let (before, after) = app.settings_edit_line.split_at_cursor();
            let prompt = format!("Append YAML > {before}|{after}");
            for chunk in hard_wrap_tokens(&prompt, inner_w) {
                lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Accent))));
            }
        }
    }
    let total = lines.len();
    let max_scroll = total.saturating_sub(inner_h);
    if structured {
        app.settings_scroll = 0;
    } else if app.editing_settings {
        app.settings_scroll = max_scroll;
    } else {
        app.settings_scroll = app.settings_scroll.min(max_scroll);
    }

    let revision = cfg.revision.as_deref().unwrap_or("absent");
    let rev_label = revision.get(..12).unwrap_or(revision);
    let dirty_tag = if cfg.dirty || (scope.named() && cfg.has_settings_edits()) {
        " [modified]"
    } else {
        ""
    };
    let scroll_tag = if total > inner_h {
        let first_row = app.settings_scroll + 1;
        let last_row = (app.settings_scroll + inner_h).min(total);
        format!(" ({first_row}-{last_row}/{total})")
    } else {
        String::new()
    };
    let title = if scope == SettingsScope::Person {
        let tag = if cfg.saving { " [saving]" } else { dirty_tag };
        format!(" Settings · Private host{tag} · Local personal projects{scroll_tag} ")
    } else if scope.named() {
        let tag = if cfg.saving { " [saving]" } else { dirty_tag };
        match &cfg.target {
            Some(Target::Owner(_)) => format!(" Agents{tag} · {} ", app.owners.label()),
            Some(Target::Project { name, .. }) => {
                format!(" Project{tag} · {name} · {} ", app.owners.label())
            }
            None => " Settings ".into(),
        }
    } else if structured {
        let count = cfg.fields.form.as_ref().map_or(0, |f| f.fields.len());
        let tag = if cfg.saving { " [saving]" } else { dirty_tag };
        let task = cfg
            .fields
            .selected()
            .map_or("General", |field| section(&field.section));
        format!(
            " Settings · {task}{tag} · {}/{} ",
            cfg.fields.cursor + 1,
            count
        )
    } else if scope == SettingsScope::Organization {
        format!(
            " Settings: {} (read-only policy){scroll_tag} ",
            scope.as_str()
        )
    } else if !is_admin {
        format!(
            " Settings: {} (read-only, rev {rev_label}){scroll_tag} ",
            scope.as_str()
        )
    } else {
        format!(
            " Settings: {} (rev {rev_label}){dirty_tag}{scroll_tag} ",
            scope.as_str()
        )
    };

    let block = Block::default()
        .title(truncate_to_width(
            &theme.words(&title),
            usize::from(body_area.width.saturating_sub(2)),
            theme.ellipsis(),
        ))
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(true))
        .style(theme.surface());

    let visible: Vec<Line<'static>> = lines
        .into_iter()
        .skip(app.settings_scroll)
        .take(inner_h)
        .collect();
    frame.render_widget(Paragraph::new(visible).block(block), body_area);

    let mode = if matches!(app.editing_field, Some(Edit::Search(_))) {
        "FIND"
    } else if app.editing_settings {
        "EDIT"
    } else {
        "SETTINGS"
    };
    let hints = if let Some(edit) = &app.editing_field {
        match edit {
            Edit::Search(_) => "↑↓ select  Enter focus  Esc cancel",
            Edit::Pick { .. }
            | Edit::Order {
                adding: Some(_), ..
            } => "Type to filter  ↑↓ choose  Enter use  Esc back",
            Edit::Order { .. } | Edit::Remove { .. } => "Enter confirm  Esc cancel",
            Edit::Name("agent_profiles") => "Enter choose its model  Esc cancel",
            Edit::Name(yunta_render::role_assignments::KEY) => "Enter choose profile  Esc cancel",
            _ => "Enter keep · Esc cancel · Ctrl+U clear",
        }
    } else if structured && is_admin {
        match cfg.fields.selected().and_then(agent_profile_line) {
            Some(AgentProfileLine::AgentProfile(_)) => "Enter open  f identity  w save  ? keys",
            Some(AgentProfileLine::Add) => "Enter add profile  w save  Tab scope  ? keys",
            None if cfg
                .fields
                .selected()
                .is_some_and(|field| field.kind == "add_assignment") =>
            {
                "Enter assign role  w save  Tab scope  ? keys"
            }
            None => field_keys(&cfg.fields),
        }
    } else if structured {
        "↑↓ move  Tab scope  r reload  y YAML  ? keys"
    } else if cfg.fields.form.is_some() && cfg.fields.advanced && !app.editing_settings {
        "y fields  e $EDITOR  w save  Tab scope  ? keys"
    } else if app.editing_settings {
        "Enter append line | Esc cancel"
    } else if scope == SettingsScope::Organization {
        "Tab scope | j/k scroll | r reload policy | : palette | ? keys"
    } else if !is_admin {
        if has_advisory {
            "Tab scope | j/k scroll | M migrations | r reload | ? keys"
        } else {
            "Tab scope | j/k scroll | r reload | : palette | ? keys"
        }
    } else if is_uninit_project {
        "Tab scope | I init starter | e $EDITOR | i line | w save | j/k scroll | ? keys"
    } else if has_advisory {
        "Tab scope | M migrations | e $EDITOR | i line | w save | j/k scroll | ? keys"
    } else {
        "Tab scope | e $EDITOR | i line | w save CAS | j/k scroll | r reload | ? keys"
    };
    let hints = with_keys(hints, theme);
    let hints = if scope.named() {
        hints.replace("Tab scope", "Tab owners")
    } else {
        hints
    };
    let status_scope = if structured { "" } else { scope.as_str() };
    render_status_bar(frame, status_area, mode, status_scope, &hints, theme);
    if let Some(row) = selected {
        // The border of the list and the sign of the cursor go before a line.
        let anchor = cell_at(body_area, 3, row + 1);
        agent_profiles::paint_open(frame, app, anchor, area, theme);
        leeway::paint_open(frame, app, anchor, area, theme);
    }
}

fn field_keys(fields: &crate::state::settings::Fields) -> &'static str {
    let Some((form, field)) = fields.form.as_ref().zip(fields.selected()) else {
        return "Tab scope  ? keys";
    };
    let reset = can_reset(form, field).is_ok()
        || (field.leeway.is_some() && fields.leeway().is_some_and(|v| v.is_set_here()));
    if let Some(switch) = switch_of(form, field) {
        if switch.blocked.is_some() {
            return match switch.use_default {
                Some(false) => "d Use default  w save  Tab scope  ? keys",
                None if reset => "x Use default  w save  Tab scope  ? keys",
                _ => "w save  Tab scope  ? keys",
            };
        }
        return match switch.use_default {
            Some(true) => "d pin value  w save  Tab scope  ? keys",
            Some(false) => "Space toggle  d Use default  w save  ? keys",
            None if reset => "Space toggle  x Use default  w save  ? keys",
            None => "Space toggle  w save  Tab scope  ? keys",
        };
    }
    match (field.kind.as_str(), reset) {
        ("toggle", false) => "Tab scope  ? keys",
        ("toggle", true) => "x Use default  w save  Tab scope  ? keys",
        ("command", true) => "Enter edit  x remove  w save  Tab scope  ? keys",
        (_, true) => "Enter edit  x Use default  w save  ? keys",
        (_, false) => "Enter edit  w save  Tab scope  ? keys",
    }
}

/// What the organization lets each project use, a line for each limit with its cost and its tokens,
/// and under the ones with a clock the project closest to each.
fn organization_limits(
    lines: &mut Vec<Line<'static>>,
    status: &PolicyStatusView,
    width: usize,
    theme: &TuiTheme,
) {
    let prices = if status.prices_hidden {
        Prices::Hidden
    } else {
        Prices::Shown
    };
    let fields = policy_fields(&status.policy, prices);
    let says = |field: &ConfigField| match &field.effective {
        Some(limit) => Amount {
            words: readable(field, limit),
            ink: theme.body(),
        },
        None => Amount {
            words: empty_means(field).to_owned(),
            ink: theme.muted(),
        },
    };
    let limits: Vec<&[ConfigField]> = fields.chunk_by(|a, b| a.row == b.row).collect();
    let columns = amount_lines::Columns::of(limits.iter().copied(), says, width);
    lines.push(Line::styled("Limits", theme.primary()));
    if status.prices_hidden {
        lines.push(Line::styled(PRICES_HIDDEN, theme.muted()));
    }
    let closest = [
        None,
        status.today.as_ref().map(|used| (used, "today")),
        status.this_month.as_ref().map(|used| (used, "this month")),
    ];
    for (limit, closest) in limits.into_iter().zip(closest) {
        lines.extend(columns.paint(limit, says, None, width, theme));
        if let Some((used, period)) = closest {
            closest_project(lines, used, period, width, theme);
        }
    }
    lines.push(Line::default());
}

/// `shop used $47.50 of $100 today, $9.10 of it in progress`, over its bar.
fn closest_project(
    lines: &mut Vec<Line<'static>>,
    used: &ProjectUsageView,
    period: &str,
    width: usize,
    theme: &TuiTheme,
) {
    let ProjectUsageView { project, meter } = used;
    let indent = Span::raw(" ".repeat(usage::GAP));
    let room = width.saturating_sub(usage::GAP);
    let working = parts(meter);
    let working = working.iter().find(|it| it.name == PartName::InProgress);
    let ink = theme.muted();
    let mut amount = usage::unsigned_amount(meter, theme);
    let after = if working.is_some() { "," } else { "" };
    amount.push(Span::styled(format!(" {period}{after}"), ink));
    let who = usage::signed(meter.level, &format!("{project} used"), ink, theme);
    let working =
        working.map(|it| vec![Span::styled(format!("{} of it in progress", it.says), ink)]);
    let says = [who, amount].into_iter().chain(working);
    let says = flow(says.map(|words| (words, false)), 1, room).lines;
    let bar = usage::bar(meter, room.min(usage::WIDEST_BAR), theme);
    let bar = Some(Line::from(bar)).filter(|bar| bar.width() > 0);
    lines.extend(says.into_iter().chain(bar).map(|mut line| {
        line.spans.insert(0, indent.clone());
        line
    }));
}

/// `hints` with the names of the arrow keys that `theme` has.
fn with_keys(hints: &str, theme: &TuiTheme) -> String {
    hints
        .replace("↑↓", theme.up_down_keys())
        .replace("←→", theme.left_right_keys())
}

/// The lines of `section` that hold several amounts.
fn lines_of<'a>(form: &'a ConfigForm, section: &str) -> Vec<&'a [ConfigField]> {
    let fields = form.fields.iter().enumerate();
    let first = fields.filter(|(at, field)| {
        field.section == section && field.row.is_some() && line_at(&form.fields, *at).start == *at
    });
    let lines = first.filter_map(|(at, _)| form.fields.get(line_at(&form.fields, at)));
    lines.collect()
}

/// What `field` says on the line it shares: the amount of this layer, else the one that holds here
/// without it.
fn amount_of(form: &ConfigForm, field: &ConfigField, theme: &TuiTheme) -> Amount {
    if let Some(value) = local_value(form, &field.path) {
        return Amount {
            words: readable(field, &value_text(value)),
            ink: theme.body(),
        };
    }
    let words = match &field.effective {
        Some(inherited) => format!("{} · inherited", readable(field, inherited)),
        // Until the daemon says what the other layers have, nobody knows.
        None if form.catalog.is_none() => "Inherited".to_owned(),
        None => empty_means(field).to_owned(),
    };
    Amount {
        words,
        ink: theme.muted(),
    }
}

/// What a limit or a price nobody set is.
fn empty_means(field: &ConfigField) -> &'static str {
    match field.path.as_slice() {
        [root, ..] if root == "prices" => "Not set",
        [_, key] if key.starts_with("downstream_") => "Nothing",
        _ => "No limit",
    }
}

/// The rows of what a field is for: a limit says what it stops, how it is set and what an empty
/// one is.
const HELP_ROWS: usize = 3;

/// Six entries leave room for the current setting, input, help and error at 60×24.
const MENU_ROWS: usize = 6;

fn window_start(at: usize, count: usize) -> usize {
    at.saturating_sub(MENU_ROWS / 2)
        .min(count.saturating_sub(MENU_ROWS))
}

fn reference_warning(form: &ConfigForm, field: &ConfigField) -> Option<&'static str> {
    form.catalog.as_ref()?;
    let value = local_value(form, &field.path)?;
    let reference = match field.path.as_slice() {
        [g, _, k] if g == "commands" && k == "environment" => true,
        _ => field.path == ["guards"],
    };
    if !reference {
        return None;
    }
    let choices = field_choices(form, &field.path, &[])?;
    let missing = |s: &str| !choices.values.iter().any(|v| v == s);
    (value.as_str().is_some_and(missing)
        || value.as_array().is_some_and(|items| {
            items
                .iter()
                .filter_map(serde_json::Value::as_str)
                .any(missing)
        }))
    .then_some("Unresolved reference. Check before launch.")
}

/// Paints the fields and what it says of the selected one, and returns the line of the screen the
/// selected one is on.
fn render_fields(
    lines: &mut Vec<Line<'static>>,
    app: &TuiApp,
    width: usize,
    height: usize,
    theme: &TuiTheme,
) -> Option<usize> {
    let fields = &app.config_state(app.settings_scope).fields;
    let (Some(form), Some(field)) = (&fields.form, fields.selected()) else {
        return None;
    };
    let agent_profile_rows = fields.agent_profiles.settings.agent_profiles();
    let columns = agent_profiles::Columns::of(&agent_profile_rows, width);
    let row_of = |field: &ConfigField| -> Option<&AgentProfileRow> {
        let Some(AgentProfileLine::AgentProfile(agent_profile)) = agent_profile_line(field) else {
            return None;
        };
        agent_profile_rows
            .iter()
            .find(|row| row.agent_profile == agent_profile)
    };
    let outside_plan = fields.leeway();
    let on_outside_plan = outside_plan.as_ref().filter(|_| field.leeway.is_some());
    let mut bottom = vec![Line::default()];
    let detail = match (row_of(field), on_outside_plan, field.effective.as_deref()) {
        (Some(row), ..) => {
            agent_profiles::about(row, fields.agent_profiles.part_of(&row.agent_profile))
        }
        (None, Some(view), _) if !view.setting.status.is_empty() => {
            format!("{} · {}", view.path(), view.setting.status)
        }
        (None, _, None) if field.kind == "add_assignment" => field.section.clone(),
        (None, _, None) | (None, Some(_), _) => field.path.join("."),
        (None, None, Some(v))
            if (field.kind == "toggle" || field.kind == "select" || !field.options.is_empty())
                && local_value(form, &field.path).is_none_or(|value| value_text(value) == v) =>
        {
            field.path.join(".")
        }
        (None, None, Some(_)) if field.kind == "toggle" => {
            let request = local_value(form, &field.path)
                .map(value_text)
                .unwrap_or_default();
            format!(
                "{} · Requested {}",
                field.path.join("."),
                readable(field, &request)
            )
        }
        (None, None, Some(v)) => format!(
            "{} · Effective: {}",
            field.path.join("."),
            readable(field, v)
        ),
    };
    for line in hard_wrap_tokens(&theme.words(&detail), width)
        .into_iter()
        .take(2)
    {
        bottom.push(Line::styled(line, theme.primary()));
    }
    if let Some(note) = on_outside_plan.and_then(|view| view.setting.note.as_ref()) {
        for row in wrapped(&theme.words(note), width) {
            bottom.push(Line::styled(row, theme.tone(Tone::Warning)));
        }
    }
    // The control of what a step does outside its plan says itself what it closes.
    if field.rules.is_some() && on_outside_plan.is_none() {
        let hints = rule_hints(field);
        if !hints.is_empty() {
            for line in hard_wrap_tokens(&theme.words(&hints.join(" · ")), width)
                .into_iter()
                .take(3)
            {
                bottom.push(Line::styled(line, theme.muted()));
            }
        }
    }
    let edits = app.editing_field.as_ref();
    if let Some(edit) = edits.filter(|edit| !matches!(edit, Edit::Leeway(_) | Edit::Identity(_))) {
        let accent = theme.tone(Tone::Accent);
        if let Edit::Order {
            items,
            at,
            adding: None,
            field,
        } = edit
        {
            let choices = field_choices(form, &field.path, &[]).unwrap_or_default();
            bottom.push(Line::styled(
                truncate_to_width(&choices.hint, width, theme.ellipsis()),
                accent,
            ));
            if items.is_empty() {
                bottom.push(Line::styled(
                    "No entries. Press + to add one.",
                    theme.muted(),
                ));
            }
            let first = window_start(*at, items.len());
            for (i, target) in items.iter().enumerate().skip(first).take(MENU_ROWS) {
                let detail = choices
                    .details
                    .get(target)
                    .map(String::as_str)
                    .unwrap_or_else(|| {
                        if form.catalog.is_some() && !choices.values.contains(target) {
                            if field.path.last().is_some_and(|s| s == "secrets") {
                                "Manual name"
                            } else {
                                "Unresolved"
                            }
                        } else {
                            ""
                        }
                    });
                let detail = if detail.is_empty() {
                    String::new()
                } else {
                    format!(" · {detail}")
                };
                let prefix = if i == *at { theme.cursor_glyph() } else { " " };
                let row = format!("{prefix} {}  {target}{detail}", i + 1);
                bottom.push(Line::styled(
                    truncate_to_width(&theme.words(&row), width, theme.ellipsis()),
                    if i == *at {
                        theme.selected()
                    } else {
                        theme.body()
                    },
                ));
            }
            let keys = with_keys("↑↓ select  ←→ move  + add  x remove", theme);
            bottom.push(Line::styled(keys, accent));
        } else if let Edit::Remove { says, .. } = edit {
            for words in hard_wrap_tokens(says.as_deref().unwrap_or_default(), width) {
                bottom.push(Line::styled(words, theme.tone(Tone::Warning)));
            }
            bottom.push(Line::styled(
                truncate_to_width(&edit.prompt(), width, theme.ellipsis()),
                accent,
            ));
        } else {
            let (before, after) = app.settings_edit_line.split_at_cursor();
            let prompt = format!(
                "{} {} {before}|{after}",
                edit.prompt(),
                theme.cursor_glyph()
            )
            .replace('\t', "⇥")
            .replace('\n', "↵\n");
            let chunks = hard_wrap_tokens(&prompt, width);
            let cursor = chunks
                .iter()
                .position(|line| line.contains('|'))
                .unwrap_or_default();
            let max = if edit.command() { 6 } else { 2 };
            for chunk in chunks
                .into_iter()
                .skip(cursor.saturating_sub(max - 1))
                .take(max)
            {
                bottom.push(Line::styled(chunk, accent));
            }
            if let Some(menu) = app.settings_menu(edit) {
                let at = menu.cursor(edit);
                bottom.push(Line::styled(
                    truncate_to_width(&menu.hint, width, theme.ellipsis()),
                    theme.muted(),
                ));
                if menu.rows.is_empty() {
                    bottom.push(Line::styled(
                        "No matches. Type a name or change the filter.",
                        theme.muted(),
                    ));
                }
                let first = window_start(at, menu.rows.len());
                for (i, row) in menu.rows.iter().enumerate().skip(first).take(MENU_ROWS) {
                    let prefix = if i == at { theme.cursor_glyph() } else { " " };
                    let style = if i == at {
                        theme.selected()
                    } else if matches!(row.action, Selection::Blocked { .. }) {
                        theme.muted()
                    } else {
                        theme.body()
                    };
                    let mark = match edit {
                        Edit::Pick { .. } if menu.picked == Some(i) => theme.in_force_glyph(),
                        Edit::Pick { .. } => theme.not_in_force_glyph(),
                        _ => "",
                    };
                    let label = if mark.is_empty() {
                        format!("{prefix} {}", row.label)
                    } else {
                        format!("{prefix} {mark} {}", row.label)
                    };
                    bottom.push(Line::styled(
                        truncate_to_width(&theme.words(&label), width, theme.ellipsis()),
                        style,
                    ));
                }
                if let Some(Selection::Blocked { reason, .. }) = menu
                    .rows
                    .get(at)
                    .map(|r| &r.action)
                    .filter(|_| fields.error.is_none())
                {
                    for line in hard_wrap_tokens(reason, width).into_iter().take(3) {
                        bottom.push(Line::styled(line, theme.tone(Tone::Warning)));
                    }
                }
            } else if edit.command() {
                bottom.push(Line::styled(
                    "Ctrl+N new line · paste keeps whitespace",
                    theme.muted(),
                ));
            } else if let Edit::Field(f) = edit {
                let hint = match f.rules.as_ref().and_then(|r| r.quantity) {
                    Some(ConfigQuantity::Bytes) => {
                        "Tab cycles B, KiB, MiB, GiB. Bare numbers are bytes."
                    }
                    Some(ConfigQuantity::Duration) => {
                        "Tab cycles s, m, h, d. Or type a value like 1h 30m."
                    }
                    Some(ConfigQuantity::Money) => "Dollars, such as $25 or 0.50.",
                    Some(ConfigQuantity::Tokens) => "Tokens, such as 40M or 600,000.",
                    None if f.kind == "list" => "Comma-separated values or JSON list",
                    _ => &f.description,
                };
                if !hint.is_empty() {
                    bottom.push(Line::styled(
                        truncate_to_width(hint, width, theme.ellipsis()),
                        theme.muted(),
                    ));
                }
            }
        }
    } else {
        if agent_profile_line(field).is_some() {
            if let Some(row) = row_of(field).filter(|_| app.can_edit_settings()) {
                let hint = match row.agent_profile {
                    AgentProfileRef::New => "←→ name or model   f icon and personality",
                    AgentProfileRef::Named(_) => "←→ model or fallbacks   f icon and personality",
                };
                bottom.push(Line::styled(with_keys(hint, theme), theme.muted()));
            }
            if row_of(field).is_some_and(|row| row.inherited) {
                bottom.push(Line::styled(FROM_OTHER_LAYERS, theme.muted()));
            }
            let lead = match app.config_state(app.settings_scope).target.as_ref() {
                Some(Target::Project { name, .. }) => {
                    Some(AgentProfileSettings::new(Some(name.clone())).lead())
                }
                None if app.settings_scope == SettingsScope::Project => app
                    .new_runs
                    .opened_name()
                    .map(|name| AgentProfileSettings::new(Some(name.into())).lead()),
                _ => Some(AgentProfileSettings::new(None).lead()),
            };
            if let Some(lead) = lead {
                for words in wrapped(&theme.words(&lead), width) {
                    bottom.push(Line::styled(words, theme.muted()));
                }
            }
        } else {
            let help = if field.description.is_empty() {
                "Enter to edit this field."
            } else {
                &field.description
            };
            // What a limit does takes more than one line to say.
            let help = wrapped(&theme.words(help), width)
                .into_iter()
                .take(HELP_ROWS);
            bottom.extend(help.map(|row| Line::styled(row, theme.muted())));
        }
        if let Some(warning) = reference_warning(form, field) {
            bottom.push(Line::styled(warning, theme.tone(Tone::Warning)));
        }
        if let Some(reason) = switch_of(form, field)
            .and_then(|switch| switch.blocked)
            .filter(|_| {
                field
                    .rules
                    .as_ref()
                    .is_none_or(|rules| rules.impact.is_none())
            })
        {
            for row in wrapped(&theme.words(reason), width) {
                bottom.push(Line::styled(row, theme.tone(Tone::Warning)));
            }
        }
        if app.can_edit_settings() {
            let keys = match row_of(field) {
                Some(row) if row.agent_profile == AgentProfileRef::New => {
                    "x cancel profile   Tab scope   y YAML"
                }
                Some(row) if !row.inherited => "+ profile   x remove   Tab scope   y YAML",
                Some(_) => "+ profile   Tab scope   y YAML",
                _ if app.settings_scope == SettingsScope::Shared => "+ profile   y YAML",
                _ if app.settings_scope == SettingsScope::Person => {
                    "+ profile   c command   p price   a field   y YAML"
                }
                _ => "+ profile   c command   a field   y YAML",
            };
            let keys = if app.settings_scope.named() {
                keys.replace("Tab scope", "Tab owners")
            } else {
                keys.to_owned()
            };
            bottom.push(Line::styled(
                truncate_to_width(&keys, width, theme.ellipsis()),
                theme.tone(Tone::Accent),
            ));
        }
    }
    if let Some(error) = &fields.error {
        for chunk in hard_wrap_tokens(error, width).into_iter().take(3) {
            bottom.push(Line::styled(chunk, theme.tone(Tone::Danger)));
        }
    } else if fields.preview_error.is_some() {
        bottom.push(Line::styled(
            "Effective values unavailable · r reload",
            theme.tone(Tone::Warning),
        ));
    }
    let mut rows = Vec::new();
    let mut section = "";
    let mut selected = 0..1;
    let says = |field: &ConfigField| amount_of(form, field, theme);
    for (index, item) in form.fields.iter().enumerate() {
        let is_agent_profile = agent_profile_line(item).is_some();
        let line = line_at(&form.fields, index);
        // The first of the amounts paints the line of all of them.
        if index > line.start {
            continue;
        }
        if item.section != section {
            section = &item.section;
            rows.push(if is_agent_profile {
                columns.heading(theme)
            } else {
                Line::styled(
                    truncate_to_width(section, width, theme.ellipsis()),
                    theme.primary(),
                )
            });
        }
        let active = index == fields.cursor;
        if item.row.is_some() {
            let on = line
                .contains(&fields.cursor)
                .then(|| fields.cursor - line.start);
            let columns = amount_lines::Columns::of(lines_of(form, section), says, width);
            let amounts = form.fields.get(line).unwrap_or_default();
            let painted = columns.paint(amounts, says, on, width, theme);
            if on.is_some() {
                selected = rows.len()..rows.len() + painted.len();
            }
            rows.extend(painted);
            continue;
        }
        if let Some(row) = row_of(item) {
            let on = active.then(|| fields.agent_profiles.part_of(&row.agent_profile));
            let lines = agent_profiles::lines(row, on, &columns, theme);
            if active {
                selected = rows.len()..rows.len() + lines.len();
            }
            rows.extend(lines);
            continue;
        }
        let left = (width / 2).min(31);
        if let Some(view) = outside_plan.as_ref().filter(|_| item.leeway.is_some()) {
            let painted = leeway::lines(view, active, left, width, theme);
            if active {
                selected = rows.len()..rows.len() + painted.len();
            }
            rows.extend(painted);
            continue;
        }
        if active {
            selected = rows.len()..rows.len() + 1;
        }
        if is_agent_profile || item.kind == "add_assignment" {
            let words = format!(
                "{} + {}",
                if active { theme.cursor_glyph() } else { " " },
                item.label
            );
            let style = if active {
                theme.selected()
            } else {
                theme.muted()
            };
            rows.push(Line::styled(words, style));
            continue;
        }
        let local = local_value(form, &item.path);
        let switch = switch_of(form, item);
        let text = match local {
            _ if item.kind == "toggle" => switch.as_ref().map_or_else(
                || "Unavailable".into(),
                |switch| readable(item, &switch.value.to_string()),
            ),
            Some(value) if item.kind == "command" => value_text(value).replace('\n', " ↵ "),
            Some(value)
                if item.kind == "list" && value.as_array().is_some_and(|a| !a.is_empty()) =>
            {
                value
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(value_text)
                    .collect::<Vec<_>>()
                    .join(" · ")
            }
            Some(value) => readable(item, &value_text(&display_value(&item.path, value))),
            None => match resolved(item) {
                Some(v)
                    if item.path.first().is_some_and(|group| {
                        matches!(group.as_str(), "commands" | "providers")
                    }) =>
                {
                    readable(item, v)
                }
                Some(v) => format!("{} · inherited", readable(item, v)),
                None if item.path.first().is_some_and(|group| group == "commands") => {
                    "Default".into()
                }
                None => "Inherited".to_owned(),
            },
        };
        let prefix = if active { theme.cursor_glyph() } else { " " };
        let label = truncate_to_width(
            &format!("{prefix} {}", item.label),
            left.saturating_sub(1),
            theme.ellipsis(),
        );
        let label = crate::geometry::pad_to_width(&label, left, theme.ellipsis());
        let value = theme.words(&text);
        let value = truncate_to_width(&value, width.saturating_sub(left), theme.ellipsis());
        let style = if active {
            theme.selected()
        } else {
            theme.body()
        };
        let follows = switch.as_ref().and_then(|switch| switch.use_default);
        let value_style = if follows == Some(true) || (!active && local.is_none()) {
            theme.muted()
        } else {
            style
        };
        let mut spans = vec![Span::styled(label, style)];
        if let Some(checked) = follows {
            let mark = if checked { "[x]" } else { "[ ]" };
            spans.push(Span::styled(format!("{value:3}"), value_style));
            spans.push(Span::styled(format!("  {mark} Use default"), style));
        } else {
            spans.push(Span::styled(value, value_style));
        }
        rows.push(Line::from(spans));
    }
    let room = height.saturating_sub(lines.len() + 1);
    if bottom.len() > room {
        bottom.drain(..bottom.len() - room);
    }
    let visible = height.saturating_sub(lines.len() + bottom.len());
    let first = selected
        .start
        .saturating_sub(visible / 2)
        .max(selected.end.saturating_sub(visible))
        .min(rows.len().saturating_sub(visible));
    let on_screen = lines.len() + selected.start.saturating_sub(first);
    lines.extend(rows.into_iter().skip(first).take(visible));
    lines.extend(bottom);
    Some(on_screen)
}
