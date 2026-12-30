//! Secondary native Ratatui views: Health (four-quadrant metrics table +
//! Braille/block/ASCII sparklines from a unified bucket array), Knowledge
//! (sources, search, learning proposals), Packs, Providers, Daemon status, and
//! external `$EDITOR` diagnostics / CAS conflict recovery.

use std::collections::BTreeMap;

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;
use surco_tokens::Tone;
use yunta_domain::breakdown::counted;
use yunta_domain::knowledge::KnowledgeSourceKind;
use yunta_domain::mark::Marked;
use yunta_domain::spend::{write_tokens, Billing, CostSource, Rate};
use yunta_protocol::methods::{ProbeRowTone, ProviderProbeResult};
use yunta_protocol::usage::ModelPriceView;
use yunta_protocol::views::{
    AgentProfileModelView, DaemonNoticeTone, ModelListSource, ProviderModelsView,
    ProviderStatusView,
};
use yunta_render::model_picker::words_of_provider;
use yunta_render::provider_probe::ProviderProbe;
use yunta_render::usage::PRICES_HIDDEN;
use yunta_render::views::{agent_profile_model_words, by_family, default_model_words};
use yunta_render::words::time_ago;

use crate::editor::format_diagnostic_snippet;
use crate::geometry::{display_width, hard_wrap_tokens, pad_to_width, truncate_to_width};
use crate::state::{HealthMetricRow, KnowledgeTab, TuiApp};
use crate::theme::TuiTheme;
use crate::views::popup::flow;
use crate::views::runs::compute_cursor_span;
use crate::views::text_box::wrapped;
use crate::views::usage::{self, Cell};
use crate::views::{render_cockpit_header, render_status_bar};

/// Number of vertical amplitude levels per Braille column (dots 7, 3, 2, 1 on left; 8, 6, 5, 4 on right).
const BRAILLE_LEVELS: usize = 4;

/// Unicode Braille Patterns block base code point (`U+2800`).
const BRAILLE_BASE: u32 = 0x2800;

/// Bitmasks for left Braille column vertical levels `0..=3` (bottom-to-top: dot 7, 3, 2, 1).
const BRAILLE_LEFT_MASKS: [u32; BRAILLE_LEVELS] = [0x40, 0x44, 0x46, 0x47];

/// Bitmasks for right Braille column vertical levels `0..=3` (bottom-to-top: dot 8, 6, 5, 4).
const BRAILLE_RIGHT_MASKS: [u32; BRAILLE_LEVELS] = [0x80, 0xA0, 0xB0, 0xB8];

/// Unicode eight-level lower-block fallback ramp for terminals without Braille glyphs.
const BLOCK_RAMP: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// Strictly ASCII six-level fallback ramp for `--glyphs ascii` / plain terminals.
const ASCII_RAMP: [char; 6] = ['.', ':', '-', '=', '+', '#'];

/// Minimum terminal columns required to show side-by-side list + detail split on secondary views.
const SECONDARY_SPLIT_MIN_COLS: u16 = 80;

/// Upper list rows when Providers is stacked vertically at `60..79` columns.
const PROVIDERS_STACKED_LIST_ROWS: u16 = 6;

/// As wide as `waiting for an answer`, the longest name of a metric.
const METRIC_NAME_WIDTH: usize = 21;

/// Maximum bucket samples listed per row inside the Health `Enter` inspection pane.
const INSPECT_BUCKETS_PER_LINE: usize = 6;

/// Visual rendering style for sparklines backed by ONE numeric bucket array.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SparklineStyle {
    /// Two vertical 4-dot samples per terminal cell (`24` buckets -> `12` cells).
    Braille,
    /// Single-column Unicode block characters (`▁`..`█`).
    Block,
    /// Pure ASCII ramp characters (`.:-=+#`) for `--glyphs ascii`.
    Ascii,
}

/// Renders one numeric bucket array (`None` = missing gap, never disguised as zero)
/// into a fixed-cell sparkline string in Braille, block, or ASCII mode.
#[must_use]
pub fn render_sparkline(
    buckets: &[Option<f64>],
    min_val: f64,
    max_val: f64,
    style: SparklineStyle,
) -> String {
    let span = (max_val - min_val).max(f64::EPSILON);
    let normalize = |v: f64| -> f64 { ((v - min_val) / span).clamp(0.0, 1.0) };

    match style {
        SparklineStyle::Braille => {
            let mut out = String::with_capacity(buckets.len().div_ceil(2) * 3);
            for pair in buckets.chunks(2) {
                let left = pair.first().copied().flatten();
                let right = pair.get(1).copied().flatten();
                if left.is_none() && right.is_none() {
                    out.push(' ');
                    continue;
                }
                let mut mask = 0u32;
                if let Some(lv) = left {
                    let level = quantize_level(normalize(lv), BRAILLE_LEVELS);
                    mask |= BRAILLE_LEFT_MASKS.get(level).copied().unwrap_or(0x40);
                }
                if let Some(rv) = right {
                    let level = quantize_level(normalize(rv), BRAILLE_LEVELS);
                    mask |= BRAILLE_RIGHT_MASKS.get(level).copied().unwrap_or(0x80);
                }
                out.push(char::from_u32(BRAILLE_BASE | mask).unwrap_or(' '));
            }
            out
        }
        SparklineStyle::Block => {
            let mut out = String::with_capacity(buckets.len().div_ceil(2) * 3);
            for pair in buckets.chunks(2) {
                match pair_mean(pair) {
                    None => out.push(' '),
                    Some(v) => {
                        let level = quantize_level(normalize(v), BLOCK_RAMP.len());
                        out.push(BLOCK_RAMP.get(level).copied().unwrap_or('▁'));
                    }
                }
            }
            out
        }
        SparklineStyle::Ascii => {
            let mut out = String::with_capacity(buckets.len().div_ceil(2));
            for pair in buckets.chunks(2) {
                match pair_mean(pair) {
                    None => out.push(' '),
                    Some(v) => {
                        let level = quantize_level(normalize(v), ASCII_RAMP.len());
                        out.push(ASCII_RAMP.get(level).copied().unwrap_or('.'));
                    }
                }
            }
            out
        }
    }
}

fn pair_mean(pair: &[Option<f64>]) -> Option<f64> {
    let mut sum = 0.0;
    let mut count = 0usize;
    for sample in pair.iter().copied().flatten() {
        sum += sample;
        count += 1;
    }
    if count == 0 {
        None
    } else {
        Some(sum / (count as f64))
    }
}

fn quantize_level(norm: f64, levels: usize) -> usize {
    if levels <= 1 {
        return 0;
    }
    let max_idx = levels - 1;
    let scaled = (norm.clamp(0.0, 1.0) * (max_idx as f64)).round();
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let idx = scaled as usize;
    idx.min(max_idx)
}

/// Renders the Health four-quadrant telemetry view with Braille/ASCII sparklines,
/// `j`/`k` metric selection, `Enter` bucket inspection, and calm policy-disabled state.
pub(crate) fn render_health(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, theme: &TuiTheme) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(8),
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

    if let Some(reason) = &app.health.policy_disabled {
        render_health_policy_disabled(frame, body_area, reason, theme);
        render_status_bar(
            frame,
            status_area,
            "NORMAL",
            "Health",
            "r refresh | 1-8 views | : palette | ? keys",
            theme,
        );
        return;
    }

    let rows = app.health_metric_rows();
    let style = if matches!(theme.glyphs, surco_term::GlyphSet::Ascii) {
        SparklineStyle::Ascii
    } else if app.health.use_block_fallback {
        SparklineStyle::Block
    } else {
        SparklineStyle::Braille
    };

    if app.health.inspecting {
        let split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
            .split(body_area);
        if let Some(&top) = split.first() {
            render_health_table(frame, top, app, &rows, style, theme);
        }
        if let Some(&bottom) = split.get(1) {
            let selected = rows.get(app.health.selected_metric);
            render_health_inspector(frame, bottom, app, selected, style, theme);
        }
    } else {
        render_health_table(frame, body_area, app, &rows, style, theme);
    }

    let spark_label = match style {
        SparklineStyle::Braille => "braille",
        SparklineStyle::Block => "block",
        SparklineStyle::Ascii => "ascii",
    };
    let hints = if app.health.inspecting {
        "j/k metric | Enter/Esc close detail | b style | r refresh | ? keys"
    } else {
        "j/k metric | Enter inspect | b style | r refresh | : palette | ? keys"
    };
    render_status_bar(
        frame,
        status_area,
        "NORMAL",
        &format!("Health ({spark_label})"),
        hints,
        theme,
    );
}

fn render_health_policy_disabled(
    frame: &mut Frame<'_>,
    area: Rect,
    reason: &str,
    theme: &TuiTheme,
) {
    let block = Block::default()
        .title(" Metrics ")
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(true))
        .style(theme.surface());
    let inner = block.inner(area);
    let w = usize::from(inner.width).max(1);
    let mut lines = vec![
        Line::from(Span::styled(
            truncate_to_width(
                "Metrics collection is disabled by policy.",
                w,
                theme.ellipsis(),
            ),
            theme.tone(Tone::Warning),
        )),
        Line::default(),
    ];
    for chunk in hard_wrap_tokens(reason, w) {
        lines.push(Line::from(Span::styled(chunk, theme.body())));
    }
    lines.push(Line::default());
    lines.push(Line::from(Span::styled(
        truncate_to_width(
            "No telemetry is collected or displayed while disabled.",
            w,
            theme.ellipsis(),
        ),
        theme.muted(),
    )));
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_health_table(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &TuiApp,
    rows: &[HealthMetricRow],
    style: SparklineStyle,
    theme: &TuiTheme,
) {
    let block = Block::default()
        .title(format!(
            " Metrics {} {} ",
            theme.sep(),
            app.health.window_label
        ))
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(true))
        .style(theme.surface());
    let inner = block.inner(area);
    let w = usize::from(inner.width).max(1);
    let h = usize::from(inner.height).max(1);

    let mut flat: Vec<(Option<usize>, Line<'static>)> = Vec::new();
    let compact = w < 68;
    // The narrow table gives 24 cells to the cursor, to what the metric is now and to its trend.
    let name = if compact {
        w.saturating_sub(24).clamp(14, METRIC_NAME_WIDTH)
    } else {
        METRIC_NAME_WIDTH
    };
    let first = name + 2;
    let hdr = if compact {
        format!("{:<first$} {:>8} {:<12}", "Metric", "Now", "Trend")
    } else {
        format!(
            "{:<first$} {:>9} {:>9}  {:<12}  {}",
            "Metric", "Now", "Detail", "Trend", "Scale"
        )
    };
    flat.push((
        None,
        Line::from(Span::styled(
            truncate_to_width(&hdr, w, theme.ellipsis()),
            theme.muted(),
        )),
    ));

    let mut current_quadrant = "";
    let mut selected_flat_idx = 0usize;
    for (idx, row) in rows.iter().enumerate() {
        if row.quadrant != current_quadrant {
            current_quadrant = row.quadrant;
            flat.push((
                None,
                Line::from(Span::styled(
                    truncate_to_width(current_quadrant, w, theme.ellipsis()),
                    theme.primary(),
                )),
            ));
        }
        let is_sel = idx == app.health.selected_metric;
        if is_sel {
            selected_flat_idx = flat.len();
        }
        let cursor = if is_sel { theme.cursor_glyph() } else { " " };
        let spark = render_sparkline(&row.buckets, row.min_val, row.max_val, style);
        let text = if compact {
            format!(
                "{cursor} {:<name$} {:>8} {}",
                truncate_to_width(&row.name, name, theme.ellipsis()),
                row.now_label,
                spark
            )
        } else {
            format!(
                "{cursor} {:<name$} {:>9} {:>9}  {}  {}",
                truncate_to_width(&row.name, name, theme.ellipsis()),
                row.now_label,
                row.p95_label,
                spark,
                row.scale_label
            )
        };
        let row_style = if is_sel {
            theme.selected()
        } else if row.policy_denied {
            theme.muted()
        } else {
            theme.body()
        };
        flat.push((
            Some(idx),
            Line::from(Span::styled(
                pad_to_width(&text, w, theme.ellipsis()),
                row_style,
            )),
        ));
    }

    let total_samples: usize = rows
        .first()
        .map_or(0, |r| r.buckets.iter().filter(|b| b.is_some()).count());
    let total_gaps: usize = rows
        .first()
        .map_or(0, |r| r.buckets.iter().filter(|b| b.is_none()).count());
    let sample_footer = if !app.connection.connected {
        "Offline - showing last received metrics snapshot".to_string()
    } else if app.health.summary.is_none() {
        "Waiting for daemon metrics.summary...".to_string()
    } else {
        format!(
            "Samples: {total_samples} populated, {} {} {}",
            counted(total_gaps, "gap", "gaps"),
            theme.sep(),
            counted(
                app.health.flaky.iter().filter(|f| f.quarantined).count(),
                "quarantined flaky test",
                "quarantined flaky tests"
            )
        )
    };
    flat.push((None, Line::default()));
    flat.push((
        None,
        Line::from(Span::styled(
            truncate_to_width(&sample_footer, w, theme.ellipsis()),
            theme.muted(),
        )),
    ));

    let (start, end) = compute_cursor_span(flat.len(), selected_flat_idx, h);
    let visible: Vec<Line<'static>> = flat
        .into_iter()
        .skip(start)
        .take(end.saturating_sub(start))
        .map(|(_, l)| l)
        .collect();
    frame.render_widget(Paragraph::new(visible).block(block), area);
}

fn render_health_inspector(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &TuiApp,
    row: Option<&HealthMetricRow>,
    style: SparklineStyle,
    theme: &TuiTheme,
) {
    let title = row.map_or_else(
        || " Bucket inspection ".to_string(),
        |r| format!(" Inspect {} {} ", r.quadrant, r.name),
    );
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(false))
        .style(theme.surface());
    let inner = block.inner(area);
    let w = usize::from(inner.width).max(1);
    let Some(metric) = row else {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "No metric selected.",
                theme.muted(),
            )))
            .block(block),
            area,
        );
        return;
    };

    let present = metric.buckets.iter().filter(|b| b.is_some()).count();
    let gaps = metric.buckets.len().saturating_sub(present);
    let spark = render_sparkline(&metric.buckets, metric.min_val, metric.max_val, style);
    let mut lines = vec![Line::from(Span::styled(
        truncate_to_width(
            &format!(
                "{} ({})  now: {}  detail: {}  scale: {}",
                metric.name, metric.unit, metric.now_label, metric.p95_label, metric.scale_label
            ),
            w,
            theme.ellipsis(),
        ),
        theme.primary(),
    ))];
    if let Some(parts) = &metric.parts {
        lines.push(Line::from(Span::styled(
            truncate_to_width(parts, w, theme.ellipsis()),
            theme.body(),
        )));
    }
    lines.push(Line::from(Span::styled(
        truncate_to_width(
            &format!(
                "Sparkline: {spark}  ({}, {})",
                counted(present, "sample", "samples"),
                counted(gaps, "gap", "gaps")
            ),
            w,
            theme.ellipsis(),
        ),
        theme.body(),
    )));

    if metric.policy_denied {
        lines.push(Line::from(Span::styled(
            truncate_to_width(
                "This metric quadrant is hidden by organization policy.",
                w,
                theme.ellipsis(),
            ),
            theme.tone(Tone::Warning),
        )));
    } else {
        for (chunk_idx, chunk) in metric.buckets.chunks(INSPECT_BUCKETS_PER_LINE).enumerate() {
            let base = chunk_idx * INSPECT_BUCKETS_PER_LINE + 1;
            let cells: Vec<String> = chunk
                .iter()
                .enumerate()
                .map(|(i, val)| match val {
                    Some(v) => format!("b{:02}={v:.1}", base + i),
                    None => format!("b{:02}=gap", base + i),
                })
                .collect();
            lines.push(Line::from(Span::styled(
                truncate_to_width(&cells.join("  "), w, theme.ellipsis()),
                theme.muted(),
            )));
        }
    }

    if !app.health.flaky.is_empty() {
        lines.push(Line::from(Span::styled(
            truncate_to_width(
                &format!("Flaky tests tracked: {}", app.health.flaky.len()),
                w,
                theme.ellipsis(),
            ),
            theme.tone(Tone::Info),
        )));
    }

    frame.render_widget(Paragraph::new(lines).block(block), area);
}

/// Renders the Knowledge view (`Sources`, `Search`, and `Learning Proposals`).
pub(crate) fn render_knowledge(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, theme: &TuiTheme) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Length(1),
            Constraint::Min(7),
            Constraint::Length(1),
        ])
        .split(area);
    let Some(&header_area) = chunks.first() else {
        return;
    };
    let Some(&tab_area) = chunks.get(1) else {
        return;
    };
    let Some(&body_area) = chunks.get(2) else {
        return;
    };
    let Some(&status_area) = chunks.get(3) else {
        return;
    };

    render_cockpit_header(frame, header_area, app, theme);

    let tab_span = |label: &str, active: bool| -> Span<'static> {
        let txt = format!(" {label}  ");
        if active {
            Span::styled(txt, theme.selected())
        } else {
            Span::styled(txt, theme.muted())
        }
    };
    let tabs = Line::from(vec![
        tab_span(
            &format!("Sources ({})", app.knowledge.sources.len()),
            app.knowledge.tab == KnowledgeTab::Sources,
        ),
        tab_span(
            &format!("Search ({})", app.knowledge.hits.len()),
            app.knowledge.tab == KnowledgeTab::Search,
        ),
        tab_span(
            &format!("Proposals ({})", app.knowledge.proposals.len()),
            app.knowledge.tab == KnowledgeTab::Proposals,
        ),
    ]);
    frame.render_widget(Paragraph::new(tabs).style(theme.subtle()), tab_area);

    match app.knowledge.tab {
        KnowledgeTab::Sources => render_knowledge_sources(frame, body_area, app, theme),
        KnowledgeTab::Search => render_knowledge_search(frame, body_area, app, theme),
        KnowledgeTab::Proposals => render_knowledge_proposals(frame, body_area, app, theme),
    }

    let mode = if app.knowledge.searching {
        "SEARCH"
    } else {
        "NORMAL"
    };
    let hints = if app.knowledge.searching {
        "Enter search | Esc cancel | Ctrl+U clear"
    } else {
        match app.knowledge.tab {
            KnowledgeTab::Sources => "Tab sub-tab | j/k move | s sync | / search | ? keys",
            KnowledgeTab::Search => "Tab sub-tab | / edit query | j/k move | ? keys",
            KnowledgeTab::Proposals => "Tab sub-tab | j/k move | x dismiss | r refresh | ? keys",
        }
    };
    render_status_bar(frame, status_area, mode, "Knowledge", hints, theme);
}

fn render_knowledge_sources(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, theme: &TuiTheme) {
    let block = Block::default()
        .title(" Knowledge Sources ")
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(true))
        .style(theme.surface());
    let inner = block.inner(area);
    let w = usize::from(inner.width).max(1);
    let h = usize::from(inner.height).max(1);

    if app.knowledge.sources.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate_to_width(
                    "No federated knowledge sources configured.",
                    w,
                    theme.ellipsis(),
                ),
                theme.muted(),
            )))
            .block(block),
            area,
        );
        return;
    }

    let sel = app
        .knowledge
        .selected_source
        .min(app.knowledge.sources.len().saturating_sub(1));
    let (start, end) = compute_cursor_span(app.knowledge.sources.len(), sel, h);
    let mut lines = Vec::new();
    for (idx, src) in app
        .knowledge
        .sources
        .iter()
        .enumerate()
        .skip(start)
        .take(end.saturating_sub(start))
    {
        let is_sel = idx == sel;
        let cursor = if is_sel { theme.cursor_glyph() } else { " " };
        let kind = match src.kind {
            KnowledgeSourceKind::Local => "local",
            KnowledgeSourceKind::Git => "git",
            KnowledgeSourceKind::Rag => "rag",
        };
        let req = if src.required { " [required]" } else { "" };
        let row = format!(
            "{cursor} {:<14} {:<5} p={:<4} {}{req}",
            truncate_to_width(&src.source_id, 14, theme.ellipsis()),
            kind,
            src.precedence,
            src.location
        );
        let style = if is_sel {
            theme.selected()
        } else {
            theme.body()
        };
        lines.push(Line::from(Span::styled(
            pad_to_width(&row, w, theme.ellipsis()),
            style,
        )));
    }
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_knowledge_search(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, theme: &TuiTheme) {
    let block = Block::default()
        .title(" Knowledge Search ")
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(true))
        .style(theme.surface());
    let inner = block.inner(area);
    let w = usize::from(inner.width).max(1);
    let h = usize::from(inner.height).max(1);

    let mut lines = Vec::new();
    let query_line = if app.knowledge.searching {
        let (before, after) = app.knowledge.query.split_at_cursor();
        format!("/ {before}|{after}")
    } else if app.knowledge.query.is_empty() {
        "Press / to search RBAC-authorized knowledge sources.".to_string()
    } else {
        format!("Query: {}  (/ edit)", app.knowledge.query.as_str())
    };
    lines.push(Line::from(Span::styled(
        truncate_to_width(&query_line, w, theme.ellipsis()),
        if app.knowledge.searching {
            theme.tone(Tone::Accent)
        } else {
            theme.muted()
        },
    )));
    lines.push(Line::default());

    if app.knowledge.hits.is_empty() {
        lines.push(Line::from(Span::styled(
            truncate_to_width("No search hits yet.", w, theme.ellipsis()),
            theme.muted(),
        )));
    } else {
        let body_h = h.saturating_sub(2).max(1);
        let sel = app
            .knowledge
            .selected_hit
            .min(app.knowledge.hits.len().saturating_sub(1));
        let (start, end) = compute_cursor_span(app.knowledge.hits.len(), sel, body_h);
        for (idx, hit) in app
            .knowledge
            .hits
            .iter()
            .enumerate()
            .skip(start)
            .take(end.saturating_sub(start))
        {
            let is_sel = idx == sel;
            let cursor = if is_sel { theme.cursor_glyph() } else { " " };
            let snippet = hit.snippet.replace('\n', " ");
            let row = format!(
                "{cursor} {}:{} (score {}) - {snippet}",
                hit.source_id, hit.path, hit.score
            );
            lines.push(Line::from(Span::styled(
                pad_to_width(&row, w, theme.ellipsis()),
                if is_sel {
                    theme.selected()
                } else {
                    theme.body()
                },
            )));
        }
    }
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_knowledge_proposals(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, theme: &TuiTheme) {
    let block = Block::default()
        .title(" Learning Proposals ")
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(true))
        .style(theme.surface());
    let inner = block.inner(area);
    let w = usize::from(inner.width).max(1);
    let h = usize::from(inner.height).max(1);

    if app.knowledge.proposals.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate_to_width("No learning proposals recorded.", w, theme.ellipsis()),
                theme.muted(),
            )))
            .block(block),
            area,
        );
        return;
    }

    let sel = app
        .knowledge
        .selected_proposal
        .min(app.knowledge.proposals.len().saturating_sub(1));
    let (start, end) = compute_cursor_span(app.knowledge.proposals.len(), sel, h);
    let mut lines = Vec::new();
    for (idx, prop) in app
        .knowledge
        .proposals
        .iter()
        .enumerate()
        .skip(start)
        .take(end.saturating_sub(start))
    {
        let is_sel = idx == sel;
        let cursor = if is_sel { theme.cursor_glyph() } else { " " };
        let mark = prop.status.mark();
        let judge_flag = if prop.requires_human_judge_review {
            " [judge-review]"
        } else {
            ""
        };
        let row = format!(
            " {}  {} -> {}:{}{judge_flag}",
            prop.status.word(),
            prop.title,
            prop.target_source_id,
            prop.target_path
        );
        let before = format!("{cursor} ");
        let sign = theme.glyph(mark);
        let room = w.saturating_sub(display_width(&before) + display_width(sign));
        let style = if is_sel {
            theme.selected()
        } else if prop.requires_human_judge_review {
            theme.tone(Tone::Warning)
        } else {
            theme.body()
        };
        lines.push(Line::from(vec![
            Span::styled(before, style),
            Span::styled(sign, style.patch(theme.sign(mark))),
            Span::styled(pad_to_width(&row, room, theme.ellipsis()), style),
        ]));
    }
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

/// Renders the installed Packs view with split detail pane at `>= 80` cols.
pub(crate) fn render_packs(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, theme: &TuiTheme) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(8),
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

    if body_area.width >= SECONDARY_SPLIT_MIN_COLS {
        let split = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(48), Constraint::Percentage(52)])
            .split(body_area);
        if let Some(&left) = split.first() {
            render_packs_list(frame, left, app, theme);
        }
        if let Some(&right) = split.get(1) {
            render_pack_detail(frame, right, app, theme);
        }
    } else {
        render_packs_list(frame, body_area, app, theme);
    }

    render_status_bar(
        frame,
        status_area,
        "NORMAL",
        "Packs",
        "j/k move | r refresh | 1-8 views | : palette | ? keys",
        theme,
    );
}

fn render_packs_list(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, theme: &TuiTheme) {
    let block = Block::default()
        .title(format!(" Packs ({}) ", app.packs.len()))
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(true))
        .style(theme.surface());
    let inner = block.inner(area);
    let w = usize::from(inner.width).max(1);
    let h = usize::from(inner.height).max(1);

    if app.packs.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate_to_width("No workflow packs installed.", w, theme.ellipsis()),
                theme.muted(),
            )))
            .block(block),
            area,
        );
        return;
    }

    let sel = app.selected_pack.min(app.packs.len().saturating_sub(1));
    let (start, end) = compute_cursor_span(app.packs.len(), sel, h);
    let mut lines = Vec::new();
    for (idx, pack) in app
        .packs
        .iter()
        .enumerate()
        .skip(start)
        .take(end.saturating_sub(start))
    {
        let is_sel = idx == sel;
        let cursor = if is_sel { theme.cursor_glyph() } else { " " };
        let scope_tag = if app
            .global_pack_keys
            .contains(&(pack.publisher.clone(), pack.name.clone()))
        {
            " [global]"
        } else {
            ""
        };
        let row = format!(
            "{cursor} {}/{}  {}  ({}){scope_tag}",
            pack.publisher, pack.name, pack.version, pack.source
        );
        lines.push(Line::from(Span::styled(
            pad_to_width(&row, w, theme.ellipsis()),
            if is_sel {
                theme.selected()
            } else {
                theme.body()
            },
        )));
    }
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_pack_detail(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, theme: &TuiTheme) {
    let block = Block::default()
        .title(" Pack Detail ")
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(false))
        .style(theme.surface());
    let inner = block.inner(area);
    let w = usize::from(inner.width).max(1);

    let Some(pack) = app.packs.get(app.selected_pack) else {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "Select a pack to inspect.",
                theme.muted(),
            )))
            .block(block),
            area,
        );
        return;
    };

    let mut lines = vec![
        Line::from(Span::styled(
            truncate_to_width(
                &format!("{}/{} {}", pack.publisher, pack.name, pack.version),
                w,
                theme.ellipsis(),
            ),
            theme.primary(),
        )),
        Line::from(Span::styled(
            truncate_to_width(
                &format!(
                    "Source: {}  License: {}",
                    pack.source, pack.manifest.license
                ),
                w,
                theme.ellipsis(),
            ),
            theme.muted(),
        )),
        Line::default(),
    ];
    for chunk in hard_wrap_tokens(&pack.manifest.description, w) {
        lines.push(Line::from(Span::styled(chunk, theme.body())));
    }
    lines.push(Line::default());
    let contents = &pack.manifest.contents;
    lines.push(Line::from(Span::styled(
        truncate_to_width(
            &format!(
                "Contents: {}, {}, {}, {}",
                counted(contents.workflows.len(), "workflow", "workflows"),
                counted(contents.prompts.len(), "prompt", "prompts"),
                counted(contents.skills.len(), "skill", "skills"),
                counted(contents.docs.len(), "doc", "docs"),
            ),
            w,
            theme.ellipsis(),
        ),
        theme.tone(Tone::Info),
    )));
    for wf in &pack.manifest.contents.workflows {
        lines.push(Line::from(Span::styled(
            truncate_to_width(&format!("  workflow: {wf}"), w, theme.ellipsis()),
            theme.body(),
        )));
    }
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

/// Renders the Providers screen: whether each starts, its models and the agent profiles it plays.
pub(crate) fn render_providers(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &mut TuiApp,
    theme: &TuiTheme,
) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(8),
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

    let ids = app.provider_ids();
    if body_area.width >= SECONDARY_SPLIT_MIN_COLS {
        let split = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(45), Constraint::Percentage(55)])
            .split(body_area);
        if let Some(&left) = split.first() {
            render_providers_list(frame, left, app, &ids, theme);
        }
        if let Some(&right) = split.get(1) {
            render_provider_detail(frame, right, app, &ids, theme);
        }
    } else {
        let list_h = PROVIDERS_STACKED_LIST_ROWS.min(body_area.height.saturating_sub(4).max(3));
        let split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(list_h), Constraint::Min(4)])
            .split(body_area);
        if let Some(&top) = split.first() {
            render_providers_list(frame, top, app, &ids, theme);
        }
        if let Some(&bottom) = split.get(1) {
            render_provider_detail(frame, bottom, app, &ids, theme);
        }
    }

    render_status_bar(
        frame,
        status_area,
        "NORMAL",
        "Providers",
        "j/k provider | J/K scroll | r look for changes | p probe | T test turn | : palette | ? keys",
        theme,
    );
}

fn render_providers_list(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &TuiApp,
    ids: &[String],
    theme: &TuiTheme,
) {
    let block = Block::default()
        .title(format!(" Providers ({}) ", ids.len()))
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(true))
        .style(theme.surface());
    let body_inner = block.inner(area);
    let w = usize::from(body_inner.width).max(1);
    let h = usize::from(body_inner.height).max(1);

    let mut lines = Vec::new();
    if ids.is_empty() {
        lines.push(Line::from(Span::styled(
            truncate_to_width("No providers reported by daemon.", w, theme.ellipsis()),
            theme.muted(),
        )));
    } else {
        let sel = app.selected_provider.min(ids.len().saturating_sub(1));
        let (start, end) = compute_cursor_span(ids.len(), sel, h);
        for (idx, id) in ids
            .iter()
            .enumerate()
            .skip(start)
            .take(end.saturating_sub(start))
        {
            let is_sel = idx == sel;
            let cursor = if is_sel { theme.cursor_glyph() } else { " " };
            let status: Option<&ProviderStatusView> = app.providers.iter().find(|p| &p.id == id);
            let starts = status.is_some_and(|provider| provider.issues.is_empty());
            // What it offers says that it can be used.
            let offers = models_of(app, id).filter(|_| starts);
            let says = match offers.map(|list| (list.models.len(), list.out_of_quota_at)) {
                Some((_, Some(_))) => "out of quota".to_owned(),
                Some((0, None)) => "no list of models".to_owned(),
                Some((count, None)) => counted(count, "model", "models"),
                None => status.map_or("catalog", words_of_provider).to_owned(),
            };
            let row = format!(
                "{cursor} {:<11} {says}",
                truncate_to_width(id, 11, theme.ellipsis()),
            );
            let style = if is_sel {
                theme.selected()
            } else if starts {
                theme.tone(Tone::Success)
            } else if status.is_some() {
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
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

/// Paints the provider's last probe as the daemon answered it: the CLI, what the machine imposes,
/// the plan part by part, the proof step by step and the verdict.
fn provider_probe_lines(
    probe: Option<&ProviderProbe>,
    inner_w: usize,
    theme: &TuiTheme,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut push = |text: &str, style| {
        for chunk in hard_wrap_tokens(text, inner_w) {
            lines.push(Line::from(Span::styled(chunk, style)));
        }
    };
    match probe {
        None => push(
            "p probes how this provider would launch on the daemon's machine; no turn is sent.",
            theme.muted(),
        ),
        Some(ProviderProbe::Running) => {
            push("Probing: the CLI starts inside the sandbox.", theme.muted())
        }
        Some(ProviderProbe::Failed(fix)) => {
            push(&format!("Probe failed: {fix}"), theme.tone(Tone::Danger))
        }
        Some(ProviderProbe::Answered(result)) => {
            for (text, style) in probe_result_rows(result, theme) {
                push(&text, style);
            }
        }
    }
    lines
}

/// The rows of one probe result, each with the style it is painted in.
fn probe_result_rows(
    result: &ProviderProbeResult,
    theme: &TuiTheme,
) -> Vec<(String, ratatui::style::Style)> {
    result
        .rows()
        .into_iter()
        .map(|row| {
            let style = match row.tone {
                ProbeRowTone::Heading => theme.primary(),
                ProbeRowTone::Body => theme.body(),
                ProbeRowTone::Warning => theme.tone(Tone::Warning),
                ProbeRowTone::Problem => theme.tone(Tone::Danger),
                ProbeRowTone::Muted => theme.muted(),
                ProbeRowTone::Ready => theme.tone(Tone::Success),
            };
            let text = row.text(|state| theme.glyph(state.mark()));
            (text, style)
        })
        .collect()
}

fn render_provider_detail(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &mut TuiApp,
    ids: &[String],
    theme: &TuiTheme,
) {
    let inner_w = usize::from(area.width.saturating_sub(2)).max(1);
    let inner_h = usize::from(area.height.saturating_sub(2)).max(1);
    let selected_id = if ids.is_empty() {
        None
    } else {
        ids.get(app.selected_provider.min(ids.len() - 1))
    };

    let mut lines: Vec<Line<'static>> = Vec::new();
    let Some(id) = selected_id else {
        let block = Block::default()
            .title(" Provider ")
            .borders(Borders::ALL)
            .border_set(theme.border_set())
            .border_style(theme.border(false))
            .style(theme.surface());
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate_to_width("Select a provider to inspect.", inner_w, theme.ellipsis()),
                theme.muted(),
            )))
            .block(block),
            area,
        );
        return;
    };

    let status = app.providers.iter().find(|p| &p.id == id);

    if let Some(p) = status {
        let ipc = if p.loopback_ipc { "loopback" } else { "egress" };
        lines.push(Line::from(Span::styled(
            truncate_to_width(
                &format!(
                    "{} [{}] binary: {} ({ipc})",
                    p.id,
                    words_of_provider(p),
                    p.binary
                ),
                inner_w,
                theme.ellipsis(),
            ),
            theme.primary(),
        )));
        let hosts = if p.hosts.is_empty() {
            "none".to_string()
        } else {
            p.hosts.join(", ")
        };
        for chunk in hard_wrap_tokens(&format!("Hosts: {hosts}"), inner_w) {
            lines.push(Line::from(Span::styled(chunk, theme.muted())));
        }
        if let Some(ref gw) = p.gateway {
            use yunta_domain::config::GatewayAccess;
            use yunta_protocol::views::GatewayStatusState;

            let access = match gw.access {
                GatewayAccess::Public => "public",
                GatewayAccess::Private => "private",
            };
            let origin = gw.origin.as_deref().unwrap_or(match gw.state {
                GatewayStatusState::Dynamic => "dynamic",
                GatewayStatusState::Configured => "managed",
                _ => "unavailable",
            });
            let (state_label, state_tone) = match gw.state {
                GatewayStatusState::Configured => ("configured", Tone::Success),
                GatewayStatusState::Dynamic => ("dynamic", Tone::Info),
                GatewayStatusState::Invalid => ("invalid", Tone::Danger),
                GatewayStatusState::PolicyDenied => ("policy denied", Tone::Danger),
            };
            for chunk in hard_wrap_tokens(
                &format!(
                    "Gateway: {} ({origin}, {access}) [{state_label}]",
                    if gw.builtin {
                        "yunta-server"
                    } else {
                        "declared"
                    }
                ),
                inner_w,
            ) {
                lines.push(Line::from(Span::styled(chunk, theme.tone(state_tone))));
            }
        }
        // What stops a session of the provider, in the launch value's own words.
        for issue in &p.issues {
            for chunk in hard_wrap_tokens(&format!("{} ({})", issue.message, issue.code), inner_w) {
                lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Danger))));
            }
            for chunk in hard_wrap_tokens(&format!("fix: {}", issue.fix), inner_w) {
                lines.push(Line::from(Span::styled(chunk, theme.muted())));
            }
        }
    } else {
        lines.push(Line::from(Span::styled(
            truncate_to_width(id, inner_w, theme.ellipsis()),
            theme.primary(),
        )));
    }

    lines.extend(provider_plan_lines(app, id, inner_w, theme));
    lines.push(Line::default());
    lines.extend(provider_probe_lines(
        app.provider_probes.get(id),
        inner_w,
        theme,
    ));
    lines.push(Line::default());

    lines.extend(provider_model_lines(app, id, inner_w, theme));
    lines.extend(provider_price_lines(app, id, inner_w, theme));
    if let Some(agent_profiles) = status.map(|status| &status.agent_profile_models) {
        lines.extend(provider_agent_profile_lines(agent_profiles, inner_w, theme));
    }

    let total = lines.len();
    let max_scroll = total.saturating_sub(inner_h);
    app.providers_detail_scroll = app.providers_detail_scroll.min(max_scroll);
    let title = if total > inner_h {
        let first_row = app.providers_detail_scroll + 1;
        let last_row = (app.providers_detail_scroll + inner_h).min(total);
        format!(" Provider ({first_row}-{last_row}/{total}) ")
    } else {
        " Provider ".to_string()
    };
    let block = Block::default()
        .title(truncate_to_width(
            &title,
            usize::from(area.width.saturating_sub(2)),
            theme.ellipsis(),
        ))
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(false))
        .style(theme.surface());
    let visible: Vec<Line<'static>> = lines
        .into_iter()
        .skip(app.providers_detail_scroll)
        .take(inner_h)
        .collect();
    frame.render_widget(Paragraph::new(visible).block(block), area);
}

/// What `provider` offers, when its list came.
fn models_of<'a>(app: &'a TuiApp, provider: &str) -> Option<&'a ProviderModelsView> {
    let mut lists = app.model_lists.providers().iter();
    lists.find(|list| list.provider.as_str() == provider)
}

/// What a provider runs by default, when that was asked and its models by family.
fn provider_model_lines(
    app: &TuiApp,
    provider: &str,
    width: usize,
    theme: &TuiTheme,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut push = |text: &str, style| {
        for chunk in wrapped(&theme.words(text), width) {
            lines.push(Line::styled(chunk, style));
        }
    };
    let checking = app.model_lists.is_checking();
    let Some(list) = models_of(app, provider) else {
        match &app.model_lists_error {
            Some(error) => push(
                &format!("Can't read its models: {error}"),
                theme.tone(Tone::Warning),
            ),
            None if checking => push("Asking for its models…", theme.muted()),
            None => push("No list of its models.", theme.muted()),
        }
        return lines;
    };
    push(&list.provider_name, theme.primary());
    push(&default_model_words(list), theme.body());
    let from = match list.source {
        ModelListSource::Observed => ", from the sessions that ran",
        ModelListSource::Live | ModelListSource::Unavailable => "",
    };
    let checked = match list.checked_at {
        _ if checking => "Checking…".to_owned(),
        Some(at) => format!("Checked {}{from}", time_ago(at, app.now)),
        None => "Not checked yet".to_owned(),
    };
    push(
        &format!("{checked} · r looks for new models"),
        theme.muted(),
    );
    if let Some(at) = list.out_of_quota_at {
        let words = format!("Ran out of quota {}", time_ago(at, app.now));
        push(&words, theme.tone(Tone::Warning));
    }
    if let Some(note) = &list.note {
        push(note, theme.tone(Tone::Warning));
    } else if list.models.is_empty() {
        push("No list of its models.", theme.muted());
    }
    if let Some(error) = &app.model_lists_error {
        push(
            &format!("Can't look for new ones: {error}"),
            theme.tone(Tone::Warning),
        );
    }
    if list.models.is_empty() {
        return lines;
    }

    lines.push(Line::default());
    let families = by_family(&list.models);
    let names = families
        .iter()
        .map(|(family, _)| display_width(&family.name));
    // Two cells apart a family and its versions read as columns.
    let column = (names.max().unwrap_or(0) + 2).min(width / 2);
    for (family, versions) in families {
        let versions = versions.into_iter().map(|model| {
            // A model whose name has no version is its family.
            let version = model.version.as_ref();
            let version = version.map_or_else(|| "one version".to_owned(), ToString::to_string);
            if list.refused.contains(&model.id) {
                format!("{version} (not allowed)")
            } else {
                version
            }
        });
        let versions = versions.collect::<Vec<_>>().join(", ");
        for (at, row) in wrapped(&versions, width - column).into_iter().enumerate() {
            let name = if at == 0 { family.name.as_str() } else { "" };
            lines.push(Line::from(vec![
                Span::styled(
                    pad_to_width(name, column, theme.ellipsis()),
                    theme.primary(),
                ),
                Span::styled(row, theme.body()),
            ]));
        }
    }
    lines
}

/// Who the turns of `provider` are billed to, and what is left of each window of the plan.
fn provider_plan_lines(
    app: &TuiApp,
    provider: &str,
    width: usize,
    theme: &TuiTheme,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let quotas = app.quotas.read.iter().flat_map(|read| &read.providers);
    let quota = quotas
        .into_iter()
        .find(|it| it.provider.as_str() == provider);
    if let Some(quota) = quota {
        let billed = match quota.billing {
            Some(Billing::Plan) => Some("Signed in with a plan"),
            Some(Billing::ApiKey) => Some("Billed to your API key"),
            None => None,
        };
        lines.extend(billed.map(|says| Line::styled(says, theme.body())));
        let windows = quota.windows.iter().map(|window| {
            usage::window_of_a_plan(
                window.name.clone(),
                window.used_percent,
                window.level(),
                window.resets_at,
                app.now,
                theme,
            )
        });
        lines.extend(usage::in_columns(windows.collect(), width, theme));
        let silent = (quota.windows.is_empty() && quota.billing == Some(Billing::Plan))
            .then_some("It does not say how much is used.");
        if let Some(says) = quota.note.as_deref().or(silent) {
            let rows = wrapped(&theme.words(says), width).into_iter();
            lines.extend(rows.map(|row| Line::styled(row, theme.muted())));
        }
    }
    if let Some(error) = &app.quotas.error {
        let says = format!("Can't read what is left of the plans: {error}");
        let ink = theme.tone(Tone::Warning);
        lines.extend(
            wrapped(&says, width)
                .into_iter()
                .map(|row| Line::styled(row, ink)),
        );
    }
    if !lines.is_empty() {
        lines.insert(0, Line::default());
    }
    lines
}

/// What the models of `provider` cost, and who says so.
fn provider_price_lines(
    app: &TuiApp,
    provider: &str,
    width: usize,
    theme: &TuiTheme,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let say = |lines: &mut Vec<Line<'static>>, words: &str, ink| {
        let rows = wrapped(&theme.words(words), width);
        lines.extend(rows.into_iter().map(|row| Line::styled(row, ink)));
    };
    if let Some(error) = &app.prices.error {
        let ink = theme.tone(Tone::Warning);
        lines.push(Line::default());
        say(&mut lines, &format!("Can't read the prices: {error}"), ink);
    }
    let Some(prices) = &app.prices.read else {
        return lines;
    };
    let of_it = prices.models.iter();
    let models: Vec<_> = of_it
        .filter(|it| it.provider.as_str() == provider)
        .collect();
    if models.is_empty() {
        return lines;
    }
    lines.push(Line::default());
    lines.push(Line::from(vec![
        Span::styled("Prices", theme.primary()),
        Span::styled(" per million tokens", theme.muted()),
    ]));
    let named = |model: &ModelPriceView| {
        let source = match model.source {
            CostSource::Reported => format!("Reported by {}", model.provider_name),
            CostSource::Yours => "Your price".to_owned(),
            CostSource::Published => "Published price".to_owned(),
            CostSource::Unpriced => "No price".to_owned(),
        };
        let ink = match model.source {
            CostSource::Unpriced => theme.tone(Tone::Warning),
            CostSource::Reported | CostSource::Yours | CostSource::Published => theme.muted(),
        };
        let name = match model.over_context {
            Some(tokens) => format!("{}, over {}", model.model_name, write_tokens(tokens)),
            None => model.model_name.clone(),
        };
        vec![Cell::words(name, theme.body()), Cell::words(source, ink)]
    };
    let rates: Vec<_> = models
        .iter()
        .map(|model| model.rate.as_ref().map(rate_in_words))
        .collect();
    let columns = rate_columns(rates.iter().flatten(), width);
    let names = usage::in_columns(models.iter().map(|it| named(it)).collect(), width, theme);
    for (name, rate) in names.into_iter().zip(rates) {
        lines.push(name);
        let Some(rate) = rate else {
            continue;
        };
        let amounts = rate.into_iter().zip(columns).map(|(words, cells)| {
            let words = pad_to_width(&words, cells.max(display_width(&words)), theme.ellipsis());
            (vec![Span::styled(words, theme.muted())], false)
        });
        let room = width.saturating_sub(usage::GAP);
        for mut row in flow(amounts, usage::GAP, room).lines {
            row.spans.insert(0, Span::raw(" ".repeat(usage::GAP)));
            lines.push(row);
        }
    }
    let ink = theme.muted();
    if prices.hidden {
        say(&mut lines, PRICES_HIDDEN, ink);
    }
    if models.iter().any(|it| it.source == CostSource::Unpriced) {
        say(&mut lines, "p in your own Settings sets a price.", ink);
    }
    let from = match prices.updated_at {
        Some(at) => format!("Published prices, updated {}", time_ago(at, app.now)),
        None => "Published prices, as they come with Yunta".to_owned(),
    };
    let more = if prices.updates {
        " · r looks for newer ones"
    } else {
        ". The configuration turned updates off."
    };
    say(&mut lines, &format!("{from}{more}"), ink);
    if let Some(problem) = &prices.problem {
        let ink = theme.tone(Tone::Warning);
        say(
            &mut lines,
            &format!("The last update failed: {problem}"),
            ink,
        );
    }
    lines
}

/// What a million tokens of each kind cost, in the order a request pays them. A cache write has
/// two prices when it is dearer to keep it an hour.
fn rate_in_words(rate: &Rate) -> [String; RATES] {
    let price = |price| rate.in_words(price).unwrap_or_else(|| "none".to_owned());
    let (short, long) = (rate.cache_write, rate.cache_write_1h);
    let write = if short == long {
        price(short)
    } else {
        format!("{} or {}", price(short), price(long))
    };
    [
        format!("New input {}", price(rate.input)),
        format!("Cache read {}", price(rate.cache_read)),
        format!("Cache write {write}"),
        format!("Output {}", price(rate.output)),
    ]
}

/// The prices of a model: its new input, what it reads of the cache and writes to it, and its
/// output.
const RATES: usize = 4;

/// The cells of each price of `rates`, or none where a line of them does not fit in `width`.
fn rate_columns<'a>(
    rates: impl IntoIterator<Item = &'a [String; RATES]>,
    width: usize,
) -> [usize; RATES] {
    let mut columns = [0; RATES];
    for rate in rates {
        for (cells, words) in columns.iter_mut().zip(rate) {
            *cells = display_width(words).max(*cells);
        }
    }
    let taken = columns
        .iter()
        .map(|cells| usage::GAP + cells)
        .sum::<usize>();
    if taken > width {
        return [0; RATES];
    }
    columns
}

/// What the agent profiles of a provider say about their models, and what each is today.
fn provider_agent_profile_lines(
    agent_profiles: &BTreeMap<String, AgentProfileModelView>,
    width: usize,
    theme: &TuiTheme,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if agent_profiles.is_empty() {
        return lines;
    }
    lines.push(Line::default());
    lines.push(Line::styled("Agent profiles", theme.primary()));
    for (name, model) in agent_profiles {
        let name = crate::theme::with_agent_profile_icon(name, model.icon);
        let words = theme.words(&format!("{name}: {}", agent_profile_model_words(model)));
        for chunk in wrapped(&words, width) {
            lines.push(Line::styled(chunk, theme.body()));
        }
    }
    lines
}

/// Renders the Daemon runtime status view.
pub(crate) fn render_daemon(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, theme: &TuiTheme) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(8),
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

    let block = Block::default()
        .title(" Daemon Status ")
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(true))
        .style(theme.surface());
    let inner = block.inner(body_area);
    let w = usize::from(inner.width).max(1);

    let mut lines = Vec::new();
    if let Some(d) = &app.daemon_status {
        let pairs: Vec<(&str, String)> = vec![
            ("Version", d.version.clone()),
            ("Uptime", format!("{}s", d.uptime_secs)),
            ("Sandbox", d.sandbox_backend.clone()),
            ("Live runs", d.live_runs.to_string()),
            ("Waiting for an answer", d.waiting_runs.to_string()),
            ("Active clients", d.active_clients.to_string()),
            ("Failed deliveries", d.failed_deliveries.to_string()),
            ("Socket", d.socket_path.clone()),
            (
                "Build ID",
                d.build_id.clone().unwrap_or_else(|| "unknown".to_string()),
            ),
            (
                "Executable",
                d.exe_path.clone().unwrap_or_else(|| "unknown".to_string()),
            ),
            (
                "Stream",
                if app.connection.connected {
                    format!("connected (rev {})", app.connection.last_revision)
                } else if let Some(detail) = &app.connection.detail {
                    format!("offline ({detail})")
                } else {
                    "offline".to_string()
                },
            ),
            (
                "Maintenance",
                d.maintenance_reason
                    .clone()
                    .unwrap_or_else(|| "none (ready)".to_string()),
            ),
            (
                "Migrations",
                app.migrations.plan.as_ref().map_or_else(
                    || "press M to inspect".to_string(),
                    |plan| {
                        let count = plan.items.len();
                        let noun = if count == 1 { "item" } else { "items" };
                        format!("{count} pending {noun} (press M)")
                    },
                ),
            ),
        ];
        for (k, v) in pairs {
            lines.push(Line::from(Span::styled(
                truncate_to_width(&format!("{k:<21} {v}"), w, theme.ellipsis()),
                theme.body(),
            )));
        }
        // Each warning and the trust store's state, in the words every daemon screen uses.
        for notice in &d.notices {
            let tone = match notice.tone {
                DaemonNoticeTone::Problem => Tone::Danger,
                DaemonNoticeTone::Warning => Tone::Warning,
                DaemonNoticeTone::Note => Tone::Info,
            };
            for chunk in hard_wrap_tokens(&notice.text, w) {
                lines.push(Line::from(Span::styled(chunk, theme.tone(tone))));
            }
            if let Some(fix) = &notice.fix {
                for chunk in hard_wrap_tokens(&format!("fix: {fix}"), w) {
                    lines.push(Line::from(Span::styled(chunk, theme.muted())));
                }
            }
        }
    } else if !app.connection.connected {
        for chunk in hard_wrap_tokens("Daemon offline.", w) {
            lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Danger))));
        }
        if let Some(detail) = &app.connection.detail {
            for chunk in hard_wrap_tokens(detail, w) {
                lines.push(Line::from(Span::styled(chunk, theme.body())));
            }
        }
        for chunk in hard_wrap_tokens("Press r to retry connecting.", w) {
            lines.push(Line::from(Span::styled(chunk, theme.muted())));
        }
    } else if app.connection.resyncing {
        for chunk in hard_wrap_tokens("Reconnecting to daemon...", w) {
            lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Warning))));
        }
        if let Some(detail) = &app.connection.detail {
            for chunk in hard_wrap_tokens(detail, w) {
                lines.push(Line::from(Span::styled(chunk, theme.body())));
            }
        }
    } else {
        lines.push(Line::from(Span::styled(
            truncate_to_width("Loading daemon status...", w, theme.ellipsis()),
            theme.muted(),
        )));
    }
    frame.render_widget(Paragraph::new(lines).block(block), body_area);

    render_status_bar(
        frame,
        status_area,
        "NORMAL",
        "Daemon",
        "M migrations | r refresh | 1-8 views | : palette | ? keys",
        theme,
    );
}

/// Renders the external `$EDITOR` diagnostics and CAS conflict recovery screen.
pub(crate) fn render_editor_diagnostics(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &mut TuiApp,
    theme: &TuiTheme,
) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(8),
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

    let Some(recovery) = &app.editor_recovery else {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "No active editor recovery buffer.",
                theme.muted(),
            ))),
            body_area,
        );
        render_status_bar(frame, status_area, "NORMAL", "Editor", "q back", theme);
        return;
    };

    let block_title = if recovery.conflict_notice.is_some() {
        format!(" Conflict {} {} ", theme.sep(), recovery.label)
    } else if recovery.ready_to_save
        && recovery.diagnostics.is_empty()
        && recovery.editor_error.is_none()
    {
        format!(" Ready to save {} {} ", theme.sep(), recovery.label)
    } else {
        format!(" Diagnostics {} {} ", theme.sep(), recovery.label)
    };
    let block = Block::default()
        .title(block_title)
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.tone(Tone::Warning))
        .style(theme.surface());
    let inner = block.inner(body_area);
    let w = usize::from(inner.width).max(1);
    let h = usize::from(inner.height).max(1);

    let mut lines: Vec<Line<'static>> = Vec::new();
    if let Some(conflict) = &recovery.conflict_notice {
        for chunk in hard_wrap_tokens(conflict, w) {
            lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Danger))));
        }
        lines.push(Line::default());
        for chunk in hard_wrap_tokens(
            "Your edited buffer is preserved. Press e to reopen, r to reload latest revision, or q to discard.",
            w,
        ) {
            lines.push(Line::from(Span::styled(chunk, theme.body())));
        }
    } else if let Some(err_msg) = &recovery.editor_error {
        for chunk in hard_wrap_tokens(err_msg, w) {
            lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Danger))));
        }
        lines.push(Line::default());
        for chunk in hard_wrap_tokens(
            "Your edited buffer is preserved. Press w to retry save, e to reopen in $EDITOR, or q to discard.",
            w,
        ) {
            lines.push(Line::from(Span::styled(chunk, theme.body())));
        }
    } else if recovery.ready_to_save && recovery.diagnostics.is_empty() {
        for chunk in hard_wrap_tokens(
            "Latest revision loaded and your unsaved edits are preserved.",
            w,
        ) {
            lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Info))));
        }
        lines.push(Line::default());
        for chunk in hard_wrap_tokens(
            "Press w to save your preserved buffer now, e to review in $EDITOR, or q to discard.",
            w,
        ) {
            lines.push(Line::from(Span::styled(chunk, theme.body())));
        }
    }

    if !recovery.diagnostics.is_empty() {
        let diag_noun = if recovery.diagnostics.len() == 1 {
            "diagnostic"
        } else {
            "diagnostics"
        };
        for chunk in hard_wrap_tokens(
            &format!(
                "Check failed: {} {diag_noun} - edited buffer retained",
                recovery.diagnostics.len()
            ),
            w,
        ) {
            lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Warning))));
        }
        lines.push(Line::default());
        for diag in &recovery.diagnostics {
            for raw_line in format_diagnostic_snippet(&recovery.label, &recovery.source, diag) {
                let style = if raw_line.starts_with("error[") {
                    theme.tone(Tone::Danger)
                } else if raw_line.starts_with("help:") {
                    theme.tone(Tone::Info)
                } else {
                    theme.body()
                };
                if raw_line.starts_with("error[") || raw_line.starts_with("help:") {
                    for chunk in hard_wrap_tokens(&raw_line, w) {
                        lines.push(Line::from(Span::styled(chunk, style)));
                    }
                } else {
                    lines.push(Line::from(Span::styled(
                        truncate_to_width(&raw_line, w, theme.ellipsis()),
                        style,
                    )));
                }
            }
            lines.push(Line::default());
        }
    }

    if let Some(first_line) = recovery.first_error_line() {
        for chunk in hard_wrap_tokens(
            &format!("Press e to reopen the recovery buffer at line {first_line}."),
            w,
        ) {
            lines.push(Line::from(Span::styled(chunk, theme.muted())));
        }
    }

    if recovery.confirm_discard {
        lines.push(Line::default());
        for chunk in hard_wrap_tokens(
            "Discard unsaved edits? Press Enter to confirm discard or Esc to keep editing.",
            w,
        ) {
            lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Danger))));
        }
    }

    let max_scroll = lines.len().saturating_sub(h);
    let offset = recovery.scroll.min(max_scroll);
    let visible: Vec<Line<'static>> = lines.into_iter().skip(offset).take(h).collect();
    frame.render_widget(Paragraph::new(visible).block(block), body_area);

    let hints = if recovery.confirm_discard {
        "Enter discard edits | Esc keep buffer"
    } else if recovery.conflict_notice.is_some() {
        "e reopen editor | r reload latest | j/k scroll | q discard"
    } else if recovery.ready_to_save || recovery.editor_error.is_some() {
        "w save buffer | e reopen editor | j/k scroll | q discard"
    } else {
        "e reopen at line | j/k scroll | q discard | Ctrl+Z suspend"
    };
    let label = recovery.label.clone();
    if let Some(rec) = &mut app.editor_recovery {
        rec.scroll = offset;
    }
    render_status_bar(frame, status_area, "EDITOR", &label, hints, theme);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparkline_renders_braille_block_and_ascii_from_single_bucket_array_with_gaps() {
        let buckets: Vec<Option<f64>> = vec![
            Some(0.0),
            Some(10.0),
            None,
            None,
            Some(5.0),
            Some(10.0),
            Some(2.0),
            None,
        ];
        let braille = render_sparkline(&buckets, 0.0, 10.0, SparklineStyle::Braille);
        let block = render_sparkline(&buckets, 0.0, 10.0, SparklineStyle::Block);
        let ascii = render_sparkline(&buckets, 0.0, 10.0, SparklineStyle::Ascii);

        assert_eq!(braille.chars().count(), 4);
        assert_eq!(block.chars().count(), 4);
        assert_eq!(ascii.chars().count(), 4);

        // Missing bucket pair renders as space gap across all styles (never disguised as zero).
        assert_eq!(braille.chars().nth(1), Some(' '));
        assert_eq!(block.chars().nth(1), Some(' '));
        assert_eq!(ascii.chars().nth(1), Some(' '));

        // ASCII fallback is strictly 7-bit ASCII.
        assert!(ascii.is_ascii(), "ascii sparkline must be ASCII: {ascii:?}");
        // Braille characters live strictly in U+2800..=U+28FF (or space for gaps).
        assert!(
            braille
                .chars()
                .all(|c| c == ' ' || ('\u{2800}'..='\u{28FF}').contains(&c)),
            "braille sparkline invalid chars: {braille:?}"
        );
    }
}
