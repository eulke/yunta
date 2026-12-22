//! Surco [`Document`] renderers for organization and team directory responses.

use surco_core::{Document, IconKind, TableRow};
use surco_tokens::Tone;
use yunta_domain::organizations::{Organization, OrganizationListResult, Team, TeamListResult};

use crate::blocks::{
    cell_plain, cell_strong, col_left, headline_doc, kv, kv_block, kv_code, prose, table_block,
    titled_doc,
};

fn join_or_none(items: &[String]) -> String {
    if items.is_empty() {
        "-".to_string()
    } else {
        items.join(", ")
    }
}

/// Renders visible organizations (`yunta organization list`).
#[must_use]
pub fn render_organization_list(res: &OrganizationListResult) -> Document {
    if res.items.is_empty() {
        return titled_doc("Organizations").with(prose("No visible organizations."));
    }
    let rows = res
        .items
        .iter()
        .map(|org| {
            TableRow::new(vec![
                cell_strong(&org.id),
                cell_plain(&org.name),
                cell_plain(org.revision.to_string()),
                cell_plain(join_or_none(&org.owners)),
                cell_plain(join_or_none(&org.projects)),
            ])
        })
        .collect();
    titled_doc("Organizations").with(table_block(
        vec![
            col_left("ID"),
            col_left("Name"),
            col_left("Rev"),
            col_left("Owners"),
            col_left("Projects"),
        ],
        rows,
    ))
}

/// Renders one saved organization (`yunta organization save`).
#[must_use]
pub fn render_organization(org: &Organization) -> Document {
    headline_doc(
        Tone::Success,
        Some(IconKind::Check),
        "Organization saved",
        &org.id,
    )
    .with(kv_block(vec![
        kv_code("id", &org.id),
        kv("name", &org.name),
        kv_code("revision", org.revision.to_string()),
        kv("owners", join_or_none(&org.owners)),
        kv("projects", join_or_none(&org.projects)),
    ]))
}

/// Renders visible teams (`yunta team list`).
#[must_use]
pub fn render_team_list(res: &TeamListResult) -> Document {
    if res.items.is_empty() {
        return titled_doc("Teams").with(prose("No visible teams."));
    }
    let rows = res
        .items
        .iter()
        .map(|team| {
            TableRow::new(vec![
                cell_strong(&team.id),
                cell_plain(&team.name),
                cell_plain(&team.organization),
                cell_plain(team.revision.to_string()),
                cell_plain(join_or_none(&team.members)),
                cell_plain(join_or_none(&team.projects)),
            ])
        })
        .collect();
    titled_doc("Teams").with(table_block(
        vec![
            col_left("ID"),
            col_left("Name"),
            col_left("Organization"),
            col_left("Rev"),
            col_left("Members"),
            col_left("Projects"),
        ],
        rows,
    ))
}

/// Renders one saved team (`yunta team save`).
#[must_use]
pub fn render_team(team: &Team) -> Document {
    headline_doc(Tone::Success, Some(IconKind::Check), "Team saved", &team.id).with(kv_block(vec![
        kv_code("id", &team.id),
        kv("name", &team.name),
        kv_code("organization", &team.organization),
        kv_code("revision", team.revision.to_string()),
        kv("members", join_or_none(&team.members)),
        kv("projects", join_or_none(&team.projects)),
    ]))
}
