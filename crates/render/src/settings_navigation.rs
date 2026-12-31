//! The native Settings pickers offer one entry per task in the current layer.
//! A field keeps its original heading and path for editing and search.

use crate::role_assignments;

/// The section that holds a heading in the form.
#[must_use]
pub fn section(heading: &str) -> &str {
    match heading {
        "Workspace" => "Environment",
        "Prices" => "Providers",
        "Other settings" => "Other",
        name if name.starts_with("Command · ") => "Commands",
        name if name.starts_with("Provider · ") => "Providers",
        name => name,
    }
}

/// Each available section and the index of its first field. Unknown headings remain reachable.
pub fn sections<'a>(headings: impl IntoIterator<Item = &'a str>) -> Vec<(&'a str, usize)> {
    let order = [
        "General",
        "Commands",
        "Environment",
        "Permissions",
        "Limits",
        "Agent profiles",
        role_assignments::SECTION,
        "Providers",
        "MCP",
        "Side chat",
        "Delivery",
        "Other",
    ];
    let mut choices = Vec::new();
    for (at, name) in headings.into_iter().map(section).enumerate() {
        if !choices.iter().any(|&(seen, _)| seen == name) {
            choices.push((name, at));
        }
    }
    choices.sort_by_key(|(name, _)| {
        order
            .iter()
            .position(|key| key == name)
            .unwrap_or(order.len())
    });
    choices
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ordering the picker leaves every jump at its original field, including an extension.
    #[test]
    fn grouped_sections_point_to_the_first_available_field() {
        let headings = [
            "Workspace",
            "Command · build",
            "Command · check",
            "Environment",
            "Provider · team",
            "Prices",
            "Extension",
            "General",
        ];
        assert_eq!(
            sections(headings),
            [
                ("General", 7),
                ("Commands", 1),
                ("Environment", 0),
                ("Providers", 4),
                ("Extension", 6),
            ]
        );
    }
}
