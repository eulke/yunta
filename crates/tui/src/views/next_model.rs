//! What a stopped session goes on with, painted where it stopped: the line that says the model,
//! and the picker over the screen.

use ratatui::layout::{Position, Rect};
use ratatui::text::{Line, Span};
use ratatui::Frame;

use super::model_picker::{self, Extras};
use super::popup::paint_with_keys;
use crate::geometry::truncate_to_width;
use crate::state::model_picker::as_open;
use crate::state::TuiApp;
use crate::theme::TuiTheme;

/// Where the words of the picker start from the edge of the window: past two cells and its own
/// border, so the edge stays in view and it reads as something open over it.
const MARGIN: u16 = 4;

/// `Goes on with GPT 6.3 Astra · Low`.
pub(super) fn goes_on_line(app: &TuiApp, width: usize, theme: &TuiTheme) -> Option<Line<'static>> {
    let model = app.goes_on_with()?;
    let words = theme.words(&format!("Goes on with {model}"));
    let settled = app.going_on().is_some_and(|on| on.next.is_settled());
    let style = if settled {
        theme.changed()
    } else {
        theme.body()
    };
    let words = truncate_to_width(&words, width, theme.ellipsis());
    Some(Line::from(Span::styled(words, style)))
}

/// Paints the open picker beside `anchor` and its keys in the last row of `area`. Does nothing
/// while it is closed.
pub(super) fn paint_picker(
    frame: &mut Frame<'_>,
    app: &TuiApp,
    anchor: Position,
    area: Rect,
    theme: &TuiTheme,
) {
    let Some((on, models)) = app
        .going_on()
        .and_then(|on| on.next.view(app.now).map(|models| (on, models)))
    else {
        return;
    };
    let open = as_open(&models);
    let mut hints = model_picker::keys(&on.keys, &open, theme);
    if !on.keys.writes(&open) {
        hints.extend([("Esc", "close"), ("r", "look for new")]);
    }
    let extras = Extras {
        title: "Model".to_string(),
        ..Extras::default()
    };
    let width = model_picker::model_cells(usize::from(area.width));
    let popup = model_picker::popup(&on.keys, &open, &models.footer, extras, width, theme);
    let anchor = Position::new(anchor.x.saturating_add(MARGIN), anchor.y);
    paint_with_keys(frame, app, popup, anchor, area, ("MODEL", &hints), theme);
}
