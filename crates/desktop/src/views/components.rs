//! Shared window chrome, route indicators and run identity. Route chips use the
//! daemon's walk, including the node holding a decision even if it is on standby.

use std::time::Duration;

use gpui::{
    div, percentage, prelude::*, svg, AnyView, App, Context, Div, ElementId, FontWeight, Hsla,
    Render, Role, SharedString, Stateful, Svg, Transformation, Window,
};
use yunta_domain::config::{AgentProfileIcon, KnownCli};
use yunta_domain::id::{NodePath, SessionId};
use yunta_domain::mark::Marked;
use yunta_domain::model::capital;
use yunta_domain::outline::StepStanding;
use yunta_domain::relay::{Figure, Joint};
use yunta_protocol::views::{NodeFailureView, NodeRouteView, RunView};
use yunta_render::mark::step_word;
use yunta_render::views::how_it_failed;

use super::arrival::time_gone;
use super::signs::{ink_of, sign, visits, SIGN};
use crate::theme::{eased, DesktopTheme};

/// How many steps [`stages`] shows: what a card of the narrowest window holds in one line.
const STAGES: usize = 4;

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
    Health,
    System,
    Settings,
    Waiting,
    Folder,
    Changes,
    Flag,
    Note,
    Next,
    Arrow,
    Refresh,
    Files,
    Window,
    Close,
    Agent,
    Command,
    PullRequest,
    Options,
    Down,
    Check,
    Up,
    Lower,
    Back,
    Warning,
    Octagon,
    Gauge,
    Spinner,
    Swap,
    More,
    Branch,
    Recommended,
    Lock,
    Undo,
    Quote,
    Ask,
    Proof,
}

impl Icon {
    pub(crate) fn draw(self, t: &DesktopTheme, size: f32, color: Hsla) -> Svg {
        let path = match self {
            Self::Sidebar => "M 5 3H19Q21 3 21 5V19Q21 21 19 21H5Q3 21 3 19V5Q3 3 5 3ZM 9 3V21",
            Self::Search => "M 17 10A7 7 0 1 1 3 10A7 7 0 1 1 17 10M 15 15L21 21",
            Self::Expand => "M 14 3H21V10M 21 3L14 10M 3 14V21H10M 3 21L10 14",
            Self::Collapse => "M 21 10H14V3M 14 10L21 3M 10 21V14H3M 3 21L10 14",
            Self::Sun => "M 17 12A5 5 0 1 1 7 12A5 5 0 1 1 17 12M 12 2V4M 12 20V22M 2 12H4M 20 12H22M 5 5L6 6M 18 18L19 19M 5 19L6 18M 18 6L19 5",
            Self::Moon => "M 20 14A9 9 0 1 1 10 3A8 8 0 0 0 20 14Z",
            Self::Plus => "M 4 12H20M 12 4V20",
            Self::Inbox => "M 2 13L7 4H17L22 13V18Q22 20 20 20H4Q2 20 2 18ZM 2 13H8L10 16H14L16 13H22",
            Self::Layers => "M 2 7L12 2L22 7L12 12ZM 2 12L12 17L22 12M 2 17L12 22L22 17",
            Self::Workflow => "M 3 3H10V10H3ZM 14 14H21V21H14ZM 6 10V14Q6 18 10 18H14",
            Self::Delivery => "M 8 5A2.5 2.5 0 1 1 3 5A2.5 2.5 0 1 1 8 5M 5.5 8V21M 21 19A2.5 2.5 0 1 1 16 19A2.5 2.5 0 1 1 21 19M 18.5 16V10Q18.5 5 12 5L15 2M 12 5L15 8",
            Self::Book => "M 12 6Q8 3 2 4V19Q8 18 12 21Q16 18 22 19V4Q16 3 12 6V21",
            Self::Health => "M 2 12H6L9 3L14 21L17 12H22",
            Self::System => "M 3 3H21V10H3ZM 3 14H21V21H3ZM 6 6.5H7M 6 17.5H7",
            Self::Settings => "M 3 5H7M 11 5H21M 3 12H14M 18 12H21M 3 19H7M 11 19H21M 7 3H11V7H7ZM 14 10H18V14H14ZM 7 17H11V21H7Z",
            Self::Waiting => "M 11 3Q12 2 13 3L21 11Q22 12 21 13L13 21Q12 22 11 21L3 13Q2 12 3 11Z",
            Self::Folder => "M 9 19H4Q2 19 2 17V5Q2 3 4 3H9L12 6H20Q22 6 22 8V12M 13 21V15H17M 15 13A2 2 0 1 1 11 13A2 2 0 1 1 15 13M 22 17A2 2 0 1 1 18 17A2 2 0 1 1 22 17",
            Self::Changes => "M 5 2H14L20 8V22H5ZM 14 2V8H20M 9 12H15M 12 9V15M 9 18H15",
            Self::Flag => "M 4 22V4Q8 1 12 4T20 4V15Q16 18 12 15T4 15",
            Self::Note => "M 3 21V5Q3 3 5 3H19Q21 3 21 5V16Q21 18 19 18H8Z",
            Self::Next => "M 9 6L15 12L9 18",
            Self::Arrow => "M 4 12H20M 13 5L20 12L13 19",
            Self::Refresh => "M 3 4V10H9M 3 10A9 9 0 1 1 4 17",
            Self::Files => "M 9 3H20V17H9ZM 5 7H4V21H15V20",
            Self::Window => "M 11 5H3V21H19V13M 14 3H21V10M 21 3L11 13",
            Self::Close => "M 6 6L18 18M 6 18L18 6",
            Self::Agent => "M 12 8V4H8M 6 8H18Q20 8 20 10V18Q20 20 18 20H6Q4 20 4 18V10Q4 8 6 8ZM 2 14H4M 20 14H22M 15 13V15M 9 13V15",
            Self::Command => "M 12 19H20M 4 17L10 11L4 5",
            Self::PullRequest => "M 21 18A3 3 0 1 1 15 18A3 3 0 1 1 21 18M 9 6A3 3 0 1 1 3 6A3 3 0 1 1 9 6M 13 6H16Q18 6 18 8V15M 6 9V21",
            Self::Options => "M 10 5H3M 12 19H3M 14 3V7M 16 17V21M 21 12H12M 21 19H16M 21 5H14M 8 10V14M 8 12H3",
            Self::Down => "M 6 9L12 15L18 9",
            Self::Check => "M 20 6L9 17L4 12",
            Self::Up => "M 5 12L12 5L19 12M 12 19V5",
            Self::Lower => "M 19 12L12 19L5 12M 12 5V19",
            Self::Back => "M 15 6L9 12L15 18",
            Self::Warning => "M 21.7 18L13.7 4Q12 1.5 10.3 4L2.3 18Q1.3 21 4 21H20Q22.7 21 21.7 18M 12 9V13M 12 17V17.1",
            Self::Octagon => "M 8 2.5H16L21.5 8V16L16 21.5H8L2.5 16V8ZM 12 8V12.5M 12 16V16.1",
            Self::Gauge => "M 12 14L16 10M 3.34 19A10 10 0 1 1 20.66 19",
            Self::Spinner => "M 21 12A9 9 0 1 1 14.8 3.4",
            Self::Swap => "M 16 3L20 7L16 11M 20 7H4M 8 21L4 17L8 13M 4 17H20",
            Self::More => "M 6 12A1 1 0 1 1 4 12A1 1 0 1 1 6 12M 13 12A1 1 0 1 1 11 12A1 1 0 1 1 13 12M 20 12A1 1 0 1 1 18 12A1 1 0 1 1 20 12",
            Self::Branch => "M 6 3V15M 21 6A3 3 0 1 1 15 6A3 3 0 1 1 21 6M 9 18A3 3 0 1 1 3 18A3 3 0 1 1 9 18M 18 9A9 9 0 0 1 9 18",
            Self::Lock => "M 5 11H19Q21 11 21 13V20Q21 22 19 22H5Q3 22 3 20V13Q3 11 5 11ZM 7 11V7A5 5 0 0 1 17 7V11",
            Self::Undo => "M 9 14L4 9L9 4M 4 9H14.5A5.5 5.5 0 0 1 14.5 20H11",
            Self::Quote => "M 16 3A2 2 0 0 0 14 5V11A2 2 0 0 0 16 13A1 1 0 0 1 17 14V15A2 2 0 0 1 15 17A1 1 0 0 0 14 18V20A1 1 0 0 0 15 21A6 6 0 0 0 21 15V5A2 2 0 0 0 19 3ZM 5 3A2 2 0 0 0 3 5V11A2 2 0 0 0 5 13A1 1 0 0 1 6 14V15A2 2 0 0 1 4 17A1 1 0 0 0 3 18V20A1 1 0 0 0 4 21A6 6 0 0 0 10 15V5A2 2 0 0 0 8 3Z",
            Self::Ask => "M 7.9 20A9 9 0 1 0 4 16.1L2 22ZM 9.1 9A3 3 0 0 1 15 10Q15 12 12 13M 12 17V17.1",
            Self::Proof => "M 8.5 2H15.5M 10 2V8L4.2 19Q3.5 22 6 22H18Q20.5 22 19.8 19L14 8V2M 6.5 15H17.5",
            Self::Recommended => "M 7 10V22M 15 6L14 10H20Q22 10.5 21.7 12.6L19.4 20.6Q18.8 22 17.5 22H4Q2 22 2 20V12Q2 10 4 10H7L11 2Q15 2 15 6",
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

/// The widest that what a sign says goes, about forty letters: two names and their joint fit.
const TIP_WIDTH: f32 = 280.;

/// `words` beside whoever stops over what has too little room for them.
pub(crate) fn tip(words: SharedString, theme: DesktopTheme, cx: &mut App) -> AnyView {
    cx.new(|_| Tip { words, theme }).into()
}

struct Tip {
    words: SharedString,
    theme: DesktopTheme,
}

impl Render for Tip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let t = &self.theme;
        div()
            .id("tip")
            .role(Role::Tooltip)
            .aria_label(self.words.clone())
            .debug_selector(|| "tip".to_string())
            .max_w(t.scaled(TIP_WIDTH))
            .px(t.scaled(8.))
            .py(t.scaled(4.))
            .rounded(t.scaled(6.))
            .border_1()
            .border_color(t.border_default())
            .bg(t.surface_overlay())
            .shadow(t.shadow(t.tokens.shadows.md))
            .text_size(t.scaled(12.))
            .line_height(t.scaled(18.))
            .text_color(t.ink_body())
            .child(self.words.clone())
    }
}

/// Long enough to see which way a chevron turns.
const TURN: Duration = Duration::from_millis(160);

/// The chevron of a line that opens what is under it. It turns down when the line opens and back
/// when it closes, and stands still where it was open or closed when it came on screen.
#[derive(IntoElement)]
pub(crate) struct Chevron {
    pub(crate) id: ElementId,
    pub(crate) open: bool,
    pub(crate) size: f32,
    pub(crate) theme: DesktopTheme,
}

impl RenderOnce for Chevron {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            id,
            open,
            size,
            theme: t,
        } = self;
        let turn = window.use_keyed_state(id, cx, |_, _| (open, None));
        let (was_open, since) = *turn.read(cx);
        let since = if was_open == open {
            since
        } else {
            let now = Some(cx.background_executor().now());
            turn.update(cx, |turn, _| *turn = (open, now));
            now
        };
        let gone = time_gone(since, TURN, cx);
        if gone.is_some() {
            window.request_animation_frame();
        }
        let gone = gone.map_or(1., |gone| eased(t.tokens.motion.standard, gone));
        let down = if open { gone } else { 1. - gone };
        Icon::Next
            .draw(&t, size, t.ink_muted())
            .with_transformation(Transformation::rotate(percentage(0.25 * down)))
    }
}

/// The face belongs to the agent profile even if another provider supplies its model.
pub(crate) fn agent_profile_face(
    icon: Option<AgentProfileIcon>,
    t: &DesktopTheme,
    size: f32,
) -> Svg {
    let (image, color): (&[u8], usize) = match icon.unwrap_or(AgentProfileIcon::Helmet) {
        AgentProfileIcon::Helmet => (
            include_bytes!("../../../../web/src/brand/profiles/helmet.svg"),
            0,
        ),
        AgentProfileIcon::Robot => (
            include_bytes!("../../../../web/src/brand/profiles/robot.svg"),
            1,
        ),
        AgentProfileIcon::Cat => (
            include_bytes!("../../../../web/src/brand/profiles/cat.svg"),
            7,
        ),
        AgentProfileIcon::Owl => (
            include_bytes!("../../../../web/src/brand/profiles/owl.svg"),
            4,
        ),
        AgentProfileIcon::Fox => (
            include_bytes!("../../../../web/src/brand/profiles/fox.svg"),
            2,
        ),
        AgentProfileIcon::Wizard => (
            include_bytes!("../../../../web/src/brand/profiles/wizard.svg"),
            6,
        ),
        AgentProfileIcon::Sprout => (
            include_bytes!("../../../../web/src/brand/profiles/sprout.svg"),
            5,
        ),
        AgentProfileIcon::Astronaut => (
            include_bytes!("../../../../web/src/brand/profiles/astronaut.svg"),
            3,
        ),
    };
    svg()
        .data(image)
        .size(t.scaled(size))
        .flex_shrink_0()
        .text_color(t.series(color))
}

/// A configured face beside a step or model. A model pick names a role, a session names a profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AgentProfileMark {
    label: SharedString,
    icon: AgentProfileIcon,
}

impl AgentProfileMark {
    pub(crate) fn new(name: &str, icon: Option<AgentProfileIcon>) -> Option<Self> {
        Self::named("Agent profile", name, icon)
    }

    pub(crate) fn for_role(name: &str, icon: Option<AgentProfileIcon>) -> Option<Self> {
        Self::named("Workflow role", name, icon)
    }

    fn named(kind: &str, name: &str, icon: Option<AgentProfileIcon>) -> Option<Self> {
        let icon = icon?;
        (!name.is_empty()).then(|| Self {
            label: format!("{kind}: {name}").into(),
            icon,
        })
    }

    pub(crate) fn of_session(run: Option<&RunView>, id: &SessionId) -> Option<Self> {
        let session = run?.sessions.iter().find(|session| session.id == *id)?;
        Self::new(&session.agent_profile, session.icon)
    }

    pub(crate) fn draw(&self, of: &str, t: &DesktopTheme, size: f32) -> Stateful<Div> {
        let label = self.label.clone();
        let id = SharedString::from(format!("{of}/agent-profile"));
        let selector = id.to_string();
        let theme = *t;
        div()
            .id(id)
            .debug_selector(move || selector)
            .role(Role::Image)
            .aria_label(label.clone())
            .tooltip(move |_, cx| tip(label.clone(), theme, cx))
            .flex_shrink_0()
            .flex()
            .items_center()
            .child(agent_profile_face(Some(self.icon), t, size))
    }
}

/// The mark of the agent that runs a model. Beside its name it is decoration, and a control that
/// shows it alone says the name in its label.
pub(crate) fn agent_mark(cli: Option<KnownCli>, t: &DesktopTheme, size: f32, color: Hsla) -> Svg {
    let mark: &[u8] = match cli {
        Some(KnownCli::Claude) => include_bytes!("marks/claude.svg"),
        Some(KnownCli::Codex) => include_bytes!("marks/codex.svg"),
        Some(KnownCli::Antigravity) => include_bytes!("marks/antigravity.svg"),
        None => return Icon::Agent.draw(t, size, color),
    };
    svg()
        .data(mark)
        .size(t.scaled(size))
        .flex_shrink_0()
        .text_color(color)
}

/// The models of `figure`, each in lines of `line`. The one that gave its place reads muted.
pub(crate) fn figure_parts(figure: &Figure, line: f32, t: &DesktopTheme) -> Vec<Div> {
    let is_alone = figure.parts().count() == 1;
    let parts = figure.parts().map(|(joint, part)| {
        let middle = |sign: Svg| div().h(t.scaled(line)).flex().items_center().child(sign);
        let mark = part
            .marked
            .then(|| middle(agent_mark(part.cli, t, 14., t.ink_muted())));
        let joint = joint.map(|joint| match joint {
            Joint::Then => middle(Icon::Arrow.draw(t, 13., t.border_strong())),
            Joint::And => div().text_color(t.ink_muted()).child(joint.sign()),
        });
        let ink = if part.muted {
            t.ink_muted()
        } else {
            t.ink_primary()
        };
        div()
            .min_w_0()
            .flex()
            .items_start()
            .gap(t.scaled(6.))
            .line_height(t.scaled(line))
            .children(joint)
            .children(mark)
            .child(
                div()
                    .min_w_0()
                    .when(!is_alone, |name| name.text_color(ink))
                    .when(!is_alone && !part.muted, |name| {
                        name.font_weight(FontWeight::SEMIBOLD)
                    })
                    .child(SharedString::from(part.words())),
            )
    });
    parts.collect()
}

/// The name of a model or of its rule beside the mark of the agent that runs it.
pub(crate) fn marked(
    cli: Option<KnownCli>,
    words: impl Into<SharedString>,
    size: f32,
    t: &DesktopTheme,
) -> Div {
    div()
        .min_w_0()
        .flex()
        .items_center()
        .gap(t.scaled(9.))
        .child(agent_mark(cli, t, size, t.ink_body()))
        .child(div().min_w_0().truncate().child(words.into()))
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
    capital(&path.as_str().replace(['-', '_'], " "))
}

/// Centers a bounded strip of workflow stages on the active node.
fn windowed_rail_range(total: usize, active: usize, max_visible: usize) -> (usize, usize) {
    if total <= max_visible || max_visible == 0 {
        return (0, total);
    }
    let half = max_visible / 2;
    let start = active.saturating_sub(half).min(total - max_visible);
    (start, start + max_visible)
}

/// The step the run is at: the one that works, or the one that waits for an answer.
pub(crate) fn current_step(run: &RunView) -> Option<&NodeRouteView> {
    let is_at = |standing| {
        matches!(
            standing,
            StepStanding::Running | StepStanding::Waiting { .. }
        )
    };
    run.route.steps().find(|step| is_at(step.standing))
}

/// Long walks keep the step `current` in view. The window of the run shows the full route.
pub(crate) fn stages(run: &RunView, current: &NodePath, t: &DesktopTheme) -> Div {
    let steps: Vec<_> = (run.route.nodes.iter())
        .filter(|step| step.in_walk || step.visits > 0 || &step.path == current)
        .collect();
    let focus = steps.iter().position(|step| &step.path == current);
    let (start, end) = windowed_rail_range(steps.len(), focus.unwrap_or_default(), STAGES);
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
    for (at, step) in steps.iter().skip(start).take(STAGES).enumerate() {
        if at > 0 {
            row = row.child(
                div()
                    .w(t.scaled(36.))
                    .h(gpui::px(1.))
                    .bg(t.border_default()),
            );
        }
        let selected = &step.path == current;
        let mark = step.standing.mark();
        let id = SharedString::from(format!("stage-{}-{}", run.id, step.path));
        let word = step_word(run, &step.path, step.standing);
        let name = stage_name(&step.path);
        row = row.child(
            div()
                .id(id.clone())
                .role(gpui::Role::Label)
                .aria_label(format!("{name}, {word}"))
                .flex()
                .items_center()
                .gap(t.scaled(5.))
                .px(t.scaled(6.))
                .py(t.scaled(3.))
                .rounded(t.scaled(6.))
                .text_color(ink_of(mark, t))
                .when(selected, |step| {
                    step.bg(t.surface_subtle())
                        .font_weight(FontWeight::SEMIBOLD)
                })
                .child(sign(mark, SIGN, t))
                .child(name)
                .children(step.sign.as_ref().map(|visited| {
                    let counts = SharedString::from(format!("{id}/visits"));
                    visits(counts, visited, None, t)
                })),
        );
    }
    if focus.is_none() {
        let alone = div().font_weight(FontWeight::SEMIBOLD);
        row = row.child(alone.child(stage_name(current)));
    }
    if steps.len() > end {
        row = row.child(format!("+{}", steps.len() - end));
    }
    row
}

/// The step that failed and how: `upload ↻ 4 · Command failed · Exit 7`. `id` is the one of the row
/// that says it.
pub(crate) fn failed_step(id: &str, failure: &NodeFailureView, t: &DesktopTheme) -> Div {
    let counts = SharedString::from(format!("{id}/visits"));
    let counts = (failure.sign.as_ref()).map(|visited| visits(counts, visited, None, t));
    div()
        .min_w_0()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_x(t.scaled(4.))
        .child(SharedString::from(failure.node.to_string()))
        .children(counts)
        .child(SharedString::from(format!("· {}", how_it_failed(failure))))
}

/// Reserve only the inline dock. Detached windows and overlay drawers cost no pane width.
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
        };
    if s.active_session()
        .is_some_and(|session| session.split_right_tab.is_some())
    {
        available / 2.
    } else {
        available
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rail_windowing_tracks_active_place_without_overflow() {
        assert_eq!(windowed_rail_range(7, 0, 5), (0, 5));
        assert_eq!(windowed_rail_range(7, 3, 5), (1, 6));
        assert_eq!(windowed_rail_range(7, 6, 5), (2, 7));
        assert_eq!(windowed_rail_range(4, 2, 5), (0, 4));
    }
}
