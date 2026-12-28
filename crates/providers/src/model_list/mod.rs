//! What a CLI says it offers: its models, the effort levels of each, and the model a session runs
//! when none is asked for.
//!
//! [`list_models`] asks it as `crate::question` says: launched as a session of the same provider
//! is, so a list names what a session can run. Each CLI answers in its own way, so each has a
//! module with its question and the reading of its answer. Sorting the models into families
//! belongs to `yunta_domain::model`, which does it for every CLI alike.
//!
//! To add a CLI: a module here, an arm in [`list_models`], and what its double prints in
//! `yunta-testkit`.

mod antigravity;
mod claude;
mod codex;

use std::fmt;
use std::time::Duration;

use yunta_domain::config::KnownCli;
use yunta_domain::model::{models, ListedModel, ProviderModels};
use yunta_sandbox::env::SecretRedactor;
use yunta_sandbox::process::ProcessMark;

use crate::launch::ProviderLaunch;
use crate::question::{NoAnswer, Question};

/// 15 s covers the slowest CLI seen: Claude Code takes up to 5.3 s on a quiet machine and
/// Antigravity 4.5 s over the network, and a loaded machine takes about three times as long.
pub const LIST_TIMEOUT: Duration = Duration::from_secs(15);

/// Why a CLI gave no list of models.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoList {
    /// It answered, with no model in it.
    Empty,
    /// It did not answer within the bound.
    TooSlow,
    /// It could not start, refused the question or ended without an answer. In its own words when
    /// it gave any, without secrets or accounts.
    Failed(String),
}

impl fmt::Display for NoList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("it listed none"),
            Self::TooSlow => NoAnswer::TooSlow.fmt(f),
            Self::Failed(why) => f.write_str(why),
        }
    }
}

impl From<NoAnswer> for NoList {
    fn from(why: NoAnswer) -> Self {
        match why {
            NoAnswer::TooSlow => Self::TooSlow,
            NoAnswer::Failed(why) => Self::Failed(why),
        }
    }
}

/// The models one answer names, before they are sorted into families.
#[derive(Debug, Default, PartialEq, Eq)]
struct Offer {
    models: Vec<ListedModel>,
    /// The ID a session runs when none is asked for.
    default: Option<String>,
}

/// Asks `cli`, started as `launch` says, for its models, and waits for at most `bound`.
pub async fn list_models(
    cli: KnownCli,
    launch: &ProviderLaunch,
    process_mark: &ProcessMark,
    redactor: &SecretRedactor,
    bound: Duration,
) -> Result<ProviderModels, NoList> {
    let question = Question {
        launch,
        process_mark,
        redactor,
        bound,
    };
    let asked = async {
        match cli {
            KnownCli::Claude => claude::ask(&question).await,
            KnownCli::Codex => codex::ask(&question).await,
            KnownCli::Antigravity => antigravity::ask(&question).await,
        }
    };
    let offer = question.put(asked).await?;
    if offer.models.is_empty() {
        return Err(NoList::Empty);
    }
    Ok(ProviderModels {
        cli: Some(cli),
        default_model: offer.default,
        models: models(Some(cli), offer.models),
    })
}

/// Puts `default` in the list when the CLI runs a model it does not list, as
/// `claude-opus-5-5[1m]`. It takes the levels of the model its ID is a variant of.
fn join_default(models: &mut Vec<ListedModel>, default: &str) {
    if models.iter().any(|model| model.id == default) {
        return;
    }
    let base = default.split('[').next().unwrap_or(default);
    let base = models.iter().find(|model| model.id == base).cloned();
    models.push(ListedModel {
        id: default.to_owned(),
        name: None,
        newest: false,
        ..base.unwrap_or_default()
    });
}

/// `text` without its surrounding space, or `None` when nothing is left.
fn filled(text: Option<String>) -> Option<String> {
    let text = text?.trim().to_owned();
    (!text.is_empty()).then_some(text)
}
