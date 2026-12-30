//! The models of one provider on its card: what it runs by default, when that was asked, its
//! versions by family, and what the agent profiles on it say. The card has the state of the provider
//! itself.

use std::collections::BTreeMap;

use gpui::{div, prelude::*, Div, FontWeight, SharedString, Text};
use yunta_domain::id::Timestamp;
use yunta_protocol::views::{AgentProfileModelView, ModelListSource, ProviderModelsView};
use yunta_render::views::{agent_profile_model_words, by_family, default_model_words};
use yunta_render::words::time_ago;

use crate::theme::DesktopTheme;
use crate::views::components::agent_profile_face;

/// Holds the name of a family, so that its versions read as a column.
const FAMILY_WIDTH: f32 = 96.;

const NO_LIST: &str = "No list of its models.";

fn line(id: String, words: impl Into<SharedString>, t: &DesktopTheme) -> Div {
    div()
        .text_size(t.scaled(13.))
        .line_height(t.scaled(19.))
        .text_color(t.ink_body())
        .child(Text::new(SharedString::from(id).into(), words.into()))
}

/// A name and what goes with it, in two columns.
fn pair(id: String, name: impl IntoElement, words: String, t: &DesktopTheme) -> Div {
    div()
        .flex()
        .gap(t.scaled(12.))
        .child(
            div()
                .flex_shrink_0()
                .w(t.scaled(FAMILY_WIDTH))
                .text_size(t.scaled(13.))
                .line_height(t.scaled(19.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(t.ink_primary())
                .child(name),
        )
        .child(line(id, words, t).flex_1().min_w_0())
}

/// What `list` says, which is `None` until the daemon answers.
pub(super) fn models(
    provider: &str,
    list: Option<&ProviderModelsView>,
    checking: bool,
    now: Timestamp,
    t: &DesktopTheme,
) -> Div {
    let id = |part: &str| format!("provider-{part}-{provider}");
    let block = div()
        .pt(t.scaled(10.))
        .border_t_1()
        .border_color(t.border_subtle())
        .flex()
        .flex_col()
        .gap(t.scaled(4.));
    let Some(list) = list else {
        let words = if checking {
            "Asking for its models…"
        } else {
            NO_LIST
        };
        return block.child(line(id("note"), words, t).text_color(t.ink_muted()));
    };
    let from = match list.source {
        ModelListSource::Observed => ", from the sessions that ran",
        ModelListSource::Live | ModelListSource::Unavailable => "",
    };
    let checked = match list.checked_at {
        _ if checking => "Checking…".to_owned(),
        Some(at) => format!("Checked {}{from}", time_ago(at, now)),
        None => "Not checked yet".to_owned(),
    };
    let warns =
        |part: &str, words: String| line(id(part), words, t).text_color(t.tone_warning_fg());
    let quota = list.out_of_quota_at.map(|at| {
        let words = format!("Ran out of quota {}", time_ago(at, now));
        warns("quota", words)
    });
    let note = match &list.note {
        Some(note) => Some(warns("note", note.clone())),
        None => {
            (list.models.is_empty()).then(|| line(id("note"), NO_LIST, t).text_color(t.ink_muted()))
        }
    };
    let families = by_family(&list.models).into_iter().map(|(family, models)| {
        let versions = models.into_iter().map(|model| {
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
        pair(
            format!("provider-family-{provider}-{}", family.id),
            family.name.clone(),
            versions,
            t,
        )
    });
    block
        .child(
            div()
                .flex()
                .flex_wrap()
                .justify_between()
                .gap_x(t.scaled(12.))
                .child(
                    line(id("default"), default_model_words(list), t).text_color(t.ink_primary()),
                )
                .child(
                    line(id("checked"), checked, t)
                        .text_size(t.scaled(12.))
                        .text_color(t.ink_muted()),
                ),
        )
        .children(quota)
        .children(note)
        .children(families)
}

/// What the agent profiles on a provider say of their model, and what each is today.
pub(super) fn agent_profiles(
    provider: &str,
    agent_profiles: &BTreeMap<String, AgentProfileModelView>,
    t: &DesktopTheme,
) -> Option<Div> {
    let rows = agent_profiles.iter().map(|(name, model)| {
        let id = format!("provider-profile-{provider}-{name}");
        let who = div()
            .flex()
            .items_center()
            .gap(t.scaled(5.))
            .children(
                model
                    .icon
                    .map(|icon| agent_profile_face(Some(icon), t, 18.)),
            )
            .child(div().min_w_0().child(name.clone()));
        pair(id, who, agent_profile_model_words(model), t)
    });
    (!agent_profiles.is_empty()).then(|| {
        div()
            .pt(t.scaled(10.))
            .border_t_1()
            .border_color(t.border_subtle())
            .flex()
            .flex_col()
            .gap(t.scaled(4.))
            .child(
                div()
                    .text_size(t.scaled(12.))
                    .text_color(t.ink_muted())
                    .child("Agent profiles"),
            )
            .children(rows)
    })
}
