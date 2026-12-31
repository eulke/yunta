//! The model picker's script, and what a picker shows as every script states it.
//!
//! [`ModelPickerScript`] holds the cases of the pickers outside the New run screen, read from
//! `data/model_picker_script.json`: the model a stopped run goes on with, and the agent profiles in
//! Settings. The web suite reads that file from disk; the Rust suites read it through
//! [`ModelPickerScript::load`]. The picker of New run has its cases in [`crate::new_run`], which
//! reads the same pieces from here.
//!
//! A case starts as its [`Place`] comes on screen, with the picker closed, and goes through its
//! steps in order: something a person does, an answer the daemon gives, or something the screen
//! must have asked, must show or must send. Each suite has one driver that maps every [`Step`] to
//! its own helpers and runs every case on a fresh screen. A step a driver cannot run is that
//! driver's failure, never a skip.
//!
//! The driver answers each `provider.models` at once with [`ModelPickerScript::listed`], and no
//! step mentions it, except in a case that says [`CaseLists::by_step`]. That case ends with none
//! left to take or to answer. In Settings, every edit goes to the draft as the screen applies any
//! other, a [`Step::EditsMade`] takes the ones made since the last, and a case ends with none
//! left.
//!
//! A model goes by the words a person reads: its provider's name and its own. The screen paints at
//! the moment [`ModelPickerScript::now`].

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{json, Map, Value};
use yunta_domain::config::provider_name;
use yunta_domain::id::{ProviderId, Timestamp};
use yunta_domain::model::{Model, ModelPick};
use yunta_domain::settings::{
    ConfigAgentProfileChoice, ConfigCatalog, ConfigEdit, ConfigForm, ConfigProviderChoice,
};
use yunta_protocol::methods::Refresh;
use yunta_protocol::views::{
    LaunchIssueView, ModelListSource, ProviderModelsView, ProviderStatusView, StoppedSessionView,
};

/// What the pickers have to offer and the cases they run.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelPickerScript {
    /// The moment every case happens at.
    pub now: Timestamp,
    /// What `provider.models` answers, in the order the daemon gives the providers.
    pub lists: Vec<ProviderModelsView>,
    pub cases: Vec<ScriptCase>,
}

/// One case: the rule it proves, in a sentence, where it happens and its steps.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptCase {
    pub name: String,
    pub rule: String,
    pub place: Place,
    #[serde(default)]
    pub lists: CaseLists,
    pub steps: Vec<Step>,
}

/// Where a person picks a model, as the screen comes to it.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Place {
    /// The way out of a run that stopped, or of the decision about its failed session.
    StoppedRun {
        /// What the run or the decision says of the session.
        stopped_on: StoppedSessionView,
        /// What `provider.status` says no session of a provider starts for, by its ID.
        #[serde(default)]
        stops: BTreeMap<String, LaunchIssueView>,
    },
    /// The agent profiles of one layer of the configuration.
    Settings(SettingsPlace),
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct SettingsPlace {
    /// The project of the layer. None when the screen edits defaults or a private file.
    pub project: Option<String>,
    /// What this layer writes under `agent_profiles:`.
    pub agent_profiles: Map<String, Value>,
    /// What the layers below write there.
    pub inherited: Map<String, Value>,
    /// What `provider.status` says no session of a provider starts for, by its ID.
    pub stops: BTreeMap<String, LaunchIssueView>,
}

/// What `provider.models` answers in one case.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct CaseLists {
    /// The case takes and answers each `provider.models` itself, with its `models_asked` and
    /// `models_listed` steps.
    pub by_step: bool,
    /// What its answers say that the lists of the script do not, by the provider's ID.
    pub changes: BTreeMap<String, ListChange>,
}

/// How the list of one provider differs from the script's. What it leaves out stays.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ListChange {
    /// Its CLI has not listed anything: no models, no default, no moment.
    pub missing: bool,
    /// The profile that takes the place of its CLI, whose list this is then.
    pub profile: Option<ProviderId>,
    pub default_model: Option<String>,
    pub models: Option<Vec<Model>>,
    pub refused: Option<Vec<String>>,
    /// How many milliseconds before now its CLI answered.
    pub checked_ms_ago: Option<i64>,
    /// How many milliseconds before now its account ran out of quota.
    pub ran_out_ms_ago: Option<i64>,
    pub note: Option<String>,
}

/// One step of a case.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case", deny_unknown_fields)]
pub enum Step {
    // What the person does.
    /// Opens the picker from its control: in Settings, the one of `agent_profile`, or of the agent profile
    /// being added when it names none.
    OpenModels {
        #[serde(default)]
        agent_profile: Option<String>,
    },
    CloseModels {},
    /// Picks the row that reads `model` under `provider`.
    PickModel {
        provider: String,
        model: String,
    },
    /// Steps to the next model of the list, as its arrow key does.
    NextModel {},
    PreviousModel {},
    /// Makes the text of the search `text`.
    SearchModels {
        text: String,
    },
    /// Presses Enter in the search, which takes its first match and closes the picker.
    EnterInSearch {},
    /// Opens the older versions of `provider`, or closes them.
    FoldOlder {
        provider: String,
    },
    /// Takes the effort level that reads `level`.
    TakeEffort {
        level: String,
    },
    /// Steps to the next effort level, as its arrow key does.
    RaiseEffort {},
    LowerEffort {},
    /// Takes the action beside the levels that gives the model's own back.
    TakeOwnEffort {},
    LookForModels {},
    /// Goes to the tab of the rules that reads `tab`.
    ShowTab {
        tab: String,
    },
    /// Takes the action that follows the family of an old version.
    FollowLatest {},
    /// Opens what a run does without `agent_profile`.
    OpenFallbacks {
        agent_profile: String,
    },
    CloseFallbacks {},
    /// Adds one of the agent profiles the open list offers.
    AddFallback {
        agent_profile: String,
    },
    /// Opens the models the open list can take, or closes them. While they are open, the steps of
    /// a picker are about them.
    AnotherModel {},
    /// Moves `entry` one place up in the open list: an agent profile by its name, or a model by the name
    /// it has without its level.
    MoveFallbackUp {
        entry: String,
    },
    MoveFallbackDown {
        entry: String,
    },
    RemoveFallback {
        entry: String,
    },
    RemoveAgentProfile {
        agent_profile: String,
    },
    AddAgentProfile {},
    /// Makes the name of the agent profile being added `name`, typing.
    NameAgentProfile {
        name: String,
    },
    /// Writes the agent profile being added, as saving does first.
    CreateAgentProfile {},
    CancelAgentProfile {},

    // What the daemon answers.
    /// Answers the newest `provider.models` with [`ModelPickerScript::lists`], as the case changes
    /// them and then as `changes` does.
    ModelsListed {
        #[serde(default)]
        changes: BTreeMap<String, ListChange>,
    },

    // What the screen asked, shows and sends.
    /// The oldest `provider.models` not yet taken asks with `refresh`. Only in a case whose lists
    /// come by step.
    ModelsAsked {
        refresh: Refresh,
    },
    ModelsOpen {
        open: bool,
    },
    /// The open picker lists exactly this.
    ModelsShow(ShownList),
    /// The one row picked in the open picker.
    PickedModelIs {
        provider: String,
        model: String,
    },
    /// What stands under the models.
    DockShows(ShownDock),
    /// The last line of the picker: how far a pick reaches, and when the lists came.
    ModelsFooterSays {
        scope: String,
        checked: String,
    },
    /// The model the stopped run goes on with, on the control that opens the picker: `None` while
    /// nothing says one that can run.
    GoesOnWith {
        #[serde(default)]
        provider: Option<String>,
        /// `Opus 5.6 · High`.
        #[serde(default)]
        model: Option<String>,
    },
    /// The model `run.resume`, or a `retry` of `decision.resolve`, carries when the person goes
    /// on: `None` when they keep the one the session had.
    PickSent {
        pick: Option<ModelPick>,
    },
    /// What Settings says before its table.
    LeadSays {
        words: String,
    },
    /// The table of agent profiles, all of them and in order.
    AgentProfilesShow {
        agent_profiles: Vec<ShownAgentProfile>,
    },
    /// The line of one agent profile, by the name in it.
    AgentProfileShows(ShownAgentProfile),
    /// The open rule: whose it is and what it writes.
    RuleShows(ShownRule),
    /// When the lists came, beside the open rule.
    CheckedSays {
        words: String,
    },
    /// The open list of fallbacks.
    FallbacksShow(ShownFallbacks),
    /// Whether the draft can be saved, as far as the agent profile being added goes.
    CanSave {
        can: bool,
    },
    /// The edits made since the last step that took them, in order.
    EditsMade {
        edits: Vec<ConfigEdit>,
    },
}

/// One line of the table of agent profiles.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownAgentProfile {
    pub name: String,
    /// `Latest Opus · High`. None for an agent profile nobody chose a model for.
    #[serde(default)]
    pub model: Option<String>,
    /// `Claude Code`, which a screen may draw as its mark.
    #[serde(default)]
    pub provider: Option<String>,
    /// The version its rule stands for, `5.6` or `Opus 5.6`, or `not reported`.
    #[serde(default)]
    pub today: Option<String>,
    /// `Opus 5.6 is out`, in place of `today`.
    #[serde(default)]
    pub newer: Option<String>,
    /// What a run does without it. None for the one being added.
    #[serde(default)]
    pub fallbacks: Option<String>,
    #[serde(default)]
    pub inherited: bool,
    #[serde(default)]
    pub named_by: Option<String>,
    #[serde(default)]
    pub problem: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownRule {
    pub title: String,
    /// The tab on screen: `Latest version`.
    pub tab: String,
    /// The keys it writes, joined by a space: `provider: claude model: opus effort: high`.
    #[serde(default)]
    pub yaml: String,
    /// The action beside an old version: `Follow the latest Opus`.
    #[serde(default)]
    pub follow_latest: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownFallbacks {
    pub title: String,
    #[serde(default)]
    pub entries: Vec<ShownFallback>,
    /// Whether an entry can be moved up or down.
    #[serde(default)]
    pub moves: bool,
    /// What it says in place of the entries when there is none.
    #[serde(default)]
    pub empty: Option<String>,
    /// The heading over the agent profiles that can be added.
    pub add: String,
    #[serde(default)]
    pub others: Vec<ShownFallback>,
    /// Its last line.
    pub foot: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownFallback {
    /// None for a model that takes over by itself: `model` is all it shows.
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub problem: Option<String>,
}

/// The rows of a picker.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownList {
    /// The providers, all of them and in order.
    #[serde(default)]
    pub sections: Vec<ShownSection>,
    /// What it says in their place when the search finds nothing.
    #[serde(default)]
    pub no_match: Option<String>,
}

/// One provider of a picker.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownSection {
    /// `Claude Code`.
    pub provider: String,
    #[serde(default)]
    pub status: Option<String>,
    /// Its rows above the fold, all of them and in order.
    #[serde(default)]
    pub rows: Vec<ShownRow>,
    /// The fold of its older versions.
    #[serde(default)]
    pub older: Option<ShownFold>,
    /// Its last line, which no key stops at: `2 not allowed by your organization`.
    #[serde(default)]
    pub refused: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownFold {
    /// `2 older versions`.
    pub label: String,
    /// The rows of an open fold. None while it is closed.
    #[serde(default)]
    pub rows: Vec<ShownRow>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownRow {
    /// `Opus 5.6`.
    pub label: String,
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default)]
    pub picked: bool,
    /// Why it cannot be picked.
    #[serde(default)]
    pub forbidden: Option<String>,
}

/// What stands under the list.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownDock {
    /// What the picked model is for, or its ID.
    pub about: String,
    /// The effort levels, all of them and in order. None when it says no level.
    #[serde(default)]
    pub levels: Vec<String>,
    /// The level in force.
    #[serde(default)]
    pub level: Option<String>,
    /// What it says beside the levels, or in their place for a model that has none.
    #[serde(default)]
    pub note: Option<String>,
    /// The same when taking it does something: `Model default is High`.
    #[serde(default)]
    pub action: Option<String>,
}

impl ModelPickerScript {
    /// The script every picker outside New run runs.
    ///
    /// # Errors
    ///
    /// Returns the parse error when the file does not hold a script.
    pub fn load() -> Result<Self, serde_json::Error> {
        serde_json::from_str(include_str!("../data/model_picker_script.json"))
    }

    /// What `provider.models` answers in `case`, with `changes` on top of its own.
    #[must_use]
    pub fn listed(
        &self,
        case: &CaseLists,
        changes: &BTreeMap<String, ListChange>,
    ) -> Vec<ProviderModelsView> {
        case.answer(&self.lists, changes, self.now)
    }

    /// What `provider.status` answers when `stops` is what no session of a provider starts for.
    #[must_use]
    pub fn statuses(&self, stops: &BTreeMap<String, LaunchIssueView>) -> Vec<ProviderStatusView> {
        let status = |list: &ProviderModelsView| {
            let id = list.provider.as_str();
            let issue = stops.get(id);
            ProviderStatusView {
                id: id.to_owned(),
                binary: id.to_owned(),
                available: issue.is_none(),
                hosts: Vec::new(),
                loopback_ipc: false,
                agent_profile_models: BTreeMap::new(),
                gateway: None,
                issues: issue.cloned().into_iter().collect(),
            }
        };
        self.lists.iter().map(status).collect()
    }

    /// The form the daemon gives for a draft whose `agent_profiles:` says `written`, over the layers
    /// `place` inherits.
    #[must_use]
    pub fn form(&self, place: &SettingsPlace, written: &Map<String, Value>) -> ConfigForm {
        let provider = |list: &ProviderModelsView| ConfigProviderChoice {
            id: list.provider.to_string(),
            cli: list.cli.map(|cli| cli.profile().id.to_owned()),
            efforts: Vec::new(),
        };
        let mut in_force = place.inherited.clone();
        in_force.extend(written.clone());
        let agent_profile = |(name, entry): (String, Value)| {
            let text = |key: &str| Some(entry.get(key)?.as_str()?.to_owned());
            let fallback = entry.get("fallback").and_then(Value::as_array);
            let fallback = fallback.into_iter().flatten().filter_map(Value::as_str);
            ConfigAgentProfileChoice {
                provider: text("provider").unwrap_or_default(),
                model: text("model"),
                icon: text("icon").and_then(|key| key.parse().ok()),
                personality: text("personality").and_then(|value| value.parse().ok()),
                effort: text("effort"),
                fallback: fallback.map(str::to_owned).collect(),
                name,
            }
        };
        ConfigForm {
            source: String::new(),
            values: json!({ "version": 1, "agent_profiles": written }),
            fields: Vec::new(),
            catalog: Some(ConfigCatalog {
                providers: self.lists.iter().map(provider).collect(),
                agent_profiles: in_force.into_iter().map(agent_profile).collect(),
                ..ConfigCatalog::default()
            }),
        }
    }
}

impl CaseLists {
    /// `lists` as this case changes them, and then as `changes` does.
    pub(crate) fn answer(
        &self,
        lists: &[ProviderModelsView],
        changes: &BTreeMap<String, ListChange>,
        now: Timestamp,
    ) -> Vec<ProviderModelsView> {
        let mut lists = lists.to_vec();
        for list in &mut lists {
            let of_list = [&self.changes, changes].map(|by| by.get(list.provider.as_str()));
            for change in of_list.into_iter().flatten() {
                change.apply(list, now);
            }
        }
        lists
    }
}

impl ListChange {
    fn apply(&self, list: &mut ProviderModelsView, now: Timestamp) {
        if self.missing {
            list.source = ModelListSource::Unavailable;
            list.models = Vec::new();
            list.default_model = None;
            list.checked_at = None;
        }
        if let Some(profile) = &self.profile {
            list.provider_name = provider_name(profile, list.cli);
            let cli = std::mem::replace(&mut list.provider, profile.clone());
            list.aliases.push(cli);
        }
        if self.default_model.is_some() {
            list.default_model.clone_from(&self.default_model);
        }
        if let Some(models) = &self.models {
            list.models.clone_from(models);
        }
        if let Some(refused) = &self.refused {
            list.refused.clone_from(refused);
        }
        if let Some(ago) = self.checked_ms_ago {
            list.checked_at = Some(now.saturating_add_millis(-ago));
        }
        if let Some(ago) = self.ran_out_ms_ago {
            list.out_of_quota_at = Some(now.saturating_add_millis(-ago));
        }
        if self.note.is_some() {
            list.note.clone_from(&self.note);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A misspelled provider is a step no screen can take, or a change that changes nothing.
    #[test]
    fn the_script_names_only_what_it_declares() {
        let script = ModelPickerScript::load().expect("the model picker script parses");
        assert!(!script.cases.is_empty());
        let has_id = |id: &String| script.lists.iter().any(|list| list.provider.as_str() == id);
        for case in &script.cases {
            let name = &case.name;
            assert!(case.lists.changes.keys().all(has_id), "{name}");
            let stops = match &case.place {
                Place::StoppedRun { stopped_on, stops } => {
                    assert!(has_id(&stopped_on.provider.to_string()), "{name}");
                    stops
                }
                Place::Settings(place) => &place.stops,
            };
            assert!(stops.keys().all(has_id), "{name}");
            let listed = script.listed(&case.lists, &BTreeMap::new());
            for step in &case.steps {
                let at = format!("{name}: {step:?}");
                match step {
                    Step::PickModel { provider, .. }
                    | Step::PickedModelIs { provider, .. }
                    | Step::FoldOlder { provider } => {
                        let is_named = |list: &ProviderModelsView| list.provider_name == *provider;
                        assert!(listed.iter().any(is_named), "{at}");
                    }
                    Step::ModelsAsked { .. } => assert!(case.lists.by_step, "{at}"),
                    Step::ModelsListed { changes } => {
                        assert!(case.lists.by_step && changes.keys().all(has_id), "{at}");
                    }
                    _ => {}
                }
            }
        }
    }

    #[test]
    fn a_step_with_a_field_its_kind_does_not_have_does_not_read() {
        for refused in [
            r#"{"step": "next_model", "provider": "Codex"}"#,
            r#"{"step": "goes_on_with", "name": "Opus 5.6"}"#,
        ] {
            assert!(serde_json::from_str::<Step>(refused).is_err(), "{refused}");
        }
    }
}
