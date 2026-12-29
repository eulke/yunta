//! The model of one session: the one it was asked to run, and the ones its CLI put in its place.
//!
//! A CLI can go on with another model by itself: Claude Code and Codex after a flagged request,
//! Claude Code also along a chain of fallbacks the person configured, and an agent whenever it
//! likes. The log keeps what it said, as it said it ([`ModelSaid`]), and [`SessionModel::hears`]
//! is the one reading of it, the same while the session runs and years later. Every screen, count
//! and rule asks a [`SessionModel`].
//!
//! The rejected alternative, a log that keeps the reading, could never put a wrong one right:
//! which IDs are one model is [`same_model`]'s to say, and it learns.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::event::SessionFailureCause;
use crate::model::{name_of, names_a_model, same_model, ExactModel};

/// Why a model stopped answering and another one took its place, whether its CLI says it or Yunta
/// does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RelayCause {
    /// A request was flagged as unsafe, and the model does not take those.
    Flagged,
    /// The account cannot use the model.
    Unavailable,
    /// The model has more requests than it can answer.
    Overloaded,
    /// The model did not answer, or its server failed.
    Down,
    /// The account has no quota left.
    OutOfQuota,
    /// The organization does not allow the model.
    NotAllowed,
    /// The session ended on anything else.
    CouldNotStart,
}

impl RelayCause {
    /// What a screen shows beside the two models.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Flagged => "flagged request",
            Self::Unavailable => "not available",
            Self::Overloaded => "overloaded",
            Self::Down => "no answer",
            Self::OutOfQuota => "out of quota",
            Self::NotAllowed => "not allowed",
            Self::CouldNotStart => "could not start",
        }
    }

    /// What people read after the name of the model that stopped.
    #[must_use]
    pub const fn words(self) -> &'static str {
        match self {
            Self::Flagged => "does not take requests flagged as unsafe",
            Self::Unavailable => "is not available on this account",
            Self::Overloaded => "is overloaded",
            Self::Down => "did not answer",
            Self::OutOfQuota => "ran out of quota",
            Self::NotAllowed => "is not allowed by the organization",
            Self::CouldNotStart => "could not start",
        }
    }
}

impl From<&SessionFailureCause> for RelayCause {
    /// Why the work of a session that `cause` ended went on with another model.
    fn from(cause: &SessionFailureCause) -> Self {
        match cause {
            SessionFailureCause::FlaggedRequest => Self::Flagged,
            SessionFailureCause::QuotaExhausted => Self::OutOfQuota,
            SessionFailureCause::RefusedAuthentication | SessionFailureCause::RefusedModel => {
                Self::Unavailable
            }
            SessionFailureCause::DisallowedModel { .. } => Self::NotAllowed,
            SessionFailureCause::Died
            | SessionFailureCause::Silent
            | SessionFailureCause::StartupTimeout
            | SessionFailureCause::ProcessSpawnFailed
            | SessionFailureCause::SandboxRefused { .. }
            | SessionFailureCause::PolicyRefused { .. }
            | SessionFailureCause::TurnTruncated
            | SessionFailureCause::PromptRenderFailed { .. }
            | SessionFailureCause::ProcessExited { .. }
            | SessionFailureCause::RefusedFinal { .. }
            | SessionFailureCause::Unreachable
            | SessionFailureCause::ContextExhausted
            | SessionFailureCause::Limit { .. }
            | SessionFailureCause::UntrustedCertificate { .. }
            | SessionFailureCause::LoginAccountChanged { .. } => Self::CouldNotStart,
        }
    }
}

/// What a CLI said of the model that answers in its session from there on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ModelSaid {
    /// The ID, as the CLI or its gateway writes it.
    pub model: String,
    /// What people call it.
    pub model_name: String,
    /// The level it runs at. Absent when nobody knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// The ID of the model it runs in place of, when the CLI says that it replaced one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instead_of: Option<String>,
    /// Why, when the CLI says it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub because: Option<RelayCause>,
}

/// The model that could not go on, and why, in a session that runs in its place.
///
/// Not a [`StandInView`], which the CLI of one session puts there by itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TookOverView {
    /// What people call it: `Haiku 5.5`.
    pub from: String,
    pub because: RelayCause,
}

/// A model that a CLI put in the place of a session's own, in the words people read.
///
/// Not the fallback of a role, which Yunta launches in a session of its own ([`TookOverView`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StandInView {
    /// What people call it: `Opus 4.8`.
    pub model_name: String,
    /// The level it runs at. Absent when nobody knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// What people call the one it replaced: `Fable 5.2`.
    pub from: String,
    /// What kept that one from answering. Absent when the CLI gave no reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub because: Option<RelayCause>,
}

impl StandInView {
    /// Whether both are one model in the place of the same other one. A CLI can say why, or at
    /// what level, after the first words of it, so neither tells them apart.
    #[must_use]
    pub fn is_same_model(&self, other: &Self) -> bool {
        (&self.model_name, &self.from) == (&other.model_name, &other.from)
    }

    /// What happened, in whole sentences. `cli` is what people call the CLI that chose this model,
    /// and `is_back` says that the session's own model answers again.
    #[must_use]
    pub fn sentence(&self, cli: &str, is_back: bool) -> String {
        let Self {
            model_name, from, ..
        } = self;
        let Some(because) = self.because else {
            return format!(
                "{cli} answered with {model_name} in place of {from} and gave no reason."
            );
        };
        let once = if is_back { " for this one" } else { "" };
        let because = because.words();
        format!("{from} {because}. {cli} chose {model_name}{once}.")
    }
}

/// The model of one session, read from what its CLI said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionModel {
    own: ExactModel,
    named: bool,
    stand_in: Option<StandIn>,
    earlier: Vec<StandIn>,
    /// What its CLI said since the model that runs last changed, each once.
    heard: Vec<ModelSaid>,
}

/// A model that ran in the place of a session's own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandIn {
    pub model: ExactModel,
    /// What people call the one it replaced.
    pub from: String,
    /// Absent when the CLI does not say, or its reason is not evidence.
    pub because: Option<RelayCause>,
}

impl SessionModel {
    /// A session that was asked to run `own` and whose CLI said nothing yet.
    #[must_use]
    pub const fn asked(own: ExactModel) -> Self {
        Self {
            own,
            named: false,
            stand_in: None,
            earlier: Vec::new(),
            heard: Vec::new(),
        }
    }

    /// Whether `said` changes what this session says of its model, or is something its CLI did not
    /// say since that model last changed. The log keeps nothing else.
    #[must_use]
    pub fn is_news(&self, said: &ModelSaid) -> bool {
        let mut after = self.clone();
        after.hears(said);
        let reads = |it: Self| (it.own, it.named, it.stand_in, it.earlier);
        reads(after) != reads(self.clone()) || !self.heard.contains(said)
    }

    /// Takes in what the CLI said. What cannot be told from it, as with the name a gateway gives
    /// a model, changes nothing: a swap that never happened misleads as much as a silent one.
    pub fn hears(&mut self, said: &ModelSaid) {
        let ran = self.now().id.clone();
        self.reads(said);
        if self.now().id != ran {
            self.heard.clear();
        }
        if !self.heard.contains(said) {
            self.heard.push(said.clone());
        }
    }

    fn reads(&mut self, said: &ModelSaid) {
        let cli = self.own.cli;
        let same = |one: &ExactModel| same_model(cli, &one.id, &said.model);
        let claims_a_swap = said.instead_of.is_some() || said.because.is_some();
        let said_names = |one: &ExactModel| !claims_a_swap && !names_a_model(cli, &one.id);

        // The first swap says what `opus` or `auto` stood for.
        let stood_for = said.instead_of.as_ref().filter(|id| {
            self.stand_in.is_none() && !names_a_model(cli, &self.own.id) && names_a_model(cli, id)
        });
        if let Some(id) = stood_for {
            self.own.id.clone_from(id);
            self.own.name = name_of(cli, id);
        }

        if self.stand_in.is_none() && said_names(&self.own) {
            self.named = names_a_model(cli, &said.model);
            take_name(&mut self.own, said);
        } else if same(self.now()) == Some(true) {
            let from = said.instead_of.as_deref().map(|id| self.name_for(id));
            match &mut self.stand_in {
                Some(stand_in) => {
                    stand_in.from = from.unwrap_or_else(|| std::mem::take(&mut stand_in.from));
                    stand_in.because = said.because.or(stand_in.because);
                    take_level(&mut stand_in.model, said);
                }
                None => {
                    self.named = true;
                    take_level(&mut self.own, said);
                }
            }
        } else if same(&self.own) == Some(true) {
            self.named = true;
            take_level(&mut self.own, said);
            self.runs(None);
        } else if let Some(mut stand_in) = self.stand_in.take_if(|it| said_names(&it.model)) {
            take_name(&mut stand_in.model, said);
            self.runs(Some(stand_in));
        } else if claims_a_swap || same(self.now()) == Some(false) {
            let ran_before = self.earlier.iter().find(|it| same(&it.model) == Some(true));
            let next = match ran_before.filter(|_| !claims_a_swap) {
                Some(again) => {
                    let mut again = again.clone();
                    take_level(&mut again.model, said);
                    again
                }
                None => StandIn {
                    model: ExactModel {
                        id: said.model.clone(),
                        name: said.model_name.clone(),
                        effort: said.effort.clone(),
                        ..self.own.clone()
                    },
                    from: said
                        .instead_of
                        .as_deref()
                        .map_or_else(|| self.own.name.clone(), |id| self.name_for(id)),
                    because: said.because,
                },
            };
            self.runs(Some(next));
        }
    }

    /// The model that runs, the stand-in when there is one.
    #[must_use]
    pub fn now(&self) -> &ExactModel {
        self.stand_in.as_ref().map_or(&self.own, |it| &it.model)
    }

    /// The model the session was asked to run: what a plain retry launches again.
    #[must_use]
    pub const fn own(&self) -> &ExactModel {
        &self.own
    }

    #[must_use]
    pub const fn stand_in(&self) -> Option<&StandIn> {
        self.stand_in.as_ref()
    }

    /// The stand-ins that do not run now, each once, in the order they stopped.
    #[must_use]
    pub fn earlier(&self) -> &[StandIn] {
        &self.earlier
    }

    /// The models another one took the place of, the session's own first, each with why as far as its
    /// CLI said it that time.
    pub fn replaced(&self) -> impl Iterator<Item = (&ExactModel, Option<RelayCause>)> {
        let own = self.stand_in.is_some().then_some(&self.own);
        let earlier = self.earlier.iter().map(|it| &it.model);
        let stopped = own.into_iter().chain(earlier);
        stopped.map(|model| (model, self.why_replaced(model)))
    }

    fn why_replaced(&self, model: &ExactModel) -> Option<RelayCause> {
        let mut last_first = self.stand_in.iter().chain(self.earlier.iter().rev());
        last_first.find(|it| it.from == model.name)?.because
    }

    /// The stand-in that runs, as people read it. In a session that ended, the one that ran last.
    #[must_use]
    pub fn stand_in_view(&self) -> Option<StandInView> {
        self.stand_in.as_ref().map(Self::view)
    }

    /// The stand-ins that do not run now, as people read them.
    #[must_use]
    pub fn earlier_views(&self) -> Vec<StandInView> {
        self.earlier.iter().map(Self::view).collect()
    }

    fn view(stand_in: &StandIn) -> StandInView {
        StandInView {
            model_name: stand_in.model.name.clone(),
            effort: stand_in.model.effort.clone(),
            from: stand_in.from.clone(),
            because: stand_in.because,
        }
    }

    /// Whether the CLI said which model runs now, by an ID that says which one it is.
    #[must_use]
    pub fn is_named(&self) -> bool {
        match &self.stand_in {
            Some(stand_in) => names_a_model(self.own.cli, &stand_in.model.id),
            None => self.named,
        }
    }

    /// `next` runs from here on, or the session's own model.
    fn runs(&mut self, next: Option<StandIn>) {
        let stopped = std::mem::replace(&mut self.stand_in, next);
        self.earlier.extend(stopped);
        let (cli, now) = (self.own.cli, self.now().id.clone());
        self.earlier
            .retain(|it| same_model(cli, &it.model.id, &now) != Some(true));
    }

    /// What people call the model `id` that the CLI says it replaced: the name it ran by, when it
    /// is one of this session.
    fn name_for(&self, id: &str) -> String {
        let cli = self.own.cli;
        let stand_ins = self.stand_in.iter().chain(&self.earlier);
        let mut ran = std::iter::once(&self.own).chain(stand_ins.map(|it| &it.model));
        let is_it = |one: &&ExactModel| same_model(cli, &one.id, id) == Some(true);
        ran.find(is_it)
            .map_or_else(|| name_of(cli, id), |one| one.name.clone())
    }
}

fn take_name(model: &mut ExactModel, said: &ModelSaid) {
    model.id.clone_from(&said.model);
    model.name.clone_from(&said.model_name);
    take_level(model, said);
}

fn take_level(model: &mut ExactModel, said: &ModelSaid) {
    if said.effort.is_some() {
        model.effort.clone_from(&said.effort);
    }
}

#[cfg(test)]
mod tests {
    use yunta_provider_catalog::KnownCli;

    use super::*;
    use crate::id::ProviderId;

    const OPUS: &str = "claude-opus-5-6";
    const HAIKU: &str = "claude-haiku-5-5";

    fn said(model: &str) -> ModelSaid {
        ModelSaid {
            model: model.to_owned(),
            model_name: name_of(Some(KnownCli::Claude), model),
            effort: None,
            instead_of: None,
            because: None,
        }
    }

    fn swapped(model: &str, instead_of: &str, because: Option<RelayCause>) -> ModelSaid {
        ModelSaid {
            instead_of: Some(instead_of.to_owned()),
            because,
            ..said(model)
        }
    }

    fn at(level: &str, said: ModelSaid) -> ModelSaid {
        ModelSaid {
            effort: Some(level.to_owned()),
            ..said
        }
    }

    /// A session asked for `id` at the level High, after its CLI said each of `all`.
    fn after(id: &str, all: &[ModelSaid]) -> SessionModel {
        let mut session = SessionModel::asked(ExactModel {
            provider: ProviderId::parse("claude").unwrap(),
            cli: Some(KnownCli::Claude),
            id: id.to_owned(),
            name: name_of(Some(KnownCli::Claude), id),
            effort: Some("high".to_owned()),
        });
        all.iter().for_each(|each| session.hears(each));
        session
    }

    /// `session` in one line: what runs, `?` when its CLI did not name it, what it replaced and
    /// why, and the stand-ins before it.
    fn read(session: &SessionModel) -> String {
        let why = |it: &StandIn| match it.because {
            Some(cause) => format!(" for {}, {}", it.from, cause.words()),
            None => format!(" for {}", it.from),
        };
        let mut line = session.now().to_string();
        if !session.is_named() {
            line.push('?');
        }
        line.extend(session.stand_in().map(why));
        let earlier = session.earlier().iter();
        line.extend(earlier.map(|it| format!("; {}{}", it.model.name, why(it))));
        line
    }

    #[test]
    fn a_session_runs_the_model_its_cli_last_named() {
        use RelayCause::{Down, Flagged, Unavailable};
        let sonnet = "claude-sonnet-5-6";
        let gone = || swapped(HAIKU, OPUS, Some(Unavailable));
        for (case, asked, all, expected) in [
            ("nobody said a thing", OPUS, vec![], "Opus 5.6 · High?"),
            (
                "the CLI names its own model",
                OPUS,
                vec![said(OPUS)],
                "Opus 5.6 · High",
            ),
            (
                "by its dated ID",
                OPUS,
                vec![said("claude-opus-5-6-20260115")],
                "Opus 5.6 · High",
            ),
            (
                "what `auto` stands for",
                "auto",
                vec![said(OPUS)],
                "Opus 5.6 · High",
            ),
            (
                "what a family stands for",
                "opus",
                vec![said(OPUS)],
                "Opus 5.6 · High",
            ),
            (
                "an alias that stands for another",
                "corp-default",
                vec![said("corp-large")],
                "Corp Large · High?",
            ),
            (
                "an alias, then the model behind it",
                "corp-default",
                vec![said("corp-default"), said(OPUS)],
                "Opus 5.6 · High",
            ),
            (
                "a swap with its reason",
                OPUS,
                vec![said(OPUS), at("low", gone())],
                "Haiku 5.5 · Low for Opus 5.6, is not available on this account",
            ),
            (
                "a swap nobody tells",
                OPUS,
                vec![said(OPUS), said(HAIKU)],
                "Haiku 5.5 for Opus 5.6",
            ),
            (
                "the name of a gateway",
                OPUS,
                vec![said(OPUS), said("corp-default")],
                "Opus 5.6 · High",
            ),
            (
                "a name of a gateway that the CLI says it moved to",
                OPUS,
                vec![swapped("corp-small", OPUS, None)],
                "Corp Small? for Opus 5.6",
            ),
            (
                "that name, then the model behind it",
                OPUS,
                vec![swapped("corp-small", OPUS, Some(Down)), said(HAIKU)],
                "Haiku 5.5 for Opus 5.6, did not answer",
            ),
            (
                "the answer names the stand-in again",
                OPUS,
                vec![gone(), said("claude-haiku-5-5-20251001")],
                "Haiku 5.5 for Opus 5.6, is not available on this account",
            ),
            (
                "the reason comes after the name",
                OPUS,
                vec![said(HAIKU), swapped(HAIKU, OPUS, Some(Flagged))],
                "Haiku 5.5 for Opus 5.6, does not take requests flagged as unsafe",
            ),
            (
                "back on its own",
                OPUS,
                vec![gone(), said(OPUS)],
                "Opus 5.6 · High; Haiku 5.5 for Opus 5.6, is not available on this account",
            ),
            (
                "back by a message that says what it replaces",
                OPUS,
                vec![said(HAIKU), swapped(OPUS, HAIKU, None)],
                "Opus 5.6 · High; Haiku 5.5 for Opus 5.6",
            ),
            (
                "the same stand-in in every turn",
                OPUS,
                vec![gone(), said(OPUS), gone(), said(OPUS), gone()],
                "Haiku 5.5 for Opus 5.6, is not available on this account",
            ),
            (
                "a swap that says what a family stood for, and back on it",
                "opus",
                vec![swapped(HAIKU, OPUS, Some(Flagged)), said(OPUS)],
                "Opus 5.6 · High; Haiku 5.5 for Opus 5.6, does not take requests flagged as unsafe",
            ),
            (
                "a swap that says what `auto` stood for",
                "auto",
                vec![swapped(HAIKU, OPUS, None), said(OPUS)],
                "Opus 5.6 · High; Haiku 5.5 for Opus 5.6",
            ),
            (
                "one stand-in after another",
                OPUS,
                vec![
                    swapped(sonnet, OPUS, Some(Down)),
                    swapped(HAIKU, sonnet, Some(Unavailable)),
                ],
                "Haiku 5.5 for Sonnet 5.6, is not available on this account; \
                 Sonnet 5.6 for Opus 5.6, did not answer",
            ),
            (
                "back on the stand-in that ran before the last one",
                OPUS,
                vec![
                    swapped(sonnet, OPUS, Some(Flagged)),
                    swapped(HAIKU, sonnet, Some(Down)),
                    said(sonnet),
                ],
                "Sonnet 5.6 for Opus 5.6, does not take requests flagged as unsafe; \
                 Haiku 5.5 for Sonnet 5.6, did not answer",
            ),
        ] {
            assert_eq!(read(&after(asked, &all)), expected, "{case}");
        }
    }

    /// Claude Code can name one stand-in by two IDs, one in its notice and one in the answers, and
    /// says both again in every turn.
    #[test]
    fn what_a_cli_repeats_is_kept_once() {
        use RelayCause::{Down, Flagged};
        let dated = said("claude-haiku-5-5-20251001");
        let mut session = after(OPUS, &[]);
        for (case, each, is_news) in [
            ("its own model", said(OPUS), true),
            ("the same, in the next turn", said(OPUS), false),
            ("the notice", swapped(HAIKU, OPUS, Some(Down)), true),
            ("the answers", dated.clone(), true),
            ("the notice again", swapped(HAIKU, OPUS, Some(Down)), false),
            ("the answers again", dated.clone(), false),
            ("another reason", swapped(HAIKU, OPUS, Some(Flagged)), true),
            ("the first reason", swapped(HAIKU, OPUS, Some(Down)), true),
            ("back on its own", said(OPUS), true),
            (
                "the notice, once more",
                swapped(HAIKU, OPUS, Some(Down)),
                true,
            ),
            ("a name nobody can place", said("corp-default"), true),
            ("that name again", said("corp-default"), false),
        ] {
            assert_eq!(session.is_news(&each), is_news, "{case}");
            if is_news {
                session.hears(&each);
            }
        }
    }

    #[test]
    fn a_stand_in_tells_what_happened() {
        let told = |because, is_back| {
            let said = swapped(HAIKU, OPUS, because);
            let view = after(OPUS, &[said]).stand_in_view().unwrap();
            view.sentence("Claude Code", is_back)
        };
        for (because, is_back, expected) in [
            (
                Some(RelayCause::Flagged),
                false,
                "Opus 5.6 does not take requests flagged as unsafe. Claude Code chose Haiku 5.5.",
            ),
            (
                Some(RelayCause::Overloaded),
                true,
                "Opus 5.6 is overloaded. Claude Code chose Haiku 5.5 for this one.",
            ),
            (
                None,
                false,
                "Claude Code answered with Haiku 5.5 in place of Opus 5.6 and gave no reason.",
            ),
        ] {
            assert_eq!(told(because, is_back), expected);
        }
    }

    #[test]
    fn a_stand_in_says_its_level_when_somebody_knows_it() {
        for (said, shown) in [
            (at("high", said(HAIKU)), Some("high")),
            (at("low", said(HAIKU)), Some("low")),
            (said(HAIKU), None),
        ] {
            let view = after(OPUS, std::slice::from_ref(&said)).stand_in_view();
            assert_eq!(view.unwrap().effort.as_deref(), shown, "{said:?}");
        }
    }

    /// Why a model stopped is what the one that took its place says, the last time that it did.
    /// One that stopped because the model before it came back gives no reason of its own.
    #[test]
    fn a_model_that_another_one_replaced_says_why() {
        use RelayCause::{Flagged, Overloaded, Unavailable};
        const SONNET: &str = "claude-sonnet-5-6";
        let little = ModelSaid {
            model_name: "The little one".to_owned(),
            ..swapped(HAIKU, OPUS, Some(Unavailable))
        };
        let flagged = swapped(HAIKU, OPUS, Some(Flagged));
        for (heard, expected) in [
            (vec![said(OPUS)], vec![]),
            (vec![flagged.clone()], vec![("Opus 5.6", Some(Flagged))]),
            (
                vec![little, swapped(SONNET, HAIKU, Some(Overloaded))],
                vec![
                    ("Opus 5.6", Some(Unavailable)),
                    ("The little one", Some(Overloaded)),
                ],
            ),
            // Its own model answered again after it.
            (vec![flagged.clone(), said(OPUS)], vec![("Haiku 5.5", None)]),
            (
                vec![flagged, said(OPUS), said(SONNET)],
                vec![("Opus 5.6", None), ("Haiku 5.5", None)],
            ),
        ] {
            let session = after(OPUS, &heard);
            let replaced = session.replaced();
            let replaced: Vec<_> = replaced.map(|(it, why)| (it.name.as_str(), why)).collect();
            assert_eq!(replaced, expected, "{heard:?}");
        }
    }

    /// The model a plain retry launches is the one the session was asked for, whatever ran.
    #[test]
    fn a_stand_in_leaves_the_sessions_own_model_as_it_was() {
        let session = after(OPUS, &[said(HAIKU)]);
        assert_eq!(session.own().id, OPUS);
        assert_eq!(session.now().id, HAIKU);
        assert_eq!(session.now().effort, None, "nobody said a level");
    }
}
