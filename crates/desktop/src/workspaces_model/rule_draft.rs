//! A rule of a workspace while a person edits it, and how a saved one reads on one line.
//!
//! What a person is writing is not a rule yet: the name of a fact can be half written, and two rows
//! can have the same one. So the editor holds a [`RuleDraft`], where all of that is text, and
//! [`RuleDraft::rule`] alone turns it into an [`AutomationRule`]. Whether the rule makes sense in
//! its workspace is for `Workspace::validate` to say, here as on the server.
//!
//! The rejected alternative edits the [`AutomationRule`] in place and keeps the name being written
//! beside it until a button adds it: a name nobody added would be lost on save without a word.

use yunta_domain::bridges::{BridgeDescription, BridgeField, KnownBridge};
use yunta_domain::id::{BridgeName, FactName};
use yunta_domain::ingestion::{WantedFacts, WorkItemSource};
use yunta_domain::routing::{AutomationConditions, AutomationRule};

use super::bridges::{bridge_description, source_title, BridgePick};

/// Where the requests of a rule come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceDraft {
    Anywhere,
    /// Somebody writes the request in Yunta.
    Yunta,
    Bridge(BridgePick),
}

/// A fact a rule asks for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FactDraft {
    pub name: String,
    pub value: String,
}

/// An [`AutomationRule`] as text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleDraft {
    pub id: String,
    pub source: SourceDraft,
    pub pattern: String,
    pub labels: Vec<String>,
    pub facts: Vec<FactDraft>,
    /// Empty when whoever asks says it, or is asked.
    pub project: String,
    /// Empty for a default.
    pub workflow: String,
    pub enabled: bool,
}

impl From<&AutomationRule> for RuleDraft {
    fn from(rule: &AutomationRule) -> Self {
        let AutomationRule {
            id,
            source,
            pattern,
            project,
            workflow,
            enabled,
            conditions: AutomationConditions { labels, facts },
        } = rule;
        let facts = facts.iter().map(|(name, value)| FactDraft {
            name: name.to_string(),
            value: value.clone(),
        });
        Self {
            id: id.clone(),
            source: match source {
                None => SourceDraft::Anywhere,
                Some(WorkItemSource::Workspace) => SourceDraft::Yunta,
                Some(WorkItemSource::Bridge(name)) => {
                    SourceDraft::Bridge(BridgePick::Offered(name.clone()))
                }
            },
            pattern: pattern.clone(),
            labels: labels.clone(),
            facts: facts.collect(),
            project: project.clone().unwrap_or_default(),
            workflow: workflow.clone().unwrap_or_default(),
            enabled: *enabled,
        }
    }
}

impl RuleDraft {
    /// A rule to fill in, under the first free id of `rules` that starts with `stem`.
    #[must_use]
    pub fn new(rules: &[Self], stem: &str, project: String) -> Self {
        let is_free = |id: &String| rules.iter().all(|rule| rule.id != *id);
        Self {
            id: (1..=rules.len() + 1)
                .map(|number| format!("{stem}-{number}"))
                .find(is_free)
                .unwrap_or_default(),
            source: SourceDraft::Anywhere,
            pattern: String::new(),
            labels: Vec::new(),
            facts: Vec::new(),
            project,
            workflow: String::new(),
            enabled: true,
        }
    }

    /// The rule to save, or what in it cannot be one. A row nobody wrote in asks for nothing.
    pub fn rule(&self) -> Result<AutomationRule, String> {
        let why = |problem: String| format!("Rule `{}`: {problem}", self.id.trim());
        let source = match &self.source {
            SourceDraft::Anywhere => None,
            SourceDraft::Yunta => Some(WorkItemSource::Workspace),
            SourceDraft::Bridge(pick) => Some(pick.name().map_err(why)?.into()),
        };
        let mut facts = WantedFacts::new();
        for FactDraft { name, value } in &self.facts {
            let (name, value) = (name.trim(), value.trim());
            if name.is_empty() && value.is_empty() {
                continue;
            }
            if name.is_empty() {
                return Err(why(format!("name the fact that is `{value}`")));
            }
            let name = FactName::parse(name).map_err(|error| why(error.to_string()))?;
            if facts.contains_key(&name) {
                return Err(why(format!("ask for `{name}` once")));
            }
            facts.insert(name, value.to_string());
        }
        let labels = self.labels.iter().map(|label| label.trim());
        let labels = labels.filter(|label| !label.is_empty()).map(str::to_string);
        Ok(AutomationRule {
            id: self.id.trim().to_string(),
            source,
            pattern: self.pattern.trim().to_string(),
            project: said(&self.project),
            workflow: said(&self.workflow),
            enabled: self.enabled,
            conditions: AutomationConditions {
                labels: labels.collect(),
                facts,
            },
        })
    }

    /// The bridge the rule is about so far.
    #[must_use]
    pub fn bridge(&self) -> Option<BridgeName> {
        match &self.source {
            SourceDraft::Bridge(pick) => pick.so_far(),
            SourceDraft::Anywhere | SourceDraft::Yunta => None,
        }
    }

    /// How the bridge of the rule describes the fact a person wrote as `name`.
    #[must_use]
    pub fn described_fact<'a>(
        &self,
        bridges: &'a [KnownBridge],
        name: &str,
    ) -> Option<&'a BridgeField> {
        let name = FactName::parse(name.trim()).ok()?;
        self.description(bridges)?.facts.get(&name)
    }

    /// The facts its bridge describes and the rule does not ask for yet.
    #[must_use]
    pub fn offered_facts<'a>(
        &self,
        bridges: &'a [KnownBridge],
    ) -> Vec<(&'a FactName, &'a BridgeField)> {
        let described = self.description(bridges).map(|bridge| &bridge.facts);
        let asked = |name: &FactName| self.facts.iter().any(|f| f.name.trim() == name.as_str());
        let described = described.into_iter().flatten();
        described.filter(|(name, _)| !asked(name)).collect()
    }

    fn description<'a>(&self, bridges: &'a [KnownBridge]) -> Option<&'a BridgeDescription> {
        bridge_description(bridges, &self.bridge()?)
    }

    /// What happens with a request the rule holds for.
    #[must_use]
    pub fn outcome(&self) -> String {
        match (said(&self.project), said(&self.workflow)) {
            (Some(project), Some(workflow)) => {
                format!("Starts {workflow} in {project} by itself.")
            }
            (None, Some(_)) => {
                "A rule with a workflow starts by itself, so it needs the project it starts in."
                    .to_string()
            }
            (Some(project), None) => format!(
                "Without a workflow it starts nothing by itself: requests like these go to {project}."
            ),
            (None, None) => "Without a workflow it starts nothing by itself: requests like these \
                             come here, and whoever asks says the project or is asked."
                .to_string(),
        }
    }
}

fn said(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// A saved rule on one line: what it asks for, and where it leads.
#[must_use]
pub fn rule_line(rule: &AutomationRule, bridges: &[KnownBridge]) -> String {
    let source = rule.source.as_ref();
    let mut asks = vec![source.map_or("Anywhere".to_string(), |s| source_title(bridges, s))];
    if rule.pattern != "*" {
        asks.push(rule.pattern.clone());
    }
    let labels = rule.conditions.labels.iter();
    asks.extend(labels.map(|label| format!("label: {label}")));
    let facts = rule.conditions.facts.iter();
    asks.extend(facts.map(|(name, value)| format!("{name}: {value}")));

    let mut line = asks.join("  ·  ");
    let project = rule.project.as_deref().unwrap_or("project as asked");
    let lead = match &rule.workflow {
        Some(workflow) => format!("  →  {project} / {workflow}"),
        None => format!("  →  {project}  ·  default"),
    };
    line.push_str(&lead);
    if !rule.enabled {
        line.push_str("  ·  disabled");
    }
    line
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn rule(json: serde_json::Value) -> AutomationRule {
        serde_json::from_value(json).unwrap()
    }

    fn bridges() -> Vec<KnownBridge> {
        serde_json::from_value(serde_json::json!([{
            "name": "tracker", "title": "Acme Tracker", "version": "1.0.0",
            "facts": {
                "board": {"title": "Board", "example": "PAY", "hint": "Before the dash of a key"},
                "kind": {"title": "Kind", "example": "Bug"},
            },
        }]))
        .unwrap()
    }

    #[test]
    fn a_rule_nobody_describes_is_saved_as_it_came() {
        for saved in [
            serde_json::json!({
                "id": "pages", "source": "alerts", "pattern": "disk*", "project": "shop",
                "workflow": "review", "enabled": false,
                "conditions": {"labels": ["night, urgent"], "facts": {"region": "eu-*"}},
            }),
            serde_json::json!({"id": "room", "source": "workspace", "pattern": "*"}),
            serde_json::json!({"id": "all", "pattern": "*", "project": "shop"}),
        ] {
            let saved = rule(saved);
            assert_eq!(RuleDraft::from(&saved).rule(), Ok(saved));
        }
    }

    #[test]
    fn what_is_half_written_is_told_and_never_dropped() {
        let saved = rule(serde_json::json!({"id": "bugs", "pattern": "*", "project": "shop"}));
        let fact = |name: &str, value: &str| FactDraft {
            name: name.into(),
            value: value.into(),
        };
        let with = |facts: Vec<FactDraft>| RuleDraft {
            facts,
            ..RuleDraft::from(&saved)
        };
        let blank = with(vec![fact(" ", "")]).rule();
        assert_eq!(blank, Ok(saved.clone()), "an empty row asks for nothing");
        for (facts, told) in [
            (vec![fact("", "PAY")], "PAY"),
            (vec![fact("Board Name", "PAY")], "Board Name"),
            (vec![fact("board", "PAY"), fact(" board", "SHOP")], "once"),
        ] {
            let why = with(facts).rule().unwrap_err();
            assert!(why.contains("bugs") && why.contains(told), "{why}");
        }

        let mut unnamed = RuleDraft::from(&saved);
        for (written, told) in [("", "name of the bridge"), ("Acme Tracker", "Acme Tracker")] {
            unnamed.source = SourceDraft::Bridge(BridgePick::Written(written.into()));
            let why = unnamed.rule().unwrap_err();
            assert!(why.contains(told), "{why}");
        }
        unnamed.source = SourceDraft::Bridge(BridgePick::Written(" alerts ".into()));
        let source = unnamed.rule().unwrap().source.unwrap();
        assert_eq!(source.as_str(), "alerts");
    }

    #[test]
    fn a_bridge_offers_the_facts_the_rule_does_not_ask_for() {
        let bridges = bridges();
        let mut draft = RuleDraft::new(&[], "auto", String::new());
        assert!(draft.offered_facts(&bridges).is_empty(), "no bridge chosen");

        draft.source = SourceDraft::Bridge(BridgePick::Written("tracker".into()));
        draft.facts.push(FactDraft {
            name: "board".into(),
            value: String::new(),
        });
        let offered = draft.offered_facts(&bridges);
        let titles: Vec<&str> = offered.iter().map(|(_, f)| f.title.as_str()).collect();
        assert_eq!(titles, ["Kind"]);
        let board = draft.described_fact(&bridges, "board").unwrap();
        assert_eq!(board.hint.as_deref(), Some("Before the dash of a key"));
        assert_eq!(draft.described_fact(&bridges, "region"), None);
    }

    #[test]
    fn a_new_rule_takes_a_free_id() {
        let mut rules = vec![RuleDraft::new(&[], "auto", String::new())];
        rules.push(RuleDraft::new(&rules, "auto", String::new()));
        rules.remove(0);
        let next = RuleDraft::new(&rules, "auto", String::new());
        assert_eq!(
            (rules[0].id.as_str(), next.id.as_str()),
            ("auto-2", "auto-1")
        );
    }

    #[test]
    fn a_rule_says_on_one_line_what_it_asks_for_and_where_it_leads() {
        let bridges = bridges();
        let line = |saved| rule_line(&rule(saved), &bridges);
        assert_eq!(
            line(serde_json::json!({
                "id": "bugs", "source": "tracker", "pattern": "retry", "project": "shop",
                "workflow": "review",
                "conditions": {"labels": ["bug"], "facts": {"board": "PAY"}},
            })),
            "Acme Tracker  ·  retry  ·  label: bug  ·  board: PAY  →  shop / review"
        );
        assert_eq!(
            line(serde_json::json!({
                "id": "room", "source": "alerts", "pattern": "*", "enabled": false,
                "conditions": {"facts": {"region": "eu"}},
            })),
            "alerts  ·  region: eu  →  project as asked  ·  default  ·  disabled"
        );
    }

    #[test]
    fn a_draft_tells_what_leaving_out_the_workflow_means() {
        let mut draft = RuleDraft::new(&[], "auto", "shop".into());
        assert!(draft.outcome().contains("starts nothing by itself"));
        assert!(draft.outcome().contains("go to shop"));
        draft.workflow = "review".into();
        assert_eq!(draft.outcome(), "Starts review in shop by itself.");
        draft.project.clear();
        assert!(draft.outcome().contains("needs the project"));
        draft.workflow.clear();
        assert!(draft.outcome().contains("whoever asks says the project"));
    }
}
