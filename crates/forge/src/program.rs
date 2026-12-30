//! A private request carries one credential to a configured connector. Only a typed
//! result crosses back. The host owns transport, process lifetime and credential lookup.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use yunta_domain::id::{BridgeName, Digest, ProjectId};
use yunta_domain::pull_request::PullRequestSettings;
use zeroize::Zeroize;

use crate::port::{
    CommitCheckSpec, ForgeError, ForgePort, PullRequestNeeds, PullRequestObservation,
    PullRequestRecord, PullRequestSpec, PullRequestTarget,
};

/// The private operation schemas a connector author can validate independently.
#[must_use]
pub fn schemas() -> [(&'static str, schemars::Schema); 2] {
    [
        ("request.json", schemars::schema_for!(Request)),
        ("reply.json", schemars::schema_for!(Reply)),
    ]
}

/// One private exchange. Keep the credential out of diagnostics and out of the reply.
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub token: String,
    pub source: String,
    pub repository: String,
    pub operation: Operation,
}

impl Drop for Request {
    fn drop(&mut self) {
        self.token.zeroize();
    }
}

impl Request {
    /// Release the credential before handing the operation to the connector.
    #[must_use]
    pub fn into_operation(mut self) -> Operation {
        std::mem::replace(&mut self.operation, Operation::DefaultBranch)
    }

    /// Execute one request after the connector selects its repository and authenticates.
    #[must_use]
    pub fn execute(self, port: &dyn ForgePort) -> Reply {
        self.into_operation().execute(port)
    }
}

/// Repository operations a connector can serve. Host credentials and shutdown stay local.
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    OpenPullRequest {
        spec: PullRequestSpec,
        head_sha: String,
    },
    UpdatePullRequest {
        number: u64,
        title: Option<String>,
        body: Option<String>,
        head_sha: Option<String>,
    },
    GetPullRequest {
        number: u64,
    },
    PostComment {
        number: u64,
        body: String,
    },
    PublishCommitCheck {
        number: u64,
        spec: CommitCheckSpec,
    },
    #[serde(deserialize_with = "no_fields")]
    DefaultBranch,
    SyncPrBranch {
        number: u64,
        target_branch: String,
    },
    MergePullRequestStrict {
        number: u64,
        expected_head_sha: String,
    },
    ObservePullRequest {
        number: u64,
        needs: PullRequestNeeds,
    },
    ReconcilePullRequest {
        target: PullRequestTarget,
        settings: PullRequestSettings,
    },
}

/// Replies identify the operation and its target. Failures carry no provider diagnostics.
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Reply {
    Opened {
        record: Box<PullRequestRecord>,
    },
    Updated {
        record: Box<PullRequestRecord>,
    },
    PullRequest {
        record: Box<PullRequestRecord>,
    },
    CommentPosted {
        number: u64,
    },
    CommitCheckPublished {
        number: u64,
        sha: String,
        context: String,
    },
    DefaultBranch {
        branch: String,
    },
    BranchSynced {
        number: u64,
        target_branch: String,
        head_sha: String,
    },
    Merged {
        number: u64,
        expected_head_sha: String,
        merge_commit_sha: String,
    },
    Observed {
        observation: Box<PullRequestObservation>,
    },
    Reconciled {
        observation: Box<PullRequestObservation>,
    },
    NotFound {
        number: u64,
    },
    #[serde(deserialize_with = "no_fields")]
    AuthRefused,
    #[serde(deserialize_with = "no_fields")]
    Conflict,
    #[serde(deserialize_with = "no_fields")]
    Transport,
}

// Serde ignores extra fields on internally tagged unit variants, including on failures.
fn no_fields<'de, D: serde::Deserializer<'de>>(input: D) -> Result<(), D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Empty {}
    Empty::deserialize(input).map(|_| ())
}

impl From<ForgeError> for Reply {
    fn from(error: ForgeError) -> Self {
        match error {
            ForgeError::NotFound { number } => Self::NotFound { number },
            ForgeError::AuthRefused(_) => Self::AuthRefused,
            ForgeError::Conflict(_) => Self::Conflict,
            ForgeError::Transport(_) => Self::Transport,
        }
    }
}

impl Operation {
    fn number(&self) -> Option<u64> {
        match self {
            Self::OpenPullRequest { .. } | Self::DefaultBranch => None,
            Self::UpdatePullRequest { number, .. }
            | Self::GetPullRequest { number }
            | Self::PostComment { number, .. }
            | Self::PublishCommitCheck { number, .. }
            | Self::SyncPrBranch { number, .. }
            | Self::MergePullRequestStrict { number, .. }
            | Self::ObservePullRequest { number, .. } => Some(*number),
            Self::ReconcilePullRequest { target, .. } => Some(target.number),
        }
    }

    /// Reject an empty revision before any write, including when a program reads the wire directly.
    fn validate(&self) -> Result<(), ForgeError> {
        let revision = match self {
            Self::OpenPullRequest { head_sha, .. } => Some(head_sha),
            Self::UpdatePullRequest { head_sha, .. } => head_sha.as_ref(),
            Self::PublishCommitCheck { spec, .. } => Some(&spec.sha),
            Self::MergePullRequestStrict {
                expected_head_sha, ..
            } => Some(expected_head_sha),
            Self::ReconcilePullRequest { target, settings } => {
                settings.validate().map_err(ForgeError::Conflict)?;
                Some(&target.head_sha)
            }
            _ => None,
        };
        if self.number() == Some(0) || revision.is_some_and(|sha| sha.trim().is_empty()) {
            return Err(ForgeError::Conflict(
                "invalid pull request number or revision".into(),
            ));
        }
        Ok(())
    }

    /// Dispatch the operation through the connector's own implementation.
    #[must_use]
    pub fn execute(self, port: &dyn ForgePort) -> Reply {
        if let Err(error) = self.validate() {
            return error.into();
        }
        match self {
            Self::OpenPullRequest { spec, head_sha } => port
                .open_pull_request(&spec, &head_sha)
                .map(|record| Reply::Opened {
                    record: Box::new(record),
                }),
            Self::UpdatePullRequest {
                number,
                title,
                body,
                head_sha,
            } => port
                .update_pull_request(
                    number,
                    title.as_deref(),
                    body.as_deref(),
                    head_sha.as_deref(),
                )
                .map(|record| Reply::Updated {
                    record: Box::new(record),
                }),
            Self::GetPullRequest { number } => {
                port.get_pull_request(number)
                    .map(|record| Reply::PullRequest {
                        record: Box::new(record),
                    })
            }
            Self::PostComment { number, body } => port
                .post_comment(number, &body)
                .map(|()| Reply::CommentPosted { number }),
            Self::PublishCommitCheck { number, spec } => port
                .publish_commit_check(number, &spec)
                .map(|()| Reply::CommitCheckPublished {
                    number,
                    sha: spec.sha,
                    context: spec.context,
                }),
            Self::DefaultBranch => port
                .default_branch()
                .map(|branch| Reply::DefaultBranch { branch }),
            Self::SyncPrBranch {
                number,
                target_branch,
            } => port
                .sync_pr_branch(number, &target_branch)
                .map(|head_sha| Reply::BranchSynced {
                    number,
                    target_branch,
                    head_sha,
                }),
            Self::MergePullRequestStrict {
                number,
                expected_head_sha,
            } => port
                .merge_pull_request_strict(number, &expected_head_sha)
                .map(|merge_commit_sha| Reply::Merged {
                    number,
                    expected_head_sha,
                    merge_commit_sha,
                }),
            Self::ObservePullRequest { number, needs } => port
                .observe_pull_request(number, needs)
                .map(|observation| Reply::Observed {
                    observation: Box::new(observation),
                }),
            Self::ReconcilePullRequest { target, settings } => port
                .reconcile_pull_request(&target, settings)
                .map(|observation| Reply::Reconciled {
                    observation: Box::new(observation),
                }),
        }
        .unwrap_or_else(Reply::from)
    }
}

/// A host-side port. The callback binds the operation to the selected source and repository.
pub struct ProgramForge {
    provider: BridgeName,
    organization: Option<String>,
    repository_id: Option<ProjectId>,
    grant_id: Option<Digest>,
    repository: String,
    check_publication: Box<dyn Fn() -> Result<(), ForgeError> + Send + Sync>,
    call: Box<dyn Fn(Operation) -> Result<Reply, ForgeError> + Send + Sync>,
}

impl ProgramForge {
    #[must_use]
    pub fn new(
        provider: BridgeName,
        repository: String,
        check_publication: impl Fn() -> Result<(), ForgeError> + Send + Sync + 'static,
        call: impl Fn(Operation) -> Result<Reply, ForgeError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            provider,
            organization: None,
            repository_id: None,
            grant_id: None,
            repository,
            check_publication: Box::new(check_publication),
            call: Box::new(call),
        }
    }

    /// Keeps the owner with this port even when another owner selects the same program.
    #[must_use]
    pub fn with_organization(mut self, organization: Option<String>) -> Self {
        self.organization = organization;
        self
    }

    /// Binds the host's port to the exact origin resolved from the project's Git remote.
    #[must_use]
    pub fn with_repository_id(mut self, id: ProjectId) -> Self {
        self.repository_id = Some(id);
        self
    }

    /// The host can replace a grant without changing the provider or repository.
    #[must_use]
    pub fn with_grant_id(mut self, id: Option<Digest>) -> Self {
        self.grant_id = id;
        self
    }

    fn exchange(&self, operation: Operation) -> Result<Reply, ForgeError> {
        operation.validate()?;
        let expected = operation.number();
        match (self.call)(operation)? {
            Reply::NotFound { number } if Some(number) == expected => {
                Err(ForgeError::NotFound { number })
            }
            Reply::NotFound { .. } => Err(invalid_reply()),
            Reply::AuthRefused => Err(ForgeError::AuthRefused(
                "the connector refused authentication".into(),
            )),
            Reply::Conflict => Err(ForgeError::Conflict(
                "the connector reports a conflicting change".into(),
            )),
            Reply::Transport => Err(ForgeError::Transport(
                "the connector could not complete the request".into(),
            )),
            reply => Ok(reply),
        }
    }
}

fn invalid_reply() -> ForgeError {
    ForgeError::Transport(
        "the connector reply does not match the requested operation or revision".into(),
    )
}

fn valid_record(record: &PullRequestRecord, number: Option<u64>) -> bool {
    record.number != 0
        && number.is_none_or(|expected| record.number == expected)
        && !record.url.trim().is_empty()
        && !record.head_sha.trim().is_empty()
}

fn check_observation(observation: &PullRequestObservation, number: u64) -> Result<(), ForgeError> {
    let PullRequestObservation { record, facts } = observation;
    if !valid_record(record, Some(number))
        || facts.head_sha != record.head_sha
        || facts.draft.is_some_and(|draft| draft != record.draft)
        || facts
            .ci
            .as_ref()
            .is_some_and(|ci| ci.head_sha != record.head_sha)
    {
        return Err(invalid_reply());
    }
    Ok(())
}

impl ForgePort for ProgramForge {
    fn check_publication(&self) -> Result<(), ForgeError> {
        (self.check_publication)()
    }

    fn connector(&self) -> Option<(&BridgeName, &str)> {
        Some((&self.provider, &self.repository))
    }

    fn organization(&self) -> Option<&str> {
        self.organization.as_deref()
    }

    fn repository_id(&self) -> Option<&ProjectId> {
        self.repository_id.as_ref()
    }

    fn grant_id(&self) -> Option<&Digest> {
        self.grant_id.as_ref()
    }

    fn open_pull_request(
        &self,
        spec: &PullRequestSpec,
        head_sha: &str,
    ) -> Result<PullRequestRecord, ForgeError> {
        match self.exchange(Operation::OpenPullRequest {
            spec: spec.clone(),
            head_sha: head_sha.to_owned(),
        })? {
            Reply::Opened { record }
                if valid_record(&record, None)
                    && record.head_sha == head_sha
                    && record.head_branch == spec.head_branch
                    && record.base_branch == spec.base_branch
                    && record.draft == spec.draft
                    && !record.is_fork =>
            {
                Ok(*record)
            }
            _ => Err(invalid_reply()),
        }
    }

    fn update_pull_request(
        &self,
        number: u64,
        title: Option<&str>,
        body: Option<&str>,
        head_sha: Option<&str>,
    ) -> Result<PullRequestRecord, ForgeError> {
        match self.exchange(Operation::UpdatePullRequest {
            number,
            title: title.map(str::to_owned),
            body: body.map(str::to_owned),
            head_sha: head_sha.map(str::to_owned),
        })? {
            Reply::Updated { record }
                if valid_record(&record, Some(number))
                    && head_sha.is_none_or(|sha| sha == record.head_sha)
                    && !record.is_fork =>
            {
                Ok(*record)
            }
            _ => Err(invalid_reply()),
        }
    }

    fn get_pull_request(&self, number: u64) -> Result<PullRequestRecord, ForgeError> {
        match self.exchange(Operation::GetPullRequest { number })? {
            Reply::PullRequest { record } if valid_record(&record, Some(number)) => Ok(*record),
            _ => Err(invalid_reply()),
        }
    }

    fn post_comment(&self, number: u64, body: &str) -> Result<(), ForgeError> {
        match self.exchange(Operation::PostComment {
            number,
            body: body.to_owned(),
        })? {
            Reply::CommentPosted { number: posted } if posted == number => Ok(()),
            _ => Err(invalid_reply()),
        }
    }

    fn publish_commit_check(&self, number: u64, spec: &CommitCheckSpec) -> Result<(), ForgeError> {
        match self.exchange(Operation::PublishCommitCheck {
            number,
            spec: spec.clone(),
        })? {
            Reply::CommitCheckPublished {
                number: posted,
                sha,
                context,
            } if posted == number && sha == spec.sha && context == spec.context => Ok(()),
            _ => Err(invalid_reply()),
        }
    }

    fn default_branch(&self) -> Result<String, ForgeError> {
        match self.exchange(Operation::DefaultBranch)? {
            Reply::DefaultBranch { branch } if !branch.trim().is_empty() => Ok(branch),
            _ => Err(invalid_reply()),
        }
    }

    fn sync_pr_branch(&self, number: u64, target_branch: &str) -> Result<String, ForgeError> {
        match self.exchange(Operation::SyncPrBranch {
            number,
            target_branch: target_branch.to_owned(),
        })? {
            Reply::BranchSynced {
                number: synced,
                target_branch: branch,
                head_sha,
            } if synced == number && branch == target_branch && !head_sha.trim().is_empty() => {
                Ok(head_sha)
            }
            _ => Err(invalid_reply()),
        }
    }

    fn merge_pull_request_strict(
        &self,
        number: u64,
        expected_head_sha: &str,
    ) -> Result<String, ForgeError> {
        match self.exchange(Operation::MergePullRequestStrict {
            number,
            expected_head_sha: expected_head_sha.to_owned(),
        })? {
            Reply::Merged {
                number: merged,
                expected_head_sha: head,
                merge_commit_sha,
            } if merged == number
                && head == expected_head_sha
                && !merge_commit_sha.trim().is_empty() =>
            {
                Ok(merge_commit_sha)
            }
            _ => Err(invalid_reply()),
        }
    }

    fn observe_pull_request(
        &self,
        number: u64,
        needs: PullRequestNeeds,
    ) -> Result<PullRequestObservation, ForgeError> {
        let Reply::Observed { observation } =
            self.exchange(Operation::ObservePullRequest { number, needs })?
        else {
            return Err(invalid_reply());
        };
        check_observation(&observation, number)?;
        Ok(*observation)
    }

    fn reconcile_pull_request(
        &self,
        target: &PullRequestTarget,
        settings: PullRequestSettings,
    ) -> Result<PullRequestObservation, ForgeError> {
        let Reply::Reconciled { observation } = self.exchange(Operation::ReconcilePullRequest {
            target: target.clone(),
            settings,
        })?
        else {
            return Err(invalid_reply());
        };
        check_observation(&observation, target.number)?;
        target.check_open(&observation.record)?;
        if !observation.facts.confirms(&settings)
            || settings.auto_merge == Some(true)
                && (observation.record.draft || observation.facts.wip == Some(true))
        {
            return Err(invalid_reply());
        }
        Ok(*observation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::port::{InMemoryForge, PullRequestState};

    fn program(
        call: impl Fn(Operation) -> Result<Reply, ForgeError> + Send + Sync + 'static,
    ) -> ProgramForge {
        ProgramForge::new(
            BridgeName::parse("alternate").expect("provider"),
            "teams/tools/app".into(),
            || Ok(()),
            call,
        )
    }

    fn spec() -> PullRequestSpec {
        PullRequestSpec {
            head_branch: "work".into(),
            base_branch: "trunk".into(),
            title: "Change".into(),
            body: "Receipt".into(),
            draft: true,
        }
    }

    /// The entire connector contract works without the host knowing its implementation.
    /// Reached by: `crates/forge/src/port.rs`
    #[test]
    fn another_forge_serves_every_operation_through_the_wire_format() {
        let provider = InMemoryForge::new();
        provider.set_repository_url("https://forge.example/teams/tools/app");
        provider.set_default_branch("trunk");
        let backend = provider.clone();
        let forge = program(move |operation| {
            let request = Request {
                token: "private-test-value".into(),
                source: "alternate".into(),
                repository: "teams/tools/app".into(),
                operation,
            };
            let bytes = serde_json::to_vec(&request).unwrap();
            let received: Request = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(received.source, "alternate");
            assert_eq!(received.repository, "teams/tools/app");
            let response = serde_json::to_string(&received.execute(&backend)).unwrap();
            assert!(!response.contains("private-test-value"));
            Ok(serde_json::from_str(&response).unwrap())
        });
        assert_eq!(forge.default_branch().unwrap(), "trunk");
        let pr = forge.open_pull_request(&spec(), "head").unwrap();
        let number = pr.number;
        assert_eq!(forge.get_pull_request(number).unwrap(), pr);
        let updated = forge
            .update_pull_request(number, Some("Updated"), None, Some("next"))
            .unwrap();
        assert_eq!(updated.title, "Updated");
        assert_eq!(updated.body, pr.body);
        let observed = forge
            .observe_pull_request(number, PullRequestNeeds::default())
            .unwrap();
        assert_eq!(observed.record, updated);
        let target = PullRequestTarget {
            number,
            url: pr.url,
            head_branch: pr.head_branch,
            base_branch: pr.base_branch,
            head_sha: "next".into(),
        };
        let settings = PullRequestSettings {
            draft: Some(false),
            wip: Some(false),
            ..Default::default()
        };
        let result = forge.reconcile_pull_request(&target, settings).unwrap();
        assert!(result.facts.confirms(&settings));
        assert!(!result.record.draft);
        forge.post_comment(number, "Review").unwrap();
        assert_eq!(provider.comments_for(number), ["Review"]);
        let check = CommitCheckSpec {
            sha: "next".into(),
            context: "test".into(),
            state: "success".into(),
            description: "Clean".into(),
            workflow_digest: "workflow".into(),
            receipt_digest: "receipt".into(),
        };
        forge.publish_commit_check(number, &check).unwrap();
        assert_eq!(provider.checks_for(number), [check]);
        let head = forge.sync_pr_branch(number, "trunk").unwrap();
        assert!(matches!(
            forge.merge_pull_request_strict(number, "old"),
            Err(ForgeError::Conflict(_))
        ));
        let merged = forge.merge_pull_request_strict(number, &head).unwrap();
        let result = forge.get_pull_request(number).unwrap();
        assert_eq!(result.state, PullRequestState::Merged);
        assert_eq!(result.merge_commit_sha, Some(merged));
        assert!(!forge.uses_synthetic_sync_shas());
    }

    #[test]
    fn credentials_and_diagnostics_never_return_in_failures() {
        for error in [
            ForgeError::Transport("private-test-value".into()),
            ForgeError::AuthRefused("private-test-value".into()),
            ForgeError::Conflict("private-test-value".into()),
        ] {
            let response = serde_json::to_string(&Reply::from(error)).unwrap();
            assert!(!response.contains("private-test-value"));
        }
        for invalid in [
            r#"{"action":"git_credentials"}"#,
            r#"{"action":"shutdown_blocking"}"#,
            r#"{"action":"uses_synthetic_sync_shas"}"#,
            r#"{"action":"default_branch","token":"unexpected"}"#,
            r#"{"action":"get_pull_request","number":2,"token":"unexpected"}"#,
        ] {
            assert!(
                serde_json::from_str::<Operation>(invalid).is_err(),
                "{invalid}"
            );
        }
        assert!(serde_json::from_str::<Request>(r#"{"token":"secret","source":"test","repository":"repo","operation":{"action":"default_branch"},"extra":true}"#).is_err());
        assert!(serde_json::from_str::<Reply>(r#"{"kind":"error","detail":"secret"}"#).is_err());
        for kind in ["auth_refused", "conflict", "transport"] {
            let response = format!(r#"{{"kind":"{kind}","detail":"secret"}}"#);
            assert!(serde_json::from_str::<Reply>(&response).is_err());
        }
    }

    /// Reached by: `crates/forge/src/port.rs`, `crates/domain/src/pull_request.rs`
    #[test]
    fn settings_require_readback_on_the_published_target() {
        let backend = InMemoryForge::new();
        let pr = backend.open_pull_request(&spec(), "head").unwrap();
        let target = PullRequestTarget {
            number: pr.number,
            url: pr.url,
            head_branch: pr.head_branch,
            base_branch: pr.base_branch,
            head_sha: pr.head_sha,
        };
        let observed = backend
            .observe_pull_request(pr.number, PullRequestNeeds::default())
            .unwrap();
        let unchanged = program(move |_| {
            Ok(Reply::Reconciled {
                observation: Box::new(observed.clone()),
            })
        });
        let draft = |draft| PullRequestSettings {
            draft: Some(draft),
            ..Default::default()
        };
        assert!(unchanged
            .reconcile_pull_request(&target, draft(false))
            .is_err());
        let mut retargeted = target;
        retargeted.base_branch = "other".into();
        assert!(unchanged
            .reconcile_pull_request(&retargeted, draft(true))
            .is_err());
        let never = program(|_| panic!("an invalid setting reaches the connector"));
        assert!(never
            .reconcile_pull_request(&retargeted, PullRequestSettings::default())
            .is_err());
        assert!(never.post_comment(0, "body").is_err());
        assert!(never.merge_pull_request_strict(1, "").is_err());
    }

    #[test]
    fn a_different_operation_number_or_revision_cannot_answer_the_request() {
        let mismatch = program(|_| Ok(Reply::CommentPosted { number: 4 }));
        assert!(mismatch.default_branch().is_err());
        assert!(mismatch.post_comment(5, "body").is_err());
        let missing = program(|_| Ok(Reply::NotFound { number: 4 }));
        assert!(matches!(
            missing.get_pull_request(4),
            Err(ForgeError::NotFound { number: 4 })
        ));
        assert!(matches!(
            missing.get_pull_request(5),
            Err(ForgeError::Transport(_))
        ));
        let provider = InMemoryForge::new();
        let record = provider.open_pull_request(&spec(), "old").unwrap();
        let opened = program(move |_| {
            Ok(Reply::Opened {
                record: Box::new(record.clone()),
            })
        });
        assert!(opened.open_pull_request(&spec(), "current").is_err());
        let mut observation = provider
            .observe_pull_request(1, PullRequestNeeds::default())
            .unwrap();
        observation.facts.head_sha = "another".into();
        let stale = program(move |_| {
            Ok(Reply::Observed {
                observation: Box::new(observation.clone()),
            })
        });
        assert!(stale
            .observe_pull_request(1, PullRequestNeeds::default())
            .is_err());
        let merged = program(|_| {
            Ok(Reply::Merged {
                number: 1,
                expected_head_sha: "stale".into(),
                merge_commit_sha: "result".into(),
            })
        });
        assert!(merged.merge_pull_request_strict(1, "current").is_err());
    }
}
