//! Every case of the model picker's script on the two places that open the picker outside New
//! run: the box of a run that stopped or asks how to go on, and the agent profiles in Settings.

use yunta_desktop::workspace::ConfigScope as DesktopScope;
use yunta_domain::config::ConfigScope;
use yunta_domain::event::StopReason;
use yunta_domain::id::OptionId;
use yunta_domain::model::ModelPick;
use yunta_domain::settings::{form, ConfigEdit, ConfigForm};
use yunta_protocol::methods::{ConfigEditParams, ConfigGetParams, ConfigSaveParams};
use yunta_protocol::views::{
    ConfigGetResult, ConfigSourceView, DecisionMenuEntry, DecisionView, StoppedSessionView,
    WorkflowCheckView,
};
use yunta_testkit::model_picker::{
    ModelPickerScript, Place, ScriptCase as PickerCase, SettingsPlace, ShownAgentProfile,
    ShownFallback, ShownFallbacks, ShownRule, Step as PickerStep,
};

use super::picker::some;
use super::*;

const RUN: &str = "01ARZ3NDEKTSV4RRFFQ69G5FBX";
const QUESTION: &str = "01ARZ3NDEKTSV4RRFFQ69G5FBY";

const PILL: &str = "run-model-pill";

/// Longer than what a confirmation waits before it can be signed, in milliseconds.
const ARMED: u32 = 500;

/// What the box of the run holds when a person goes on from a stopped session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Asks {
    Run,
    Decision,
}

/// The layer of the configuration one case edits, as its daemon keeps it.
pub(super) struct Layer {
    script: ModelPickerScript,
    place: SettingsPlace,
    saved: Mutex<String>,
}

impl Layer {
    pub(super) fn new(script: &ModelPickerScript, place: &SettingsPlace) -> Self {
        let agent_profiles = place
            .agent_profiles
            .iter()
            .map(|(name, entry)| ConfigEdit::Set {
                path: vec!["agent_profiles".into(), name.clone()],
                value: entry.clone(),
            });
        let agent_profiles: Vec<_> = agent_profiles.collect();
        let source = form("version: 1\n", Self::scope(place), &agent_profiles, None);
        Self {
            script: script.clone(),
            place: place.clone(),
            saved: Mutex::new(source.expect("the layer reads").source),
        }
    }

    const fn scope(place: &SettingsPlace) -> ConfigScope {
        match place.project {
            Some(_) => ConfigScope::Project,
            None => ConfigScope::Person,
        }
    }

    /// The form of `source` with `edits`, with what the agent profiles of `place` can be.
    fn form(&self, source: &str, edits: &[ConfigEdit]) -> ConfigForm {
        let draft = form(source, Self::scope(&self.place), edits, None).expect("the draft reads");
        let written = draft
            .values
            .get("agent_profiles")
            .and_then(Value::as_object);
        let written = written.cloned().unwrap_or_default();
        ConfigForm {
            catalog: self.script.form(&self.place, &written).catalog,
            ..draft
        }
    }

    pub(super) fn answer(&self, method: Method, params: Value) -> Option<Value> {
        Some(match method {
            Method::ConfigGet => {
                let asked: ConfigGetParams = serde_json::from_value(params).unwrap();
                let source = self.saved.lock().unwrap().clone();
                json!(ConfigGetResult::Source(ConfigSourceView {
                    scope: asked.scope?,
                    revision: Some(format!("rev-{}", source.len())),
                    source,
                }))
            }
            Method::ConfigEdit => {
                let asked: ConfigEditParams = serde_json::from_value(params).unwrap();
                json!(self.form(&asked.source, &asked.edits))
            }
            Method::ConfigCheck => json!(WorkflowCheckView {
                ok: true,
                diagnostics: Vec::new(),
            }),
            Method::ConfigSave => {
                let asked: ConfigSaveParams = serde_json::from_value(params).unwrap();
                *self.saved.lock().unwrap() = asked.source;
                json!({ "ok": true })
            }
            _ => return None,
        })
    }
}

/// A daemon that answers what `case` says of the models.
fn daemon(script: &ModelPickerScript, case: &PickerCase) -> ScriptDaemon {
    let stops = match &case.place {
        Place::StoppedRun { stops, .. } => stops,
        Place::Settings(place) => &place.stops,
    };
    let (listed, lists) = (script.clone(), case.lists.clone());
    ScriptDaemon {
        now: script.now,
        lists: Box::new(move |changes| listed.listed(&lists, changes)),
        lists_by_step: case.lists.by_step,
        statuses: Mutex::new(script.statuses(stops)),
        ..ScriptDaemon::new(super::script())
    }
}

/// A run whose session stopped, and what it asks when it does.
fn stopped(on: &StoppedSessionView, asks: Asks) -> (RunView, DecisionView) {
    let id = DecisionId::parse(QUESTION).unwrap();
    let mut run = started("acme/build", Some("Add the export"));
    run.id = RunId::parse(RUN).unwrap();
    match asks {
        Asks::Run => {
            run.status = RunStatus::Stopped;
            run.stop_reason = Some(StopReason::Person);
            run.stopped_on = Some(on.clone());
        }
        Asks::Decision => {
            run.status = RunStatus::Waiting;
            run.decisions = vec![DecisionSummaryView {
                can_resolve: None,
                id: id.clone(),
                kind: DecisionKind::Failure,
                node: on.step.clone(),
                open: true,
                pull_request_wait: None,
                about_the_checks: false,
                limit_reached: None,
                note_count: 0,
                resolved_option: None,
                expires_at: None,
            }];
        }
    }
    let option = |id: &str, label: &str| DecisionMenuEntry {
        option: OptionId::parse(id).unwrap(),
        offered: true,
        not_offered_reason: None,
        to_node: None,
        next_round: None,
        max_rounds: None,
        next_nodes: Vec::new(),
        next_task_count: None,
        settles_findings: BTreeMap::new(),
        note_routing: Vec::new(),
        recommended: false,
        label: label.to_string(),
        grant: None,
        leaves_undone: None,
    };
    let decision = DecisionView {
        id,
        run: run.id.clone(),
        revision: run.revision,
        kind: DecisionKind::Failure,
        node: on.step.clone(),
        open: true,
        question: "The session stopped.".to_string(),
        detail: None,
        menu: vec![option("retry", "Retry step"), option("stop", "Stop run")],
        recommendation: None,
        plan: None,
        card: None,
        approval: None,
        questions: None,
        document_deliverers: BTreeMap::new(),
        base_criteria: Vec::new(),
        proof_files: BTreeMap::new(),
        diff_files: BTreeMap::new(),
        findings: Vec::new(),
        notes: Vec::new(),
        opened_places: Vec::new(),
        previous_round: None,
        resolved_option: None,
        resolved_text: None,
        operation_inputs: BTreeMap::new(),
        about_the_checks: false,
        launch_issues: Vec::new(),
        config_drift: None,
        stopped_on: Some(on.clone()),
        may_not_fit: None,
    };
    (run, decision)
}

/// The words after `prefix` in `label`, which starts with it.
fn after<'a>(label: &'a str, prefix: &str) -> &'a str {
    let rest = label.strip_prefix(prefix);
    rest.unwrap_or_else(|| panic!("`{label}` does not start with `{prefix}`"))
}

/// `Latest Opus · High, Claude Code` as the model and its provider.
fn model_of(words: &str) -> (String, String) {
    let parts = words.rsplit_once(", ");
    let (model, provider) = parts.unwrap_or_else(|| panic!("`{words}` says no provider"));
    (model.to_string(), provider.to_string())
}

impl Desk {
    fn tab_until(&mut self, id: &str) {
        // More presses than the window has controls.
        for _ in 0..80 {
            if self.painted().iter().any(|at| at.focused && at.id == id) {
                return;
            }
            self.press("tab");
        }
        panic!("Tab never gets to `{id}`");
    }

    /// Takes a step that is the same in every picker. Gives whether it was one.
    fn picks(&mut self, step: &PickerStep) -> bool {
        match step {
            PickerStep::ModelsListed { changes } => self.list_models(changes),
            PickerStep::ModelsAsked { refresh } => self.models_were_asked(*refresh),
            PickerStep::PickModel { provider, model } => self.pick_model(provider, model),
            PickerStep::NextModel {} => self.step_model("down"),
            PickerStep::PreviousModel {} => self.step_model("up"),
            PickerStep::SearchModels { text } => self.search_models(text),
            PickerStep::EnterInSearch {} => self.enter_in_search(),
            PickerStep::FoldOlder { provider } => self.fold_older(provider),
            PickerStep::TakeEffort { level } => self.take_effort(level),
            PickerStep::RaiseEffort {} => self.step_effort("right"),
            PickerStep::LowerEffort {} => self.step_effort("left"),
            PickerStep::TakeOwnEffort {} => self.click("model-effort-own"),
            PickerStep::LookForModels {} => self.click("model-look-for-new"),
            PickerStep::CloseModels {} => {
                assert!(self.shows_models(), "a picker is open");
                self.press("escape");
            }
            PickerStep::ModelsOpen { open } => same(&self.shows_models(), open, "the picker"),
            PickerStep::ModelsShow(stated) => {
                same(&self.sections(), &stated.sections, "the models");
                same(&self.no_match(), &stated.no_match, "what no model matches");
            }
            PickerStep::PickedModelIs { provider, model } => {
                let stated = vec![(provider.clone(), model.clone())];
                same(&self.picked_models(), &stated, "the model picked");
            }
            PickerStep::DockShows(stated) => same(&self.dock(), stated, "under the models"),
            _ => return false,
        }
        true
    }

    /// What the button after the model sends, once the person confirms it. The daemon refuses, and
    /// the person goes back to the box.
    fn sent_pick(&mut self, asks: Asks) -> Option<ModelPick> {
        let painted = self.painted().into_iter();
        let mut after = painted.skip_while(|at| at.id != PILL).skip(1);
        let goes_on = after.find(|at| at.role == "Button");
        self.click(&goes_on.expect("a button takes the model").id);
        self.confirm_and_go_back(asks)
    }

    fn confirm_and_go_back(&mut self, asks: Asks) -> Option<ModelPick> {
        assert!(!self.shows_models(), "a confirmation closes the picker");
        assert!(self.find(PILL).is_none(), "nor is there a way to open it");
        self.passes(ARMED);
        self.press(&primary("enter"));
        let sent = self.daemon.sent.lock().unwrap().pop_front();
        let pick = match (asks, sent) {
            (Asks::Run, Some(Request::Resume(sent))) => {
                same(&sent.run_id.to_string(), &RUN.to_string(), "the run");
                sent.model
            }
            (Asks::Decision, Some(Request::Resolve(sent))) => {
                same(&sent.option.to_string(), &"retry".to_string(), "the answer");
                sent.model
            }
            (_, sent) => panic!("the window sent {sent:?}"),
        };
        self.press("escape");
        assert!(self.find(PILL).is_some(), "Escape goes back to the box");
        pick
    }

    fn goes_on(&mut self, step: &PickerStep, asks: Asks) {
        match step {
            PickerStep::OpenModels { .. } => {
                self.click(PILL);
                assert!(self.at(PILL).open, "a press opens the picker");
            }
            PickerStep::ModelsFooterSays { scope, checked } => {
                let says = ["model-reach", "model-checked"];
                let says = says.map(|id| self.at(id).says().to_string());
                same(&says, &[scope.clone(), checked.clone()], "the last line");
            }
            PickerStep::GoesOnWith { provider, model } => {
                let (reads, spoken) = {
                    let reads = self.at("run-model-reads").says().to_string();
                    (reads, self.at(PILL).label)
                };
                match (provider, model) {
                    (Some(provider), Some(model)) => {
                        same(&reads, model, "the model it goes on with");
                        let ends = spoken.ends_with(&format!(", {provider}"));
                        assert!(ends, "`{spoken}` says its provider, {provider}");
                    }
                    _ => same(&reads, &"Choose a model".to_string(), "the pill"),
                }
            }
            PickerStep::PickSent { pick } => {
                same(&self.sent_pick(asks), pick, "what goes on");
            }
            step => assert!(self.picks(step), "the driver does not run {step:?}"),
        }
    }

    /// One line of the table, from the control of its model.
    fn agent_profile(&mut self, control: &Painted) -> ShownAgentProfile {
        let painted = self.painted();
        let find = |id: &str| painted.iter().find(|at| at.id == id);
        let says = |id: String| find(&id).map(|at| at.says().to_string());
        let is_new = control.id == "new-agent-profile-model";
        let line = after(&control.label, "Model for ");
        let (whose, model) = line.split_once(": ").expect("the control says its model");
        let name = if is_new {
            let field = painted
                .iter()
                .find(|at| at.is_text() && at.label == "Profile name");
            field.expect("a new agent profile is named").value.clone()
        } else {
            whose.to_string()
        };
        let (rule, state) = match model.split_once(". ") {
            Some((rule, state)) => (rule, Some(state.to_string())),
            None => (model, None),
        };
        let (model, provider) = (rule != "Choose a model").then(|| model_of(rule)).unzip();
        let is_newer = |state: &String| state.ends_with(" is out");
        let removes = find(&format!("agent-profile-remove-{name}"));
        let named_by = removes.and_then(|at| some(&at.description));
        let fallbacks = find(&format!("agent-profile-fallback-{name}")).filter(|_| !is_new);
        let problem = if is_new { "new" } else { "problem" };
        ShownAgentProfile {
            model,
            provider,
            today: state.clone().filter(|state| !is_newer(state)),
            newer: state.filter(is_newer),
            fallbacks: fallbacks
                .map(|at| after(&at.label, &format!("If {name} can't run: ")).to_string()),
            inherited: !is_new && removes.is_none(),
            named_by,
            problem: says(format!("agent-profile-{problem}-{name}")),
            name,
        }
    }

    fn agent_profiles(&mut self) -> Vec<ShownAgentProfile> {
        let painted = self.painted().into_iter();
        let controls: Vec<_> = painted
            .filter(|at| {
                at.id == "new-agent-profile-model" || at.id.starts_with("agent-profile-model-")
            })
            .collect();
        controls
            .iter()
            .map(|control| self.agent_profile(control))
            .collect()
    }

    fn rule(&mut self) -> ShownRule {
        let tabs = ["model-tab-latest", "model-tab-fixed"].map(|id| self.at(id));
        let tab = tabs.into_iter().find(|tab| tab.on);
        ShownRule {
            title: self.at("agent-profile-model").label,
            tab: tab.expect("one tab is on screen").label,
            yaml: self.at("model-yaml").label,
            follow_latest: self
                .find("model-follow-latest")
                .map(|at| at.says().to_string()),
        }
    }

    /// Presses the button of the open list that says `label`: the first one, when two entries read
    /// the same.
    fn press_in_list(&mut self, label: &str) {
        let painted = self.painted().into_iter();
        let mut buttons = painted.filter(|at| at.id.starts_with("fallback-"));
        let button = buttons.find(|at| at.label == label);
        let button = button.unwrap_or_else(|| panic!("nothing in the list says `{label}`"));
        self.click(&button.id);
    }

    fn fallbacks(&mut self) -> ShownFallbacks {
        let read = |label: &str| {
            let (line, problem) = match label.split_once(". ") {
                Some((line, problem)) => (line, Some(problem.to_string())),
                None => (label, None),
            };
            // An agent profile says its name before its model. A model is its own name.
            let (name, model) = match line.splitn(3, ", ").collect::<Vec<_>>()[..] {
                [name, model, _] => (Some(name), Some(model)),
                [model, _] => (None, Some(model)),
                _ => (Some(line), None),
            };
            ShownFallback {
                name: name.map(str::to_string),
                model: model.map(str::to_string),
                problem,
            }
        };
        let entries = self.numbered("fallback-").into_iter();
        let entries = entries.map(|at| read(&at.label)).collect();
        let painted = self.painted();
        let of = |start: &'static str| painted.iter().filter(move |at| at.id.starts_with(start));
        let moves = of("fallback-up-").next().is_some();
        let others = of("fallback-add-");
        ShownFallbacks {
            title: self.at("agent-profile-fallbacks").label,
            entries,
            moves,
            others: others.map(|at| read(&at.label)).collect(),
            empty: self.find("fallbacks-empty").map(|at| at.says().to_string()),
            add: self.at("fallbacks-add").says().to_string(),
            foot: self.at("fallbacks-order").says().to_string(),
        }
    }

    /// The draft of the layer on screen.
    fn draft(&self, scope: DesktopScope) -> String {
        self.store.read_with(&self.cx, |s, _| {
            let editor = s.config_editors.get(&scope);
            editor.expect("the layer is on screen").draft_source.clone()
        })
    }

    fn sets(&mut self, step: &PickerStep) {
        match step {
            PickerStep::OpenModels { agent_profile } => {
                let control = match agent_profile {
                    Some(name) => format!("agent-profile-model-{name}"),
                    None => "new-agent-profile-model".to_string(),
                };
                self.click(&control);
                assert!(self.at(&control).open, "a press opens the picker");
            }
            PickerStep::ShowTab { tab } => {
                let tabs = ["model-tab-latest", "model-tab-fixed"];
                let tab = tabs.into_iter().find(|id| self.at(id).label == *tab);
                self.click(tab.expect("the picker has the tab"));
            }
            PickerStep::FollowLatest {} => self.click("model-follow-latest"),
            PickerStep::OpenFallbacks { agent_profile } => {
                self.click(&format!("agent-profile-fallback-{agent_profile}"));
                assert!(
                    self.find("agent-profile-fallbacks").is_some(),
                    "a press opens it"
                );
            }
            PickerStep::CloseFallbacks {} => {
                self.press("escape");
                assert!(
                    self.find("agent-profile-fallbacks").is_none(),
                    "Escape closes it"
                );
            }
            PickerStep::AddFallback { agent_profile } => {
                self.click(&format!("fallback-add-{agent_profile}"))
            }
            PickerStep::AnotherModel {} => {
                let open = self.at("fallbacks-another").open;
                self.click("fallbacks-another");
                let now = self.at("fallbacks-another").open;
                same(&now, &!open, "whether the models of the list are open");
            }
            PickerStep::MoveFallbackUp { entry } => {
                self.press_in_list(&format!("Move {entry} up"));
            }
            PickerStep::MoveFallbackDown { entry } => {
                self.press_in_list(&format!("Move {entry} down"));
            }
            PickerStep::RemoveFallback { entry } => {
                self.press_in_list(&format!("Remove {entry}"));
            }
            PickerStep::RemoveAgentProfile { agent_profile } => {
                let button = format!("agent-profile-remove-{agent_profile}");
                let named_by = self.at(&button).description;
                self.click(&button);
                if !named_by.is_empty() {
                    // Others count on it, so it asks first and says who.
                    let asks = self.at(&format!("agent-profile-named-{agent_profile}"));
                    same(&asks.says().to_string(), &named_by, "who falls back to it");
                    self.click("agent-profile-remove");
                }
            }
            PickerStep::AddAgentProfile {} => self.click("settings-add-agent-profiles"),
            PickerStep::NameAgentProfile { name } => {
                self.click("new-agent-profile-name");
                self.press(&primary("a"));
                self.press("backspace");
                self.cx.simulate_input(name);
                self.settle();
            }
            PickerStep::CreateAgentProfile {} => self.click("settings-save-btn"),
            PickerStep::CancelAgentProfile {} => self.click("new-agent-profile-cancel"),
            PickerStep::LeadSays { words } => {
                same(
                    &self.at("agent-profiles-lead").says().to_string(),
                    words,
                    "the lead",
                );
            }
            PickerStep::AgentProfilesShow { agent_profiles } => {
                same(&self.agent_profiles(), agent_profiles, "the table")
            }
            PickerStep::AgentProfileShows(stated) => {
                let mut rows = self.agent_profiles().into_iter();
                let row = rows.find(|row| row.name == stated.name);
                same(&row.as_ref(), &Some(stated), "the agent profile");
            }
            PickerStep::RuleShows(stated) => same(&self.rule(), stated, "the rule"),
            PickerStep::CheckedSays { words } => {
                let checked = self.at("model-look-for-new").description;
                same(&checked, words, "when the lists came");
            }
            PickerStep::FallbacksShow(stated) => {
                same(&self.fallbacks(), stated, "what takes over");
            }
            PickerStep::CanSave { can } => {
                let note = self.at("settings-section").description;
                same(
                    &!note.contains("Agent profiles"),
                    can,
                    "whether it can be saved",
                );
            }
            step => assert!(self.picks(step), "the driver does not run {step:?}"),
        }
    }
}

/// Runs `take` on each step, and says which one failed.
fn each(steps: &[PickerStep], mut take: impl FnMut(&PickerStep)) {
    for (at, step) in steps.iter().enumerate() {
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| take(step)));
        if let Err(panic) = done {
            panic!("step {}, {step:?}: {}", at + 1, why(&*panic));
        }
    }
}

fn stopped_desk(
    cx: &mut TestAppContext,
    script: &ModelPickerScript,
    case: &PickerCase,
    on: &StoppedSessionView,
    asks: Asks,
) -> Desk {
    let mut daemon = daemon(script, case);
    let (mut run, decision) = stopped(on, asks);
    run.target = daemon.runs.lock().unwrap()[0].target.clone();
    daemon.decision = Some(decision);
    daemon.runs.lock().unwrap().push(run);
    let mut desk = Desk::on(cx, daemon);
    desk.click("nav-inbox");
    desk.click(&match asks {
        Asks::Run => format!("inbox-run-{RUN}"),
        Asks::Decision => format!("inbox-decision-{RUN}-{QUESTION}"),
    });
    desk
}

fn run_stopped(
    cx: &mut TestAppContext,
    script: &ModelPickerScript,
    case: &PickerCase,
    on: &StoppedSessionView,
    asks: Asks,
) {
    let mut desk = stopped_desk(cx, script, case, on, asks);
    each(&case.steps, |step| desk.goes_on(step, asks));
    desk.nothing_sent();
    desk.no_list_awaited();
}

/// The window on the agent profiles of `layer`.
fn settings_desk(
    cx: &mut TestAppContext,
    script: &ModelPickerScript,
    case: &PickerCase,
    layer: &Arc<Layer>,
) -> Desk {
    let mut daemon = daemon(script, case);
    let place = &layer.place;
    let answers = Arc::clone(layer);
    daemon.config = Some(Box::new(move |method, params| {
        answers.answer(method, params)
    }));
    let mut desk = Desk::on(cx, daemon);
    if let Some(project) = &place.project {
        same(&desk.daemon.script.project.name, project, "the project");
    }
    desk.click("nav-settings");
    desk.click(&format!("settings-scope-{}", scope_of(place).api_scope()));
    desk.click("settings-section");
    desk.click("settings-section-Agent profiles");
    desk
}

const fn scope_of(place: &SettingsPlace) -> DesktopScope {
    match place.project {
        Some(_) => DesktopScope::Project,
        None => DesktopScope::Person,
    }
}

fn run_settings(
    cx: &mut TestAppContext,
    script: &ModelPickerScript,
    case: &PickerCase,
    place: &SettingsPlace,
) {
    let layer = Arc::new(Layer::new(script, place));
    let mut source = layer.saved.lock().unwrap().clone();
    let scope = scope_of(place);
    let mut desk = settings_desk(cx, script, case, &layer);
    each(&case.steps, |step| match step {
        PickerStep::EditsMade { edits } => {
            source = layer.form(&source, edits).source;
            same(&desk.draft(scope), &source, "the draft");
        }
        step => desk.sets(step),
    });
    same(
        &desk.draft(scope),
        &source,
        "what no step took from the draft",
    );
    desk.nothing_sent();
    desk.no_list_awaited();
}

/// The cases about a stopped session, with the session.
fn stopped_sessions(
    script: &ModelPickerScript,
) -> impl Iterator<Item = (&PickerCase, &StoppedSessionView)> {
    script.cases.iter().filter_map(|case| match &case.place {
        Place::StoppedRun { stopped_on, .. } => Some((case, stopped_on)),
        Place::Settings(_) => None,
    })
}

/// The cases about the agent profiles of a layer, with the layer.
fn layers(script: &ModelPickerScript) -> impl Iterator<Item = (&PickerCase, &SettingsPlace)> {
    script.cases.iter().filter_map(|case| match &case.place {
        Place::Settings(place) => Some((case, place)),
        Place::StoppedRun { .. } => None,
    })
}

fn run_every_stopped_case(cx: &mut TestAppContext, asks: Asks) {
    let script = ModelPickerScript::load().expect("the model picker script parses");
    each_case(
        &stopped_sessions(&script).collect::<Vec<_>>(),
        |(case, _)| case.name.clone(),
        |(case, stopped_on)| run_stopped(cx, &script, case, stopped_on, asks),
    );
}

/// Every case of the model picker's script about a stopped session runs on the box of its run:
/// what each list and dock says, what the keys and the pointer change, and what going on sends.
///
/// Reached by: `crates/render/src/model_picker.rs`, `crates/render/src/next_model.rs`,
/// `crates/render/src/run_window/going_on.rs`,
/// `crates/testkit/data/model_picker_script.json`, `crates/testkit/src/model_picker.rs`
#[gpui::test]
fn a_stopped_run_runs_every_case_of_the_script(cx: &mut TestAppContext) {
    run_every_stopped_case(cx, Asks::Run);
}

/// The same cases run while the run asks how to go on after the session: the box has the same
/// model beside the retry and sends the pick with the answer.
///
/// Reached by: `crates/render/src/model_picker.rs`, `crates/render/src/next_model.rs`,
/// `crates/render/src/run_window/going_on.rs`,
/// `crates/testkit/data/model_picker_script.json`, `crates/testkit/src/model_picker.rs`
#[gpui::test]
fn a_failure_decision_runs_every_case_of_the_script(cx: &mut TestAppContext) {
    run_every_stopped_case(cx, Asks::Decision);
}

/// Every case of the model picker's script about the agent profiles of a layer runs in Settings: what
/// the table and each rule say, and what every step writes in the draft.
///
/// Reached by: `crates/render/src/model_picker.rs`, `crates/render/src/agent_profile_settings.rs`,
/// `crates/testkit/data/model_picker_script.json`, `crates/testkit/src/model_picker.rs`
#[gpui::test]
fn the_agent_profiles_run_every_case_of_the_script(cx: &mut TestAppContext) {
    let script = ModelPickerScript::load().expect("the model picker script parses");
    each_case(
        &layers(&script).collect::<Vec<_>>(),
        |(case, _)| case.name.clone(),
        |(case, place)| run_settings(cx, &script, case, place),
    );
}

/// The row of an agent profile being added comes in sight, however many are over it in a small window.
///
/// Reached by: `crates/desktop/src/views/factory_views/settings.rs`,
/// `crates/desktop/src/views/factory_views/settings/agent_profiles.rs`
#[gpui::test]
fn an_agent_profile_being_added_is_in_sight(cx: &mut TestAppContext) {
    let script = ModelPickerScript::load().expect("the model picker script parses");
    let (case, place) = layers(&script)
        .find(|(_, place)| place.project.is_some() && place.agent_profiles.len() > 1)
        .expect("a project has several agent profiles");
    let layer = Arc::new(Layer::new(&script, place));
    let mut desk = settings_desk(cx, &script, case, &layer);
    let small = gpui::size(px(728.), px(520.));
    desk.cx.simulate_resize(small);
    desk.settle();
    desk.click("settings-add-agent-profiles");
    let name = desk
        .bounds("new-agent-profile-name")
        .expect("the name is painted");
    let table = desk.bounds("settings-body").expect("the page is painted");
    assert!(table.bottom() <= small.height);
    assert!(
        table.top() <= name.top() && name.bottom() <= table.bottom(),
        "{name:?} in {table:?}"
    );
}

/// A person who never touches the pointer adds a model to a list. A pick is written at once, so the
/// arrows go over the models without one, and Escape closes them before it closes the list.
///
/// Reached by: `crates/render/src/agent_profile_settings.rs`,
/// `crates/testkit/data/model_picker_script.json`
#[gpui::test]
fn the_keys_add_another_model(cx: &mut TestAppContext) {
    let script = ModelPickerScript::load().expect("the model picker script parses");
    let (case, place) = layers(&script)
        .find(|(case, _)| case.steps.contains(&PickerStep::AnotherModel {}))
        .expect("one opens the models of a list");
    let layer = Arc::new(Layer::new(&script, place));
    let mut desk = settings_desk(cx, &script, case, &layer);
    desk.click("agent-profile-fallback-builder");
    let written = desk.draft(DesktopScope::Project);
    let to_another = |desk: &mut Desk| {
        // More presses than the list has controls.
        for _ in 0..20 {
            if desk.at("fallbacks-another").focused {
                return;
            }
            desk.press("tab");
        }
        panic!("Tab never gets to it");
    };

    to_another(&mut desk);
    desk.press("enter");
    let first = desk.focused();
    assert_eq!(first.role, "RadioButton");
    desk.press("down");
    let second = desk.focused();
    assert_eq!(second.role, "RadioButton");
    assert_ne!(first.id, second.id, "an arrow moves");
    desk.press("up up");
    assert_eq!(desk.focused().id, first.id, "it stays at the end");
    desk.press("down");
    assert_eq!(desk.draft(DesktopScope::Project), written, "and picks none");

    desk.press("enter");
    assert!(!desk.shows_models());
    assert_ne!(desk.draft(DesktopScope::Project), written);
    let added = desk.focused();
    assert!(added.id.starts_with("fallback-remove-"), "{}", added.id);
    assert_eq!(added.label, format!("Remove {}", second.label));

    to_another(&mut desk);
    desk.press("enter /");
    let mut painted = desk.painted().into_iter();
    let searching = painted.any(|at| at.focused && at.label == "Search models");
    assert!(searching, "`/` goes to the search");
    desk.press("escape");
    assert!(!desk.shows_models());
    assert!(desk.at("fallbacks-another").focused);
    desk.press("escape");
    assert_eq!(desk.find("agent-profile-fallbacks"), None);
    assert!(desk.at("agent-profile-fallback-builder").focused);
}

/// Two entries of a list can read the same. A person who moves one of them stays on it, so the
/// next press of the same key moves that one again.
///
/// Reached by: `crates/render/src/agent_profile_settings.rs`
#[gpui::test]
fn the_keys_stay_on_the_entry_they_move(cx: &mut TestAppContext) {
    let script = ModelPickerScript::load().expect("the model picker script parses");
    let (case, place) = layers(&script)
        .find(|(case, _)| case.name == "a_provider_in_a_list_is_the_model_it_runs")
        .expect("one has two entries that read the same");
    let layer = Arc::new(Layer::new(&script, place));
    let mut desk = settings_desk(cx, &script, case, &layer);
    desk.click("agent-profile-fallback-builder");
    let order = |desk: &mut Desk| {
        let entries = desk.fallbacks().entries.into_iter();
        let entries = entries.map(|it| it.name.or(it.model).unwrap_or_default());
        entries.collect::<Vec<_>>()
    };
    let [codex, at_max] = ["Codex default · Medium", "Codex default · Max"];
    assert_eq!(order(&mut desk), [codex, codex, at_max, "triage"]);
    assert!(desk.at("fallback-down-0").focused);
    desk.press("enter enter");
    assert_eq!(order(&mut desk), [codex, at_max, codex, "triage"]);
    assert!(desk.at("fallback-down-2").focused);
}

/// A person who never touches the pointer picks a model, asks to go on and confirms it.
///
/// Reached by: `crates/render/src/next_model.rs`, `crates/render/src/run_window/going_on.rs`
#[gpui::test]
fn the_keys_go_on_with_another_model(cx: &mut TestAppContext) {
    let script = ModelPickerScript::load().expect("the model picker script parses");
    let (case, stopped_on) = stopped_sessions(&script)
        .find(|(case, _)| !case.lists.by_step)
        .expect("one is answered");
    for asks in [Asks::Run, Asks::Decision] {
        let mut desk = stopped_desk(cx, &script, case, stopped_on, asks);
        desk.tab_until(PILL);
        desk.press("enter");
        desk.press("down");
        let model = desk.focused().label;
        desk.press("enter");
        assert_eq!(desk.focused().id, PILL);
        assert!(desk.focused().label.contains(&model), "{model}");
        desk.press("tab");
        assert_eq!(desk.focused().id, "run-continue");
        desk.press("enter");
        assert!(desk.confirm_and_go_back(asks).is_some());
    }
}
