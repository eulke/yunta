//! Native Ratatui Plan Review Desk renderer.
//!
//! For multiple places, renders a responsive side-rail (`>= 102` cols) or horizontal places strip
//! (`< 102` cols), numbered task changes and folded proof files with `h`/`l`
//! horizontal panning, hard-wrapped inline notes preserving unbroken tokens,
//! structured questions, and the pinned `NOTE` / reflow-safe `CONFIRM` footer.
//!
//! Every sentence about a decision is the view's: the question, the configuration drift a
//! failure decision carries, and each option's engine label. The screen adds only the digit a
//! person presses and the layout.

use std::collections::{BTreeMap, BTreeSet};

use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;
use surco_tokens::Tone;
use yunta_domain::document::{FindingSeverity, Part, QuestionType, TaskCriterion, TaskItem};
use yunta_protocol::views::{DecisionView, RunView};
use yunta_render::plan::{
    author_note_label, build_change_code_highlighted, build_proof_code_highlighted,
    finding_relates_to_task, format_confirm_amount_prompt, format_confirm_footer_status,
    format_confirm_footer_title, format_confirm_note_prompt, format_menu_entry,
    format_operation_input_entry, option_label, runner_change_line, ChosenBy, CodeRow,
    ConfirmFooterStatus, InlineNote, NoteHighlight, NumberedCode,
};

use crate::geometry::{
    display_width, hard_wrap_tokens, pad_to_width, slice_horizontal_pan, truncate_to_width,
};
use crate::plan_review_state::{
    ConfirmState, PlanPlace, PlanPlaceKind, PlanReviewState, CHOICE_PAGE_SIZE, PLAN_RAIL_MAX_WIDTH,
    PLAN_RAIL_MIN_COLS, PLAN_RAIL_MIN_WIDTH,
};
use crate::state::next_model::RETRY;
use crate::state::TuiApp;
use crate::theme::TuiTheme;
use crate::views::next_model::{goes_on_line, paint_picker};
use crate::views::render_status_bar;

/// Percentage of terminal width allocated to the side Places rail on wide terminals.
const RAIL_WIDTH_PERCENT: u16 = 28;

/// Fixed minimum rows reserved for the pinned decision bar footer.
const DECISION_BAR_MIN_ROWS: u16 = 4;

/// Fixed rows reserved for the inline note composer footer.
const NOTE_COMPOSER_ROWS: u16 = 4;

/// Fixed header rows above the Plan Review reading area (title + thin divider/strip).
const HEADER_ROWS_WIDE: u16 = 2;

/// Fixed header rows when `< 102` cols adds the horizontal sliding Places strip.
const HEADER_ROWS_NARROW: u16 = 3;

/// Fixed gutter width in cells reserved for cursor + line number (`" 9999 |"`).
const CODE_GUTTER_WIDTH: usize = 8;

/// Minimum remaining display width for code cells after reserving the line gutter.
const MIN_CODE_VIEW_WIDTH: usize = 12;

/// Renders the complete Plan Review Desk inside `area`.
pub(crate) fn render_plan_review(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &TuiApp,
    theme: &TuiTheme,
) {
    let Some(pr) = &app.plan_review else {
        let msg = Paragraph::new("Loading decision...").style(theme.muted());
        frame.render_widget(msg, area);
        return;
    };

    let places = pr.places();
    let wide = places.len() > 1 && area.width >= PLAN_RAIL_MIN_COLS;
    let strip = places.len() > 1 && !wide;
    let header_h = if !strip {
        HEADER_ROWS_WIDE
    } else {
        HEADER_ROWS_NARROW
    };
    let footer_h = compute_footer_height(app, pr, area.width, area.height);

    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(header_h),
            Constraint::Min(4),
            Constraint::Length(footer_h),
            Constraint::Length(1),
        ])
        .split(area);

    let Some(&header_area) = vertical.first() else {
        return;
    };
    let Some(&body_area) = vertical.get(1) else {
        return;
    };
    let Some(&footer_area) = vertical.get(2) else {
        return;
    };
    let Some(&status_area) = vertical.get(3) else {
        return;
    };

    render_header(frame, header_area, app, pr, &places, strip, theme);

    if wide {
        let rail_w = ((u32::from(body_area.width) * u32::from(RAIL_WIDTH_PERCENT)) / 100).clamp(
            u32::from(PLAN_RAIL_MIN_WIDTH),
            u32::from(PLAN_RAIL_MAX_WIDTH),
        );
        let rail_cols = u16::try_from(rail_w).unwrap_or(PLAN_RAIL_MIN_WIDTH);
        let split = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(rail_cols), Constraint::Min(20)])
            .split(body_area);
        if let Some(&rail_area) = split.first() {
            render_places_rail(frame, rail_area, pr, &places, theme);
        }
        if let Some(&reading_area) = split.get(1) {
            render_reading_pane(frame, reading_area, app, pr, theme);
        }
    } else {
        render_reading_pane(frame, body_area, app, pr, theme);
    }

    render_pinned_footer(frame, footer_area, app, pr, theme);

    let mode = if pr.note_draft.is_some() {
        "NOTE"
    } else if pr.typing_question.is_some() {
        "ANSWER"
    } else if pr.confirm.is_some() {
        "CONFIRM"
    } else if pr.visual_anchor.is_some() {
        "VISUAL"
    } else if pr.decision.plan.is_some() {
        "PLAN"
    } else {
        "REVIEW"
    };
    let hints = if pr.note_draft.is_some() {
        "Enter send  Esc keep draft  Ctrl+E editor".to_string()
    } else if pr.typing_question.is_some() {
        "Enter save answer  Esc undo".into()
    } else if let Some(confirm) = &pr.confirm {
        format!("{} scroll  Enter confirm  Esc back", confirm.scroll_keys())
    } else if pr.active_place_kind() == PlanPlaceKind::Questions {
        "j/k move  y/n/a/1-9 answer  d menu  Esc back".into()
    } else if !app.can_answer(&pr.decision) || !pr.decision.open {
        "Read only  j/k scroll  ? keys  Esc back".into()
    } else if pr.decision.plan.is_some() {
        if area.width < 90 {
            "1-9 choose  w file  p proof  n note  ?  Esc back".into()
        } else {
            "1-9 choose  Tab place  w file  p proof  v range  n note  ? keys  Esc back".into()
        }
    } else {
        let model = if app.going_on().is_some() {
            "  o model"
        } else {
            ""
        };
        format!("1-9 choose{model}  j/k scroll  ? keys  Esc back")
    };
    render_status_bar(frame, status_area, mode, "", &hints, theme);
    let picks_at = Position::new(footer_area.x, footer_area.y);
    paint_picker(frame, app, picks_at, area, theme);
}

/// Whether the confirmation opens the stopped session again, so it says with which model.
fn retries(confirm: &ConfirmState) -> bool {
    confirm.entry.option.as_str() == RETRY
}

fn compute_footer_height(
    app: &TuiApp,
    pr: &PlanReviewState,
    total_width: u16,
    total_height: u16,
) -> u16 {
    let max_footer = total_height.saturating_sub(10).max(DECISION_BAR_MIN_ROWS);
    if pr.note_draft.is_some() {
        return NOTE_COMPOSER_ROWS.min(max_footer);
    }
    if let Some(confirm) = &pr.confirm {
        let refusal_rows = confirm.refusal.as_deref().map_or(0, |refusal| {
            hard_wrap_tokens(refusal, usize::from(total_width.saturating_sub(2)).max(1)).len()
        });
        let rows = confirm
            .visible_rows
            .saturating_add(4)
            .saturating_add(refusal_rows)
            .saturating_add(usize::from(
                retries(confirm) && app.goes_on_with().is_some(),
            ));
        return u16::try_from(rows).unwrap_or(6).min(max_footer);
    }
    let extra_err = usize::from(pr.validation_error.is_some());
    let base = usize::from(DECISION_BAR_MIN_ROWS) + extra_err;
    u16::try_from(base)
        .unwrap_or(DECISION_BAR_MIN_ROWS)
        .min(max_footer)
}

fn review_title(pr: &PlanReviewState) -> &'static str {
    if pr.decision.kind == yunta_domain::event::DecisionKind::Failure {
        "Failure review"
    } else if pr.decision.plan.is_some() || pr.decision.questions.is_some() {
        "Plan review"
    } else {
        "Decision"
    }
}

fn render_header(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &TuiApp,
    pr: &PlanReviewState,
    places: &[PlanPlace],
    show_strip: bool,
    theme: &TuiTheme,
) {
    let w = usize::from(area.width);
    let state_tag = if pr.decision.open { "open" } else { "resolved" };
    let title = format!(
        "{} {} {} ({state_tag}) {} node {}",
        review_title(pr),
        theme.sep(),
        short_decision_id(&pr.decision.id),
        theme.sep(),
        pr.decision.node.as_str()
    );
    let conn = if !app.connection.connected {
        "Offline".to_string()
    } else if app.connection.resyncing {
        format!("Resyncing rev {}", pr.review_rev)
    } else {
        format!("rev {}", pr.review_rev)
    };
    let conn_w = display_width(&conn);
    let title_budget = w.saturating_sub(conn_w + 1);
    let r0 = Line::from(vec![
        Span::styled(
            pad_to_width(&title, title_budget, theme.ellipsis()),
            theme.primary(),
        ),
        Span::raw(" "),
        Span::styled(
            truncate_to_width(&conn, conn_w, theme.ellipsis()),
            if app.connection.connected {
                theme.tone(Tone::Success)
            } else {
                theme.tone(Tone::Danger)
            },
        ),
    ]);

    let pan_badge = if pr.horizontal_pan > 0 {
        format!("pan +{} (0 reset)", pr.horizontal_pan)
    } else if pr.decision.plan.is_none() {
        format!("{} notes", pr.decision.notes.len())
    } else {
        format!(
            "{} notes {} {}",
            pr.decision.notes.len(),
            theme.sep(),
            if pr.show_proof {
                "proof view"
            } else {
                "changes view"
            }
        )
    };
    let r1_text = if let Some(run) = run_on_display(app, &pr.decision) {
        let target = if let Some(target) = &run.target {
            let mut label = super::compact_target(target);
            if let Some(item) = &target.work_item {
                let item = truncate_to_width(item, 12, theme.ellipsis());
                label.push_str(&format!(" [{item}]"));
            }
            label
        } else {
            run.project.clone().unwrap_or_else(|| "local".into())
        };
        format!(
            "{target} {} {} {} {} {} {pan_badge}",
            theme.sep(),
            run.workflow,
            theme.sep(),
            run.id.short_id(),
            theme.sep()
        )
    } else {
        let asks = pr.decision.question.lines().next().unwrap_or_default();
        format!("{asks} {} {pan_badge}", theme.sep())
    };
    let r1 = Line::from(Span::styled(
        truncate_to_width(&r1_text, w, theme.ellipsis()),
        theme.muted(),
    ));

    let mut lines = vec![r0, r1];
    if show_strip {
        lines.push(build_narrow_places_strip(pr, places, w, theme));
    }
    frame.render_widget(Paragraph::new(lines).style(theme.subtle()), area);
}

fn build_narrow_places_strip(
    pr: &PlanReviewState,
    places: &[PlanPlace],
    width: usize,
    theme: &TuiTheme,
) -> Line<'static> {
    if places.is_empty() {
        return Line::from(Span::styled("Places: none", theme.muted()));
    }
    let idx = pr.selected_place.min(places.len().saturating_sub(1));
    let mut spans: Vec<Span<'static>> = Vec::new();
    let prefix = format!("Places ({}/{}): ", idx + 1, places.len());
    let mut used = display_width(&prefix);
    spans.push(Span::styled(prefix, theme.muted()));

    let start = idx.saturating_sub(1);
    if start > 0 && used + 2 < width {
        spans.push(Span::styled("< ", theme.muted()));
        used += 2;
    }

    for (i, place) in places.iter().enumerate().skip(start) {
        let marker = if place.caution { "!" } else { "" };
        let count = if place.note_count > 0 {
            format!(" ({})", place.note_count)
        } else {
            String::new()
        };
        let label = format!(" {marker}{}{count} ", place.label);
        let remaining = width.saturating_sub(used);
        if remaining < 4 {
            break;
        }
        let clipped = truncate_to_width(&label, remaining, theme.ellipsis());
        let cw = display_width(&clipped);
        let style = if i == idx {
            theme.selected()
        } else if place.caution {
            theme.tone(Tone::Warning)
        } else {
            theme.body()
        };
        spans.push(Span::styled(clipped, style));
        used += cw;
        if used + 1 < width {
            spans.push(Span::raw(" "));
            used += 1;
        }
    }
    Line::from(spans)
}

fn render_places_rail(
    frame: &mut Frame<'_>,
    area: Rect,
    pr: &PlanReviewState,
    places: &[PlanPlace],
    theme: &TuiTheme,
) {
    let block = Block::default()
        .title(" Places ")
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(false))
        .style(theme.surface());
    let inner = block.inner(area);
    let inner_w = usize::from(inner.width).max(1);
    let visible_h = usize::from(inner.height).max(1);

    let total = places.len();
    let sel = pr.selected_place.min(total.saturating_sub(1));
    let start = if total <= visible_h {
        0
    } else {
        sel.saturating_sub(visible_h / 2)
            .min(total.saturating_sub(visible_h))
    };

    let mut lines = Vec::with_capacity(visible_h);
    for (i, place) in places.iter().enumerate().skip(start).take(visible_h) {
        let is_sel = i == sel;
        let cursor = if is_sel { theme.cursor_glyph() } else { " " };
        let opened = if pr.opened_places.contains(&place.kind) {
            " "
        } else {
            "*"
        };
        let caution = if place.caution { "!" } else { " " };
        let suffix = if place.note_count > 0 {
            format!(" [{}]", place.note_count)
        } else {
            String::new()
        };
        let row = format!("{cursor}{opened}{caution} {}{suffix}", place.label);
        let style = if is_sel {
            theme.selected()
        } else if place.caution {
            theme.tone(Tone::Warning)
        } else {
            theme.body()
        };
        lines.push(Line::from(Span::styled(
            pad_to_width(&row, inner_w, theme.ellipsis()),
            style,
        )));
    }
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

/// Keep a passage identifiable after its file heading scrolls out of view.
fn selected_file_title(pr: &PlanReviewState) -> Option<String> {
    if !matches!(pr.active_place_kind(), PlanPlaceKind::Task(_)) || pr.target_cursor == 0 {
        return None;
    }
    let targets = pr.note_targets();
    let target = targets.get(pr.target_cursor)?;
    let path = match &target.part {
        Part::Change { path, .. } | Part::ProofFile { path, .. } => path,
        _ => return None,
    };
    let line = target.line?;
    if let Some(other) = pr
        .visual_anchor
        .and_then(|idx| targets.get(idx))
        .filter(|a| a.part == target.part)
        .and_then(|a| a.line)
    {
        return Some(format!(
            "Lines {}-{}  {path}",
            line.min(other),
            line.max(other)
        ));
    }
    Some(format!("Line {line}  {path}"))
}

fn render_reading_pane(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &TuiApp,
    pr: &PlanReviewState,
    theme: &TuiTheme,
) {
    let place_title = selected_file_title(pr).unwrap_or_else(|| {
        pr.places()
            .get(pr.selected_place)
            .map_or_else(|| "Review".to_string(), |p| p.label.clone())
    });
    let block = Block::default()
        .title(format!(" {place_title} "))
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(true))
        .style(theme.surface());
    let inner = block.inner(area);
    let inner_w = usize::from(inner.width).max(1);
    let inner_h = usize::from(inner.height).max(1);

    let (all_lines, focus_span) = match pr.active_place_kind() {
        PlanPlaceKind::TheChange => (build_the_change_lines(app, pr, inner_w, theme), None),
        PlanPlaceKind::Questions => build_questions_lines(pr, inner_w, theme),
        PlanPlaceKind::Task(idx) => build_task_lines(pr, idx, inner_w, theme),
        PlanPlaceKind::DecidedForYou => (build_choices_lines(pr, inner_w, theme), None),
        PlanPlaceKind::OutOfScope => (
            build_numbered_list_lines(
                pr,
                pr.decision
                    .plan
                    .as_ref()
                    .map_or(&[], |p| p.out_of_scope.as_slice()),
                &Part::OutOfScope,
                inner_w,
                theme,
            ),
            None,
        ),
        PlanPlaceKind::Risks => (
            build_numbered_list_lines(
                pr,
                pr.decision
                    .plan
                    .as_ref()
                    .map_or(&[], |p| p.risks.as_slice()),
                &Part::Risks,
                inner_w,
                theme,
            ),
            None,
        ),
        PlanPlaceKind::Findings => (build_findings_lines(pr, inner_w, theme), None),
        PlanPlaceKind::YourNotes => (build_your_notes_lines(pr, inner_w, theme), None),
    };

    let max_scroll = all_lines.len().saturating_sub(inner_h);
    let offset = if let Some((sel_start, sel_end)) = focus_span {
        let sel_end_clamped = sel_end.min(all_lines.len());
        let desired = if sel_end_clamped <= inner_h {
            0
        } else if sel_end_clamped.saturating_sub(sel_start) >= inner_h {
            sel_start
        } else {
            sel_end_clamped.saturating_sub(inner_h)
        };
        let cur = pr.scroll.min(max_scroll);
        if sel_start >= cur && sel_end_clamped <= cur.saturating_add(inner_h) {
            cur
        } else if sel_start < cur {
            sel_start.min(max_scroll)
        } else {
            desired.min(max_scroll)
        }
    } else {
        pr.scroll.min(max_scroll)
    };
    let visible: Vec<Line<'static>> = all_lines.into_iter().skip(offset).take(inner_h).collect();

    frame.render_widget(Paragraph::new(visible).block(block), area);
}

fn push_wrapped(
    lines: &mut Vec<Line<'static>>,
    text: &str,
    width: usize,
    style: ratatui::style::Style,
) {
    for chunk in hard_wrap_tokens(text, width) {
        lines.push(Line::from(Span::styled(chunk, style)));
    }
}

/// The run on display, when `decision` is about it. The header then says which run it is, and
/// what the decision asks otherwise.
fn run_on_display<'a>(app: &'a TuiApp, decision: &DecisionView) -> Option<&'a RunView> {
    let run = app.active_run.as_ref();
    run.filter(|run| run.id == decision.run)
}

/// Leaves a blank row after what `lines` has, if it has not one already.
fn leave_gap(lines: &mut Vec<Line<'static>>) {
    if lines.last().is_some_and(|last| last.width() > 0) {
        lines.push(Line::default());
    }
}

fn build_the_change_lines(
    app: &TuiApp,
    pr: &PlanReviewState,
    width: usize,
    theme: &TuiTheme,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let dec = &pr.decision;

    let failed = dec.kind == yunta_domain::event::DecisionKind::Failure;
    if failed {
        let on_display = run_on_display(app, dec);
        // Its first line is in the header, unless the header says the run.
        let in_header = usize::from(on_display.is_none());
        for line in dec.question.lines().skip(in_header) {
            push_wrapped(&mut lines, line, width, theme.body());
        }
        lines.extend(goes_on_line(app, width, theme));
        leave_gap(&mut lines);
        if let Some(run) = on_display.or_else(|| app.runs.iter().find(|run| run.id == dec.run)) {
            for failure in run
                .failures
                .iter()
                .filter(|attempt| attempt.node == dec.node)
                .rev()
            {
                push_wrapped(
                    &mut lines,
                    &crate::inbox::failure_summary(failure),
                    width,
                    theme.tone(Tone::Danger),
                );
            }
            let personal = run.project.as_deref().is_none_or(|p| p == "default")
                && app.workflows.iter().any(|workflow| {
                    workflow.name == run.workflow
                        && matches!(workflow.place, yunta_protocol::views::WorkflowPlace::Person)
                });
            let scope = if personal {
                "Personal"
            } else {
                run.project.as_deref().unwrap_or("Project")
            };
            push_wrapped(
                &mut lines,
                &theme.words(&format!(
                    "Inspect {} in {scope} · .yunta/workflows/{}.yaml",
                    dec.node, run.workflow
                )),
                width,
                theme.body(),
            );
            push_wrapped(
                &mut lines,
                &format!("Base {}", run.base_sha),
                width,
                theme.muted(),
            );
        }
        push_wrapped(
            &mut lines,
            "Command output unavailable. Compare the step with the base before retrying.",
            width,
            theme.body(),
        );
        if app.can_answer(&pr.decision) && dec.open {
            for entry in dec.menu.iter().filter(|item| item.offered) {
                match entry.option.as_str() {
                    "retry" => push_wrapped(&mut lines, "Retry repeats this step on the same commit. Commit any fix and start a new run to use it.", width, theme.body()),
                    "stop" => push_wrapped(&mut lines, "Stop ends this attempt and keeps its history.", width, theme.body()),
                    _ => {}
                }
            }
        }
        leave_gap(&mut lines);
    }
    if let Some(rec) = &dec.recommendation {
        push_wrapped(
            &mut lines,
            &format!("Recommendation: {} - {}", rec.option.as_str(), rec.reason),
            width,
            theme.tone(Tone::Accent),
        );
        lines.push(Line::default());
    }

    for proposed in dec
        .base_criteria
        .iter()
        .filter(|c| c.base_status == "pending")
    {
        push_wrapped(
            &mut lines,
            &format!(
                "Proposed check {} · {}",
                proposed.criterion_id, proposed.proves
            ),
            width,
            theme.tone(Tone::Info),
        );
        push_wrapped(&mut lines, &proposed.command, width, theme.body());
        lines.push(Line::default());
    }
    let judged = dec
        .base_criteria
        .iter()
        .filter(|c| c.base_status != "pending")
        .count();
    if judged > 0 {
        let green = dec
            .base_criteria
            .iter()
            .filter(|r| {
                r.base_status.eq_ignore_ascii_case("green")
                    || r.base_status.eq_ignore_ascii_case("pass")
            })
            .count();
        push_wrapped(
            &mut lines,
            &format!("Base criteria: {green}/{judged} green"),
            width,
            if green == judged {
                theme.tone(Tone::Success)
            } else {
                theme.tone(Tone::Warning)
            },
        );
        lines.push(Line::default());
    }

    if let Some(prior) = &dec.previous_round {
        push_wrapped(
            &mut lines,
            &format!(
                "Since previous round ({}): {} parts changed, {} notes",
                prior.option_taken.as_str(),
                prior.part_changes.len(),
                prior.notes.len()
            ),
            width,
            theme.tone(Tone::Info),
        );
        for pn in &prior.notes {
            let reply = pn.answers.first().map_or("pending", |a| a.text.as_str());
            push_wrapped(
                &mut lines,
                &format!(" Note #{}: {} -> {reply}", pn.index, pn.text),
                width,
                theme.muted(),
            );
        }
        lines.push(Line::default());
    }

    if let Some(plan) = &dec.plan {
        lines.push(Line::from(Span::styled("Summary", theme.primary())));
        push_wrapped(&mut lines, &plan.summary, width, theme.body());
        if let Some(design) = &plan.design {
            lines.push(Line::default());
            lines.push(Line::from(Span::styled("Design", theme.primary())));
            push_wrapped(&mut lines, design, width, theme.body());
        }
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            format!("Tasks ({})", plan.tasks.len()),
            theme.primary(),
        )));
        for (i, t) in plan.tasks.iter().enumerate() {
            let warn = if t.unproven.is_some() {
                " [unproven]"
            } else {
                ""
            };
            push_wrapped(
                &mut lines,
                &format!("{}. {}{warn}", i + 1, t.title),
                width,
                if t.unproven.is_some() {
                    theme.tone(Tone::Warning)
                } else {
                    theme.body()
                },
            );
        }
    } else {
        if !failed {
            push_wrapped(&mut lines, &dec.question, width, theme.body());
        }
        for issue in &dec.launch_issues {
            leave_gap(&mut lines);
            push_wrapped(
                &mut lines,
                &format!("{} ({})", issue.message, issue.code),
                width,
                theme.tone(Tone::Warning),
            );
            push_wrapped(
                &mut lines,
                &format!("fix: {}", issue.fix),
                width,
                theme.body(),
            );
        }
    }

    if let Some(drift) = &dec.config_drift {
        leave_gap(&mut lines);
        push_wrapped(&mut lines, &drift.heading, width, theme.tone(Tone::Warning));
        for change in &drift.runners {
            push_wrapped(
                &mut lines,
                &format!("  {}", runner_change_line(change)),
                width,
                theme.body(),
            );
        }
        if let Some(kept) = &drift.kept {
            push_wrapped(&mut lines, kept, width, theme.muted());
        }
    }

    if !dec.operation_inputs.is_empty() {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            "Operation inputs (untrusted)",
            theme.tone(Tone::Warning),
        )));
        push_wrapped(
            &mut lines,
            "Review exact quoted values before approving.",
            width,
            theme.muted(),
        );
        for (key, value) in &dec.operation_inputs {
            push_wrapped(
                &mut lines,
                &format_operation_input_entry(key, value),
                width,
                theme.body(),
            );
        }
    }

    let plan_notes: Vec<_> = dec
        .notes
        .iter()
        .filter(|n| matches!(n.part, Part::Plan))
        .collect();
    if !plan_notes.is_empty() {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            "Plan notes",
            theme.tone(Tone::Warning),
        )));
        for n in plan_notes {
            push_wrapped(
                &mut lines,
                &format!("[{}] {}", author_note_label(&n.author), n.text),
                width,
                theme.tone(Tone::Warning),
            );
        }
    }

    lines
}

fn build_questions_lines(
    pr: &PlanReviewState,
    width: usize,
    theme: &TuiTheme,
) -> (Vec<Line<'static>>, Option<(usize, usize)>) {
    let mut lines = Vec::new();
    let Some(qdoc) = &pr.decision.questions else {
        lines.push(Line::from(Span::styled(
            "No structured questions.",
            theme.muted(),
        )));
        return (lines, None);
    };

    let mut focus_span: Option<(usize, usize)> = None;
    for (idx, q) in qdoc.questions.iter().enumerate() {
        let is_sel = idx == pr.selected_question;
        let q_start = lines.len();
        let cursor = if is_sel { theme.cursor_glyph() } else { " " };
        let ans = pr
            .question_answers
            .get(q.id.as_str())
            .map(String::as_str)
            .filter(|s| !s.trim().is_empty());
        let badge = match (ans, q.assumes.as_deref()) {
            (Some(a), _) => format!("[answered: {a}]"),
            (None, Some(def)) if !def.trim().is_empty() => format!("[assumes: {def}]"),
            _ if q.required => "[required]".to_string(),
            _ => "[optional]".to_string(),
        };
        let header = format!("{cursor} {}. {} {badge}", idx + 1, q.text);
        let style = if is_sel {
            theme.selected()
        } else if q.required && ans.is_none() && q.assumes.is_none() {
            theme.tone(Tone::Warning)
        } else {
            theme.body()
        };
        push_wrapped(&mut lines, &header, width, style);

        if is_sel {
            match q.kind {
                QuestionType::Bool => {
                    push_wrapped(
                        &mut lines,
                        " Press y (true) or n (false), or Space to toggle.",
                        width,
                        theme.muted(),
                    );
                }
                QuestionType::Choice => {
                    let pages = q.values.len().div_ceil(CHOICE_PAGE_SIZE).max(1);
                    let effective_page = pr.choice_page.min(pages.saturating_sub(1));
                    let start = effective_page * CHOICE_PAGE_SIZE;
                    for (ci, val) in q
                        .values
                        .iter()
                        .skip(start)
                        .take(CHOICE_PAGE_SIZE)
                        .enumerate()
                    {
                        let mark = if ans == Some(val.as_str()) { "*" } else { " " };
                        push_wrapped(
                            &mut lines,
                            &format!(" {mark} [{}] {val}", ci + 1),
                            width,
                            if ans == Some(val.as_str()) {
                                theme.tone(Tone::Success)
                            } else {
                                theme.body()
                            },
                        );
                    }
                    let digit_mode = if pr.focus_decision_bar {
                        "digits=decision (press d for choices)"
                    } else {
                        "digits=choice (press d for decision options)"
                    };
                    let page_hint = if pages > 1 {
                        format!(
                            " Page {}/{} (< / >) | {digit_mode}",
                            effective_page + 1,
                            pages
                        )
                    } else {
                        format!(" {digit_mode}")
                    };
                    push_wrapped(&mut lines, &page_hint, width, theme.muted());
                }
                QuestionType::Text => {
                    if let Some(buf) = &pr.typing_question {
                        let (before, after) = buf.split_at_cursor();
                        push_wrapped(
                            &mut lines,
                            &format!(" > {before}|{after}"),
                            width,
                            theme.tone(Tone::Accent),
                        );
                    } else {
                        push_wrapped(
                            &mut lines,
                            " Press a or Space to type an answer.",
                            width,
                            theme.muted(),
                        );
                    }
                }
            }
            focus_span = Some((q_start, lines.len()));
        }
        lines.push(Line::default());
    }
    (lines, focus_span)
}

fn build_task_lines(
    pr: &PlanReviewState,
    idx: usize,
    width: usize,
    theme: &TuiTheme,
) -> (Vec<Line<'static>>, Option<(usize, usize)>) {
    let mut focus = None;
    let mut lines = Vec::new();
    let Some(task) = pr.decision.plan.as_ref().and_then(|p| p.tasks.get(idx)) else {
        lines.push(Line::from(Span::styled("Task not found.", theme.muted())));
        return (lines, None);
    };

    lines.push(Line::from(Span::styled(
        truncate_to_width(
            &format!("{}. {}", idx + 1, task.title),
            width,
            theme.ellipsis(),
        ),
        theme.primary(),
    )));
    if let Some(unproven) = &task.unproven {
        push_wrapped(
            &mut lines,
            &format!("Unproven: {unproven}"),
            width,
            theme.tone(Tone::Warning),
        );
    }
    if let Some(notes) = &task.notes {
        push_wrapped(&mut lines, notes, width, theme.body());
    }

    let task_findings: Vec<_> = pr
        .decision
        .findings
        .iter()
        .filter(|f| finding_relates_to_task(f, task))
        .collect();
    if !task_findings.is_empty() {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            "Related findings",
            theme.tone(Tone::Warning),
        )));
        for f in task_findings {
            let sev = match f.severity {
                FindingSeverity::Blocking => "blocking",
                FindingSeverity::Major => "major",
                FindingSeverity::Minor => "minor",
                FindingSeverity::Note => "note",
            };
            push_wrapped(
                &mut lines,
                &format!("[{sev}] {}: {}", f.id, f.summary),
                width,
                theme.tone(Tone::Warning),
            );
        }
    }

    let task_part = Part::Task {
        task: task.id.clone(),
    };
    for n in pr.decision.notes.iter().filter(|n| n.part == task_part) {
        push_wrapped(
            &mut lines,
            &format!(" [{}] {}", author_note_label(&n.author), n.text),
            width,
            theme.tone(Tone::Warning),
        );
    }

    let active_hl = active_highlight(pr);
    let hl_ref = active_hl.as_ref().map(|(part, passage)| NoteHighlight {
        part,
        passage: *passage,
    });
    let targets = pr.note_targets();
    let selected_range = visual_target_range(pr);

    lines.push(Line::default());
    if pr.show_proof {
        render_task_proof_section(
            &mut lines,
            &pr.decision,
            task,
            pr.horizontal_pan,
            hl_ref,
            &targets,
            pr.target_cursor,
            selected_range,
            &mut focus,
            width,
            theme,
        );
    } else {
        render_task_changes_section(
            &mut lines,
            &pr.decision,
            task,
            pr.horizontal_pan,
            hl_ref,
            &targets,
            pr.target_cursor,
            selected_range,
            &mut focus,
            width,
            theme,
        );
    }

    (lines, focus)
}

#[allow(clippy::too_many_arguments)]
fn render_task_changes_section(
    lines: &mut Vec<Line<'static>>,
    dec: &DecisionView,
    task: &TaskItem,
    horizontal_pan: usize,
    highlight: Option<NoteHighlight<'_>>,
    targets: &[crate::plan_review_state::NoteTarget],
    target_cursor: usize,
    visual_range: Option<(usize, usize)>,
    focus: &mut Option<(usize, usize)>,
    width: usize,
    theme: &TuiTheme,
) {
    lines.push(Line::from(Span::styled(
        "Changes (press p for proof, h/l to pan)",
        theme.muted(),
    )));
    for change in &task.changes {
        let part = Part::Change {
            task: task.id.clone(),
            path: change.at.clone(),
        };
        lines.push(Line::default());
        if targets
            .get(target_cursor)
            .is_some_and(|t| t.part == part && t.line.is_none())
        {
            *focus = Some((lines.len(), lines.len() + 1));
        }
        push_wrapped(
            lines,
            &format!("File: {}", change.at),
            width,
            theme.tone(Tone::Info),
        );
        push_wrapped(lines, &change.what, width, theme.body());
        for n in dec
            .notes
            .iter()
            .filter(|n| n.part == part && n.passage.is_none())
        {
            push_wrapped(
                lines,
                &format!(" [{}] {}", author_note_label(&n.author), n.text),
                width,
                theme.tone(Tone::Warning),
            );
        }
        if let Some(code_str) = &change.code {
            let block = build_change_code_highlighted(
                &change.at,
                Some(change.what.clone()),
                code_str,
                &part,
                &dec.notes,
                highlight,
            );
            render_numbered_code_lines(
                lines,
                &block,
                &part,
                horizontal_pan,
                targets,
                target_cursor,
                visual_range,
                focus,
                width,
                theme,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_task_proof_section(
    lines: &mut Vec<Line<'static>>,
    dec: &DecisionView,
    task: &TaskItem,
    horizontal_pan: usize,
    highlight: Option<NoteHighlight<'_>>,
    targets: &[crate::plan_review_state::NoteTarget],
    target_cursor: usize,
    visual_range: Option<(usize, usize)>,
    focus: &mut Option<(usize, usize)>,
    width: usize,
    theme: &TuiTheme,
) {
    lines.push(Line::from(Span::styled(
        "Proof criteria (press p for changes, h/l to pan)",
        theme.muted(),
    )));
    let proof_part = Part::Proof {
        task: task.id.clone(),
    };
    for n in dec
        .notes
        .iter()
        .filter(|n| n.part == proof_part && n.passage.is_none())
    {
        push_wrapped(
            lines,
            &format!(" [{}] {}", author_note_label(&n.author), n.text),
            width,
            theme.tone(Tone::Warning),
        );
    }
    for (ci, crit) in task.criteria.iter().enumerate() {
        let num = u32::try_from(ci + 1).unwrap_or(1);
        let desc = match crit {
            TaskCriterion::Cmd { cmd, .. } => format!("cmd: {cmd}"),
            TaskCriterion::Run { run, .. } => format!("run: {run}"),
            TaskCriterion::Gone { gone, .. } => format!("gone: {gone}"),
        };
        let is_cur = targets
            .get(target_cursor)
            .is_some_and(|t| t.part == proof_part && t.line == Some(num));
        if is_cur {
            *focus = Some((lines.len(), lines.len() + 1));
        }
        let cursor = if is_cur { theme.cursor_glyph() } else { " " };
        push_wrapped(
            lines,
            &format!("{cursor} {num}. {desc}"),
            width,
            if is_cur {
                theme.selected()
            } else {
                theme.body()
            },
        );
        for n in dec.notes.iter().filter(|n| {
            n.part == proof_part && n.passage.is_some_and(|p| p.start <= num && num <= p.end)
        }) {
            push_wrapped(
                lines,
                &format!(" [{}] {}", author_note_label(&n.author), n.text),
                width,
                theme.tone(Tone::Warning),
            );
        }
    }

    let mut paths = BTreeSet::new();
    for c in &task.criteria {
        let proofs: &[String] = match c {
            TaskCriterion::Cmd { proof, .. } | TaskCriterion::Run { proof, .. } => proof,
            TaskCriterion::Gone { .. } => &[],
        };
        for p in proofs {
            paths.insert(p.clone());
        }
    }
    if paths.is_empty() {
        for p in dec.proof_files.keys() {
            paths.insert(p.clone());
        }
    }

    for path in paths {
        if let Some(src) = dec.proof_files.get(&path) {
            let pf_part = Part::ProofFile {
                task: task.id.clone(),
                path: path.clone(),
            };
            lines.push(Line::default());
            push_wrapped(
                lines,
                &format!("Proof file: {path}"),
                width,
                theme.tone(Tone::Info),
            );
            let block = build_proof_code_highlighted(&path, src, &pf_part, &dec.notes, highlight);
            render_numbered_code_lines(
                lines,
                &block,
                &pf_part,
                horizontal_pan,
                targets,
                target_cursor,
                visual_range,
                focus,
                width,
                theme,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_numbered_code_lines(
    lines: &mut Vec<Line<'static>>,
    code: &NumberedCode,
    part: &Part,
    horizontal_pan: usize,
    targets: &[crate::plan_review_state::NoteTarget],
    target_cursor: usize,
    visual_range: Option<(usize, usize)>,
    focus: &mut Option<(usize, usize)>,
    width: usize,
    theme: &TuiTheme,
) {
    let mut notes_by_line: BTreeMap<usize, Vec<&InlineNote>> = BTreeMap::new();
    for inline in &code.inline_notes {
        notes_by_line
            .entry(inline.after_line)
            .or_default()
            .push(inline);
    }

    let code_w = width
        .saturating_sub(CODE_GUTTER_WIDTH)
        .max(MIN_CODE_VIEW_WIDTH);
    for row in &code.rows {
        match row {
            CodeRow::Source {
                number,
                text,
                marked,
            } => {
                let ln_u32 = u32::try_from(*number).unwrap_or(u32::MAX);
                let target_idx = targets
                    .iter()
                    .position(|t| &t.part == part && t.line == Some(ln_u32));
                let is_cur = target_idx == Some(target_cursor);
                if is_cur {
                    *focus = Some((lines.len(), lines.len() + 1));
                }
                let in_visual = target_idx
                    .is_some_and(|ti| visual_range.is_some_and(|(lo, hi)| ti >= lo && ti <= hi));
                let cursor = if is_cur {
                    theme.cursor_glyph()
                } else if in_visual || *marked {
                    theme.passage_bar()
                } else {
                    " "
                };
                let sliced = slice_horizontal_pan(text, horizontal_pan, code_w);
                let clipped_left = horizontal_pan > 0;
                let clipped_right = display_width(text) > horizontal_pan.saturating_add(code_w);
                let pan_prefix = if clipped_left { "<" } else { " " };
                let pan_suffix = if clipped_right { ">" } else { "" };
                let gutter = format!("{cursor}{number:>4}|{pan_prefix}");
                let body = format!("{sliced}{pan_suffix}");
                let line_style = if is_cur {
                    theme.selected()
                } else if in_visual {
                    theme.tone(Tone::Accent).add_modifier(Modifier::BOLD)
                } else if text.starts_with('+') {
                    theme.diff_added(*marked)
                } else if text.starts_with('-') {
                    theme.diff_removed(*marked)
                } else if *marked {
                    theme.tone(Tone::Warning)
                } else {
                    theme.body()
                };
                let full = truncate_to_width(&format!("{gutter}{body}"), width, theme.ellipsis());
                lines.push(Line::from(Span::styled(full, line_style)));

                if let Some(anchored) = notes_by_line.get(number) {
                    for note in anchored {
                        let note_str = format!("  [{}] {}", note.author_label, note.text);
                        // Unbroken-token hard wrap guarantees 100% of note characters are shown.
                        push_wrapped(lines, &note_str, width, theme.tone(Tone::Warning));
                    }
                }
            }
            CodeRow::Folded { summary } => {
                let row_txt = format!("     | {summary}");
                lines.push(Line::from(Span::styled(
                    truncate_to_width(&row_txt, width, theme.ellipsis()),
                    theme.muted(),
                )));
            }
        }
    }

    if let Some(cut) = &code.cut_note {
        push_wrapped(lines, &format!("  ({cut})"), width, theme.muted());
    }
}

fn build_choices_lines(pr: &PlanReviewState, width: usize, theme: &TuiTheme) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let Some(plan) = &pr.decision.plan else {
        return lines;
    };
    for (idx, choice) in plan.choices.iter().enumerate() {
        let is_sel = idx == pr.target_cursor;
        let cursor = if is_sel { theme.cursor_glyph() } else { " " };
        push_wrapped(
            &mut lines,
            &format!("{cursor} {} - {}", choice.id.as_str(), choice.question),
            width,
            if is_sel {
                theme.selected()
            } else {
                theme.primary()
            },
        );
        push_wrapped(
            &mut lines,
            &format!(" Chose: {}", choice.choice),
            width,
            theme.body(),
        );
        if !choice.why.is_empty() {
            push_wrapped(
                &mut lines,
                &format!(" Why: {}", choice.why),
                width,
                theme.muted(),
            );
        }
        let choice_part = Part::Choice {
            id: choice.id.clone(),
        };
        for n in pr.decision.notes.iter().filter(|n| n.part == choice_part) {
            push_wrapped(
                &mut lines,
                &format!(" [{}] {}", author_note_label(&n.author), n.text),
                width,
                theme.tone(Tone::Warning),
            );
        }
        lines.push(Line::default());
    }
    lines
}

fn build_numbered_list_lines(
    pr: &PlanReviewState,
    items: &[String],
    part: &Part,
    width: usize,
    theme: &TuiTheme,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        let num = idx + 1;
        let is_cur = pr.target_cursor == num;
        let cursor = if is_cur { theme.cursor_glyph() } else { " " };
        push_wrapped(
            &mut lines,
            &format!("{cursor} {num}. {item}"),
            width,
            if is_cur {
                theme.selected()
            } else {
                theme.body()
            },
        );
    }
    for n in pr.decision.notes.iter().filter(|n| &n.part == part) {
        push_wrapped(
            &mut lines,
            &format!("  [{}] {}", author_note_label(&n.author), n.text),
            width,
            theme.tone(Tone::Warning),
        );
    }
    lines
}

fn build_findings_lines(
    pr: &PlanReviewState,
    width: usize,
    theme: &TuiTheme,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for (idx, f) in pr.decision.findings.iter().enumerate() {
        let is_sel = idx == pr.target_cursor;
        let cursor = if is_sel { theme.cursor_glyph() } else { " " };
        let sev = match f.severity {
            FindingSeverity::Blocking => "blocking",
            FindingSeverity::Major => "major",
            FindingSeverity::Minor => "minor",
            FindingSeverity::Note => "note",
        };
        let settled = if f.settled { " [settled]" } else { "" };
        let loc = f.location.as_deref().unwrap_or("");
        push_wrapped(
            &mut lines,
            &format!("{cursor} [{sev}] {} {loc}{settled}", f.id),
            width,
            if is_sel {
                theme.selected()
            } else if matches!(
                f.severity,
                FindingSeverity::Major | FindingSeverity::Blocking
            ) && !f.settled
            {
                theme.tone(Tone::Warning)
            } else {
                theme.body()
            },
        );
        push_wrapped(&mut lines, &format!(" {}", f.summary), width, theme.body());
        if let Ok(fid) = yunta_domain::id::FindingId::parse(&f.id) {
            let f_part = Part::Finding { id: fid };
            for n in pr.decision.notes.iter().filter(|n| n.part == f_part) {
                push_wrapped(
                    &mut lines,
                    &format!(" [{}] {}", author_note_label(&n.author), n.text),
                    width,
                    theme.tone(Tone::Warning),
                );
            }
        }
        lines.push(Line::default());
    }
    lines
}

fn build_your_notes_lines(
    pr: &PlanReviewState,
    width: usize,
    theme: &TuiTheme,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for (idx, n) in pr.decision.notes.iter().enumerate() {
        let passage = n
            .passage
            .map(|p| format!(":{}-{}", p.start, p.end))
            .unwrap_or_default();
        push_wrapped(
            &mut lines,
            &format!(
                "{}. {}{passage} [{}]",
                idx + 1,
                n.part,
                author_note_label(&n.author)
            ),
            width,
            theme.tone(Tone::Warning),
        );
        push_wrapped(&mut lines, &format!("  {}", n.text), width, theme.body());
        lines.push(Line::default());
    }
    lines
}

fn render_pinned_footer(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &TuiApp,
    pr: &PlanReviewState,
    theme: &TuiTheme,
) {
    if let Some(draft) = &pr.note_draft {
        render_note_composer_footer(frame, area, pr, draft, theme);
        return;
    }
    if let Some(confirm) = &pr.confirm {
        render_confirm_footer(frame, area, app, confirm, theme);
        return;
    }

    let block = Block::default()
        .title(" Decision ")
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(false))
        .style(theme.subtle());
    let inner = block.inner(area);
    let inner_w = usize::from(inner.width).max(1);

    let mut lines = Vec::new();
    if let Some(err) = &pr.validation_error {
        lines.push(Line::from(Span::styled(
            truncate_to_width(err, inner_w, theme.ellipsis()),
            theme.tone(Tone::Danger),
        )));
    }

    if !app.can_answer(&pr.decision) || !pr.decision.open {
        let message = if pr.decision.open {
            "Read only. An approver can answer this decision."
        } else {
            "Decision closed. Press Esc to inspect the run."
        };
        lines.push(Line::from(Span::styled(message, theme.muted())));
        frame.render_widget(Paragraph::new(lines).block(block), area);
        return;
    }
    let menu_text = pr
        .decision
        .menu
        .iter()
        .enumerate()
        .map(|(i, e)| format_menu_entry(i + 1, e, &pr.decision, ChosenBy::Digit))
        .collect::<Vec<_>>()
        .join(" | ");
    let mut chunks = hard_wrap_tokens(&menu_text, inner_w);
    if chunks.len() + lines.len() > usize::from(inner.height) {
        let options = pr
            .decision
            .menu
            .iter()
            .enumerate()
            .filter(|(_, e)| e.offered)
            .map(|(i, e)| format!("{}. {}", i + 1, e.option))
            .collect::<Vec<_>>()
            .join(" | ");
        chunks = hard_wrap_tokens(&options, inner_w);
    }
    for chunk in chunks {
        lines.push(Line::from(Span::styled(chunk, theme.body())));
    }
    if lines.len() < usize::from(inner.height) && pr.active_place_kind() != PlanPlaceKind::Questions
    {
        let shortcuts = ['a', 'x']
            .into_iter()
            .filter_map(|key| {
                let idx = pr.option_shortcut(key)?;
                let entry = pr.decision.menu.get(idx - 1)?;
                Some(format!("{key} {}", entry.option))
            })
            .collect::<Vec<_>>();
        if !shortcuts.is_empty() {
            lines.push(Line::styled(
                format!(
                    "{}  {}  Enter confirms after review",
                    shortcuts.join("  "),
                    theme.sep()
                ),
                theme.muted(),
            ));
        }
    }
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_note_composer_footer(
    frame: &mut Frame<'_>,
    area: Rect,
    pr: &PlanReviewState,
    draft: &crate::plan_review_state::ActiveNoteDraft,
    theme: &TuiTheme,
) {
    let targets = pr.note_targets();
    let anchor_desc = if draft.anchor_invalidated {
        format!("{} [target changed]", draft.part)
    } else {
        targets
            .get(draft.target_index)
            .filter(|t| t.part == draft.part && t.line == draft.line)
            .map_or_else(|| draft.part.to_string(), |t| t.label.clone())
    };
    let span_desc = if draft.span_len > 1 {
        format!(" (+{} lines)", draft.span_len - 1)
    } else {
        String::new()
    };
    let replace_tag = if draft.replaces_existing {
        " [replaces existing]"
    } else {
        ""
    };
    let title = format!(" Note on {anchor_desc}{span_desc}{replace_tag} ");
    let block = Block::default()
        .title(truncate_to_width(
            &title,
            usize::from(area.width.saturating_sub(2)),
            theme.ellipsis(),
        ))
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.tone(Tone::Warning))
        .style(theme.overlay());
    let inner = block.inner(area);
    let inner_w = usize::from(inner.width).max(1);

    let (before, after) = draft.buffer.split_at_cursor();
    let input_line = format!("> {before}|{after}");
    let mut lines: Vec<Line<'static>> = hard_wrap_tokens(&input_line, inner_w)
        .into_iter()
        .map(|l| Line::from(Span::styled(l, theme.primary())))
        .collect();
    if let Some(err) = &pr.validation_error {
        lines.push(Line::from(Span::styled(
            truncate_to_width(err, inner_w, theme.ellipsis()),
            theme.tone(Tone::Danger),
        )));
    }
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_confirm_footer(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &TuiApp,
    confirm: &ConfirmState,
    theme: &TuiTheme,
) {
    let title = format_confirm_footer_title(confirm.option_index + 1, option_label(&confirm.entry));
    let block = Block::default()
        .title(truncate_to_width(
            &title,
            usize::from(area.width.saturating_sub(2)),
            theme.ellipsis(),
        ))
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.tone(Tone::Warning))
        .style(theme.overlay());
    let inner = block.inner(area);
    let inner_w = usize::from(inner.width).max(1);

    let mut lines = Vec::new();
    for l in confirm
        .wrapped_lines
        .iter()
        .skip(confirm.footer_scroll)
        .take(confirm.visible_rows)
    {
        lines.push(Line::from(Span::styled(
            truncate_to_width(l, inner_w, theme.ellipsis()),
            theme.body(),
        )));
    }

    if retries(confirm) {
        lines.extend(goes_on_line(app, inner_w, theme));
    }
    let (before, after) = confirm.answer_text.split_at_cursor();
    let field_prompt = if confirm.entry.grant.is_some() {
        format_confirm_amount_prompt(&confirm.entry, before, after)
    } else {
        format_confirm_note_prompt(before, after)
    };
    lines.push(Line::from(Span::styled(
        truncate_to_width(&field_prompt, inner_w, theme.ellipsis()),
        theme.muted(),
    )));
    for chunk in confirm
        .refusal
        .as_deref()
        .map(|refusal| hard_wrap_tokens(refusal, inner_w))
        .unwrap_or_default()
    {
        lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Danger))));
    }

    let remaining = confirm.remaining_lines();
    let rev_verified = app
        .plan_review
        .as_ref()
        .is_none_or(|pr| pr.review_rev_verified);
    let (gate_status, gate_tone) = if !app.connection.connected {
        (ConfirmFooterStatus::DaemonOffline, Tone::Danger)
    } else if app.connection.resyncing {
        (ConfirmFooterStatus::Resyncing, Tone::Warning)
    } else if !rev_verified {
        (ConfirmFooterStatus::RevisionUnverified, Tone::Warning)
    } else if !app.terminal_focused {
        (ConfirmFooterStatus::TerminalUnfocused, Tone::Warning)
    } else if !confirm.read_all {
        (
            ConfirmFooterStatus::ReadRemaining {
                remaining,
                sep: theme.sep(),
                keys: confirm.scroll_keys(),
            },
            Tone::Warning,
        )
    } else {
        (ConfirmFooterStatus::Ready, Tone::Success)
    };
    let gate_msg = format_confirm_footer_status(gate_status);
    lines.push(Line::from(Span::styled(
        truncate_to_width(&gate_msg, inner_w, theme.ellipsis()),
        theme.tone(gate_tone),
    )));

    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn active_highlight(
    pr: &PlanReviewState,
) -> Option<(Part, Option<yunta_domain::document::Passage>)> {
    let draft = pr.note_draft.as_ref()?;
    let targets = pr.note_targets();
    PlanReviewState::draft_anchor(&targets, draft)
}

fn visual_target_range(pr: &PlanReviewState) -> Option<(usize, usize)> {
    let (a, b) = (pr.visual_anchor?, pr.visual_end?);
    Some((a.min(b), a.max(b)))
}

pub(super) fn short_decision_id(id: &yunta_domain::id::DecisionId) -> &str {
    let raw = id.as_str();
    let keep = 6usize;
    raw.get(raw.len().saturating_sub(keep)..).unwrap_or(raw)
}
