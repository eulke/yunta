//! A workspace desk, written as Markdown: its title with its edge, what it is
//! about and what was asked, each group of its rail, the whole of what is
//! being read under its title, then what is being asked with what answers it
//! and its keys.

use super::{code_span, drawn, plain_text, screen, Page, GLYPHS};
use crate::components::{Desk, DeskFoot, FootRow, Pane, RailGroup, RailRow, TypedRow};
use crate::glyphs::Mark;

/// A desk as a Markdown file says it, each part a paragraph of its own.
pub(super) fn desk(desk: &Desk, page: Page) -> String {
    let mut parts = vec![title(desk)];
    parts.extend(desk.gist.as_deref().map(plain_text));
    parts.extend(
        desk.asked
            .as_deref()
            .map(|asked| format!("you asked: {}", plain_text(asked))),
    );
    parts.extend(desk.rail.iter().map(group));
    parts.push(pane(&desk.pane, page));
    parts.extend(foot(&desk.foot));
    parts.join("\n\n")
}

/// The title's parts, the first in bold, with the desk's edge after them.
fn title(desk: &Desk) -> String {
    let sep = GLYPHS.spaced_sep();
    let parts: Vec<String> = desk
        .title
        .iter()
        .enumerate()
        .map(|(at, part)| match at {
            0 => format!("**{}**", plain_text(part)),
            _ => plain_text(part),
        })
        .chain(desk.edge.as_deref().map(plain_text))
        .collect();
    parts.join(&sep)
}

/// A group of the rail: its title in bold, then each of its rows as a list item.
fn group(group: &RailGroup) -> String {
    let rows = group.rows.iter().map(|row| format!("- {}", rail_row(row)));
    group
        .title
        .as_deref()
        .map(|title| format!("**{}**", plain_text(title)))
        .into_iter()
        .chain(rows)
        .collect::<Vec<_>>()
        .join("\n")
}

/// One row of the rail.
fn rail_row(row: &RailRow) -> String {
    match row {
        RailRow::Stop {
            lead,
            name,
            pointed,
        } => {
            let pointer = match pointed {
                true => format!("{} ", GLYPHS.pointer()),
                false => String::new(),
            };
            let lead = match lead.is_empty() {
                true => String::new(),
                false => format!("{} ", plain_text(lead)),
            };
            format!("{pointer}{lead}{}", plain_text(name))
        }
        RailRow::Tally { what, count, key } => {
            let key = key
                .map(|key| format!(" {}", code_span(&key.to_string())))
                .unwrap_or_default();
            format!("{} {count}{key}", plain_text(what))
        }
        RailRow::Weighs(words) => plain_text(words),
    }
}

/// What is being read: its title in bold with where it stands and its edge, then
/// all of it, drawn with Yunta's Markdown surface so nested prompts and domain
/// blocks render cleanly.
fn pane(pane: &Pane, page: Page) -> String {
    let sep = GLYPHS.spaced_sep();
    let head: Vec<String> = std::iter::once(format!("**{}**", plain_text(&pane.title)))
        .chain(pane.place.as_deref().map(plain_text))
        .chain(pane.edge.as_deref().map(plain_text))
        .collect();
    let body = drawn(&pane.doc, page);
    if body.trim().is_empty() {
        head.join(&sep)
    } else {
        format!("{}\n\n{}", head.join(&sep), body.trim_end())
    }
}

/// What is being asked: the question under the mark of what needs a person, what
/// answers it, the words being typed for an option with what is asked of them and why
/// they were not taken, and its keys.
fn foot(foot: &DeskFoot) -> Vec<String> {
    let question = format!(
        "{} **{}**",
        GLYPHS.mark(Mark::NeedsYou),
        plain_text(&foot.question)
    );
    let answers = foot_answers(&foot.row);
    let typing = foot_typing(&foot.row);
    let keys = screen::legend(&foot.legend);
    [question, answers]
        .into_iter()
        .chain(typing)
        .chain([keys])
        .filter(|part| !part.is_empty())
        .collect()
}

fn foot_answers(row: &FootRow) -> String {
    match row {
        FootRow::Options { named, more } => {
            let sep = GLYPHS.spaced_sep();
            let mut options: Vec<String> = named
                .iter()
                .enumerate()
                .map(|(at, name)| format!("`{}` {}", at + 1, plain_text(name)))
                .collect();
            if *more > 0 {
                options.push(crate::text::counted(*more, "more option") + " on the card");
            }
            options.join(&sep)
        }
        FootRow::Confirming(option) | FootRow::Saying { chosen: option, .. } => {
            let mut said = format!("**{}**", plain_text(&option.name));
            for part in [&option.said, &option.cost].into_iter().flatten() {
                said.push(' ');
                said.push_str(&plain_text(part));
            }
            said
        }
    }
}

fn foot_typing(row: &FootRow) -> Vec<String> {
    match row {
        FootRow::Saying {
            asks,
            typed,
            refused,
            ..
        } => {
            let mut typing = vec![format!("**{}**", plain_text(asks)), typed_line(typed)];
            typing.extend(
                refused.as_deref().map(|refused| {
                    format!("{} {}", GLYPHS.mark(Mark::Failed), plain_text(refused))
                }),
            );
            typing
        }
        _ => Vec::new(),
    }
}

/// The row words are typed on, whole, with what opens it.
fn typed_line(typed: &TypedRow) -> String {
    let sep = if !typed.prompt.is_empty()
        && !typed.prompt.ends_with(char::is_whitespace)
        && !typed.is_empty()
    {
        " "
    } else {
        ""
    };
    plain_text(&format!(
        "{}{sep}{}{}",
        typed.prompt, typed.before, typed.after
    ))
}

#[cfg(test)]
mod tests;
