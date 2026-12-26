//! The way the box and the rail of the New run screen go to their places on the page of the run
//! they became.
//!
//! The two pages are painted by different views, so the first one notes where it last painted each
//! part and the second one brings it from there. It moves only what is painted: the page has its
//! final layout from the first frame, so nothing around the part moves with it.

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    point, prelude::*, px, AnyElement, App, Bounds, Element, ElementId, GlobalElementId,
    InspectorElementId, LayoutId, Pixels, Point, Window,
};

use crate::theme::{eased, DesktopTheme};

/// Long enough to be followed across a tall window, short enough not to be waited for.
const TRAVEL: Duration = Duration::from_millis(320);

/// Where a part of a page was last painted in its window.
#[derive(Clone, Default)]
pub(crate) struct LastPlace(Rc<Cell<Option<Point<Pixels>>>>);

/// Where the New run screen of a pane last painted what the page of the run keeps.
#[derive(Default)]
pub(crate) struct KeptParts {
    pub(crate) writing_box: LastPlace,
    pub(crate) rail: LastPlace,
}

/// Whether what started at `since` is still on its way.
pub(crate) fn is_arriving(since: Instant, cx: &App) -> bool {
    cx.background_executor().now().duration_since(since) < TRAVEL
}

/// How much of its way what started at `since` went, or `None` when nothing moves: it arrived, or
/// the person asked their system for less motion.
pub(crate) fn way_gone(since: Option<Instant>, t: &DesktopTheme, cx: &App) -> Option<f32> {
    time_gone(since, TRAVEL, cx).map(|gone| eased(t.tokens.motion.standard, gone))
}

/// How much of the time that something `takes` went since it started, or `None` when nothing moves.
pub(crate) fn time_gone(since: Option<Instant>, takes: Duration, cx: &App) -> Option<f32> {
    let gone = cx.background_executor().now().duration_since(since?);
    (gone < takes && !cx.reduce_motion()).then(|| gone.div_duration_f32(takes))
}

impl LastPlace {
    /// Paints `part` and notes where.
    pub(crate) fn note(&self, part: impl IntoElement) -> AnyElement {
        let place = self.clone();
        Moved {
            part: part.into_any_element(),
            way: Some(Box::new(move |origin| {
                place.0.set(Some(origin));
                None
            })),
        }
        .into_any_element()
    }

    /// Paints `part` on its way from here, `gone` of it behind, see [`way_gone`].
    pub(crate) fn bring(&self, part: impl IntoElement, gone: Option<f32>) -> AnyElement {
        let part = part.into_any_element();
        let Some((gone, from)) = gone.zip(self.0.get()) else {
            return part;
        };
        Moved {
            part,
            way: Some(Box::new(move |origin| {
                let away = from - origin;
                Some(point(away.x * (1. - gone), away.y * (1. - gone)))
            })),
        }
        .into_any_element()
    }
}

/// Says, from where a part is laid out, how far from there it is painted while it moves.
type Way = Box<dyn FnOnce(Point<Pixels>) -> Option<Point<Pixels>>>;

struct Moved {
    part: AnyElement,
    way: Option<Way>,
}

impl Element for Moved {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (self.part.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        (): &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let away = self.way.take().and_then(|way| way(bounds.origin));
        if away.is_some() {
            window.request_animation_frame();
        }
        let away = away.unwrap_or(point(px(0.), px(0.)));
        window.with_element_offset(away, |window| self.part.prepaint(window, cx));
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        (): &mut (),
        (): &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.part.paint(window, cx);
    }
}
