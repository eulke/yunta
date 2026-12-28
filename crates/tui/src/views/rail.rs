//! The route of a run as a person follows it: its stops in one line, before the start and for as
//! long as the run lives. After the name of a stop the run had to come back to goes the count of
//! its visits.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use yunta_domain::mark::{Mark, Marked};
use yunta_domain::outline::current_stop;
use yunta_protocol::views::{RouteStop, RouteStopKind, StepStanding};
use yunta_render::mark::tone_of;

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
        let sign = stop_sign(stop, theme);
        let before = sign.as_ref().map_or(0, |sign| sign.width() + 1);
        let visits = stop.sign.as_ref().map(|sign| theme.visits(sign.total));
        let after = visits
            .as_ref()
            .map_or(0, |visits| display_width(visits) + 1);
        let label = truncate_to_width(
            &stop_words(stop, theme),
            width.saturating_sub(tail + before + after),
            theme.ellipsis(),
        );
        let cells = before + display_width(&label) + after;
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
        if let Some(sign) = sign {
            row.push(sign);
            row.push(Span::raw(" "));
        }
        row.push(Span::styled(label, stop_style(stop, theme)));
        if let Some(visits) = visits {
            row.push(Span::raw(" "));
            row.push(Span::styled(visits, theme.body()));
        }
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

fn stop_words(stop: &RouteStop, theme: &TuiTheme) -> String {
    let label = theme.words(&stop.label);
    match stop.kind {
        RouteStopKind::Undecided => format!("( {label} )"),
        _ => label,
    }
}

/// Whether the run got to `stop`. One it ended without reaching keeps the icon of its kind.
const fn began(stop: &RouteStop) -> bool {
    !matches!(
        stop.standing,
        StepStanding::Ahead | StepStanding::Asks | StepStanding::LeftOut
    )
}

/// What stands before the words of `stop`: its state once the run got there, and before that the
/// icon of its kind, which only a gate has here.
fn stop_sign(stop: &RouteStop, theme: &TuiTheme) -> Option<Span<'static>> {
    if began(stop) {
        let mark = stop.standing.mark();
        return Some(Span::styled(theme.glyph(mark), theme.sign(mark)));
    }
    let is_gate = stop.kind == RouteStopKind::Gate;
    is_gate.then(|| Span::styled(theme.gate_glyph(), stop_style(stop, theme)))
}

/// In bold where the run is now, or where it stands. A gate ahead is in plain ink, because the run
/// stops there.
fn stop_style(stop: &RouteStop, theme: &TuiTheme) -> Style {
    let mark = stop.standing.mark();
    let style = theme.tone(tone_of(mark));
    if stop.standing == StepStanding::Asks {
        theme.body()
    } else if began(stop) && mark != Mark::Done {
        style.add_modifier(Modifier::BOLD)
    } else {
        style
    }
}

#[cfg(test)]
mod tests {
    use yunta_domain::visits::VisitsSign;

    use super::*;

    fn stop(kind: RouteStopKind, label: &str, standing: StepStanding) -> RouteStop {
        RouteStop {
            kind,
            label: label.to_string(),
            standing,
            sign: None,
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
            stop(Agent, "sort", StepStanding::Done),
            stop(Gate, "depth: Quick", StepStanding::Answered),
            stop(Undecided, "steps depend on depth", StepStanding::Ahead),
            stop(Agent, "fix", StepStanding::Running),
            stop(Command, "tests", StepStanding::Failed),
            stop(Gate, "ship", StepStanding::Asks),
            stop(Gate, "notes", StepStanding::LeftOut),
            stop(PullRequest, "pr", StepStanding::Ahead),
        ];
        assert_eq!(
            painted(&route, 34, &TuiTheme::plain_unicode()),
            [
                "✓ sort ── ✓ depth: Quick ──",
                "( steps depend on depth ) ──",
                "● fix ── ✕ tests ── ◆ ship ──",
                "◆ notes ── pr",
            ]
        );
        assert_eq!(
            painted(&route, 200, &TuiTheme::plain_ascii()),
            ["+ sort -- + depth: Quick -- ( steps depend on depth ) -- * fix -- x tests -- <> ship -- <> notes -- pr"]
        );
        assert_eq!(painted(&[], 34, &TuiTheme::plain_unicode()), [""; 0]);
    }

    #[test]
    fn a_stop_the_run_came_back_to_has_the_count_of_its_visits() {
        let sign = VisitsSign {
            total: 4,
            title: "Visited 4 times".to_string(),
            parts: Vec::new(),
        };
        let check = RouteStop {
            sign: Some(sign),
            ..stop(RouteStopKind::Command, "check", StepStanding::Done)
        };
        let route = [
            check,
            stop(RouteStopKind::Gate, "publish", StepStanding::Ahead),
        ];
        let (unicode, ascii) = (TuiTheme::plain_unicode(), TuiTheme::plain_ascii());
        assert_eq!(painted(&route, 40, &unicode), ["✓ check ↻ 4 ── ◆ publish"]);
        assert_eq!(
            painted(&route, 40, &ascii),
            ["+ check 4 visits -- <> publish"]
        );
        // The name gives way to its count, which nothing else on the row says.
        assert_eq!(painted(&route, 12, &unicode)[0], "✓ ch… ↻ 4 ──");
        let (_, places) = lay_out(&route, 40, &unicode);
        assert_eq!(places[0].cells, display_width("✓ check ↻ 4"));
    }

    #[test]
    fn a_route_longer_than_its_room_shows_where_the_run_is() {
        let route = |now: usize| {
            let stops = (0..6).map(|at| {
                let standing = match at.cmp(&now) {
                    std::cmp::Ordering::Less => StepStanding::Done,
                    std::cmp::Ordering::Equal => StepStanding::Running,
                    std::cmp::Ordering::Greater => StepStanding::Ahead,
                };
                stop(RouteStopKind::Command, &format!("s{at}"), standing)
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
