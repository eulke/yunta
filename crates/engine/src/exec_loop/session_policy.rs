//! What the CLI of one session may do: the files it writes, the commands it runs, and whether the
//! model that runs goes on with the work.
//!
//! A CLI can move a session to another model by itself. While somebody comes next in the line, a
//! move for a flagged request turns that model down, and so does an organization that does not
//! allow it ([`TurnedDown`]). The switch a driver turns off in its CLI
//! ([`WhenFlagged::HandsOver`]) only spares that request: the rule is here, because not every CLI
//! has one.
//!
//! An organization can also forbid the model a session was asked for while it runs. The engine
//! asks again before each turn, and that one gets no other: the visit fails as one that could not
//! open its first session.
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
use yunta_domain::model::{capital, name_of, names_a_model, ExactModel, ProviderModels};
use yunta_domain::policy::OrgPolicy;
use yunta_domain::session_model::{ModelSaid, RelayCause, SessionModel};
use yunta_providers::port::{
    DefaultPolicyBroker, ModelReport, PermissionDecision, PolicyBroker, WhenFlagged,
};

use crate::tools::SessionGate;

/// A model that does not go on with the work of the session: one that its CLI moved to by itself,
/// or its own.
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
    /// The ID of the model the session was asked to run.
    asked: String,
    /// What the provider offered as the session opened.
    offered: ProviderModels,
    /// Read before each turn and at each model that its CLI names, because an organization can
    /// change it while a run goes on.
    organization: Arc<yunta_blocking::Mutex<Option<OrgPolicy>>>,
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
        organization: Arc<yunta_blocking::Mutex<Option<OrgPolicy>>>,
        when_flagged: WhenFlagged,
    ) -> Self {
        Self {
            files_and_commands,
            gate,
            asked: asked.id.clone(),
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

    /// Why `session` cannot go on with the model that runs. It is asked of the session's model and
    /// not of what its CLI said last, because a CLI gives the same reason with another ID of the
    /// model that already runs.
    fn turns_down(&self, session: &SessionModel) -> Option<TurnedDown> {
        let runs = session.now();
        let Some(stand_in) = session.stand_in_view() else {
            let (rule, message) = self.forbids(runs, self.judged_by(runs))?;
            let detail = format!("[{rule}] {message}");
            return Some(TurnedDown {
                model: runs.id.clone(),
                cause: SessionFailureCause::PolicyRefused {
                    rule: rule.to_string(),
                    detail: message.clone(),
                },
                detail,
                words: capital(&message),
            });
        };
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
        let (rule, message) = self.forbids(runs, self.listed(&runs.id))?;
        let words = format!("{moved} {}", capital(&message));
        let detail = format!("[{rule}] {words}");
        let said = format!("disallowed_model: {detail}");
        let cause = SessionFailureCause::DisallowedModel { stand_in, detail };
        Some(turned_down(cause, said, words))
    }

    /// The rule of the organization against `id`, which is of the provider of `runs`, and what it
    /// says.
    fn forbids(&self, runs: &ExactModel, id: &str) -> Option<(&'static str, String)> {
        let organization = self.organization.lock().ok()?.clone()?;
        let provider = runs.provider.as_str();
        let judged = organization.check_provider_and_model(provider, runs.cli, Some(id));
        judged.err()
    }

    /// The ID the organization judges `own` by, the model the session was asked for: what it was
    /// asked by, as when the session opened. A family or the provider's default is the model its
    /// CLI named since, unless that is the alias of a gateway, which nobody can place.
    fn judged_by<'a>(&'a self, own: &'a ExactModel) -> &'a str {
        let says_which = |id: &str| names_a_model(own.cli, id);
        if says_which(&self.asked) || !says_which(&own.id) {
            return &self.asked;
        }
        self.listed(&own.id)
    }

    /// `id` as the list of its provider writes it.
    fn listed<'a>(&'a self, id: &'a str) -> &'a str {
        let listed = self.offered.known_as(id);
        listed.map_or(id, |listed| &listed.id)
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
    use yunta_domain::model::{models, ListedModel};

    const HAIKU: &str = "claude-haiku-5-5";
    const OPUS: &str = "claude-opus-5-6";

    /// What Claude Code asks for as `model`, at the level Extra high.
    fn asked(model: &str) -> ExactModel {
        let claude = ProviderId::parse("claude").unwrap();
        let level = Some("xhigh".to_owned());
        asked_model(&claude, Some(KnownCli::Claude), model, None, level)
    }

    /// The policy of a session that is asked for `model`, under `organization`.
    fn of_a_session(
        model: &str,
        organization: &Arc<yunta_blocking::Mutex<Option<OrgPolicy>>>,
    ) -> SessionPolicy {
        let levels = |all: &[&str]| Some(all.iter().map(ToString::to_string).collect());
        let listed = |id: &str, efforts| ListedModel {
            id: id.to_owned(),
            efforts,
            default_effort: Some("high".to_owned()),
            ..ListedModel::default()
        };
        let offered = vec![
            listed(OPUS, levels(&["high", "xhigh"])),
            listed(HAIKU, levels(&["low", "high"])),
        ];
        let cli = Some(KnownCli::Claude);
        SessionPolicy::new(
            Arc::new(DefaultPolicyBroker::new(
                "/tree".into(),
                &[],
                Vec::new(),
                true,
            )),
            SessionGate::default(),
            asked(model),
            ProviderModels {
                cli,
                models: models(cli, offered),
                ..ProviderModels::default()
            },
            Arc::clone(organization),
            WhenFlagged::CliChooses,
        )
    }

    fn allows(model: &str) -> Option<OrgPolicy> {
        Some(OrgPolicy {
            models_allow: vec![model.to_owned()],
            ..OrgPolicy::default()
        })
    }

    /// A CLI that moves to another model keeps the level it was asked for, as far as that model
    /// has it, and does not say so. A level nobody can tell is left out.
    ///
    /// Reached by: `crates/domain/src/model.rs`, `crates/providers/src/claude.rs`
    #[test]
    fn a_stand_in_is_told_at_a_level_it_has() {
        let policy = of_a_session(OPUS, &Arc::default());
        for (model, level) in [
            (OPUS, Some("xhigh")),
            (HAIKU, Some("high")),
            ("claude-haiku-5-5-20260929", Some("high")),
            ("claude-opus-4-8", None),
        ] {
            let said = policy.said_of(&asked(OPUS), ModelReport::of(model));
            assert_eq!(said.effort.as_deref(), level, "{model}");
        }
        let says_it = ModelReport {
            effort: Some("low".to_owned()),
            ..ModelReport::of(HAIKU)
        };
        let said = policy.said_of(&asked(OPUS), says_it);
        assert_eq!(said.effort.as_deref(), Some("low"));
    }

    /// An organization can change what it allows while a session runs. A model that its CLI had
    /// moved to before gets nothing more then.
    ///
    /// Reached by: `crates/domain/src/policy.rs`, `crates/domain/src/session_model.rs`
    #[test]
    fn a_model_that_runs_already_can_be_forbidden() {
        let organization = Arc::new(yunta_blocking::Mutex::new(None));
        let policy = of_a_session(OPUS, &organization);
        let moves = ModelReport {
            instead_of: Some(OPUS.to_owned()),
            because: Some(RelayCause::Overloaded),
            ..ModelReport::of(HAIKU)
        };
        assert_eq!(policy.authorize_model(&moves), PermissionDecision::Allow);
        assert_eq!(policy.turned_down(), None);

        *organization.lock().unwrap() = allows(OPUS);
        let turned_down = policy.turned_down().expect("it is forbidden now");
        assert_eq!(turned_down.model, HAIKU);
        let over = PermissionDecision::Deny {
            reason: SessionGate::CLOSED.to_owned(),
        };
        assert_eq!(policy.authorize_command("true"), over);
    }

    /// The model a session was asked for is judged as when it opened, by the ID it was asked by.
    /// When that says no version, by the one its CLI names. The alias of a gateway names none, so
    /// a session that could open goes on.
    ///
    /// Reached by: `crates/domain/src/policy.rs`, `crates/domain/src/model.rs`
    #[test]
    fn a_session_goes_on_while_its_own_model_is_allowed() {
        for (asked, named, allowed, goes_on) in [
            (OPUS, None, OPUS, true),
            (OPUS, None, HAIKU, false),
            (OPUS, None, "codex/*", false),
            (OPUS, Some("claude-opus-5-6-20260929"), OPUS, true),
            ("opus", Some(OPUS), OPUS, true),
            ("opus", Some(OPUS), "opus", true),
            ("opus", Some(OPUS), HAIKU, false),
            ("opus", Some("corp-large"), "opus", true),
            ("opus", Some("corp-large"), HAIKU, false),
            ("auto", Some(OPUS), OPUS, true),
            ("auto", Some("corp-large"), "claude/*", true),
        ] {
            let case = format!("{asked}, {named:?}, under {allowed}");
            let organization = Arc::new(yunta_blocking::Mutex::new(None));
            let policy = of_a_session(asked, &organization);
            if let Some(named) = named {
                let answers = policy.authorize_model(&ModelReport::of(named));
                assert_eq!(answers, PermissionDecision::Allow, "{case}");
            }
            *organization.lock().unwrap() = allows(allowed);
            let turned_down = policy.turned_down();
            assert_eq!(turned_down.is_none(), goes_on, "{case}: {turned_down:?}");
            let hands_over = turned_down.is_some_and(|it| it.cause.hands_over());
            assert!(
                !hands_over,
                "{case}: nobody takes the place of a forbidden model"
            );
        }
    }
}
