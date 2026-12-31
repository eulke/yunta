//! Settings reads one YAML layer and changes only the entries a person edits.
//! The effective configuration can explain a field but is never a source for saving.

use std::collections::BTreeSet;

use crate::config::{
    parse_config, resolve_layers, AgentProfileIcon, AgentProfilePersonality, Config, ConfigLayer,
    ConfigScope, PriceSource,
};
use crate::limit_keys::LimitKeys;
use crate::outside_plan::{OutsidePlan, OutsidePlanLayers};
use crate::policy::OrgPolicy;
use crate::spend::{Measure, Prices, Rate, SpendLimit, Usd};
use crate::yaml::{parse_yaml, YamlError};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

mod controls;
mod leeway;
mod shared;

pub use shared::{
    owning_organization, validate_shared, ProjectDefaults, SettingsOwner, SharedSettings,
};

pub use leeway::{LeewayChoice, LeewayFiles, LeewayPlaces, LeewaySetting};

/// Where a layer says what a step does with a file its plan does not name.
const OUTSIDE_PLAN: [&str; 2] = ["permissions", "outside_plan"];
/// The kind of that field: a [`Choice`](crate::outside_plan::Choice) with the places it holds in,
/// written as one text.
pub const OUTSIDE_PLAN_KIND: &str = "outside_plan";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum ConfigEdit {
    Set { path: Vec<String>, value: Value },
    Unset { path: Vec<String> },
}

/// Only keys present in the edited layer occur in `values`. The client can remove
/// any override without copying values inherited from another layer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfigForm {
    pub source: String,
    pub values: Value,
    pub fields: Vec<ConfigField>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog: Option<ConfigCatalog>,
}

/// References resolved against this draft. An absent catalog means resolution is unavailable.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfigCatalog {
    pub providers: Vec<ConfigProviderChoice>,
    pub agent_profiles: Vec<ConfigAgentProfileChoice>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub assignments: std::collections::BTreeMap<crate::id::AgentName, crate::roles::RoleAssignment>,
    pub commands: Vec<String>,
    pub environments: Vec<String>,
    pub secrets: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfigProviderChoice {
    pub id: String,
    pub cli: Option<String>,
    pub efforts: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfigAgentProfileChoice {
    pub name: String,
    pub provider: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub fallback: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<AgentProfileIcon>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub personality: Option<AgentProfilePersonality>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConfigQuantity {
    Duration,
    Bytes,
    /// Dollars, written `$25` or `0.50`. A millionth of a dollar is its unit in `min` and `max`.
    Money,
    /// Tokens, written `40M` or `600,000`.
    Tokens,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FieldRules {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quantity: Option<ConfigQuantity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zero: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherited: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub impact: Option<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub blocked: std::collections::BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfigField {
    pub path: Vec<String>,
    pub label: String,
    /// Fields that share a row are one line on screen, under this name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row: Option<String>,
    pub section: String,
    pub description: String,
    pub kind: String,
    pub options: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules: Option<FieldRules>,
    /// The control of a field of [`OUTSIDE_PLAN_KIND`]. Absent on every other.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leeway: Option<LeewaySetting>,
}

/// Reads the choice as a surface sends it: its text, or the same already parsed.
fn outside_plan(value: &Value) -> Result<OutsidePlan, String> {
    match value {
        Value::String(text) => text.parse().map_err(|e: YamlError| e.message),
        other => OutsidePlan::deserialize(other).map_err(|e| e.to_string()),
    }
}

impl ConfigField {
    fn is_in_dollars(&self) -> bool {
        let rules = self.rules.as_ref();
        rules.and_then(|rules| rules.quantity) == Some(ConfigQuantity::Money)
    }

    /// The option `value` picks, as [`FieldRules::blocked`] names it.
    #[must_use]
    pub fn option_of(&self, value: &Value) -> String {
        let picked = (self.kind == OUTSIDE_PLAN_KIND)
            .then(|| outside_plan(value).ok())
            .flatten();
        match (picked, value) {
            (Some(picked), _) => picked.choice().key().to_string(),
            (None, Value::String(text)) => text.clone(),
            (None, other) => other.to_string(),
        }
    }
}

impl ConfigForm {
    /// The same for who may not see prices: no field is in dollars.
    #[must_use]
    pub fn without_prices(self) -> Self {
        Self {
            fields: fields_without_dollars(self.fields),
            ..self
        }
    }

    /// Keeps what the daemon said of the other layers in `before`, until it answers for this one. A
    /// form read from a draft knows its layer alone, and would open for a moment what they close.
    pub fn keep_the_other_layers(&mut self, before: &Self) {
        fn at<'a>(values: &'a Value, path: &[String]) -> Option<&'a Value> {
            path.iter().try_fold(values, |v, k| v.get(k))
        }
        let old: std::collections::BTreeMap<_, _> = before
            .fields
            .iter()
            .map(|field| (&field.path, field))
            .collect();
        for field in &mut self.fields {
            let Some(previous) = old.get(&field.path) else {
                continue;
            };
            let value = at(&self.values, &field.path);
            let same = value == at(&before.values, &field.path);
            if same {
                field.effective.clone_from(&previous.effective);
                field.leeway.clone_from(&previous.leeway);
                field.rules.clone_from(&previous.rules);
                continue;
            }
            if let Some(parent) = &previous.rules {
                let blocked =
                    value.is_some_and(|v| parent.blocked.contains_key(&field.option_of(v)));
                let rules = field.rules.get_or_insert_default();
                rules.inherited.clone_from(&parent.inherited);
                rules.origin.clone_from(&parent.origin);
                rules.blocked.clone_from(&parent.blocked);
                if value.is_none() || blocked {
                    field.effective.clone_from(&parent.inherited);
                }
            }
            if let (Some(held), Some(said)) = (field.leeway.as_mut(), previous.leeway.as_ref()) {
                held.follow_restrictions(said);
            }
        }
    }
}

/// `fields` without the ones in dollars. The first line that lost one says why, once for all.
fn fields_without_dollars(fields: Vec<ConfigField>) -> Vec<ConfigField> {
    let fields = fields.into_iter();
    let (hidden, mut fields): (Vec<_>, Vec<_>) = fields.partition(ConfigField::is_in_dollars);
    let lost_one = |field: &&mut ConfigField| {
        field.row.is_some() && hidden.iter().any(|it| it.row == field.row)
    };
    if let Some(field) = fields.iter_mut().find(lost_one) {
        let why = " Your organization hides prices, so limits in dollars do not show here.";
        field.description.push_str(why);
    }
    fields
}

/// `source`, the configuration of `scope` as it is written, without what it sets in dollars. One
/// that cannot be read is left out whole, since nobody can tell what in it is a price.
#[must_use]
pub fn without_prices(source: &str, scope: ConfigScope) -> String {
    let read = |edits: &[ConfigEdit]| form(source, scope, edits, None);
    let priceless = read(&[]).and_then(|written| {
        let in_dollars = written.fields.iter().filter(|field| field.is_in_dollars());
        let unset = in_dollars.map(|field| ConfigEdit::Unset {
            path: field.path.clone(),
        });
        read(&unset.collect::<Vec<_>>())
    });
    match priceless {
        Ok(form) => form.source,
        Err(_) => "# This file has an error, and your organization hides prices.\n".to_owned(),
    }
}

/// Builds a form without touching a file. Callers keep the original revision for save.
pub fn form(
    source: &str,
    scope: ConfigScope,
    edits: &[ConfigEdit],
    effective: Option<&Config>,
) -> Result<ConfigForm, String> {
    form_under(
        source,
        scope,
        edits,
        effective,
        &OutsidePlanLayers::default(),
    )
}

/// The form of a layer over others while one of those does not read. Nobody knows what is in force
/// then, so no field says a value from above. `standing` is what the ones that read say of files
/// outside a plan: the strictest wins, so it holds whatever the broken one says.
pub fn form_over_a_broken_layer(
    source: &str,
    scope: ConfigScope,
    edits: &[ConfigEdit],
    standing: &OutsidePlanLayers,
) -> Result<ConfigForm, String> {
    form_under(source, scope, edits, None, standing)
}

fn form_under(
    source: &str,
    scope: ConfigScope,
    edits: &[ConfigEdit],
    effective: Option<&Config>,
    above: &OutsidePlanLayers,
) -> Result<ConfigForm, String> {
    let (mut draft, layer) = apply(source, scope, edits)?;
    refuse_looser(edits, layer.as_ref(), above)?;
    let priced = priced_models(&draft.values, effective);
    draft.fields = fields(&draft.values, scope, effective, &priced);
    let beside = above.person.as_ref();
    set_leeway(&mut draft.fields, scope, layer.as_ref(), above, beside);
    draft.catalog = effective.map(ConfigCatalog::resolved);
    Ok(draft)
}

/// Uses the same layer resolver as launch. Only presentation fields inherit values.
/// The caller supplies trusted parents in precedence order, excluding the edited layer. `project` is
/// what the project picked for files outside a plan, when a person edits their own layer: it inherits
/// nothing from it, and still says when the project is stricter.
pub fn layered_form(
    source: &str,
    scope: ConfigScope,
    edits: &[ConfigEdit],
    parents: Vec<ConfigLayer>,
    project: Option<&OutsidePlan>,
    policy: impl Fn(&mut Config),
) -> Result<ConfigForm, String> {
    let mut layers = parents;
    let (mut draft, layer) = apply(source, scope, edits)?;
    let priced = priced_models(&draft.values, layers.iter().map(|layer| &layer.config));
    let of = |values: &Value, config: Option<&Config>| fields(values, scope, config, &priced);
    let mut origins = std::collections::BTreeMap::new();
    let mut base = Config::default();
    let mut parent_fields = of(&draft.values, Some(&base));
    for (index, parent) in layers.iter().enumerate() {
        let name = match parent.scope {
            Some(ConfigScope::Machine) => "Machine",
            Some(ConfigScope::Organization) => "Organization",
            Some(ConfigScope::Shared) => "Shared defaults",
            Some(ConfigScope::Person) => "Personal",
            _ => continue,
        };
        let Some(prefix) = layers.get(..=index) else {
            continue;
        };
        base = resolve_layers(prefix);
        let next = of(&draft.values, Some(&base));
        for (before, after) in parent_fields.iter().zip(&next) {
            // A default may be pinned even when it agrees with the built-in value.
            // A layer that tries to lift a restriction never owns the result.
            let pinned = after.path == ["metrics", "enabled"] && parent.explicit_metrics_enabled
                || after.path == ["side_chat", "enabled"]
                    && parent.explicit_side_chat_enabled
                    && parent.config.host.side_chat.enabled == base.host.side_chat.enabled;
            if before.effective != after.effective || pinned {
                origins.insert(after.path.clone(), name);
            }
        }
        parent_fields = next;
    }
    policy(&mut base);
    refuse_looser(edits, layer.as_ref(), &base.run.permissions.outside_plan)?;
    let inherited = of(&draft.values, Some(&base));
    for (before, after) in parent_fields.iter().zip(&inherited) {
        if before.effective != after.effective {
            origins.insert(after.path.clone(), "Organization policy");
        }
    }
    let local = of(&draft.values, layer.as_ref().map(|l| &l.config));
    let parent_count = layers.len();
    layers.extend(layer);
    let mut resolved = resolve_layers(&layers);
    let own = layers.split_off(parent_count);
    let requested = of(&draft.values, Some(&resolved));
    policy(&mut resolved);
    draft.fields = of(&draft.values, Some(&resolved));
    let above = &base.run.permissions.outside_plan;
    let beside = above.person.as_ref().or(project);
    set_leeway(&mut draft.fields, scope, own.first(), above, beside);
    draft.catalog = Some(ConfigCatalog::resolved(&resolved));
    for ((field, before), (parent, local)) in draft
        .fields
        .iter_mut()
        .zip(requested)
        .zip(inherited.into_iter().zip(local))
    {
        let origin = origins.get(&field.path).copied();
        controls::restrict_choices(field, scope, &layers, &base, origin);
        let overridden = field
            .path
            .iter()
            .try_fold(&draft.values, |v, k| v.get(k))
            .is_some();
        let rules = field.rules.get_or_insert_default();
        rules.inherited.clone_from(&parent.effective);
        rules.origin = origin.map(str::to_owned);
        let policy_note = (field.effective != before.effective)
            .then_some("Organization policy changes the effective value.");
        if let Some(note) = policy_note {
            rules.impact = Some(note.into());
        } else if overridden && field.effective != local.effective {
            rules.impact = Some(controls::explain_limit(
                &field.path,
                rules.origin.as_deref(),
                field.effective.as_deref(),
            ));
        }
        if field.kind == "toggle" {
            continue;
        }
        if let Some(note) = policy_note {
            field.description.push(' ');
            field.description.push_str(note);
        }
        if let Some(name) = origin {
            if !overridden {
                field
                    .description
                    .push_str(&format!(" Inherited from {name}."));
            } else if field.section == "Limits" {
                if let Some(value) = &parent.effective {
                    field
                        .description
                        .push_str(&format!(" {name} sets the inherited limit to {value}."));
                }
            }
        }
    }
    Ok(draft)
}

/// Gives the field of the choice outside the plan its control, for a layer that says what `own`
/// says.
fn set_leeway(
    fields: &mut [ConfigField],
    scope: ConfigScope,
    own: Option<&ConfigLayer>,
    above: &OutsidePlanLayers,
    beside: Option<&OutsidePlan>,
) {
    let own = own.and_then(|own| own.config.run.permissions.outside_plan.said().next());
    let own = own.map(|(_, said)| said);
    let field = fields.iter_mut().find(|field| field.path == OUTSIDE_PLAN);
    if let Some(field) = field {
        field.leeway = Some(LeewaySetting::of(scope, own, above, beside));
    }
}

/// Refuses `edits` that pick for files outside a plan something looser than what is `above`.
fn refuse_looser(
    edits: &[ConfigEdit],
    layer: Option<&ConfigLayer>,
    above: &OutsidePlanLayers,
) -> Result<(), String> {
    let Some(layer) = layer.filter(|_| edits.iter().any(sets_outside_plan)) else {
        return Ok(());
    };
    let own = &layer.config.run.permissions.outside_plan;
    let refused = own.said().find_map(|(_, picked)| above.refusal(picked));
    refused.map_or(Ok(()), Err)
}

/// Whether an edit writes the choice, a part of it or a group that holds it. An edit of another
/// setting leaves a choice its parents no longer allow as it is, for a person to mend.
fn sets_outside_plan(edit: &ConfigEdit) -> bool {
    match edit {
        ConfigEdit::Set { path, .. } => path.iter().zip(OUTSIDE_PLAN).all(|(key, own)| key == own),
        ConfigEdit::Unset { .. } => false,
    }
}

fn apply(
    source: &str,
    scope: ConfigScope,
    edits: &[ConfigEdit],
) -> Result<(ConfigForm, Option<ConfigLayer>), String> {
    if edits.len() > 128 {
        return Err("Preview up to 128 changes at a time.".into());
    }
    let empty = source
        .lines()
        .all(|l| l.trim().is_empty() || l.trim_start().starts_with('#'));
    let mut yaml = source.to_owned();
    let mut values = if empty {
        serde_json::json!({})
    } else {
        read_values(source)?
    };
    for edit in edits {
        let (path, value) = match edit {
            ConfigEdit::Set { path, value } => (path, Some(value)),
            ConfigEdit::Unset { path } => (path, None),
        };
        if path.is_empty()
            || path.len() > 16
            || path
                .iter()
                .any(|p| p.trim().is_empty() || p.chars().any(char::is_control))
        {
            return Err("Choose a non-empty configuration key up to 16 levels deep.".into());
        }
        if values == serde_json::json!({}) && empty && value.is_some() {
            if !yaml.is_empty() && !yaml.ends_with('\n') {
                yaml.push('\n');
            }
            yaml.push_str("version: 1\n");
            values = serde_json::json!({"version":1});
        }
        yaml = patch(&yaml, &mut values, path, value)?;
    }
    let layer = if empty && values.as_object().is_some_and(|v| v.is_empty()) {
        None
    } else {
        Some(parse_config(&yaml, scope).map_err(|e| e.to_string())?)
    };
    Ok((
        ConfigForm {
            source: yaml,
            values,
            fields: Vec::new(),
            catalog: None,
        },
        layer,
    ))
}

fn read_values(yaml: &str) -> Result<Value, String> {
    let parsed = parse_yaml(yaml).map_err(|e| e.to_string())?;
    parsed.as_mapping("config").map_err(|e| e.to_string())?;
    Ok(parsed.to_json())
}

fn patch(
    source: &str,
    values: &mut Value,
    path: &[String],
    value: Option<&Value>,
) -> Result<String, String> {
    use yaml_edit::YamlFile;
    let written = match value {
        Some(value) if path == OUTSIDE_PLAN => Some(outside_plan(value)?),
        _ => None,
    };
    let typed = written.as_ref().map(|written| serde_json::json!(written));
    let value = typed.as_ref().or(value);
    // A block with no children parses as null. Prune only groups emptied by this reset.
    let error = || {
        format!(
            "Cannot safely edit {}. Review the source in Advanced.",
            path.join(".")
        )
    };
    let mut depth = path.len();
    if value.is_none() {
        depth = 1;
        let mut node = &*values;
        for (i, segment) in path.iter().enumerate() {
            if node.as_object().is_some_and(|m| m.len() > 1) {
                depth = i + 1;
            }
            let Some(child) = node.get(segment) else {
                return Ok(source.to_owned());
            };
            node = child;
        }
    }
    let tree = YamlFile::parse(source).tree();
    let mut target = tree
        .document()
        .and_then(|d| d.as_mapping())
        .ok_or_else(error)?;
    let mut parent = &mut *values;
    let mut segments = path.iter().take(depth).peekable();
    let key = loop {
        let key = segments.next().ok_or_else(error)?;
        if segments.peek().is_none() || parent.get(key).is_none() {
            break key.as_str();
        }
        target = target.get_mapping(key.as_str()).ok_or_else(error)?;
        parent = parent.get_mut(key).ok_or_else(error)?;
    };
    let map = parent.as_object_mut().ok_or_else(error)?;
    let next = value.map(|v| {
        let groups: Vec<&String> = segments.rev().collect();
        let next = groups.iter().fold(
            v.clone(),
            |child, name| serde_json::json!({(name.as_str()):child}),
        );
        let text = match written {
            Some(written) => groups.iter().fold(written.to_string(), |child, name| {
                format!("{{ {name}: {child} }}")
            }),
            None => next.to_string(),
        };
        (next, text)
    });
    if map.get(key) == next.as_ref().map(|(next, _)| next) {
        return Ok(source.to_owned());
    }
    if let Some((next, text)) = next {
        // Flow values keep the surrounding mapping's indentation and style.
        let fragment = YamlFile::parse(&text).tree();
        let doc = fragment.document().ok_or_else(error)?;
        if let Some(child) = doc.as_mapping() {
            target.set(key, child);
        } else if let Some(child) = doc.as_sequence() {
            target.set(key, child);
        } else {
            target.set(key, doc.as_scalar().ok_or_else(error)?);
        }
        map.insert(key.into(), next);
    } else {
        target.remove(key).ok_or_else(error)?;
        map.remove(key);
    }
    let updated = tree.to_string();
    if read_values(&updated).as_ref() != Ok(&*values) {
        return Err(error());
    }
    Ok(updated)
}

/// What a person sets a field with.
enum Control {
    Text,
    Number,
    Quantity(ConfigQuantity),
    Adoption,
    Toggle,
    List,
    Select(&'static [&'static str]),
    /// Its kind is its own and its options stay empty: each option but two carries places, so a
    /// surface that paints a closed list for any `options` would lose them.
    OutsidePlan,
}

/// A limit a person sets on one line: what it may cost beside how many tokens it may use.
struct LimitRow {
    section: &'static str,
    name: &'static str,
    /// The mapping that holds its keys. Empty when they are at the top of the file.
    within: &'static str,
    keys: LimitKeys,
    description: &'static str,
}

const EACH_RUN: LimitRow = LimitRow {
    section: "Limits",
    name: "Each run",
    within: "limits",
    keys: LimitKeys::RUN,
    description: "What one run may use. Set a cost, tokens, or both: the run stops at whichever \
                  it reaches first. Empty is no limit.",
};
const EACH_SESSION: LimitRow = LimitRow {
    section: "Limits",
    name: "Each session of an agent",
    within: "limits",
    keys: LimitKeys::SESSION,
    description: "What an agent may use each time it starts to work. Set a cost, tokens, or both: \
                  the session stops at whichever it reaches first. Empty is no limit.",
};
const AFTER_THE_PLAN: LimitRow = LimitRow {
    section: "Limits",
    name: "Kept for after the plan",
    within: "limits",
    keys: LimitKeys::DOWNSTREAM,
    description: "What a plan leaves of the run's limit for what comes after it, such as a \
                  review. With a cost and tokens, the plan stops at whichever it reaches first. \
                  Empty keeps nothing.",
};
const SIDE_CHAT_EACH_DAY: LimitRow = LimitRow {
    section: "Limits",
    name: "Side chat, each day",
    within: "side_chat",
    keys: LimitKeys::SIDE_CHAT_DAY,
    description: "What one person may use on questions in 24 hours, in all runs. Set a cost, \
                  tokens, or both: the answers stop at whichever is reached first. Empty is no \
                  limit.",
};
const ORGANIZATION_EACH_RUN: LimitRow = LimitRow {
    section: "Organization",
    name: "Each run, at most",
    within: "",
    keys: LimitKeys::POLICY_RUN,
    description: "What a run of any project may use, whatever limit the run has. Set a cost, \
                  tokens, or both: the run stops at whichever it reaches first. Empty is no limit.",
};
const ORGANIZATION_EACH_DAY: LimitRow = LimitRow {
    section: "Organization",
    name: "Each day",
    within: "",
    keys: LimitKeys::POLICY_DAY,
    description: "What each project may use in a day, which starts at midnight UTC. Set a cost, \
                  tokens, or both: the project stops at whichever it reaches first. Empty is no \
                  limit.",
};
const ORGANIZATION_EACH_MONTH: LimitRow = LimitRow {
    section: "Organization",
    name: "Each month",
    within: "",
    keys: LimitKeys::POLICY_MONTH,
    description: "What each project may use in a month, which starts at midnight UTC of its first \
                  day. Set a cost, tokens, or both: the project stops at whichever it reaches \
                  first. Empty is no limit.",
};

/// The fields of a form, in the order a screen shows them.
struct FieldList {
    fields: Vec<ConfigField>,
    /// Whether a configuration gives the values, so a field can say its own.
    resolved: bool,
}

impl FieldList {
    fn add(
        &mut self,
        section: &str,
        key: &str,
        label: &str,
        control: Control,
        description: &str,
        value: Value,
    ) {
        let path = key.split('.').map(String::from).collect();
        self.push(section, path, label, control, description, value);
    }

    fn push(
        &mut self,
        section: &str,
        path: Vec<String>,
        label: &str,
        control: Control,
        description: &str,
        value: Value,
    ) {
        let quantity = match &control {
            Control::Quantity(unit) => Some(*unit),
            Control::Text
            | Control::Number
            | Control::Adoption
            | Control::Toggle
            | Control::List
            | Control::Select(_)
            | Control::OutsidePlan => None,
        };
        let (kind, options) = match control {
            Control::Text | Control::Quantity(_) => ("text", vec![]),
            Control::Adoption => (
                "number",
                (0..=crate::ingestion::MAX_ADOPTION_LEVEL)
                    .map(|n| n.to_string())
                    .collect(),
            ),
            Control::Number => ("number", vec![]),
            Control::Toggle => ("toggle", vec![]),
            Control::List => ("list", vec![]),
            Control::OutsidePlan => (OUTSIDE_PLAN_KIND, vec![]),
            Control::Select(choices) => (
                "select",
                choices.iter().copied().map(String::from).collect(),
            ),
        };
        let effective = match value {
            _ if !self.resolved => None,
            Value::Null => None,
            Value::String(s) => Some(s),
            Value::Array(items) => Some(
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
            other => Some(other.to_string()),
        };
        self.fields.push(ConfigField {
            rules: FieldRules::for_control(&path.join("."), kind, quantity),
            path,
            label: label.into(),
            row: None,
            section: section.into(),
            description: description.into(),
            kind: kind.into(),
            options,
            effective,
            leeway: None,
        });
    }

    fn limit(&mut self, row: &LimitRow, limit: &SpendLimit) {
        for measure in Measure::ALL {
            let (label, unit) = match measure {
                Measure::Cost => ("Cost", ConfigQuantity::Money),
                Measure::Tokens => ("Tokens", ConfigQuantity::Tokens),
            };
            let key = row.keys.of(measure);
            let path = [row.within, key]
                .into_iter()
                .filter(|part| !part.is_empty());
            let amount = limit.of(measure).map(|amount| measure.write(amount));
            self.push(
                row.section,
                path.map(String::from).collect(),
                label,
                Control::Quantity(unit),
                row.description,
                serde_json::json!(amount),
            );
            self.in_row(row.name);
        }
    }

    /// The rates of `model`, one line.
    fn rates(&mut self, model: &str, rate: Option<&Rate>) {
        type Price = fn(&Rate) -> Usd;
        let prices: [(&str, &str, Price); 5] = [
            ("input", "Input", |rate| rate.input),
            ("cache_read", "Cache read", |rate| rate.cache_read),
            ("cache_write", "Cache write", |rate| rate.cache_write),
            ("cache_write_1h", "One-hour cache write", |rate| {
                rate.cache_write_1h
            }),
            ("output", "Output", |rate| rate.output),
        ];
        for (key, label, price) in prices {
            let path = ["prices", "models", model, key];
            self.push(
                "Prices",
                path.map(String::from).to_vec(),
                label,
                Control::Quantity(ConfigQuantity::Money),
                "Dollars for a million tokens. A price of the cache you leave out is the one of the \
                 input.",
                serde_json::json!(rate.map(|rate| price(rate).write())),
            );
            self.in_row(model);
        }
    }

    /// Puts the last field on the line called `name`.
    fn in_row(&mut self, name: &str) {
        if let Some(field) = self.fields.last_mut() {
            field.row = Some(name.to_string());
        }
    }
}

/// What a policy says an organization may use, as fields. A path is a key of the policy, and the
/// text a person writes in the field is a value the policy takes. Who may not see `prices` has no
/// field in dollars, rather than one that says there is no limit.
#[must_use]
pub fn policy_fields(policy: &OrgPolicy, prices: Prices) -> Vec<ConfigField> {
    let mut form = FieldList {
        fields: Vec::new(),
        resolved: true,
    };
    form.limit(&ORGANIZATION_EACH_RUN, &policy.per_run);
    form.limit(&ORGANIZATION_EACH_DAY, &policy.per_day);
    form.limit(&ORGANIZATION_EACH_MONTH, &policy.per_month);
    match prices {
        Prices::Shown => form.fields,
        Prices::Hidden => fields_without_dollars(form.fields),
    }
}

/// The models a person can see a price of their own for: those the draft writes and those a layer
/// has. Every form of one draft lists the same, so its fields stay in the same places whatever
/// configuration gives their values.
fn priced_models<'a>(
    values: &Value,
    configs: impl IntoIterator<Item = &'a Config>,
) -> BTreeSet<String> {
    let draft = values
        .pointer("/prices/models")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|models| models.keys().cloned());
    let layers = configs.into_iter();
    draft
        .chain(layers.flat_map(|config| config.host.prices.models.keys().cloned()))
        .collect()
}

fn fields(
    values: &Value,
    scope: ConfigScope,
    effective: Option<&Config>,
    priced: &BTreeSet<String>,
) -> Vec<ConfigField> {
    use serde_json::json;
    use Control::{List, Number, Quantity, Select, Text, Toggle};
    let mut form = FieldList {
        fields: Vec::new(),
        resolved: effective.is_some(),
    };
    let default;
    let c = if let Some(config) = effective {
        config
    } else {
        default = Config::default();
        &default
    };
    let run = &c.run;
    form.add(
        "General",
        "project.base",
        "Base branch",
        Text,
        "Branch new runs start from.",
        json!(run.project_base),
    );
    form.add(
        "General",
        "defaults.ask",
        "Approval requests",
        Select(&["when_needed", "always"]),
        "Choose when to ask for a decision.",
        json!(run.default_ask),
    );
    form.add(
        "General",
        "defaults.loads",
        "Session settings",
        Select(&["run", "person"]),
        "Choose how agents load CLI settings.",
        json!(run.default_loads),
    );
    form.add(
        "General",
        "metrics.enabled",
        "Collect metrics",
        Toggle,
        "Record usage for Health.",
        json!(run.metrics_enabled),
    );
    form.add(
        "General",
        "adoption.level",
        "Adoption ceiling",
        Control::Adoption,
        "Limit automation for this project. Raising the ceiling does not promote a pack.",
        json!(run
            .adoption_level
            .unwrap_or(crate::ingestion::MAX_ADOPTION_LEVEL)),
    );
    form.add(
        "General",
        "guards",
        "Guard commands",
        List,
        "Choose the checks that must pass for this project.",
        json!(run.guards),
    );
    let side_chat = &c.host.side_chat;
    form.add(
        "Side chat",
        "side_chat.enabled",
        "Answer questions",
        Toggle,
        "Ask about a run without touching it.",
        json!(side_chat.enabled),
    );
    if matches!(scope, ConfigScope::Person | ConfigScope::Shared) {
        form.add(
            "Side chat",
            "side_chat.agent_profile",
            "Agent profile",
            Text,
            "Agent profile that answers. Without one, the provider of the run answers.",
            json!(side_chat.agent_profile),
        );
    }

    let limits = &run.limits;
    form.limit(&EACH_RUN, &limits.run);
    form.limit(&EACH_SESSION, &limits.session);
    form.limit(&AFTER_THE_PLAN, &limits.downstream);
    form.limit(&SIDE_CHAT_EACH_DAY, &side_chat.per_day);
    let resolved = json!(limits);
    for (key, label, hint) in [
        (
            "parallel_sessions",
            "Parallel sessions",
            "Sessions that can run at once.",
        ),
        (
            "parallel_runs",
            "Parallel runs",
            "Runs that can execute at once.",
        ),
        (
            "parallel_environments",
            "Parallel environments",
            "Environments that can run at once.",
        ),
        (
            "max_concurrent_runs_per_repo",
            "Runs per repository",
            "Limit parallel work in the same repository.",
        ),
        (
            "visits",
            "Step visits",
            "Limit the visits a run makes to all its steps.",
        ),
        (
            "call_depth",
            "Workflow depth",
            "Limit nested calls to other workflows.",
        ),
        (
            "contest_rounds",
            "Contest rounds",
            "Limit rounds of review.",
        ),
        (
            "knowledge_calls_per_session",
            "Knowledge calls",
            "Limit lookups in one session.",
        ),
        (
            "session_processes",
            "Processes per session",
            "Limit the number of processes a session can start.",
        ),
    ] {
        form.add(
            "Limits",
            &format!("limits.{key}"),
            label,
            Number,
            hint,
            resolved.get(key).cloned().unwrap_or_default(),
        );
    }
    form.add(
        "Limits",
        "limits.strict_budget",
        "Only limits a provider holds exactly",
        Toggle,
        "A limit stops a session once it is passed, so a little more can be used. Turn this on to \
         refuse a run whose provider cannot stop in time.",
        json!(limits.strict_budget),
    );
    for (key, label, duration) in [
        ("session_idle", "Idle timeout", Some(limits.session_idle)),
        ("session_wall", "Session timeout", limits.session_wall),
        (
            "judgment_timeout",
            "Check timeout",
            Some(limits.judgment_timeout),
        ),
    ] {
        form.add(
            "Limits",
            &format!("limits.{key}"),
            label,
            Quantity(ConfigQuantity::Duration),
            "Use a duration such as 30s or 10m.",
            json!(duration.map(|v| format!("{}s", v.0))),
        );
    }
    for (key, label) in [
        ("tool_output_inline", "Inline tool output"),
        ("inline_context", "Inline context"),
        ("session_memory", "Session memory"),
        ("disk", "Disk space"),
        ("object_size", "Object size"),
        ("artifact_size", "Artifact size"),
        ("checkpoint_size", "Checkpoint size"),
    ] {
        form.add(
            "Limits",
            &format!("limits.{key}"),
            label,
            Quantity(ConfigQuantity::Bytes),
            "Enter bytes or a size such as 8MiB.",
            resolved.get(key).cloned().unwrap_or_default(),
        );
    }
    let p = &run.permissions;
    form.add(
        "Permissions",
        "permissions.read.mode",
        "Home access",
        Select(&["private-home", "allowlist", "open"]),
        "Project rules can only tighten host access.",
        json!(c.host.read.mode),
    );
    form.add(
        "Permissions",
        "permissions.outside_plan",
        "When a step needs something outside the plan",
        Control::OutsidePlan,
        "What a step does with a file its plan does not name. The strictest layer decides.",
        json!(p.outside_plan.in_force()),
    );
    for (key, label, hint, entries) in [
        (
            "read.allow",
            "Readable paths",
            "Allow reads inside these paths.",
            &c.host.read.allow,
        ),
        (
            "read.deny",
            "Private paths",
            "Hide these paths from launched processes.",
            &c.host.read.deny,
        ),
        (
            "paths.deny",
            "Protected paths",
            "Block edits to matching paths.",
            &p.paths_deny,
        ),
        (
            "commands.allow",
            "Allowed commands",
            "Allow matching commands.",
            &p.commands_allow,
        ),
        (
            "commands.deny",
            "Blocked commands",
            "Block matching commands.",
            &p.commands_deny,
        ),
    ] {
        form.add(
            "Permissions",
            &format!("permissions.{key}"),
            label,
            List,
            hint,
            json!(entries),
        );
    }
    if scope != ConfigScope::Project {
        form.add(
            "Permissions",
            "permissions.system.allow",
            "Services and devices",
            List,
            "Let the sandbox use these sockets, devices and system services of this machine.",
            json!(c.host.system.allow),
        );
    }
    let w = &run.workspace;
    let shorthand = values
        .pointer("/workspace/branch")
        .is_some_and(Value::is_string);
    form.add(
        "Workspace",
        if shorthand {
            "workspace.branch"
        } else {
            "workspace.branch.template"
        },
        "Branch template",
        Text,
        "Name the working branch for each run.",
        json!(w.branch_template),
    );
    if !shorthand {
        form.add(
            "Workspace",
            "workspace.branch.edit_template",
            "Edit branch template",
            Text,
            "Name branches for edits.",
            json!(w.edit_branch_template),
        );
    }
    form.add(
        "Workspace",
        "workspace.worktree",
        "Worktree template",
        Text,
        "Choose where to create worktrees.",
        json!(w.worktree_template),
    );
    form.add(
        "Workspace",
        "workspace.test_paths",
        "Test paths",
        List,
        "Identify test files in this repository.",
        json!(w.test_paths),
    );
    form.add(
        "Workspace",
        "workspace.warm",
        "Warm directories",
        List,
        "Use relative paths such as target or node_modules.",
        json!(w.warm),
    );
    form.add(
        "Environment",
        "network.hosts",
        "Network hosts",
        List,
        "Hosts that sessions can reach. Add localhost to let tests start servers here.",
        json!(run.network_hosts),
    );
    form.add(
        "Environment",
        "env.pass",
        "Environment variables",
        List,
        "Enter variable names only. Keep their values private.",
        json!(c.host.env_pass),
    );
    form.add(
        "Environment",
        "skills.paths",
        "Skill paths",
        List,
        "Directories to search for skills.",
        json!(run.skills_paths),
    );
    if scope == ConfigScope::Person {
        form.add(
            "Environment",
            "network.upstream_proxy",
            "Upstream proxy",
            Text,
            "Use the proxy address for this machine.",
            Value::Null,
        );
        form.add(
            "Environment",
            "network.ca_bundle",
            "CA bundle",
            Text,
            "Absolute path to a PEM certificate bundle.",
            Value::Null,
        );
    }
    let f = &run.forge;
    form.add(
        "Delivery",
        "forge.title",
        "Pull request title",
        Text,
        "Default title when the workflow leaves it open.",
        json!(f.title),
    );
    form.add(
        "Delivery",
        "forge.poll",
        "Polling interval",
        Quantity(ConfigQuantity::Duration),
        "How often Yunta checks for pull request updates.",
        json!(format!("{}s", f.poll.0)),
    );
    form.add(
        "Delivery",
        "merge_queue.mode",
        "Merge method",
        Select(&["pr_api_strict", "external", "manual_pr_merge"]),
        "Choose who merges approved changes.",
        json!(run.merge_queue.mode),
    );
    form.add(
        "Delivery",
        "merge_queue.on_stale_approval",
        "Stale approvals",
        Select(&["sync_before_approval", "require_reapproval"]),
        "Handle changes to the base branch.",
        json!(run.merge_queue.on_stale_approval),
    );
    form.add(
        "Delivery",
        "merge_queue.max_repairs",
        "Repair attempts",
        Number,
        "Limit retries in the merge queue.",
        json!(run.merge_queue.max_repairs),
    );
    if scope == ConfigScope::Person {
        let prices = &c.host.prices;
        form.add(
            "Prices",
            "prices.source",
            "Price list",
            Text,
            "An https address with a list of your own, or off to download none. Empty is the public \
             list.",
            match &prices.source {
                PriceSource::Public => Value::Null,
                PriceSource::Off => json!("off"),
                PriceSource::Url(address) => json!(address),
            },
        );
        for model in priced {
            form.rates(model, prices.models.get(model));
        }
    }
    if scope == ConfigScope::Shared {
        form.fields.retain(|field| {
            field.path == ["side_chat", "enabled"]
                || field.path == ["side_chat", "agent_profile"]
                || field.section == "Delivery"
        });
    }
    form.fields
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn set(path: &str, value: Value) -> ConfigEdit {
        ConfigEdit::Set {
            path: path.split('.').map(String::from).collect(),
            value,
        }
    }

    #[test]
    fn command_edits_preserve_lines_and_reject_an_empty_program() {
        let source = "commands:\n  check:\n    cmd: |-\n      echo one\n      echo two\n    repeatable: true\n";
        let draft = |value: &str| {
            form(
                source,
                ConfigScope::Project,
                &[set("commands.check.cmd", json!(value))],
                None,
            )
        };
        let program = "echo first\n\necho two # done\n";
        let changed = draft(program).unwrap();
        let config = parse_config(&changed.source, ConfigScope::Project)
            .unwrap()
            .config;
        let check = config.run.commands.values().next().unwrap();
        assert_eq!(check.cmd, program);
        assert!(check.repeatable);
        assert!(draft("  ").is_err());
        assert!(parse_config("commands: { check: '' }", ConfigScope::Project).is_err());
    }

    #[test]
    fn choices_follow_the_draft_and_resolved_provider_not_the_saved_layer() {
        let parent = parse_config("providers: { team: { cli: claude } }\nagent_profiles: { peer: {provider: team, model: sonnet} }\ncommands: { check: echo }\n", ConfigScope::Person).unwrap();
        let draft = layered_form(
            "agent_profiles: { obsolete: {provider: codex} }\n",
            ConfigScope::Project,
            &[
                ConfigEdit::Unset {
                    path: vec!["agent_profiles".into(), "obsolete".into()],
                },
                set(
                    "agent_profiles.worker",
                    json!({"provider":"team","fallback":["peer"]}),
                ),
            ],
            vec![parent],
            None,
            |_| {},
        )
        .unwrap();
        let choices = draft.catalog.unwrap();
        assert_eq!(
            choices
                .agent_profiles
                .iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>(),
            ["peer", "worker"]
        );
        assert_eq!(choices.commands, ["check"]);
        let team = choices.providers.iter().find(|p| p.id == "team").unwrap();
        assert_eq!(team.cli.as_deref(), Some("claude"));
        assert!(team.efforts.iter().any(|e| e == "adaptive"));
        assert!(!team.efforts.iter().any(|e| e == "ultra"));
        for (written, id) in [("team", "team"), ("codex", "codex"), ("agy", "antigravity")] {
            assert_eq!(choices.provider(written).unwrap().id, id);
        }
        assert!(choices.provider("nobody").is_none());
        for effort in &team.efforts {
            assert!(parse_config(
                &format!("agent_profiles: {{ builder: {{provider: claude, effort: {effort} }} }}"),
                ConfigScope::Project
            )
            .is_ok());
        }
        assert!(draft.values.get("providers").is_none());
    }

    #[test]
    fn controls_distinguish_equal_units_from_restrictions_and_missing_parents() {
        let source = "limits: {session_idle: 10m, artifact_size: 16MiB, parallel_runs: 8}\npermissions: {read: {mode: open}}\nenv: {pass: [SAMPLE]}\n";
        let draft = layered_form(source, ConfigScope::Project, &[], vec![], None, |_| {}).unwrap();
        let rules = |path: &str| {
            draft
                .fields
                .iter()
                .find(|f| f.path.join(".") == path)
                .unwrap()
                .rules
                .as_ref()
                .unwrap()
        };
        assert_eq!(
            rules("limits.session_idle").quantity,
            Some(ConfigQuantity::Duration)
        );
        assert_eq!(
            rules("limits.artifact_size").quantity,
            Some(ConfigQuantity::Bytes)
        );
        assert_eq!(rules("limits.judgment_timeout").min, Some(1));
        assert_eq!(rules("forge.poll").min, Some(0));
        assert_eq!(
            rules("forge.poll").zero.as_deref(),
            Some("Zero turns off periodic checks.")
        );
        for field in draft.fields.iter().filter(|f| f.section == "Limits") {
            if let Some(rules) = &field.rules {
                if rules.min == Some(0) {
                    assert!(
                        rules.zero.is_some(),
                        "Missing zero behavior for {:?}",
                        field.path
                    );
                }
            }
        }
        assert!(rules("limits.artifact_size").impact.is_none());
        assert!(rules("limits.session_idle").impact.is_none());
        assert!(rules("limits.parallel_runs").impact.is_some());
        assert!(rules("env.pass").impact.is_some());
        assert!(rules("permissions.read.mode").blocked.contains_key("open"));
        assert!(rules("defaults.loads").blocked.contains_key("person"));
        assert!(rules("permissions.outside_plan").blocked.is_empty());
        assert_ne!(rules("limits.visits").zero, rules("limits.disk").zero);
        let nothing = OutsidePlanLayers::default();
        let scope = ConfigScope::Project;
        let unknown = form_over_a_broken_layer(source, scope, &[], &nothing).unwrap();
        assert!(unknown.catalog.is_none());
        assert!(unknown.fields.iter().all(|f| f.effective.is_none()));
        let trusted = layered_form(
            "permissions: {read: {mode: open}}\nproviders: {agent: {acp: [demo]}}\nagent_profiles: {custom: {provider: agent, effort: custom-tier}}\n",
            ConfigScope::Person, &[], vec![], None, |_| {}
        ).unwrap();
        let access = trusted
            .fields
            .iter()
            .find(|f| f.path.join(".") == "permissions.read.mode")
            .unwrap();
        assert_eq!(access.effective.as_deref(), Some("open"));
        assert!(!access.rules.as_ref().unwrap().blocked.contains_key("open"));
        let acp = trusted.catalog.unwrap();
        let custom = acp.providers.iter().find(|p| p.id == "agent").unwrap();
        assert!(custom.cli.is_none());
        assert!(custom.efforts.is_empty());
    }

    /// A client can edit again before it receives a new resolved form.
    /// Reached by: `crates/desktop/src/workspace.rs`, `crates/tui/src/state/settings.rs`
    #[test]
    fn optimistic_controls_keep_the_default_and_cannot_offer_a_forbidden_choice() {
        let org = parse_config(
            "side_chat: {enabled: false}\npermissions: {outside_plan: ask}\ndefaults: {ask: always}\n",
            ConfigScope::Organization,
        ).unwrap();
        let scope = ConfigScope::Project;
        let previous = layered_form(
            "permissions: {outside_plan: never}\nside_chat: {enabled: false}\n",
            scope,
            &[],
            vec![org],
            None,
            |_| {},
        )
        .unwrap();
        let mut draft = form("project: {base: main}", scope, &[], None).unwrap();
        draft.keep_the_other_layers(&previous);
        let find = |name: &str| {
            draft
                .fields
                .iter()
                .find(|f| f.path.join(".") == name)
                .unwrap()
        };
        let answers = find("side_chat.enabled");
        assert_eq!(answers.effective.as_deref(), Some("false"));
        let rules = answers.rules.as_ref().unwrap();
        assert_eq!(rules.inherited.as_deref(), Some("false"));
        assert_eq!(rules.origin.as_deref(), Some("Organization"));
        assert!(rules.blocked.contains_key("true"));
        let ask = find("defaults.ask");
        assert_eq!(ask.effective.as_deref(), Some("always"));
        assert!(ask
            .rules
            .as_ref()
            .unwrap()
            .blocked
            .contains_key("when_needed"));
        let leeway = find("permissions.outside_plan").leeway.as_ref().unwrap();
        assert!(leeway.reset.is_none());
        assert_eq!(leeway.options.iter().filter(|item| item.picked).count(), 1);
        let chosen = leeway.options.iter().find(|item| item.picked).unwrap();
        assert_eq!(chosen.key, "ask");
        assert!(chosen.blocked.is_none());
        assert_eq!(draft.values, json!({"project":{"base":"main"}}));
    }

    #[test]
    fn a_switch_can_follow_pin_or_restore_the_same_value_without_writing_other_fields() {
        for scope in [ConfigScope::Person, ConfigScope::Project] {
            let initial = layered_form("", scope, &[], vec![], None, |_| {}).unwrap();
            for field in initial.fields.into_iter().filter(|f| f.kind == "toggle") {
                let inherited = field.rules.as_ref().unwrap().inherited.as_deref().unwrap();
                assert_eq!(field.effective.as_deref(), Some(inherited));
                let state = inherited.parse::<bool>().unwrap();
                let path = field.path;
                let edit = ConfigEdit::Set {
                    path: path.clone(),
                    value: json!(state),
                };
                let pinned = layered_form("", scope, &[edit], vec![], None, |_| {}).unwrap();
                let value = path.iter().try_fold(&pinned.values, |v, k| v.get(k));
                assert_eq!(value, Some(&json!(state)));
                let restored = layered_form(
                    &pinned.source,
                    scope,
                    &[ConfigEdit::Unset { path: path.clone() }],
                    vec![],
                    None,
                    |_| {},
                )
                .unwrap();
                assert!(path
                    .iter()
                    .try_fold(&restored.values, |v, k| v.get(k))
                    .is_none());
                let again = restored.fields.iter().find(|f| f.path == path).unwrap();
                assert_eq!(again.effective, field.effective);
            }
        }
    }

    /// A switch can follow an explicit setting equal to the product default.
    /// An owner cannot use that setting to undo a host restriction.
    /// Reached by: `crates/domain/src/config.rs`, `crates/domain/src/settings/controls.rs`
    #[test]
    fn shared_chat_names_the_source_and_respects_the_host() {
        let chat = |scope, enabled| {
            parse_config(&format!("side_chat: {{enabled: {enabled}}}"), scope).unwrap()
        };
        let switch = |scope, source: &str, parents| {
            layered_form(source, scope, &[], parents, None, |_| {})
                .unwrap()
                .fields
                .into_iter()
                .find(|f| f.path == ["side_chat", "enabled"])
                .unwrap()
        };
        let on = chat(ConfigScope::Shared, true);
        let description = switch(ConfigScope::Project, "", vec![]).description;
        let inherited = switch(ConfigScope::Project, "", vec![on.clone()]);
        assert_eq!(inherited.effective.as_deref(), Some("true"));
        assert_eq!(inherited.description, description);
        let rules = inherited.rules.unwrap();
        assert_eq!(rules.origin.as_deref(), Some("Shared defaults"));
        assert!(rules.blocked.is_empty());
        let local = switch(
            ConfigScope::Project,
            "side_chat: {enabled: false}",
            vec![on.clone()],
        );
        assert_eq!(local.effective.as_deref(), Some("false"));
        assert_eq!(local.rules.unwrap().inherited.as_deref(), Some("true"));
        let off = switch(
            ConfigScope::Project,
            "",
            vec![chat(ConfigScope::Shared, false)],
        );
        assert_eq!(off.description, description);
        let reason = &off.rules.unwrap().blocked["true"];
        assert_eq!(reason, "A shared setting turned the side chat off.");
        let host = chat(ConfigScope::Organization, false);
        for field in [
            switch(
                ConfigScope::Shared,
                "side_chat: {enabled: true}",
                vec![host.clone()],
            ),
            switch(ConfigScope::Project, "", vec![host, on]),
        ] {
            assert_eq!(field.effective.as_deref(), Some("false"));
            assert_eq!(field.description, description);
            let rules = field.rules.unwrap();
            assert_eq!(rules.origin.as_deref(), Some("Organization"));
            assert!(rules.blocked.contains_key("true"));
        }
    }

    #[test]
    fn the_side_chat_settings_say_what_a_layer_above_decided() {
        let organization = parse_config(
            "side_chat: {enabled: false, cost_per_day: $1}\n",
            ConfigScope::Organization,
        )
        .unwrap();
        let source = "side_chat: {enabled: true, cost_per_day: $9, tokens_per_day: 2M}\n";
        let field = |scope, path: &str| {
            layered_form(source, scope, &[], vec![organization.clone()], None, |_| {})
                .unwrap()
                .fields
                .into_iter()
                .find(|field| field.path.join(".") == path)
        };

        let day = field(ConfigScope::Person, "side_chat.cost_per_day").unwrap();
        assert_eq!(day.effective.as_deref(), Some("$1"));
        assert_eq!(
            day.rules.unwrap().impact.as_deref(),
            Some("Organization limits this setting to $1.")
        );
        let tokens = field(ConfigScope::Person, "side_chat.tokens_per_day").unwrap();
        assert_eq!(tokens.effective.as_deref(), Some("2M"));
        assert_eq!(tokens.rules.unwrap().impact, None);

        let answers = field(ConfigScope::Person, "side_chat.enabled").unwrap();
        assert_eq!(answers.effective.as_deref(), Some("false"));
        assert!(answers.rules.unwrap().blocked.contains_key("true"));

        assert!(field(ConfigScope::Person, "side_chat.agent_profile").is_some());
        assert!(field(ConfigScope::Project, "side_chat.agent_profile").is_none());
    }

    /// Reached by: `crates/domain/src/outside_plan.rs`
    #[test]
    fn a_layer_cannot_pick_a_looser_choice_outside_the_plan_than_the_ones_above_it() {
        let parent = |scope, said: &str| {
            parse_config(&format!("permissions: {{ outside_plan: {said} }}\n"), scope).unwrap()
        };
        let organization = parent(ConfigScope::Organization, "ask");
        let machine = parent(ConfigScope::Machine, "never");
        let person = parent(ConfigScope::Person, "never");
        let draft = |source: &str, parents: &[&ConfigLayer], edits: &[ConfigEdit]| {
            let parents = parents.iter().map(|parent| (*parent).clone()).collect();
            layered_form(source, ConfigScope::Project, edits, parents, None, |_| {})
        };
        let field = |form: ConfigForm| {
            let mut fields = form.fields.into_iter();
            fields.find(|field| field.path == OUTSIDE_PLAN).unwrap()
        };
        let line = "Your organization picked “Always ask first”. Here you can only be stricter.";
        let pick = |value: Value| [set("permissions.outside_plan", value)];

        let shown = field(draft("", &[&organization, &person], &[]).unwrap());
        assert_eq!(shown.section, "Permissions");
        assert_eq!(shown.label, "When a step needs something outside the plan");
        assert_eq!(shown.kind, OUTSIDE_PLAN_KIND);
        assert_eq!(shown.effective.as_deref(), Some("never"));
        let blocked = shown.rules.unwrap().blocked;
        let told: Vec<_> = blocked
            .iter()
            .map(|(key, why)| (key.as_str(), why.as_str()))
            .collect();
        // What a person picked for themselves holds nobody else of the project.
        assert_eq!(told, [("ask_in_some_cases", line), ("go_on", line)]);

        let shown = field(draft("", &[&machine, &organization], &[]).unwrap());
        let blocked = shown.rules.unwrap().blocked;
        assert_eq!(blocked.len(), 3);
        let line_of_the_machine =
            "Your machine picked “Stay inside the plan”. Here you can only be stricter.";
        assert!(blocked.values().all(|why| why == line_of_the_machine));
        assert!(field(draft("", &[&person], &[]).unwrap())
            .rules
            .unwrap()
            .blocked
            .is_empty());

        for looser in [
            json!("go_on"),
            json!("{ask_after_files: 9}"),
            json!({"go_on_in": ["a"]}),
        ] {
            let refused = draft("", &[&organization], &pick(looser.clone()));
            assert_eq!(refused.unwrap_err(), line, "{looser}");
        }
        let group = [set("permissions", json!({"outside_plan": "go_on"}))];
        assert_eq!(draft("", &[&organization], &group).unwrap_err(), line);
        assert!(draft("", &[&organization], &pick(json!("never"))).is_ok());

        // A layer written before the one above it was: a person mends another setting first.
        let old = "permissions: { outside_plan: go_on }\n";
        let other = [set("limits.visits", json!(9))];
        let shown = field(draft(old, &[&organization], &other).unwrap());
        assert_eq!(shown.effective.as_deref(), Some("ask"));
        assert!(shown.rules.as_ref().unwrap().impact.is_some());
        assert_eq!(shown.option_of(&json!("go_on")), "go_on");
        assert_eq!(
            shown.option_of(&json!({"ask_in": ["a"]})),
            "ask_in_some_cases"
        );
    }

    /// One line of a screen: its name, and the label and the text of each of its fields.
    type Row = (String, Vec<(String, Option<String>)>);

    fn rows(fields: &[ConfigField]) -> Vec<Row> {
        let mut rows: Vec<Row> = Vec::new();
        for field in fields {
            let Some(row) = &field.row else { continue };
            let says = (field.label.clone(), field.effective.clone());
            match rows.last_mut().filter(|(name, _)| name == row) {
                Some((_, line)) => line.push(says),
                None => rows.push((row.clone(), vec![says])),
            }
        }
        rows
    }

    #[test]
    fn a_limit_is_one_line_with_its_cost_and_its_tokens() {
        let source = "limits: {cost_per_run: 25, tokens_per_run: 40000000, tokens_per_session: \
                      '600,000', downstream_cost: 0.5}\nside_chat: {cost_per_day: $1}\n";
        for scope in [ConfigScope::Project, ConfigScope::Person] {
            let draft = layered_form(source, scope, &[], vec![], None, |_| {}).unwrap();
            let line = |name: &str, cost: Option<&str>, tokens: Option<&str>| {
                let says = |label: &str, amount: Option<&str>| {
                    (label.to_string(), amount.map(ToString::to_string))
                };
                (
                    name.to_string(),
                    vec![says("Cost", cost), says("Tokens", tokens)],
                )
            };
            assert_eq!(
                rows(&draft.fields),
                [
                    line("Each run", Some("$25"), Some("40M")),
                    line("Each session of an agent", None, Some("600K")),
                    line("Kept for after the plan", Some("$0.50"), None),
                    line("Side chat, each day", Some("$1"), None),
                ]
            );
        }
    }

    #[test]
    fn a_limit_a_form_sets_is_the_one_a_layer_reads() {
        let edits = [
            set("limits.cost_per_run", json!("$25")),
            set("limits.tokens_per_run", json!("40M")),
            set("side_chat.cost_per_day", json!("0.50")),
        ];
        let draft = layered_form("", ConfigScope::Person, &edits, vec![], None, |_| {}).unwrap();
        let config = parse_config(&draft.source, ConfigScope::Person)
            .unwrap()
            .config;
        assert_eq!(
            config.run.limits.run,
            SpendLimit {
                cost: Some(Usd::parse("$25").unwrap()),
                tokens: Some(40_000_000)
            }
        );
        for field in &draft.fields {
            let Some(shown) = field.effective.as_ref().filter(|_| field.row.is_some()) else {
                continue;
            };
            let again = ConfigEdit::Set {
                path: field.path.clone(),
                value: json!(shown),
            };
            let again = form(&draft.source, ConfigScope::Person, &[again], None).unwrap();
            let again = parse_config(&again.source, ConfigScope::Person).unwrap();
            assert_eq!(again.config, config, "{:?}", field.path);
        }
        let empty = ["cost_per_run", "tokens_per_run"].map(|key| ConfigEdit::Unset {
            path: vec!["limits".into(), key.into()],
        });
        let empty = form(&draft.source, ConfigScope::Person, &empty, None).unwrap();
        assert_eq!(empty.values.get("limits"), None);

        for (path, value, why) in [
            (
                "limits.cost_per_run",
                "0",
                "must be above zero; leave it out for no limit",
            ),
            (
                "limits.tokens_per_run",
                "$5",
                "write tokens, such as 40M or 600,000",
            ),
        ] {
            let change = set(path, json!(value));
            let refused = form("", ConfigScope::Person, &[change], None).unwrap_err();
            assert!(refused.contains(why), "{refused}");
            assert!(refused.contains(path), "{refused}");
        }
    }

    #[test]
    fn a_reserve_of_a_layer_above_can_only_grow() {
        let organization =
            parse_config("limits: {downstream_cost: $4}", ConfigScope::Organization).unwrap();
        let draft = layered_form(
            "limits: {downstream_cost: $1}",
            ConfigScope::Project,
            &[],
            vec![organization],
            None,
            |_| {},
        )
        .unwrap();
        let mut fields = draft.fields.into_iter();
        let kept = fields.find(|field| field.path == ["limits", "downstream_cost"]);
        assert_eq!(
            kept.unwrap().rules.unwrap().impact.as_deref(),
            Some("Organization keeps $4. This layer can keep more, not less.")
        );
    }

    #[test]
    fn the_choice_outside_the_plan_is_written_in_its_shortest_form_and_a_wrong_one_is_refused() {
        let source = "# mine\nversion: 1\npermissions:\n  read: { mode: open } # all\n";
        let write = |source: &str, value: Value| {
            let edit = [set("permissions.outside_plan", value)];
            form(source, ConfigScope::Person, &edit, None)
        };
        let some = "{ ask_in: [migrations/**], ask_after_files: 4 }";
        for value in [
            json!("{ask_after_files: 4,ask_in: [migrations/**]}"),
            json!({"ask_in": ["migrations/**"], "ask_after_files": 4}),
        ] {
            let draft = write(source, value).unwrap();
            let line = format!("  outside_plan: {some}");
            assert!(
                draft.source.lines().any(|own| own == line),
                "{}",
                draft.source
            );
            assert!(draft.source.starts_with(source), "{}", draft.source);
            let read = parse_config(&draft.source, ConfigScope::Person)
                .unwrap()
                .config;
            let said = read.run.permissions.outside_plan.person.unwrap();
            assert_eq!(said.to_string(), some);
        }
        let new = write("", json!("{ go_on_in: [] }")).unwrap();
        assert_eq!(
            new.values,
            json!({"version": 1, "permissions": {"outside_plan": "ask"}})
        );
        let section = "permissions: { outside_plan: ask }";
        assert!(
            new.source.lines().any(|own| own == section),
            "{}",
            new.source
        );

        for (value, reason) in [
            (json!("sometimes"), "has no choice `sometimes`"),
            (json!("{ask_in: [../x]}"), "`../x` leaves the project"),
            (json!({"ask_in": ["../x"]}), "`../x` leaves the project"),
            (json!(null), "`outside_plan` is empty"),
        ] {
            let refused = write(source, value.clone()).unwrap_err();
            assert!(refused.contains(reason), "{value}: {refused}");
            assert!(
                refused.contains("`{ go_on_in: [docs/**] }` or `never`"),
                "{refused}"
            );
        }
    }

    #[test]
    fn a_policy_shows_its_limits_as_a_layer_does() {
        let mut policy: OrgPolicy = serde_json::from_value(json!({
            "max_cost_per_run": "$25", "max_tokens_per_day": "80M", "max_cost_per_month": 900
        }))
        .unwrap();
        let fields = policy_fields(&policy, Prices::Shown);
        let amounts: Vec<_> = rows(&fields)
            .into_iter()
            .map(|(name, line)| (name, line.into_iter().map(|(_, says)| says).collect()))
            .collect();
        let line = |name: &str, says: [Option<&str>; 2]| -> (String, Vec<Option<String>>) {
            let says = says.map(|amount| amount.map(ToString::to_string));
            (name.to_string(), says.to_vec())
        };
        assert_eq!(
            amounts,
            [
                line("Each run, at most", [Some("$25"), None]),
                line("Each day", [None, Some("80M")]),
                line("Each month", [Some("$900"), None]),
            ]
        );

        let written: serde_json::Map<_, _> = fields
            .iter()
            .filter_map(|field| Some((field.path.join("."), json!(field.effective.as_ref()?))))
            .collect();
        let again: OrgPolicy = serde_json::from_value(Value::Object(written)).unwrap();
        assert_eq!(again, policy);
        policy.per_day = SpendLimit::NONE;
        let shown = policy_fields(&policy, Prices::Shown);
        assert!(shown[3].effective.is_none());

        let hidden = policy_fields(&policy.without_prices(), Prices::Hidden);
        let labels: Vec<_> = hidden.iter().map(|field| field.label.as_str()).collect();
        assert_eq!(labels, ["Tokens"; 3]);
        let say_why = hidden
            .iter()
            .filter(|field| field.description.contains("hides prices"));
        assert_eq!(say_why.count(), 1, "once is enough");
    }

    #[test]
    fn who_may_not_see_prices_reads_the_settings_without_dollars() {
        let scope = ConfigScope::Project;
        let written =
            "# Ours\nlimits:\n  cost_per_run: $10 # a day of work\n  tokens_per_run: 20M\n  \
                       cost_per_session: $2\nproject:\n  base: trunk\n";
        let source = without_prices(written, scope);
        assert_eq!(
            source,
            "# Ours\nlimits:\n  tokens_per_run: 20M\nproject:\n  base: trunk\n"
        );
        let in_flow = "limits: {cost_per_run: $10, tokens_per_run: 20M}\n";
        assert_eq!(
            without_prices(in_flow, scope),
            "limits: {tokens_per_run: 20M}\n"
        );
        let broken = without_prices("limits: {cost_per_run: $10", scope);
        assert!(!broken.contains("$10"), "{broken}");
        assert!(form(&broken, scope, &[], None).is_ok(), "{broken}");

        let organization = "limits: {cost_per_run: $25, cost_per_session: $4, downstream_cost: $1}";
        let organization = parse_config(organization, ConfigScope::Organization).unwrap();
        let parents = vec![organization];
        let draft = layered_form(&source, scope, &[], parents, None, |_| {}).unwrap();
        let whole = serde_json::to_string(&draft).unwrap();
        assert!(whole.contains("$25"), "{whole}");
        let draft = draft.without_prices();
        let said = serde_json::to_string(&draft).unwrap();
        let dollars = |text: &str| text.starts_with(|it: char| it.is_ascii_digit());
        assert!(!said.split('$').skip(1).any(dollars), "{said}");
        for (name, line) in rows(&draft.fields) {
            let labels: Vec<_> = line.iter().map(|(label, _)| label.as_str()).collect();
            assert_eq!(labels, ["Tokens"], "{name}");
        }
        let run = draft
            .fields
            .iter()
            .find(|field| field.path == ["limits", "tokens_per_run"]);
        let says = &run.unwrap().description;
        assert!(
            says.ends_with("so limits in dollars do not show here."),
            "{says}"
        );
    }

    #[test]
    fn each_priced_model_is_one_line_of_its_rates() {
        let edits = [
            ConfigEdit::Set {
                path: ["prices", "models", "gpt-6.2-sol", "input"]
                    .map(String::from)
                    .to_vec(),
                value: json!("$2"),
            },
            ConfigEdit::Set {
                path: ["prices", "models", "gpt-6.2-sol", "output"]
                    .map(String::from)
                    .to_vec(),
                value: json!("$10"),
            },
            set("prices.source", json!("off")),
        ];
        let draft = layered_form("", ConfigScope::Person, &edits, vec![], None, |_| {}).unwrap();
        let source = |draft: &ConfigForm| {
            let mut fields = draft.fields.iter();
            let source = fields.find(|field| field.path == ["prices", "source"]);
            source.map(|field| field.effective.clone())
        };
        let price = |draft: &ConfigForm, model: &str| {
            let rows = rows(&draft.fields).into_iter();
            let mut rates = rows.filter(|(name, _)| name == model);
            rates.next().map(|(_, line)| {
                let says = line
                    .into_iter()
                    .map(|(label, says)| format!("{label} {}", says.unwrap_or_default()));
                says.collect::<Vec<_>>().join(", ")
            })
        };
        assert_eq!(source(&draft), Some(Some("off".into())));
        assert_eq!(
            price(&draft, "gpt-6.2-sol").as_deref(),
            Some("Input $2, Cache read $2, Cache write $2, One-hour cache write $2, Output $10")
        );

        let organization = parse_config(
            "prices: {models: {claude-opus: {input: $5, output: $25}}}",
            ConfigScope::Organization,
        )
        .unwrap();
        let parents = vec![organization];
        let under = layered_form(
            &draft.source,
            ConfigScope::Person,
            &[],
            parents.clone(),
            None,
            |_| {},
        )
        .unwrap();
        assert!(price(&under, "claude-opus").unwrap().contains("Output $25"));
        let mut fields = under.fields.iter();
        let mine = fields
            .find(|field| field.path == ["prices", "models", "gpt-6.2-sol", "output"])
            .unwrap();
        assert_eq!(mine.effective, None);
        assert_eq!(
            mine.rules.as_ref().unwrap().impact.as_deref(),
            Some("The machine or the organization sets prices, and those hold.")
        );

        // A project sets no price, so it is offered none.
        let project = layered_form("", ConfigScope::Project, &[], parents, None, |_| {}).unwrap();
        assert_eq!(source(&project), None);
        assert_eq!(price(&project, "claude-opus"), None);
    }

    #[test]
    fn a_project_is_not_offered_what_opens_the_machine() {
        let offers = |scope| {
            let form = form("", scope, &[], Some(&Config::default())).unwrap();
            let mut paths = form.fields.iter().map(|field| field.path.join("."));
            paths.any(|path| path == "permissions.system.allow")
        };
        assert!(offers(ConfigScope::Person));
        assert!(!offers(ConfigScope::Project));
    }

    #[test]
    fn forms_leave_the_git_remote_and_repository_to_each_checkout() {
        for scope in [ConfigScope::Project, ConfigScope::Person] {
            let editor = form("", scope, &[], Some(&Config::default())).unwrap();
            assert!(!editor.fields.iter().any(|field| matches!(
                field.path.join(".").as_str(),
                "forge.remote" | "forge.repo"
            )));
        }
    }

    #[test]
    fn each_control_supplies_a_value_the_layer_accepts() {
        for scope in [ConfigScope::Project, ConfigScope::Person] {
            let initial = form("", scope, &[], Some(&Config::default())).unwrap();
            for field in initial.fields {
                let name = field.path.join(".");
                let quantity = field.rules.as_ref().and_then(|rules| rules.quantity);
                let inputs = match field.kind.as_str() {
                    "list" => vec![json!(["/opt/example"])],
                    "toggle" => vec![json!(true), json!(false)],
                    "number" => vec![json!(1)],
                    OUTSIDE_PLAN_KIND => {
                        assert!(field.options.is_empty(), "each option carries its places");
                        assert_eq!(field.effective.as_deref(), Some("go_on"));
                        let forms = ["go_on", "ask", "never", "{ ask_after_files: 4 }"];
                        let parsed = json!({"go_on_in": ["docs/**"]});
                        forms.map(Value::from).into_iter().chain([parsed]).collect()
                    }
                    "select" => {
                        assert!(
                            field
                                .options
                                .iter()
                                .any(|o| Some(o) == field.effective.as_ref()),
                            "{field:?}"
                        );
                        field.options.into_iter().map(Value::String).collect()
                    }
                    "text" if quantity == Some(ConfigQuantity::Money) => {
                        vec![json!("$0.50"), json!("25"), json!(25)]
                    }
                    "text" if quantity == Some(ConfigQuantity::Tokens) => {
                        vec![json!("40M"), json!("600,000"), json!(600_000)]
                    }
                    "text" => vec![json!(match name.as_str() {
                        "prices.source" => "off",
                        "network.ca_bundle" => "/opt/roots.pem",
                        "network.upstream_proxy" => "http://proxy.invalid",
                        _ if name.starts_with("limits.") =>
                            field
                                .effective
                                .as_deref()
                                .unwrap_or(if name == "limits.session_wall" {
                                    "30s"
                                } else {
                                    "2MiB"
                                }),
                        _ => field.effective.as_deref().unwrap_or("example"),
                    })],
                    _ => panic!("{name} does not have a control"),
                };
                for input in inputs {
                    let input = match name.as_str() {
                        "workspace.warm" => json!(["target"]),
                        "guards" => json!(["check"]),
                        _ => input,
                    };
                    let change = set(&name, input.clone());
                    let edited = form("", scope, &[change], None)
                        .unwrap_or_else(|e| panic!("{name} {input}: {e}"));
                    let reset = ConfigEdit::Unset {
                        path: field.path.clone(),
                    };
                    let reset = form(&edited.source, scope, &[reset], None).unwrap();
                    assert_eq!(reset.values, json!({"version":1}), "reset {name}");
                }
            }
        }
    }

    #[test]
    fn reset_last_override_in_a_layer_without_a_version_keeps_a_valid_document() {
        let reset = ConfigEdit::Unset {
            path: vec!["limits".into(), "visits".into()],
        };
        let draft = form(
            "# Limits\nlimits:\n  visits: 3\n",
            ConfigScope::Project,
            &[reset],
            None,
        )
        .unwrap();
        assert!(draft.source.contains("# Limits"));
        parse_config(&draft.source, ConfigScope::Project).unwrap();
        assert_eq!(draft.values, json!({}));
    }

    #[test]
    fn list_replacement_keeps_the_following_block_and_hash_characters_in_values() {
        let source = "network:\n  hosts:\n    - old.example\n# Commands\ncommands:\n  test: {cmd: 'echo ok'}\n";
        let inputs = [
            set("network.hosts", json!(["new.example", "other.example"])),
            set("commands.test.cmd", json!("echo 'some: # text'")),
        ];
        let draft = form(source, ConfigScope::Project, &inputs, None).unwrap();
        assert!(draft.source.contains("# Commands"), "{}", draft.source);
    }

    #[test]
    fn new_layer_adds_only_edited_values_and_can_reset_one_group() {
        let edits = [
            set("metrics.enabled", json!(false)),
            set(
                "agent_profiles.writer",
                json!({"provider":"claude", "model":"auto"}),
            ),
            set("agent_profiles.writer.effort", json!("high")),
            set("network.hosts", json!(["example.com", "localhost"])),
            set("limits.parallel_runs", json!(2)),
            ConfigEdit::Unset {
                path: vec!["metrics".into(), "enabled".into()],
            },
        ];
        let after = form("# Personal", ConfigScope::Person, &edits, None).unwrap();
        assert!(after.source.starts_with("# Personal\n"));
        assert_eq!(after.values["agent_profiles"]["writer"]["effort"], "high");
        assert_eq!(after.values["limits"]["parallel_runs"], 2);
        assert_eq!(
            after.values["network"]["hosts"],
            json!(["example.com", "localhost"])
        );
        assert_eq!(after.values.get("metrics"), None);
    }

    #[test]
    fn changing_block_values_preserves_comments_and_keys_with_dots() {
        let src = "version: 1\nlimits:\n  visits: 15 # cap\n  # local preference\n  session_wall: 1h\nworkspace:\n  vars:\n    a.b: '10'\n";
        let edits = [
            set("limits.visits", json!(23)),
            ConfigEdit::Set {
                path: vec!["workspace".into(), "vars".into(), "a.b".into()],
                value: json!("true"),
            },
        ];
        let after = form(src, ConfigScope::Project, &edits, None).unwrap();
        assert!(
            after
                .source
                .contains("23 # cap\n  # local preference\n  session_wall: 1h"),
            "{}",
            after.source
        );
        assert_eq!(after.values["workspace"]["vars"]["a.b"], "true");
    }

    #[test]
    fn invalid_scope_or_invalid_value_never_produces_a_draft() {
        for change in [
            set("network.ca_bundle", json!("/etc/root.pem")),
            set("limits.visits", json!("six")),
            set("defaults.ask", json!("never")),
        ] {
            assert!(form("version: 1\n", ConfigScope::Project, &[change], None).is_err());
        }
    }

    #[test]
    fn setting_one_role_leaves_comments_and_unrelated_layers_alone() {
        let src = "# owned locally\nversion: 1\nagent_profiles:\n  builder: { provider: codex, model: old } # local\n  reviewer: { provider: claude }\n";
        let change = ConfigEdit::Set {
            path: vec!["agent_profiles".into(), "builder".into(), "model".into()],
            value: json!("new"),
        };
        let after = form(
            src,
            ConfigScope::Project,
            &[change],
            Some(&Config::default()),
        )
        .unwrap();
        assert_eq!(after.values["agent_profiles"]["builder"]["model"], "new");
        assert!(after.source.contains("# local"));
        assert!(after.source.contains("# owned locally"));
        assert!(after.source.contains("  reviewer: { provider: claude }"));
        assert!(!after.source.contains("limits:"));
        let reset = ConfigEdit::Unset {
            path: vec!["agent_profiles".into(), "builder".into(), "model".into()],
        };
        let after = form(&after.source, ConfigScope::Project, &[reset], None).unwrap();
        assert_eq!(
            after.values["agent_profiles"]["builder"],
            json!({"provider":"codex"})
        );
    }
}
