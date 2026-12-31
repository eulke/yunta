//! Choosing a provider for an owner and granting an account to one repository
//! are separate confirmations. Each uses the revision of the view being reviewed.

use serde_json::Value;
use yunta_domain::breakdown::counted;
use yunta_domain::id::{BridgeName, Digest};
use yunta_protocol::connectors::{
    DeliveryConnection, DeliveryOwner, DeliveryProviderSettings, DeliverySource,
    PullRequestDelivery,
};
use yunta_protocol::error::ProtocolError;

use crate::settings_calls::{decode, wrong_target, SettingsCall, Target};
use yunta_domain::settings::SettingsOwner;

#[derive(Debug, Clone)]
pub struct OptionRow {
    pub title: String,
    pub confirm: &'static str,
    pub consequence: String,
    choice: Option<BridgeName>,
}

#[derive(Debug, Default, Clone)]
pub struct Delivery {
    review: Option<(Target, Digest)>,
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
                let matches_owner = matches!(
                    (&view.owner, owner),
                    (DeliveryOwner::Personal, SettingsOwner::Personal {})
                        | (DeliveryOwner::Server, SettingsOwner::Server {})
                        | (
                            DeliveryOwner::Organization { .. },
                            SettingsOwner::Organization { .. }
                        )
                );
                if !matches_owner
                    || &view.project != name
                    || view.editor.as_ref().is_some_and(|editor| {
                        editor.organization.as_deref() != owner.organization()
                    })
                {
                    return Err(wrong_target());
                }
                Ok(Self::project(target.clone(), view))
            }
        }
    }

    pub fn matches(&self, target: &Target, expected: &Digest) -> bool {
        self.review
            .as_ref()
            .is_some_and(|(at, revision)| at == target && revision == expected)
    }

    /// The selected option can only use the target and revision that supplied it.
    pub fn choose(&self, index: usize) -> Option<SettingsCall> {
        let (target, expected) = self.review.as_ref()?;
        let option = self.options.get(index)?;
        Some(SettingsCall::Choose {
            target: target.clone(),
            expected: expected.clone(),
            choice: option.choice.clone(),
        })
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
        result.review = Some((Target::Owner(view.owner), view.revision));
        result
            .summary
            .push("Confirm repository access under Projects.".into());
        if view.choices.is_empty() {
            result
                .summary
                .push("Connect a repository account in Yunta Web → Settings → Connectors.".into());
        }
        result.options.extend(
            view.choices
                .into_iter()
                .filter(|program| {
                    !view
                        .provider
                        .as_ref()
                        .is_some_and(|active| active.name == program.name)
                })
                .map(|program| OptionRow {
                    title: format!("Use {} ({})", program.title, program.name),
                    confirm: "Save provider",
                    consequence: format!(
                        "{effect}. New runs use this provider. Existing grants stay in place."
                    ),
                    choice: Some(program.name),
                }),
        );
        if view.source != DeliverySource::Disabled {
            result.options.push(OptionRow {
                title: "Turn off pull requests".into(),
                confirm: "Turn off",
                consequence: format!("{effect}. Stops new publication and keeps project grants."),
                choice: None,
            });
        }
        result
    }

    fn project(target: Target, view: PullRequestDelivery) -> Self {
        let mut result = Self::default();
        let provider = view.provider.as_ref().map_or("None", |p| p.title.as_str());
        let repo = view.repository.as_deref().unwrap_or("No repository");
        result
            .summary
            .push(format!("Provider · {provider} · {}", source(view.source)));
        if view.repository.is_some() {
            result.summary.push(format!("Repository · {repo}"));
        }
        let pending = matches!(view.connection, DeliveryConnection::PendingApproval);
        let connected = matches!(view.connection, DeliveryConnection::Connected { .. });
        let unlinked = matches!(view.connection, DeliveryConnection::Unlinked);
        result.summary.push(match view.connection {
            DeliveryConnection::NoRepository => "Add a Git remote to this checkout.".into(),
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
        if (view.repository.is_some() && editor.needs_connection)
            || (unlinked
                && view.provider.is_some()
                && view.repository.is_some()
                && editor.project.accounts.is_empty())
        {
            result
                .summary
                .push("Connect a repository account in Yunta Web → Settings → Connectors.".into());
        } else if view.repository.is_some() && view.source == DeliverySource::Unset {
            result
                .summary
                .push("Choose a provider in shared Delivery settings.".into());
        }
        result.review = Some((target, editor.revision));
        if editor.project.granted {
            let confirm = if pending {
                "Withdraw request"
            } else if connected {
                "Disable pull requests"
            } else {
                "Remove saved access"
            };
            result.options.push(OptionRow {
                title: confirm.into(),
                confirm,
                consequence:
                    "This removes pull request access for this project across all providers. \
                    Runs waiting on a pull request pause. Incoming requests keep their settings."
                        .into(),
                choice: None,
            });
        }
        if view.repository.is_some()
            && view.provider.is_some()
            && matches!(
                view.source,
                DeliverySource::Selected | DeliverySource::Trusted
            )
            && !pending
            && (!connected || editor.project.accounts.len() > 1)
        {
            let verb = if editor.project.requires_approval {
                "Request approval"
            } else if connected {
                "Change account"
            } else {
                "Enable pull requests"
            };
            let replacement = if editor.project.granted {
                format!(" This replaces any saved access for {provider}. Other providers keep their permissions.")
            } else {
                String::new()
            };
            result.options.extend(
                editor
                    .project
                    .accounts
                    .into_iter()
                    .map(|account| OptionRow {
                        title: format!("{verb} · {} ({})", account.account, account.connection),
                        confirm: verb,
                        consequence: format!(
                            "When the workflow and policy allow it, this project can open, update, track and merge pull requests for {repo} via {provider} using {}.{replacement}",
                            account.account
                        ),
                        choice: Some(account.connection),
                    }),
            );
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn target() -> Target {
        Target::Project {
            owner: SettingsOwner::Personal {},
            name: "api".into(),
        }
    }

    fn project(connection: Value) -> Value {
        json!({
            "project": "api", "owner": {"kind":"personal"}, "source":"selected",
            "provider": {"name":"forge","title":"Forge"}, "repository":"north/api",
            "connection":connection,
            "editor":{"revision":Digest::example(),"needs_connection":false,"project":{
                "accounts":[{"connection":"writer","account":"Robin"}],
                "granted":true, "requires_approval":true
            }}
        })
    }

    #[test]
    fn a_pending_request_or_the_only_connected_account_can_only_be_withdrawn() {
        for (connection, action) in [
            (json!({"kind":"pending_approval"}), "Withdraw request"),
            (
                json!({"kind":"connected","account":"Robin"}),
                "Disable pull requests",
            ),
        ] {
            let review = Delivery::read(&target(), Ok(project(connection))).unwrap();
            assert_eq!(review.options.len(), 1);
            assert_eq!(review.options[0].title, action);
            let call = review.choose(0).unwrap();
            assert_eq!(call.params()["choice"]["kind"], "disable_project");
            assert!(review.choose(1).is_none());
        }
    }

    /// Saved permission can belong to a different provider than the one on screen.
    /// Reached by: `crates/server/src/connectors/lifecycle.rs`, `crates/server/src/dispatch/delivery.rs`
    #[test]
    fn saved_access_is_revocable_without_claiming_the_selected_provider_is_active() {
        let review = Delivery::read(&target(), Ok(project(json!({"kind":"available"})))).unwrap();
        assert_eq!(review.options[0].title, "Remove saved access");
        assert!(review.options[0].consequence.contains("all providers"));
        assert!(!review.options[0].consequence.contains("north/api"));
        assert_eq!(
            review.choose(0).unwrap().params()["choice"]["kind"],
            "disable_project"
        );
        assert!(review.options[1]
            .consequence
            .contains("Other providers keep their permissions."));
        assert_eq!(
            review.choose(1).unwrap().params()["choice"]["connection"],
            "writer"
        );
    }

    #[test]
    fn an_account_review_cannot_cross_a_change_of_owner_or_checkout() {
        let mut reply = project(json!({"kind":"available"}));
        for (field, other) in [
            ("owner", json!({"kind":"server"})),
            ("project", json!("other")),
        ] {
            let mut mismatched = reply.clone();
            mismatched[field] = other;
            assert!(Delivery::read(&target(), Ok(mismatched)).is_err());
        }
        let org = Target::Project {
            owner: SettingsOwner::Organization { id: "north".into() },
            name: "api".into(),
        };
        reply["owner"] = json!({"kind":"organization","name":"North"});
        reply["editor"]["organization"] = json!("another-north");
        assert!(Delivery::read(&org, Ok(reply.clone())).is_err());
        reply["editor"]["organization"] = json!("north");
        let review = Delivery::read(&org, Ok(reply)).unwrap();
        assert!(!review.matches(&target(), &Digest::example()));
        assert!(review.matches(&org, &Digest::example()));
    }

    #[test]
    fn a_fixed_or_already_selected_provider_does_not_ask_for_the_same_choice() {
        let owner = SettingsOwner::Personal {};
        let provider = json!({"name":"forge","title":"Forge"});
        for (source, expected) in [
            ("selected", 1),
            ("disabled", 1),
            ("trusted", 0),
            ("trusted_disabled", 0),
        ] {
            let current = (source == "selected" || source == "trusted").then_some(&provider);
            let view = json!({"owner":owner,"provider":current,"source":source,
                "choices":[provider],"projects":["api"],"open_runs":[],"revision":Digest::example()});
            let review = Delivery::read(&Target::Owner(owner.clone()), Ok(view)).unwrap();
            assert_eq!(review.options.len(), expected);
            assert!(review.choose(expected).is_none());
        }
    }
}
