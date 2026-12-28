//! Why a provider has no new list of models, and what a reader is told of it.

use yunta_providers::model_list::NoList;

use crate::cli_answers::NoLaunch;

/// Why a provider has no new list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NoNewList {
    /// Nobody asked it yet.
    Unasked,
    /// The configuration names the program that would answer, and nobody asked it yet.
    CommandUnasked,
    /// Its agent has no question for its models.
    ListsNone,
    /// The machine has no such program.
    NotInstalled,
    /// Yunta's gateway mints a credential for a run's session and for nothing else.
    GatewayOfRuns,
    TooSlow,
    Empty,
    /// In the words of the CLI, or of the check that stopped its launch.
    Failed(String),
}

impl From<NoList> for NoNewList {
    fn from(why: NoList) -> Self {
        match why {
            NoList::Empty => Self::Empty,
            NoList::TooSlow => Self::TooSlow,
            NoList::Failed(why) => Self::Failed(why),
        }
    }
}

impl From<NoLaunch> for NoNewList {
    fn from(why: NoLaunch) -> Self {
        match why {
            NoLaunch::GatewayOfRuns => Self::GatewayOfRuns,
            NoLaunch::Failed(why) => Self::Failed(why),
        }
    }
}

impl NoNewList {
    /// What a reader of the list of `provider` is told. A remote one learns what happened and
    /// nothing in the words of this machine, which can name its paths.
    pub(super) fn note(&self, provider: &str, remote: bool) -> String {
        match (self, remote) {
            (Self::Unasked, false) => format!("Look for new models to list what {provider} offers."),
            (Self::CommandUnasked, false) => {
                "Look for new models to list what this command offers.".to_owned()
            }
            (Self::Unasked | Self::CommandUnasked, true) => format!(
                "The models of {provider} are listed once someone looks for them on the machine that runs Yunta."
            ),
            (Self::ListsNone, _) => format!(
                "{provider} does not list its models, so they appear here as its sessions run them."
            ),
            (Self::GatewayOfRuns, _) => format!(
                "{provider} runs through Yunta's gateway, which serves only runs, so its models appear here as sessions run them."
            ),
            (Self::NotInstalled, false) => {
                format!("Install {provider} on this machine to list its models.")
            }
            (Self::NotInstalled, true) => {
                format!("Install {provider} on the machine that runs Yunta to list its models.")
            }
            (Self::TooSlow, _) => {
                format!("{provider} did not answer in time: look for new models to ask it again.")
            }
            (Self::Empty, _) => format!(
                "{provider} listed no models: check that it is signed in, then look for new models."
            ),
            (Self::Failed(why), false) => format!(
                "{provider} did not list its models: {}.",
                why.trim_end_matches('.')
            ),
            (Self::Failed(_), true) => {
                format!("{provider} did not list its models on the machine that runs Yunta.")
            }
        }
    }
}
