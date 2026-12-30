//! Choosing a provider for an owner and granting an account to one repository
//! are separate confirmations. Each uses the revision of the view being reviewed.

use serde_json::Value;
use yunta_domain::breakdown::counted;
use yunta_domain::id::{BridgeName, Digest};
use yunta_protocol::connectors::{
    DeliveryConnection, DeliveryProviderSettings, DeliverySource, PullRequestDelivery,
};
use yunta_protocol::error::ProtocolError;

use super::owners::{decode, wrong_target};
use crate::settings_calls::Target;

#[derive(Debug, Clone)]
pub(crate) struct OptionRow {
    pub title: String,
    pub consequence: String,
    pub choice: Option<BridgeName>,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct Delivery {
    pub revision: Option<Digest>,
    pub summary: Vec<String>,
    pub options: Vec<OptionRow>,
    pub impact: Vec<String>,
}

fn source(source: DeliverySource) -> &'static str {
    match source {
        DeliverySource::Trusted => "Fixed by the host",
        DeliverySource::TrustedDisabled => "Off at the host",
        DeliverySource::ProjectDisabled => "Off in this project",
        DeliverySource::Selected => "Selected by the owner",
        DeliverySource::Disabled => "Off for this owner",
        DeliverySource::Unset => "No provider selected",
    }
}

impl Delivery {
    pub fn read(
        target: &Target,
        answer: Result<Value, ProtocolError>,
    ) -> Result<Self, ProtocolError> {
        match target {
            Target::Owner(owner) => {
                let view: DeliveryProviderSettings = decode(answer)?;
                if &view.owner != owner {
                    return Err(wrong_target());
                }
                Ok(Self::provider(view))
            }
            Target::Project { name, owner } => {
                let view: PullRequestDelivery = decode(answer)?;
                if &view.project != name
                    || view.editor.as_ref().is_some_and(|editor| {
                        editor.organization.as_deref() != owner.organization()
                    })
                {
                    return Err(wrong_target());
                }
                Ok(Self::project(view))
            }
        }
    }

    fn provider(view: DeliveryProviderSettings) -> Self {
        let mut result = Self::default();
        let current = view
            .provider
            .as_ref()
            .map_or("None", |provider| &provider.title);
        result
            .summary
            .push(format!("Provider · {current} · {}", source(view.source)));
        let effect = format!(
            "{} · {}",
            counted(view.projects.len(), "project", "projects"),
            counted(
                view.open_runs.len(),
                "open pull request",
                "open pull requests"
            )
        );
        result.summary.push(effect.clone());
        result
            .impact
            .extend(view.projects.iter().map(|name| format!("Project · {name}")));
        result.impact.extend(
            view.open_runs
                .iter()
                .map(|run| format!("{} #{} · {}", run.project, run.number, run.run_id)),
        );
        if matches!(
            view.source,
            DeliverySource::Trusted | DeliverySource::TrustedDisabled
        ) {
            result
                .summary
                .push("Read-only. The host controls this choice.".into());
            return result;
        }
        result.revision = Some(view.revision);
        result
            .summary
            .push("Grant each repository an account under Projects.".into());
        if view.choices.is_empty() {
            result
                .summary
                .push("Connect a repository account to choose a provider.".into());
        }
        result
            .options
            .extend(view.choices.into_iter().map(|program| OptionRow {
                title: format!("Use {} ({})", program.title, program.name),
                consequence: format!(
                    "{effect}. New runs use this provider. Existing grants stay in place."
                ),
                choice: Some(program.name),
            }));
        result.options.push(OptionRow {
            title: "Turn delivery off".into(),
            consequence: format!("{effect}. Stops new publication and keeps project grants."),
            choice: None,
        });
        result
    }

    fn project(view: PullRequestDelivery) -> Self {
        let mut result = Self::default();
        let provider = view.provider.as_ref().map_or("None", |p| p.title.as_str());
        let repo = view.repository.as_deref().unwrap_or("No repository");
        result
            .summary
            .push(format!("Provider · {provider} · {}", source(view.source)));
        result.summary.push(format!("Repository · {repo}"));
        result.summary.push(match view.connection {
            DeliveryConnection::NoRepository => "No repository detected.".into(),
            DeliveryConnection::Unlinked => "No linked account.".into(),
            DeliveryConnection::Ambiguous => "Choose the repository account.".into(),
            DeliveryConnection::Available => "Ready to authorize.".into(),
            DeliveryConnection::PendingApproval => "Waiting for approval.".into(),
            DeliveryConnection::Connected { account } => {
                format!("Connected · {}", account.as_deref().unwrap_or(provider))
            }
        });
        let Some(editor) = view.editor else {
            result
                .summary
                .push("Read-only. A project administrator manages delivery.".into());
            return result;
        };
        result.revision = Some(editor.revision);
        if editor.project.granted {
            result.options.push(OptionRow {
                title: "Withdraw project access".into(),
                consequence: format!(
                    "Stops publishing to {repo} for this project. Incoming requests stay enabled."
                ),
                choice: None,
            });
        }
        if view.repository.is_some()
            && view.provider.is_some()
            && view.source != DeliverySource::ProjectDisabled
        {
            let verb = if editor.project.requires_approval {
                "Request approval"
            } else {
                "Allow publishing"
            };
            result.options.extend(
                editor
                    .project
                    .accounts
                    .into_iter()
                    .map(|account| OptionRow {
                        title: format!("{verb} · {} ({})", account.account, account.connection),
                        consequence: format!(
                            "{verb} to {repo} via {provider} using {}.",
                            account.account
                        ),
                        choice: Some(account.connection),
                    }),
            );
        }
        result
    }
}
