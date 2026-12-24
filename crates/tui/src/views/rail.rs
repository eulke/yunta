//! The route of a run as a person follows it: its stops in one line, before the start and for as
//! long as the run lives.

use ratatui::text::{Line, Span};
use surco_tokens::Tone;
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

/// Paints the `rows` rows of `stops` that hold where the run is now.
pub(crate) fn rail_around_now(
    stops: &[RouteStop],
    width: usize,
    rows: usize,
    theme: &TuiTheme,
) -> Vec<Line<'static>> {
    let (lines, line_of) = lay_out(stops, width, theme);
    let is = |marks: &[RouteStopMark]| {
        let mut at = stops.iter().enumerate();
        at.rfind(|(_, stop)| marks.contains(&stop.mark))
    };
    let now = is(&[RouteStopMark::Waiting])
        .or_else(|| is(&[RouteStopMark::Running, RouteStopMark::Failed]))
        .or_else(|| is(&[RouteStopMark::Done]))
        .and_then(|(at, _)| line_of.get(at).copied());
    let top = (now.unwrap_or(0) + 1).saturating_sub(rows);
    lines.into_iter().skip(top).take(rows).collect()
}

/// The rows of `stops`, and the row each stop is in. A row breaks between two stops, and the link
/// to the next one stays at its end.
fn lay_out(
    stops: &[RouteStop],
    width: usize,
    theme: &TuiTheme,
) -> (Vec<Line<'static>>, Vec<usize>) {
    let link = theme.route_link();
    let link_cells = display_width(link) + 1;
    let mut lines = Vec::new();
    let mut line_of = Vec::new();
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
        line_of.push(lines.len());
        row.push(Span::styled(label, theme.tone(stop_tone(stop.mark))));
        used += cells;
        if !last {
            row.push(Span::styled(format!(" {link}"), theme.muted()));
            used += link_cells;
        }
    }
    if !row.is_empty() {
        lines.push(Line::from(row));
    }
    (lines, line_of)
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
    };
    format!("{sign} {label}")
}

const fn stop_tone(mark: RouteStopMark) -> Tone {
    match mark {
        RouteStopMark::Ahead => Tone::Muted,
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
            let lines = rail_around_now(&route(now), 18, 1, &TuiTheme::plain_unicode());
            lines.iter().map(ToString::to_string).collect::<String>()
        };
        assert_eq!(shown(0), "● s0 ── s1 ──");
        assert_eq!(shown(5), "✓ s4 ── ● s5");
    }
}
