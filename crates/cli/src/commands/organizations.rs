//! CLI handlers for `yunta organization` and `yunta team`.

use serde_json::json;
use yunta_domain::organizations::{Organization, Team};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::Method;

use super::{unreadable_file_error, CliOutput, CommandCtx};
use crate::cli::{OrganizationAction, TeamAction};

pub(super) async fn handle_organization(
    ctx: &CommandCtx<'_>,
    action: OrganizationAction,
) -> CliOutput {
    match action {
        OrganizationAction::List => ctx.exec(Method::OrganizationList, json!({})).await,
        OrganizationAction::Save {
            file,
            id,
            name,
            revision,
            owner,
            project,
        } => {
            let organization = if let Some(path) = file {
                let raw = match tokio::fs::read(&path).await {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        return ctx.render_error_with_code(&unreadable_file_error(&path, &err), 1);
                    }
                };
                match serde_json::from_slice::<Organization>(&raw) {
                    Ok(org) => org,
                    Err(err) => {
                        tracing::warn!(path = %path.display(), error = %err, "invalid organization JSON");
                        return ctx.render_error(
                            &ProtocolError::invalid(
                                "invalid_organization_json",
                                format!("Invalid organization JSON in `{}`.", path.display()),
                            )
                            .with_fix("Fix the organization JSON and try again."),
                        );
                    }
                }
            } else {
                Organization {
                    id: id.unwrap_or_default(),
                    name: name.unwrap_or_default(),
                    revision: revision.unwrap_or(0),
                    owners: owner,
                    projects: project,
                }
            };
            ctx.exec(
                Method::OrganizationSave,
                json!({ "organization": organization }),
            )
            .await
        }
        OrganizationAction::Remove { id, revision } => {
            ctx.exec(
                Method::OrganizationRemove,
                json!({ "id": id, "revision": revision }),
            )
            .await
        }
    }
}

pub(super) async fn handle_team(ctx: &CommandCtx<'_>, action: TeamAction) -> CliOutput {
    match action {
        TeamAction::List { organization } => {
            ctx.exec(Method::TeamList, json!({ "organization": organization }))
                .await
        }
        TeamAction::Save {
            file,
            id,
            name,
            organization,
            revision,
            member,
            project,
        } => {
            let team = if let Some(path) = file {
                let raw = match tokio::fs::read(&path).await {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        return ctx.render_error_with_code(&unreadable_file_error(&path, &err), 1);
                    }
                };
                match serde_json::from_slice::<Team>(&raw) {
                    Ok(t) => t,
                    Err(err) => {
                        tracing::warn!(path = %path.display(), error = %err, "invalid team JSON");
                        return ctx.render_error(
                            &ProtocolError::invalid(
                                "invalid_team_json",
                                format!("Invalid team JSON in `{}`.", path.display()),
                            )
                            .with_fix("Fix the team JSON and try again."),
                        );
                    }
                }
            } else {
                Team {
                    id: id.unwrap_or_default(),
                    name: name.unwrap_or_default(),
                    revision: revision.unwrap_or(0),
                    organization: organization.unwrap_or_default(),
                    members: member,
                    projects: project,
                }
            };
            ctx.exec(Method::TeamSave, json!({ "team": team })).await
        }
        TeamAction::Remove { id, revision } => {
            ctx.exec(
                Method::TeamRemove,
                json!({ "id": id, "revision": revision }),
            )
            .await
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use crate::cli::{Cli, Command, OrganizationAction, TeamAction};

    #[test]
    fn cli_parses_organization_and_team_flag_and_file_commands() {
        let org_save = Cli::try_parse_from([
            "yunta",
            "organization",
            "save",
            "--id",
            "acme",
            "--name",
            "Acme",
            "--owner",
            "olivia",
            "--project",
            "shop",
        ])
        .expect("parse organization save");
        assert!(matches!(
            org_save.command,
            Some(Command::Organization {
                action: OrganizationAction::Save { .. }
            })
        ));

        let org_alias = Cli::try_parse_from(["yunta", "org", "list"]).expect("parse org alias");
        assert!(matches!(
            org_alias.command,
            Some(Command::Organization {
                action: OrganizationAction::List
            })
        ));

        let team_save = Cli::try_parse_from([
            "yunta",
            "team",
            "save",
            "--id",
            "checkout",
            "--name",
            "Checkout",
            "--organization",
            "acme",
            "--member",
            "alice",
            "--member",
            "group:web",
            "--project",
            "shop",
        ])
        .expect("parse team save");
        assert!(matches!(
            team_save.command,
            Some(Command::Team {
                action: TeamAction::Save { .. }
            })
        ));

        let team_file = Cli::try_parse_from(["yunta", "team", "save", "--file", "team.json"])
            .expect("parse team save --file");
        assert!(matches!(
            team_file.command,
            Some(Command::Team {
                action: TeamAction::Save { file: Some(_), .. }
            })
        ));

        // Conflicting --file and --id must be refused.
        assert!(Cli::try_parse_from([
            "yunta",
            "organization",
            "save",
            "--file",
            "org.json",
            "--id",
            "acme",
        ])
        .is_err());
    }
}
