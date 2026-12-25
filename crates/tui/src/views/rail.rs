//! The route of a run as a person follows it: its stops in one line, before the start and for as
//! long as the run lives.

use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use surco_tokens::Tone;
use yunta_domain::outline::current_stop;
use yunta_protocol::views::{RouteStop, RouteStopKind, RouteStopMark};

use crate::geometry::{display_width, truncate_to_width};
use crate::theme::TuiTheme;

/// Paints `stops` in rows of `width` cells.
pub(crate) fn rail_lines(
    stops: &[RouteStop],
    width: usize,
    theme: &TuiTheme,
) -> Vec<Line<'static>> {
    lay_out(stops, width, theme).0
}

/// Where a stop is painted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Placed {
    pub(crate) row: usize,
    pub(crate) column: usize,
    pub(crate) cells: usize,
}

/// Paints the `rows` rows of `stops` that hold where the run is now, with the place of each stop
/// that shows, by its order.
pub(crate) fn rail_around_now(
    stops: &[RouteStop],
    width: usize,
    rows: usize,
    theme: &TuiTheme,
) -> (Vec<Line<'static>>, Vec<(usize, Placed)>) {
    let (lines, places) = lay_out(stops, width, theme);
    let now = current_stop(stops).and_then(|at| places.get(at));
    let top = (now.map_or(0, |place| place.row) + 1).saturating_sub(rows);
    let shown = places.into_iter().enumerate().filter_map(|(at, place)| {
        let row = place.row.checked_sub(top).filter(|row| *row < rows)?;
        Some((at, Placed { row, ..place }))
    });
    let shown = shown.collect();
    (lines.into_iter().skip(top).take(rows).collect(), shown)
}

/// The rows of `stops`, and the place of each. A row breaks between two stops, and the link
/// to the next one stays at its end.
fn lay_out(
    stops: &[RouteStop],
    width: usize,
    theme: &TuiTheme,
) -> (Vec<Line<'static>>, Vec<Placed>) {
    let link = theme.route_link();
    let link_cells = display_width(link) + 1;
    let mut lines = Vec::new();
    let mut places = Vec::new();
    let mut row: Vec<Span<'static>> = Vec::new();
    let mut used = 0;
    for (at, stop) in stops.iter().enumerate() {
        let last = at + 1 == stops.len();
        let tail = if last { 0 } else { link_cells };
        let label = truncate_to_width(
            &stop_words(stop, theme),
            width.saturating_sub(tail),
            theme.ellipsis(),
        );
        let cells = display_width(&label);
        let gap = usize::from(!row.is_empty());
        if gap == 1 && used + gap + cells + tail > width {
            lines.push(Line::from(std::mem::take(&mut row)));
            used = 0;
        } else if gap == 1 {
            row.push(Span::raw(" "));
            used += 1;
        }
        places.push(Placed {
            row: lines.len(),
            column: used,
            cells,
        });
        let mut style = theme.tone(stop_tone(stop.mark));
        if is_now(stop.mark) {
            style = style.add_modifier(Modifier::BOLD);
        }
        row.push(Span::styled(label, style));
        used += cells;
        if !last {
            row.push(Span::styled(format!(" {link}"), theme.muted()));
            used += link_cells;
        }
    }
    if !row.is_empty() {
        lines.push(Line::from(row));
    }
    (lines, places)
}

/// Whether the run is at the stop with this mark, or stands there.
const fn is_now(mark: RouteStopMark) -> bool {
    matches!(
        mark,
        RouteStopMark::Running
            | RouteStopMark::Waiting
            | RouteStopMark::Failed
            | RouteStopMark::Stopped
    )
}

/// The words of `stop`, with the sign that tells its mark apart without color.
fn stop_words(stop: &RouteStop, theme: &TuiTheme) -> String {
    let label = theme.words(&stop.label);
    if stop.kind == RouteStopKind::Undecided {
        return format!("( {label} )");
    }
    let sign = match stop.mark {
        RouteStopMark::Ahead => return label,
        RouteStopMark::Asks | RouteStopMark::Waiting => theme.node_glyph("waiting"),
        RouteStopMark::Answered | RouteStopMark::Done => theme.node_glyph("done"),
        RouteStopMark::Running => theme.node_glyph("running"),
        RouteStopMark::Failed => theme.node_glyph("failed"),
        RouteStopMark::Stopped => theme.node_glyph("stopped"),
    };
    format!("{sign} {label}")
}

const fn stop_tone(mark: RouteStopMark) -> Tone {
    match mark {
        RouteStopMark::Ahead | RouteStopMark::Stopped => Tone::Muted,
        RouteStopMark::Asks => Tone::Strong,
        RouteStopMark::Answered | RouteStopMark::Running => Tone::Accent,
        RouteStopMark::Waiting => Tone::Warning,
        RouteStopMark::Done => Tone::Success,
        RouteStopMark::Failed => Tone::Danger,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stop(kind: RouteStopKind, label: &str, mark: RouteStopMark) -> RouteStop {
        RouteStop {
            kind,
            label: label.to_string(),
            mark,
            runners: Vec::new(),
            node: None,
        }
    }

    fn painted(stops: &[RouteStop], width: usize, theme: &TuiTheme) -> Vec<String> {
        let lines = rail_lines(stops, width, theme);
        lines.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn a_route_wraps_between_stops_and_every_mark_reads_without_color() {
        use RouteStopKind::{Agent, Command, Gate, PullRequest, Undecided};
        let route = [
            stop(Agent, "sort", RouteStopMark::Done),
            stop(Gate, "depth: Quick", RouteStopMark::Answered),
            stop(Undecided, "steps depend on depth", RouteStopMark::Ahead),
            stop(Agent, "fix", RouteStopMark::Running),
            stop(Command, "tests", RouteStopMark::Failed),
            stop(Gate, "ship", RouteStopMark::Asks),
            stop(PullRequest, "pr", RouteStopMark::Ahead),
        ];
        assert_eq!(
            painted(&route, 34, &TuiTheme::plain_unicode()),
            [
                "✓ sort ── ✓ depth: Quick ──",
                "( steps depend on depth ) ──",
                "● fix ── ✕ tests ── ◆ ship ── pr",
            ]
        );
        assert_eq!(
            painted(&route, 200, &TuiTheme::plain_ascii()),
            ["+ sort -- + depth: Quick -- ( steps depend on depth ) -- * fix -- x tests -- ? ship -- pr"]
        );
        assert_eq!(painted(&[], 34, &TuiTheme::plain_unicode()), [""; 0]);
    }

    #[test]
    fn a_route_longer_than_its_room_shows_where_the_run_is() {
        let route = |now: usize| {
            let stops = (0..6).map(|at| {
                let mark = match at.cmp(&now) {
                    std::cmp::Ordering::Less => RouteStopMark::Done,
                    std::cmp::Ordering::Equal => RouteStopMark::Running,
                    std::cmp::Ordering::Greater => RouteStopMark::Ahead,
                };
                stop(RouteStopKind::Command, &format!("s{at}"), mark)
            });
            stops.collect::<Vec<_>>()
        };
        let shown = |now| {
            let (lines, _) = rail_around_now(&route(now), 18, 1, &TuiTheme::plain_unicode());
            lines.iter().map(ToString::to_string).collect::<String>()
        };
        assert_eq!(shown(0), "● s0 ── s1 ──");
        assert_eq!(shown(5), "✓ s4 ── ● s5");
    }
}
