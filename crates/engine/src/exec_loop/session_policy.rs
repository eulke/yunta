//! What the CLI of one session may do: the files it writes, the commands it runs, and whether a
//! model it moves to goes on with the work.
//!
//! A CLI can move a session to another model by itself. While somebody comes next in the line, a
//! move for a flagged request turns that model down, and so does an organization that does not
//! allow it ([`TurnedDown`]). The switch a driver turns off in its CLI
//! ([`WhenFlagged::HandsOver`]) only spares that request: the rule is here, because not every CLI
//! has one.
//!
//! A driver asks about a model as soon as it reads that its CLI moved, and from a no on it gets
//! nothing: no file, no command, and none of Yunta's own tools. The rejected alternative, to
//! decide when the engine reads the event, let the model write and run commands until the
//! interrupt reached its CLI, because a driver answers what a CLI asks as it reads it.
//!
//! A model that was turned down is no model of the session: nothing of it was taken, and the log
//! says which one it was in why the session ended.

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use yunta_domain::config::provider_name;
use yunta_domain::event::SessionFailureCause;
use yunta_domain::model::{capital, name_of, ExactModel, ProviderModels};
use yunta_domain::policy::OrgPolicy;
use yunta_domain::session_model::{ModelSaid, RelayCause, SessionModel};
use yunta_providers::port::{
    DefaultPolicyBroker, ModelReport, PermissionDecision, PolicyBroker, WhenFlagged,
};

use crate::tools::SessionGate;

/// A model that a CLI moved to by itself and that does not go on with the work of the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TurnedDown {
    /// Its ID. What the turn used counts for it.
    pub(crate) model: String,
    /// Why the session ends.
    pub(crate) cause: SessionFailureCause,
    /// What happened, as the log of a run says it.
    pub(crate) detail: String,
    /// The same for a person, with no code in it.
    pub(crate) words: String,
}

/// The policy of one session, which its driver asks.
pub(crate) struct SessionPolicy {
    files_and_commands: Arc<DefaultPolicyBroker>,
    gate: SessionGate,
    /// What the provider offered as the session opened.
    offered: ProviderModels,
    /// Read at each question, because an organization can change it while a run goes on.
    organization: Arc<Mutex<Option<OrgPolicy>>>,
    when_flagged: WhenFlagged,
    heard: Mutex<Heard>,
}

/// What the driver has heard of the model of its session, ahead of what the engine has read.
struct Heard {
    model: SessionModel,
    turned_down: Option<TurnedDown>,
}

impl SessionPolicy {
    /// The policy of a session that is asked to run `asked`. It closes `gate`, which its tools
    /// hold too.
    pub(crate) fn new(
        files_and_commands: Arc<DefaultPolicyBroker>,
        gate: SessionGate,
        asked: ExactModel,
        offered: ProviderModels,
        organization: Arc<Mutex<Option<OrgPolicy>>>,
        when_flagged: WhenFlagged,
    ) -> Self {
        Self {
            files_and_commands,
            gate,
            offered,
            organization,
            when_flagged,
            heard: Mutex::new(Heard {
                model: SessionModel::asked(asked),
                turned_down: None,
            }),
        }
    }

    /// The model that the session does not go on with, once there is one: its CLI moved to it, or
    /// the organization has forbidden since the one that was there.
    pub(crate) fn turned_down(&self) -> Option<TurnedDown> {
        self.judge(&mut self.heard())
    }

    fn heard(&self) -> MutexGuard<'_, Heard> {
        self.heard.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn judge(&self, heard: &mut Heard) -> Option<TurnedDown> {
        if heard.turned_down.is_none() {
            heard.turned_down = self.turns_down(&heard.model);
        }
        if heard.turned_down.is_some() {
            self.gate.close();
        }
        heard.turned_down.clone()
    }

    /// `report` of a session whose own model is `own`, as the log keeps it: with the name that its
    /// provider's list has for the model, and the level that model runs at when the CLI does not
    /// say it.
    pub(crate) fn said_of(&self, own: &ExactModel, report: ModelReport) -> ModelSaid {
        let listed = self.offered.known_as(&report.model);
        let level = || listed?.effort_for(own.effort.as_deref()).map(str::to_owned);
        ModelSaid {
            effort: report.effort.clone().or_else(level),
            model_name: listed.map_or_else(
                || name_of(own.cli, &report.model),
                |listed| listed.name.clone(),
            ),
            model: report.model,
            instead_of: report.instead_of,
            because: report.because,
        }
    }

    /// Why `session` cannot go on, when the model that runs in the place of its own is one that is
    /// turned down. It is asked of the session's model and not of what its CLI said last, because
    /// a CLI gives the same reason with another ID of the model that already runs.
    fn turns_down(&self, session: &SessionModel) -> Option<TurnedDown> {
        let runs = &session.stand_in()?.model;
        let stand_in = session.stand_in_view()?;
        let moved = stand_in.sentence(&provider_name(&runs.provider, runs.cli), false);
        let turned_down = |cause, detail, words| TurnedDown {
            model: runs.id.clone(),
            cause,
            detail,
            words,
        };
        // First, so that a forbidden model a flagged request leads to counts as flagged.
        let is_flagged = stand_in.because == Some(RelayCause::Flagged);
        if is_flagged && self.when_flagged == WhenFlagged::HandsOver {
            let detail = format!("flagged_request: {moved}");
            return Some(turned_down(
                SessionFailureCause::FlaggedRequest,
                detail,
                moved,
            ));
        }
        let organization = self.organization.lock().ok()?.clone()?;
        let listed = self.offered.known_as(&runs.id);
        let id = listed.map_or(&runs.id, |listed| &listed.id);
        let provider = runs.provider.as_str();
        let refused = organization.check_provider_and_model(provider, runs.cli, Some(id));
        let (rule, message) = refused.err()?;
        let words = format!("{moved} {}", capital(&message));
        let detail = format!("[{rule}] {words}");
        let said = format!("disallowed_model: {detail}");
        let cause = SessionFailureCause::DisallowedModel { stand_in, detail };
        Some(turned_down(cause, said, words))
    }

    /// What `answer` says, unless the session takes nothing more of what its CLI asks.
    fn while_open(&self, answer: impl FnOnce() -> PermissionDecision) -> PermissionDecision {
        if self.gate.is_closed() {
            let reason = SessionGate::CLOSED.to_owned();
            return PermissionDecision::Deny { reason };
        }
        answer()
    }
}

impl PolicyBroker for SessionPolicy {
    fn authorize_model(&self, report: &ModelReport) -> PermissionDecision {
        let mut heard = self.heard();
        let said = self.said_of(heard.model.own(), report.clone());
        heard.model.hears(&said);
        self.judge(&mut heard);
        self.while_open(|| PermissionDecision::Allow)
    }

    fn authorize_read(&self, path: &Path) -> PermissionDecision {
        self.while_open(|| self.files_and_commands.authorize_read(path))
    }

    fn authorize_write(&self, path: &Path) -> PermissionDecision {
        self.while_open(|| self.files_and_commands.authorize_write(path))
    }

    fn authorize_command(&self, command: &str) -> PermissionDecision {
        self.while_open(|| self.files_and_commands.authorize_command(command))
    }

    fn on_file_written(&self, path: &Path) {
        self.files_and_commands.on_file_written(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_views::asked_model;
    use yunta_domain::config::KnownCli;
    use yunta_domain::id::ProviderId;

    /// An organization can change what it allows while a session runs. A model that its CLI had
    /// moved to before gets nothing more then.
    ///
    /// Reached by: `crates/domain/src/policy.rs`, `crates/domain/src/session_model.rs`
    #[test]
    fn a_model_that_runs_already_can_be_forbidden() {
        const HAIKU: &str = "claude-haiku-5-5";
        const OPUS: &str = "claude-opus-5-6";
        let claude = ProviderId::parse("claude").unwrap();
        let organization = Arc::new(Mutex::new(None));
        let policy = SessionPolicy::new(
            Arc::new(DefaultPolicyBroker::new("/tree".into(), &[], Vec::new(), true).unwrap()),
            SessionGate::default(),
            asked_model(&claude, Some(KnownCli::Claude), OPUS, None, None),
            ProviderModels::default(),
            Arc::clone(&organization),
            WhenFlagged::CliChooses,
        );
        let moves = ModelReport {
            instead_of: Some(OPUS.to_owned()),
            because: Some(RelayCause::Overloaded),
            ..ModelReport::of(HAIKU)
        };
        assert_eq!(policy.authorize_model(&moves), PermissionDecision::Allow);
        assert_eq!(policy.turned_down(), None);

        *organization.lock().unwrap() = Some(OrgPolicy {
            models_allow: vec![OPUS.to_owned()],
            ..OrgPolicy::default()
        });
        let turned_down = policy.turned_down().expect("it is forbidden now");
        assert_eq!(turned_down.model, HAIKU);
        let over = PermissionDecision::Deny {
            reason: SessionGate::CLOSED.to_owned(),
        };
        assert_eq!(policy.authorize_command("true"), over);
    }
}
