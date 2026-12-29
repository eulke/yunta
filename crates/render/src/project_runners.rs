//! The runners of a project, for who writes a workflow.
//!
//! A workflow names a runner and never a model, so the same one works in every project. Whoever
//! writes it still wants to know what a step runs, so each runner says its rule and the version
//! that rule stands for in one project. The rules come from the configuration that project
//! resolves to and the versions from the lists the daemon has, which the screen already keeps.

use yunta_domain::config::{provider_name, Config, KnownCli, RunnerConfig, RunnerIcon};
use yunta_domain::id::RunnerName;
use yunta_domain::model::{at_effort, ExactModel, ModelRule};

use crate::model_picker::ModelLists;
use crate::words::listed;

/// The runners a project resolves to.
#[derive(Debug, Clone, Default)]
pub struct ProjectRunners {
    /// `None` for the project of the place the app is on, when it has no name.
    project: Option<String>,
    config: Config,
}

/// One runner of a project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectRunner {
    pub name: RunnerName,
    pub icon: Option<RunnerIcon>,
    /// The CLI that runs it, for its mark. Absent for an agent Yunta knows nothing about.
    pub cli: Option<KnownCli>,
    /// `Claude Code`, for who does not see the mark.
    pub provider: String,
    /// `Latest Opus · High`.
    pub rule: String,
    /// The version it stands for. `None` when nobody says which.
    pub today: Option<ExactModel>,
}

impl ProjectRunner {
    /// `Opus 5.6 · High`, or the rule when nobody says which version it stands for.
    #[must_use]
    pub fn runs(&self) -> String {
        match &self.today {
            Some(exact) => exact.to_string(),
            None => self.rule.clone(),
        }
    }
}

impl ProjectRunners {
    #[must_use]
    pub const fn new(project: Option<String>, config: Config) -> Self {
        Self { project, config }
    }

    /// The runners, by name.
    #[must_use]
    pub fn all(&self, lists: &ModelLists) -> Vec<ProjectRunner> {
        let runners = self.config.run.runners.iter();
        runners
            .map(|(name, runner)| self.read(name, runner, lists))
            .collect()
    }

    /// `None` for a name this project gives to no runner.
    #[must_use]
    pub fn find(&self, name: &RunnerName, lists: &ModelLists) -> Option<ProjectRunner> {
        let runner = self.config.run.runners.get(name)?;
        Some(self.read(name, runner, lists))
    }

    /// What the runners `named` by a step run here, and that it is only here. `None` when this
    /// project has none of them.
    #[must_use]
    pub fn hint(&self, named: &[RunnerName], lists: &ModelLists) -> Option<String> {
        let mut models: Vec<String> = Vec::new();
        for name in named {
            let Some(runner) = self.find(name, lists) else {
                continue;
            };
            let model = match &runner.today {
                Some(exact) => exact.name.clone(),
                None => runner.rule,
            };
            if !models.contains(&model) {
                models.push(model);
            }
        }
        if models.is_empty() {
            return None;
        }
        let models = listed(&models);
        let project = self.project.as_deref().unwrap_or("this project");
        let runs = if named.len() > 1 {
            "they run"
        } else {
            "it runs"
        };
        Some(format!(
            "In {project} {runs} {models}. Another project can use other models without touching \
             this workflow."
        ))
    }

    fn read(&self, name: &RunnerName, runner: &RunnerConfig, lists: &ModelLists) -> ProjectRunner {
        let offered = lists.offered(&runner.provider, runner.known_cli(&self.config));
        let provider = match lists.of(&runner.provider) {
            Some(list) => list.provider_name.clone(),
            None => provider_name(&runner.provider, offered.cli),
        };
        let today = offered.exact(runner);
        let effort = match &today {
            Some(exact) => exact.effort.as_deref(),
            None => runner.effort.as_deref(),
        };
        let rule = ModelRule::read(runner.model.as_deref(), &offered).label(&provider);
        let rule = at_effort(&rule, effort);
        ProjectRunner {
            name: name.clone(),
            icon: runner.icon,
            cli: offered.cli,
            provider,
            rule,
            today,
        }
    }
}

#[cfg(test)]
mod tests {
    use yunta_domain::config::{parse_config, ConfigScope};
    use yunta_domain::id::ProviderId;
    use yunta_domain::model::{Model, ModelFamily};
    use yunta_protocol::methods::Refresh;
    use yunta_protocol::views::{ModelListSource, ProviderModelsView};

    use super::*;

    fn named(names: &[&str]) -> Vec<RunnerName> {
        let name = |name: &&str| RunnerName::parse(name).unwrap();
        names.iter().map(name).collect()
    }

    fn project(name: Option<&str>) -> ProjectRunners {
        let source = "version: 1\nrunners:\n  \
             builder: { provider: claude, model: opus, effort: high, icon: helmet }\n  \
             twin: { provider: claude, model: claude-opus-5-6, icon: owl }\n  \
             triage: { provider: claude, model: claude-haiku-5-5 }\n  \
             own: { provider: codex }\n";
        let layer = parse_config(source, ConfigScope::Project).unwrap();
        ProjectRunners::new(name.map(str::to_owned), layer.config)
    }

    fn lists() -> ModelLists {
        let model = |id: &str, name: &str, family: &str| Model {
            id: id.to_owned(),
            name: name.to_owned(),
            about: None,
            family: ModelFamily {
                id: family.to_lowercase(),
                name: family.to_owned(),
            },
            version: None,
            latest: true,
            efforts: Some(vec!["medium".to_owned(), "high".to_owned()]),
            default_effort: Some("medium".to_owned()),
        };
        let claude = ProviderModelsView {
            provider: ProviderId::parse("claude").unwrap(),
            provider_name: "Claude Code".to_owned(),
            aliases: Vec::new(),
            cli: Some(KnownCli::Claude),
            source: ModelListSource::Live,
            default_model: Some("claude-opus-5-6".to_owned()),
            models: vec![
                model("claude-opus-5-6", "Opus 5.6", "Opus"),
                model("claude-haiku-5-5", "Haiku 5.5", "Haiku"),
            ],
            refused: Vec::new(),
            checked_at: None,
            out_of_quota_at: None,
            note: None,
        };
        let mut lists = ModelLists::default();
        assert_eq!(lists.opened(), Some(Refresh::Never));
        assert_eq!(
            lists.listed(Refresh::Never, vec![claude]),
            Some(Refresh::WhenOld)
        );
        lists
    }

    /// Reached by: `crates/domain/src/config.rs`, `crates/domain/src/model.rs`
    #[test]
    fn a_runner_says_its_rule_and_what_it_runs_today() {
        let (project, lists) = (project(None), lists());
        let says = |name: &str| {
            let name = RunnerName::parse(name).unwrap();
            let runner = project.find(&name, &lists).unwrap();
            (runner.provider.clone(), runner.rule.clone(), runner.runs())
        };
        let words = |of: [&str; 3]| (of[0].to_owned(), of[1].to_owned(), of[2].to_owned());
        assert_eq!(
            says("builder"),
            words(["Claude Code", "Latest Opus · High", "Opus 5.6 · High"])
        );
        assert_eq!(
            says("triage"),
            words(["Claude Code", "Haiku 5.5 · Medium", "Haiku 5.5 · Medium"])
        );
        // Nobody lists what Codex runs by default.
        assert_eq!(
            says("own"),
            words(["Codex", "Codex default", "Codex default"])
        );
        assert_eq!(project.find(&named(&["reviewer"])[0], &lists), None);
        assert_eq!(project.all(&lists).len(), 4);
        let icon = |name: &str| project.find(&name.parse().unwrap(), &lists).unwrap().icon;
        assert_eq!(icon("builder"), Some(RunnerIcon::Helmet));
        assert_eq!(icon("twin"), Some(RunnerIcon::Owl));
        assert_eq!(icon("own"), None);
    }

    #[test]
    fn the_hint_names_each_model_once_and_the_project() {
        let lists = lists();
        let hint = |of: &ProjectRunners, names: &[&str]| of.hint(&named(names), &lists);
        let payments = project(Some("payments-api"));
        assert_eq!(
            hint(&payments, &["builder"]).unwrap(),
            "In payments-api it runs Opus 5.6. Another project can use other models without \
             touching this workflow."
        );
        let starts = |names: &[&str]| {
            let said = hint(&payments, names).unwrap();
            said.split(". Another").next().unwrap().to_owned()
        };
        assert_eq!(
            starts(&["builder", "triage"]),
            "In payments-api they run Opus 5.6 and Haiku 5.5"
        );
        assert_eq!(
            starts(&["builder", "twin", "triage", "own"]),
            "In payments-api they run Opus 5.6, Haiku 5.5 and Codex default"
        );
        assert_eq!(
            starts(&["builder", "twin"]),
            "In payments-api they run Opus 5.6"
        );
        assert_eq!(hint(&payments, &["reviewer"]), None);
        let unnamed = hint(&project(None), &["builder"]).unwrap();
        assert!(
            unnamed.starts_with("In this project it runs Opus 5.6"),
            "{unnamed}"
        );
    }
}
