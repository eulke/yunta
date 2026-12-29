//! Native Ratatui Storage and Configuration Migrations view (`ScreenId::Migrations`).
//!
//! Renders cleanly at `60x24`, `80x24`, and `120x35`: lists pending storage,
//! policy, and configuration migrations, provides a scrollable and horizontally
//! pannable (`h`/`l`/`0`) diff/SQL preview with `backup_path`, and pins a
//! reflow-safe 2-step `CONFIRM` footer (`a` then `Enter`, Admin-only).

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;
use surco_tokens::Tone;
use yunta_protocol::views::{
    MigrationDomain, MigrationRisk, MigrationSeverity, PendingMigrationView,
};

use crate::geometry::{hard_wrap_tokens, pad_to_width, slice_horizontal_pan, truncate_to_width};
use crate::secondary_state::MigrationConfirmState;
use crate::state::TuiApp;
use crate::theme::TuiTheme;
use crate::views::runs::compute_cursor_span;
use crate::views::{render_cockpit_header, render_status_bar};

/// Minimum terminal columns for side-by-side migration list and preview split (`>= 80`).
const MIGRATIONS_SPLIT_MIN_COLS: u16 = 80;

/// Percentage of width allocated to the pending items list on wide viewports.
const MIGRATIONS_LIST_PERCENT: u16 = 42;

/// Upper list pane height in rows when stacked vertically on narrow `60..79` terminals.
const MIGRATIONS_STACKED_LIST_ROWS: u16 = 6;

/// Renders the Storage and Configuration Migrations screen.
pub(crate) fn render_migrations(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &mut TuiApp,
    theme: &TuiTheme,
) {
    let confirm_rows = app.migrations.confirm.as_ref().map_or(0_u16, |c| {
        u16::try_from(c.visible_rows + 3)
            .unwrap_or(6)
            .min(area.height.saturating_sub(8))
    });
    let has_banner = app.is_in_maintenance() || !app.is_admin();
    let banner_rows: u16 = if has_banner { 2 } else { 0 };

    let mut constraints = vec![Constraint::Length(2)];
    if banner_rows > 0 {
        constraints.push(Constraint::Length(banner_rows));
    }
    constraints.push(Constraint::Min(6));
    if confirm_rows > 0 {
        constraints.push(Constraint::Length(confirm_rows));
    }
    constraints.push(Constraint::Length(1));

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(area);

    let mut idx = 0usize;
    let Some(&header_area) = chunks.get(idx) else {
        return;
    };
    idx += 1;
    let banner_area = if banner_rows > 0 {
        let a = chunks.get(idx).copied();
        idx += 1;
        a
    } else {
        None
    };
    let Some(&body_area) = chunks.get(idx) else {
        return;
    };
    idx += 1;
    let confirm_area = if confirm_rows > 0 {
        let a = chunks.get(idx).copied();
        idx += 1;
        a
    } else {
        None
    };
    let Some(&status_area) = chunks.get(idx) else {
        return;
    };

    render_cockpit_header(frame, header_area, app, theme);

    if let Some(b_area) = banner_area {
        render_migrations_banner(frame, b_area, app, theme);
    }

    if body_area.width >= MIGRATIONS_SPLIT_MIN_COLS {
        let split = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Percentage(MIGRATIONS_LIST_PERCENT),
                Constraint::Percentage(100 - MIGRATIONS_LIST_PERCENT),
            ])
            .split(body_area);
        if let Some(&left) = split.first() {
            render_migrations_list(frame, left, app, theme);
        }
        if let Some(&right) = split.get(1) {
            render_migration_preview(frame, right, app, theme);
        }
    } else {
        let list_h = MIGRATIONS_STACKED_LIST_ROWS.min(body_area.height.saturating_sub(4).max(3));
        let split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(list_h), Constraint::Min(4)])
            .split(body_area);
        if let Some(&top) = split.first() {
            render_migrations_list(frame, top, app, theme);
        }
        if let Some(&bottom) = split.get(1) {
            render_migration_preview(frame, bottom, app, theme);
        }
    }

    if let (Some(c_area), Some(confirm)) = (confirm_area, app.migrations.confirm.as_ref()) {
        render_migration_confirm_footer(frame, c_area, confirm, theme);
    }

    let mode = if app.migrations.confirm.is_some() {
        "CONFIRM"
    } else if app.is_in_maintenance() {
        "MAINT"
    } else {
        "NORMAL"
    };
    let hints = if let Some(confirm) = &app.migrations.confirm {
        if confirm.read_all {
            "Enter confirm apply | j/k scroll | Esc cancel"
        } else {
            "j/k read remaining consequences | Esc cancel"
        }
    } else if app.is_admin() {
        "a apply (2-step) | Tab pane | j/k move/scroll | h/l pan | 0 reset | r refresh | ? keys"
    } else {
        "Read-only: yunta migrate --apply | Tab | j/k | h/l | r"
    };
    render_status_bar(frame, status_area, mode, "Migrations", hints, theme);
}

fn render_migrations_banner(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, theme: &TuiTheme) {
    let w = usize::from(area.width).max(1);
    let mut lines = Vec::new();
    if let Some(reason) = app.maintenance_reason() {
        let ver = app.migrations.plan.as_ref().map_or_else(String::new, |p| {
            format!(
                " | schema {}/{} proj {}/{}",
                p.schema_version,
                p.supported_schema_version,
                p.projection_version,
                p.supported_projection_version
            )
        });
        lines.push(Line::from(Span::styled(
            truncate_to_width(
                &format!("MAINTENANCE MODE: {reason}{ver}"),
                w,
                theme.ellipsis(),
            ),
            theme.tone(Tone::Warning),
        )));
    }
    if !app.is_admin() {
        lines.push(Line::from(Span::styled(
            truncate_to_width(
                "Read-only: ask an Admin to run `yunta migrate --apply`.",
                w,
                theme.ellipsis(),
            ),
            theme.tone(Tone::Info),
        )));
    } else if lines.len() < usize::from(area.height) {
        lines.push(Line::from(Span::styled(
            truncate_to_width(
                "Review backup path and preview below, then press a to arm 2-step apply.",
                w,
                theme.ellipsis(),
            ),
            theme.muted(),
        )));
    }
    frame.render_widget(Paragraph::new(lines).style(theme.subtle()), area);
}

fn render_migrations_list(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, theme: &TuiTheme) {
    let item_count = app
        .migrations
        .plan
        .as_ref()
        .map_or(0, |plan| plan.items.len());
    let title = format!(" Pending ({item_count}) ");
    let block = Block::default()
        .title(truncate_to_width(
            &title,
            usize::from(area.width.saturating_sub(2)),
            theme.ellipsis(),
        ))
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(!app.migrations.focus_preview))
        .style(theme.surface());
    let inner = block.inner(area);
    let w = usize::from(inner.width).max(1);
    let h = usize::from(inner.height).max(1);

    let mut lines: Vec<Line<'static>> = Vec::new();
    if app.migrations.loading && app.migrations.plan.is_none() {
        lines.push(Line::from(Span::styled(
            truncate_to_width("Loading migration plan...", w, theme.ellipsis()),
            theme.muted(),
        )));
    } else if let Some(plan) = &app.migrations.plan {
        if plan.items.is_empty() {
            lines.push(Line::from(Span::styled(
                truncate_to_width("No pending migrations.", w, theme.ellipsis()),
                theme.tone(Tone::Success),
            )));
            lines.push(Line::from(Span::styled(
                truncate_to_width(
                    &format!(
                        "Schema {}/{} | Projections {}/{}",
                        plan.schema_version,
                        plan.supported_schema_version,
                        plan.projection_version,
                        plan.supported_projection_version
                    ),
                    w,
                    theme.ellipsis(),
                ),
                theme.muted(),
            )));
        } else {
            let sel = app.migrations.selected.min(plan.items.len() - 1);
            let (start, end) = compute_cursor_span(plan.items.len(), sel, h);
            for (idx, item) in plan
                .items
                .iter()
                .enumerate()
                .skip(start)
                .take(end.saturating_sub(start))
            {
                let is_sel = idx == sel;
                let cursor = if is_sel { theme.cursor_glyph() } else { " " };
                let sev = compact_severity_tag(item.severity);
                let dom = domain_label(item.domain);
                let row = format!("{cursor} [{sev}] {} ({dom})", item.id);
                let style = if is_sel {
                    theme.selected()
                } else if item.severity == MigrationSeverity::Blocking {
                    theme.tone(Tone::Warning)
                } else {
                    theme.body()
                };
                lines.push(Line::from(Span::styled(
                    pad_to_width(&row, w, theme.ellipsis()),
                    style,
                )));
            }
        }
    } else if let Some(err) = &app.migrations.error {
        let presented = yunta_render::views::present_error(err);
        for chunk in hard_wrap_tokens(&presented.problem, w) {
            lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Danger))));
        }
        if let Some(fix) = &presented.fix {
            for chunk in hard_wrap_tokens(fix, w) {
                lines.push(Line::from(Span::styled(chunk, theme.muted())));
            }
        }
    } else {
        lines.push(Line::from(Span::styled(
            truncate_to_width("Press r to load migration plan.", w, theme.ellipsis()),
            theme.muted(),
        )));
    }

    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_migration_preview(frame: &mut Frame<'_>, area: Rect, app: &mut TuiApp, theme: &TuiTheme) {
    let inner_w = usize::from(area.width.saturating_sub(2)).max(1);
    let inner_h = usize::from(area.height.saturating_sub(2)).max(1);
    let pan = app.migrations.horizontal_pan;

    let mut lines: Vec<Line<'static>> = Vec::new();
    let item_opt = app.migrations.selected_item().cloned();

    if app.migrations.applying {
        lines.push(Line::from(Span::styled(
            truncate_to_width("Applying migrations...", inner_w, theme.ellipsis()),
            theme.tone(Tone::Warning),
        )));
        lines.push(Line::default());
    }

    if let Some(err) = &app.migrations.error {
        let presented = yunta_render::views::present_error(err);
        for chunk in hard_wrap_tokens(&presented.problem, inner_w) {
            lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Danger))));
        }
        if let Some(fix) = &presented.fix {
            for chunk in hard_wrap_tokens(fix, inner_w) {
                lines.push(Line::from(Span::styled(chunk, theme.muted())));
            }
        }
        lines.push(Line::default());
    }

    if let Some(item) = &item_opt {
        append_item_detail_lines(&mut lines, item, inner_w, pan, theme);
    } else if let Some(res) = &app.migrations.last_result {
        let count = res.applied.len();
        let noun = if count == 1 {
            "migration"
        } else {
            "migrations"
        };
        lines.push(Line::from(Span::styled(
            truncate_to_width(
                &format!("Last apply succeeded: {count} {noun} applied."),
                inner_w,
                theme.ellipsis(),
            ),
            theme.tone(Tone::Success),
        )));
        for applied in &res.applied {
            let backup = applied
                .backup_path
                .as_deref()
                .map_or_else(String::new, |p| format!(" (backup: {p})"));
            for chunk in hard_wrap_tokens(
                &format!(
                    "  {} [{}]: {}{backup}",
                    applied.id,
                    domain_label(applied.domain),
                    applied.detail
                ),
                inner_w,
            ) {
                lines.push(Line::from(Span::styled(chunk, theme.body())));
            }
        }
    } else {
        lines.push(Line::from(Span::styled(
            truncate_to_width(
                "All storage and repository checks are up to date.",
                inner_w,
                theme.ellipsis(),
            ),
            theme.muted(),
        )));
    }

    let total = lines.len();
    let max_scroll = total.saturating_sub(inner_h);
    app.migrations.preview_scroll = app.migrations.preview_scroll.min(max_scroll);

    let pan_tag = if pan > 0 {
        format!(" pan +{pan}")
    } else {
        String::new()
    };
    let scroll_tag = if total > inner_h {
        let first_row = app.migrations.preview_scroll + 1;
        let last_row = (app.migrations.preview_scroll + inner_h).min(total);
        format!(" ({first_row}-{last_row}/{total})")
    } else {
        String::new()
    };
    let title = format!(" Preview{pan_tag}{scroll_tag} ");
    let block = Block::default()
        .title(truncate_to_width(
            &title,
            usize::from(area.width.saturating_sub(2)),
            theme.ellipsis(),
        ))
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(app.migrations.focus_preview))
        .style(theme.surface());

    let visible: Vec<Line<'static>> = lines
        .into_iter()
        .skip(app.migrations.preview_scroll)
        .take(inner_h)
        .collect();
    frame.render_widget(Paragraph::new(visible).block(block), area);
}

fn append_item_detail_lines(
    lines: &mut Vec<Line<'static>>,
    item: &PendingMigrationView,
    inner_w: usize,
    pan: usize,
    theme: &TuiTheme,
) {
    lines.push(Line::from(Span::styled(
        truncate_to_width(
            &format!(
                "{} [{} | {} | {}]",
                item.id,
                domain_label(item.domain),
                severity_tag(item.severity),
                risk_label(item.risk)
            ),
            inner_w,
            theme.ellipsis(),
        ),
        theme.primary(),
    )));
    for chunk in hard_wrap_tokens(&format!("Target: {}", item.target), inner_w) {
        lines.push(Line::from(Span::styled(chunk, theme.body())));
    }
    let backup = item.backup_path.as_deref().unwrap_or(match item.domain {
        MigrationDomain::StoreSchema | MigrationDomain::PolicyState => {
            "created automatically before apply (0600 local backup)"
        }
        MigrationDomain::StoreProjections => "none (derived projections rebuilt from event log)",
        MigrationDomain::ConfigYaml
        | MigrationDomain::WorkflowYaml
        | MigrationDomain::PacksLock => "none (protected by CAS revision check)",
    });
    for chunk in hard_wrap_tokens(&format!("Backup: {backup}"), inner_w) {
        lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Info))));
    }
    let rev_text = if item.reversible { "yes" } else { "no" };
    let cas_text = item
        .expected_revision
        .as_deref()
        .map_or_else(String::new, |r| {
            format!(" | CAS rev: {}", r.get(..12).unwrap_or(r))
        });
    lines.push(Line::from(Span::styled(
        truncate_to_width(
            &format!("Reversible: {rev_text}{cas_text}"),
            inner_w,
            theme.ellipsis(),
        ),
        theme.muted(),
    )));
    for chunk in hard_wrap_tokens(&item.summary, inner_w) {
        lines.push(Line::from(Span::styled(chunk, theme.body())));
    }
    lines.push(Line::default());
    lines.push(Line::from(Span::styled(
        truncate_to_width(
            "Diff / SQL preview (h/l pan, 0 reset):",
            inner_w,
            theme.ellipsis(),
        ),
        theme.muted(),
    )));
    if item.preview.trim().is_empty() {
        lines.push(Line::from(Span::styled(
            truncate_to_width("(no preview text)", inner_w, theme.ellipsis()),
            theme.muted(),
        )));
    } else {
        for raw in item.preview.lines() {
            let style = if raw.starts_with("@@") {
                theme.tone(Tone::Accent)
            } else if raw.starts_with('+') && !raw.starts_with("+++") {
                theme.tone(Tone::Success)
            } else if raw.starts_with('-') && !raw.starts_with("---") {
                theme.tone(Tone::Danger)
            } else {
                theme.body()
            };
            let sliced = slice_horizontal_pan(raw, pan, inner_w);
            lines.push(Line::from(Span::styled(sliced, style)));
        }
    }
}

fn render_migration_confirm_footer(
    frame: &mut Frame<'_>,
    area: Rect,
    confirm: &MigrationConfirmState,
    theme: &TuiTheme,
) {
    let inner_w = usize::from(area.width.saturating_sub(2)).max(1);
    let block = Block::default()
        .title(truncate_to_width(
            " CONFIRM MIGRATION APPLY ",
            inner_w,
            theme.ellipsis(),
        ))
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.tone(Tone::Warning))
        .style(theme.overlay());

    let mut lines: Vec<Line<'static>> = confirm
        .wrapped_lines
        .iter()
        .skip(confirm.footer_scroll)
        .take(confirm.visible_rows)
        .map(|line| {
            Line::from(Span::styled(
                truncate_to_width(line, inner_w, theme.ellipsis()),
                theme.body(),
            ))
        })
        .collect();

    let status_line = if confirm.read_all {
        "All consequences reviewed: press Enter to apply or Esc to cancel.".to_string()
    } else {
        let rem = confirm.remaining_lines();
        let noun = if rem == 1 { "line" } else { "lines" };
        format!("Read remaining consequences (j/Down): {rem} {noun} below")
    };
    lines.push(Line::from(Span::styled(
        truncate_to_width(&status_line, inner_w, theme.ellipsis()),
        if confirm.read_all {
            theme.tone(Tone::Success)
        } else {
            theme.tone(Tone::Warning)
        },
    )));
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn domain_label(domain: MigrationDomain) -> &'static str {
    match domain {
        MigrationDomain::StoreSchema => "store_schema",
        MigrationDomain::StoreProjections => "store_projections",
        MigrationDomain::PolicyState => "policy_state",
        MigrationDomain::ConfigYaml => "config_yaml",
        MigrationDomain::WorkflowYaml => "workflow_yaml",
        MigrationDomain::PacksLock => "packs_lock",
    }
}

fn severity_tag(severity: MigrationSeverity) -> &'static str {
    match severity {
        MigrationSeverity::Blocking => "blocking",
        MigrationSeverity::Advisory => "advisory",
    }
}

fn compact_severity_tag(severity: MigrationSeverity) -> &'static str {
    match severity {
        MigrationSeverity::Blocking => "blk",
        MigrationSeverity::Advisory => "adv",
    }
}

fn risk_label(risk: MigrationRisk) -> &'static str {
    match risk {
        MigrationRisk::DerivedRebuild => "derived_rebuild",
        MigrationRisk::SchemaRepair => "schema_repair",
        MigrationRisk::PolicyReset => "policy_reset",
        MigrationRisk::UserFileEdit => "user_file_edit",
    }
}
