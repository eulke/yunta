//! Shared window chrome, route indicators and run identity. Route chips use the
//! daemon's walk, including the node holding a decision even if it is on standby.

use gpui::{div, prelude::*, svg, Div, FontWeight, Hsla, Stateful, Svg};
use yunta_domain::event::RunStatus;
use yunta_domain::id::NodePath;
use yunta_protocol::views::RunView;

use crate::theme::DesktopTheme;

#[derive(Clone, Copy)]
pub(crate) enum Icon {
    Sidebar,
    Search,
    Expand,
    Collapse,
    Sun,
    Moon,
    Plus,
    Inbox,
    Layers,
    Workflow,
    Delivery,
    Book,
    Studio,
    Health,
    System,
    Settings,
    Waiting,
    Active,
    Done,
    Pending,
    Alert,
    Folder,
    Changes,
    Flag,
    Note,
    History,
    Activity,
    Next,
    Arrow,
    Refresh,
    Files,
    Window,
    Close,
}

impl Icon {
    pub(crate) fn draw(self, t: &DesktopTheme, size: f32, color: Hsla) -> Svg {
        let path = match self {
            Self::Sidebar => "M5 3H19Q21 3 21 5V19Q21 21 19 21H5Q3 21 3 19V5Q3 3 5 3ZM9 3V21",
            Self::Search => "M17 10A7 7 0 1 1 3 10A7 7 0 1 1 17 10M15 15L21 21",
            Self::Expand => "M14 3H21V10M21 3L14 10M3 14V21H10M3 21L10 14",
            Self::Collapse => "M21 10H14V3M14 10L21 3M10 21V14H3M3 21L10 14",
            Self::Sun => "M17 12A5 5 0 1 1 7 12A5 5 0 1 1 17 12M12 2V4M12 20V22M2 12H4M20 12H22M5 5L6 6M18 18L19 19M5 19L6 18M18 6L19 5",
            Self::Moon => "M20 14A9 9 0 1 1 10 3A8 8 0 0 0 20 14Z",
            Self::Plus => "M4 12H20M12 4V20",
            Self::Inbox => "M2 13L7 4H17L22 13V18Q22 20 20 20H4Q2 20 2 18ZM2 13H8L10 16H14L16 13H22",
            Self::Layers => "M2 7L12 2L22 7L12 12ZM2 12L12 17L22 12M2 17L12 22L22 17",
            Self::Workflow => "M3 3H10V10H3ZM14 14H21V21H14ZM6 10V14Q6 18 10 18H14",
            Self::Delivery => "M8 5A2.5 2.5 0 1 1 3 5A2.5 2.5 0 1 1 8 5M5.5 8V21M21 19A2.5 2.5 0 1 1 16 19A2.5 2.5 0 1 1 21 19M18.5 16V10Q18.5 5 12 5L15 2M12 5L15 8",
            Self::Book => "M12 6Q8 3 2 4V19Q8 18 12 21Q16 18 22 19V4Q16 3 12 6V21",
            Self::Studio => "M9 2H15V8H9ZM2 16H8V22H2ZM16 16H22V22H16ZM5 16V12H19V16M12 8V12",
            Self::Health => "M2 12H6L9 3L14 21L17 12H22",
            Self::System => "M3 3H21V10H3ZM3 14H21V21H3ZM6 6.5H7M6 17.5H7",
            Self::Settings => "M3 5H7M11 5H21M3 12H14M18 12H21M3 19H7M11 19H21M7 3H11V7H7ZM14 10H18V14H14ZM7 17H11V21H7Z",
            Self::Waiting => "M11 3Q12 2 13 3L21 11Q22 12 21 13L13 21Q12 22 11 21L3 13Q2 12 3 11Z",
            Self::Active => "M21 12A9 9 0 1 1 3 12A9 9 0 1 1 21 12M11 12H13",
            Self::Done => "M21 12A9 9 0 1 1 3 12A9 9 0 1 1 21 12M8 12L11 15L16 9",
            Self::Pending => "M9 3.5Q12 2.5 15 3.5M18 5Q20 7 21 10M21 14Q20 17 18 19M15 20.5Q12 21.5 9 20.5M6 19Q4 17 3 14M3 10Q4 7 6 5",
            Self::Alert => "M22 12A10 10 0 1 1 2 12A10 10 0 1 1 22 12M12 7V13M12 16V17",
            Self::Folder => "M9 19H4Q2 19 2 17V5Q2 3 4 3H9L12 6H20Q22 6 22 8V12M13 21V15H17M15 13A2 2 0 1 1 11 13A2 2 0 1 1 15 13M22 17A2 2 0 1 1 18 17A2 2 0 1 1 22 17",
            Self::Changes => "M5 2H14L20 8V22H5ZM14 2V8H20M9 12H15M12 9V15M9 18H15",
            Self::Flag => "M4 22V4Q8 1 12 4T20 4V15Q16 18 12 15T4 15",
            Self::Note => "M3 21V5Q3 3 5 3H19Q21 3 21 5V16Q21 18 19 18H8Z",
            Self::History => "M6 7H2V5Q2 3 4 3H17Q19 3 19 5V17M4 3Q6 3 6 5V19Q6 21 8 21H20Q22 21 22 19V17H10V19Q10 21 8 21M10 8H15M10 12H15",
            Self::Activity => "M2 10V14M7 6V18M12 2V22M17 6V18M22 10V14",
            Self::Next => "M9 6L15 12L9 18",
            Self::Arrow => "M4 12H20M13 5L20 12L13 19",
            Self::Refresh => "M3 4V10H9M3 10A9 9 0 1 1 4 17",
            Self::Files => "M9 3H20V17H9ZM5 7H4V21H15V20",
            Self::Window => "M11 5H3V21H19V13M14 3H21V10M21 3L11 13",
            Self::Close => "M6 6L18 18M6 18L18 6",
        };
        let data = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24"><path d="{path}" stroke="black" fill="none" stroke-linecap="round" stroke-linejoin="round" stroke-width="1.65"/></svg>"#
        );
        svg()
            .data(data.as_bytes())
            .size(t.scaled(size))
            .flex_shrink_0()
            .text_color(color)
    }
}

pub(crate) fn icon_button(
    id: &'static str,
    label: &'static str,
    icon: Icon,
    selected: bool,
    t: &DesktopTheme,
) -> Stateful<Div> {
    div()
        .id(id)
        .role(gpui::Role::Button)
        .aria_label(label)
        .debug_selector(|| id.to_owned())
        .size(t.scaled(30.))
        .flex_shrink_0()
        .rounded(t.scaled(6.))
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .when(selected, |btn| btn.bg(t.control_selected()))
        .hover(|st| st.bg(t.control_highlight()))
        .child(icon.draw(
            t,
            16.,
            if selected {
                t.tone_accent_fg()
            } else {
                t.ink_body()
            },
        ))
}

pub(crate) fn badge(
    text: impl Into<gpui::SharedString>,
    fg: Hsla,
    bg: Hsla,
    t: &DesktopTheme,
) -> Div {
    div()
        .flex_shrink_0()
        .rounded(t.scaled(5.))
        .px(t.scaled(7.))
        .py(t.scaled(2.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_size(t.scaled(11.5))
        .line_height(t.scaled(17.))
        .text_color(fg)
        .bg(bg)
        .child(text.into())
}

pub(crate) fn heading(text: impl Into<gpui::SharedString>, size: f32, t: &DesktopTheme) -> Div {
    div()
        .text_color(t.ink_primary())
        .text_size(t.scaled(size))
        .line_height(t.scaled(size * 1.32))
        .font_weight(FontWeight::SEMIBOLD)
        .child(text.into())
}

pub(crate) fn plural(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

pub(crate) fn run_status(status: RunStatus, t: &DesktopTheme) -> (Icon, Hsla, Hsla) {
    match status {
        RunStatus::Waiting => (Icon::Waiting, t.tone_warning_fg(), t.tone_warning_bg()),
        RunStatus::Running => (Icon::Active, t.tone_accent_fg(), t.control_selected()),
        RunStatus::Finished => (Icon::Done, t.tone_success_fg(), t.tone_success_bg()),
        RunStatus::Closed => (Icon::Done, t.ink_muted(), t.surface_subtle()),
        RunStatus::Stopped => (Icon::Alert, t.tone_warning_fg(), t.tone_warning_bg()),
    }
}

/// Keep an issue key separate only when the request actually starts with one.
pub(crate) fn run_identity(run: &RunView) -> (String, String) {
    let request = run
        .request
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&run.workflow);
    if let Some((key, title)) = request.split_once(':') {
        if key.split_once('-').is_some_and(|(prefix, number)| {
            !prefix.is_empty()
                && prefix
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
                && !number.is_empty()
                && number.chars().all(|c| c.is_ascii_digit())
        }) && !title.trim().is_empty()
        {
            return (key.to_owned(), title.trim().to_owned());
        }
    }
    (format!("r/{}", run.id.short_id()), request.to_owned())
}

pub(crate) fn stage_name(path: &NodePath) -> String {
    let name = path.as_str().replace(['-', '_'], " ");
    let mut chars = name.chars();
    chars
        .next()
        .map(|c| c.to_uppercase().collect::<String>() + chars.as_str())
        .unwrap_or_default()
}

/// Long walks keep the current step in view. The run inspector shows the full route.
pub(crate) fn stages(run: &RunView, current: &NodePath, t: &DesktopTheme) -> Div {
    let nodes: Vec<_> = run
        .route
        .nodes
        .iter()
        .filter(|n| n.in_walk || &n.path == current)
        .collect();
    let focus = nodes.iter().position(|n| &n.path == current);
    let (start, end) =
        super::diff_and_plan::windowed_rail_range(nodes.len(), focus.unwrap_or_default(), 4);
    let mut row = div()
        .flex()
        .items_center()
        .flex_wrap()
        .gap(t.scaled(7.))
        .text_size(t.scaled(12.))
        .line_height(t.scaled(18.))
        .text_color(t.ink_muted());
    if start > 0 {
        row = row.child(format!("+{start}"));
    }
    for (i, node) in nodes.iter().skip(start).take(4).enumerate() {
        if i > 0 {
            row = row.child(
                div()
                    .w(t.scaled(36.))
                    .h(gpui::px(1.))
                    .bg(t.border_default()),
            );
        }
        let selected = &node.path == current;
        let (icon, color) = match node.status.as_str() {
            "failed" => (Icon::Alert, t.tone_danger_fg()),
            _ if selected => (Icon::Waiting, t.tone_warning_fg()),
            "done" | "finished" => (Icon::Done, t.tone_success_fg()),
            "running" => (Icon::Active, t.tone_info_fg()),
            "waiting" => (Icon::Waiting, t.tone_warning_fg()),
            _ => (Icon::Pending, t.ink_muted()),
        };
        row = row.child(
            div()
                .flex()
                .items_center()
                .gap(t.scaled(5.))
                .px(t.scaled(6.))
                .py(t.scaled(3.))
                .rounded(t.scaled(6.))
                .text_color(color)
                .when(selected, |step| {
                    step.bg(t.tone_warning_bg())
                        .font_weight(FontWeight::SEMIBOLD)
                })
                .child(icon.draw(t, 15., color))
                .child(stage_name(&node.path)),
        );
    }
    if focus.is_none() {
        row = row.child(badge(
            stage_name(current),
            t.tone_warning_fg(),
            t.tone_warning_bg(),
            t,
        ));
    }
    if nodes.len() > end {
        row = row.child(format!("+{}", nodes.len() - end));
    }
    row
}

/// Reserve only the inline docks. Detached windows and overlay drawers cost no pane width.
pub(crate) fn pane_width(
    s: &crate::workspace::DesktopStore,
    origin: crate::workspace::WindowOrigin,
    window: &gpui::Window,
) -> f32 {
    let width = f32::from(window.viewport_size().width);
    if origin != crate::workspace::WindowOrigin::Main {
        return width;
    }
    let inline = width >= crate::geometry::FOCUS_FRAME_BREAKPOINT_PX;
    let available = width
        - if inline && s.left_dock_open {
            s.left_dock_px
        } else {
            0.
        }
        - if inline && s.right_dock_open && s.active_run().is_some() {
            s.right_dock_px
        } else {
            0.
        };
    if s.active_session()
        .is_some_and(|session| session.split_right_tab.is_some())
    {
        available / 2.
    } else {
        available
    }
}
