//! What a method answers, until it is known who reads it and whether they may see prices.
//!
//! An organization can keep prices from people, and every surface reads the same daemon, so the
//! daemon takes them out before an answer leaves. An arm of the dispatch hands its view to
//! [`to_val`] and gets an [`Answer`], which nobody can read without saying to whom it goes:
//! `Dispatcher::handle_with_local_context` does that once, for every method and every error. A view
//! passes only when it says here what a [`Reader`] gets of it, so one that is new does not compile
//! until somebody decides whether it holds a price. The alternative, each arm asking the policy,
//! leaks from the arm that forgets. What subscribers are told is read by [`Reader::subscribed`]
//! before it is serialized, because a view that was does not hold the sentence for who may not see
//! prices.
//!
//! A limit of the configuration or of the policy is a price too. Whoever may save one of the two
//! reads what is written there, because they save back what they read.
//!
//! What a view says in a sentence is worded by the engine for its reader, who the arm names with
//! `PolicyManager::prices`: no amount can be taken out of a sentence here. The outbox words its
//! events by itself with the same answer, because a webhook sends them with no method to answer.
//!
//! To answer with a new view: add it to `holds_no_price!`, or give it a `without_prices` next to
//! its type and add it to `leaves_its_prices!`.

use serde::Serialize;
use serde_json::Value;
use yunta_domain::bridges::{AccountLink, KnownBridge};
use yunta_domain::cluster::WorkerNodeRecord;
use yunta_domain::document::Receipt;
use yunta_domain::event::Event;
use yunta_domain::initiative::InitiativeView;
use yunta_domain::learning::LearningProposal;
use yunta_domain::merge_queue::MergeQueueItem;
use yunta_domain::metrics::MetricsSummaryView;
use yunta_domain::naming::ResolvedWorkspaceNames;
use yunta_domain::organizations::{Organization, OrganizationListResult, Team, TeamListResult};
use yunta_domain::routing::{WorkDiagnoseResult, WorkspaceWorkflowsResult};
use yunta_domain::settings::ConfigForm;
use yunta_domain::spend::Prices;
use yunta_domain::workspaces::{WorkItem, Workspace, WorkspaceListResult};
use yunta_protocol::bridges::{BridgeListResult, IdentityListResult};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::*;
use yunta_protocol::side_chat::SideChat;
use yunta_protocol::thread::{RunChanges, RunPlan, RunThread};
use yunta_protocol::usage::{ProviderPricesView, ProviderQuotasView, StatsView, WorkflowUsageView};
use yunta_protocol::views::*;

/// Who reads a view.
#[derive(Debug, Clone, Copy)]
pub(super) struct Reader {
    /// What their organization lets people see.
    pub(super) prices: Prices,
    pub(super) role: Role,
}

impl Reader {
    /// Anyone who listens. One notification goes to all of them, so it holds what the one who may
    /// do the least reads.
    pub(super) const fn subscribed(prices: Prices) -> Self {
        Self {
            prices,
            role: Role::Viewer,
        }
    }

    /// The same one in front of what `save` writes: whoever may call it sees each price there.
    fn of_what(self, save: Method) -> Self {
        let prices = if self.role.can_invoke(save) {
            Prices::Shown
        } else {
            self.prices
        };
        Self { prices, ..self }
    }

    /// `view`, or what `without_prices` leaves of it for one who may not see them.
    fn gets<T>(self, view: T, without_prices: impl FnOnce(T) -> T) -> T {
        match self.prices {
            Prices::Shown => view,
            Prices::Hidden => without_prices(view),
        }
    }
}

/// What `reader` gets of a view.
pub(super) trait ReadBy {
    #[must_use]
    fn read_by(self, reader: Reader) -> Self;
}

/// Views that say what something costs, each with its own `without_prices`.
macro_rules! leaves_its_prices {
    ($($view:ty),+ $(,)?) => {
        $(impl ReadBy for $view {
            fn read_by(self, reader: Reader) -> Self {
                reader.gets(self, <$view>::without_prices)
            }
        })+

        #[cfg(test)]
        fn views_with_prices() -> Vec<tests::View> {
            vec![$(tests::View::of::<$view>()),+]
        }
    };
}

/// Views that hold no price, or only the ones in a workflow, which reads as its author wrote it.
macro_rules! holds_no_price {
    ($($view:ty),+ $(,)?) => {
        $(impl ReadBy for $view {
            fn read_by(self, _reader: Reader) -> Self {
                self
            }
        })+
    };
}

leaves_its_prices!(
    DecisionResolveResult,
    DecisionSummaryView,
    DecisionView,
    GrantProposalView,
    PreflightReport,
    ProviderPricesView,
    Receipt,
    RunGrantResult,
    RunResumeResult,
    RunStartResult,
    RunThread,
    RunView,
    SideChat,
    StatsView,
    SubscriptionEvent,
    VerifyReport,
    WorkflowUsageView,
);

/// A schema says a shape and no amount.
#[derive(Serialize)]
#[serde(transparent)]
pub(super) struct Shape(pub(super) Value);

holds_no_price!(
    AccountLink,
    AckResult,
    AdoptionStatusView,
    AuditExportPage,
    BlobPresignResult,
    bool,
    BoxRunResult,
    BridgeListResult,
    yunta_protocol::connectors::ConnectorChoicesResult,
    yunta_protocol::connectors::ConnectorAuthorization,
    yunta_protocol::connectors::ConnectorListResult,
    yunta_protocol::connectors::ProjectSources,
    yunta_protocol::connectors::PullRequestDelivery,
    yunta_protocol::connectors::DeliveryProviderSettings,
    yunta_protocol::settings::SettingsDirectory,
    yunta_protocol::settings::SharedSettingsSource,
    yunta_protocol::connectors::ConnectorPreviewResult,
    DaemonStatusView,
    DeploymentStatusResult,
    DiagnoseBundle,
    EventsSincePage,
    IdentityListResult,
    IngestionSubmitResult,
    InitializeResult,
    InitiativeAbortResult,
    InitiativeCheckResult,
    InitiativeListResult,
    InitiativeView,
    KnowledgeGetResult,
    KnowledgeResolveResult,
    KnowledgeSearchResult,
    KnowledgeSourcesResult,
    KnowledgeSyncResult,
    KnownBridge,
    LearningProposal,
    LearningProposalsResult,
    LearningSignalsResult,
    LearningTriggerResult,
    MergeQueueItem,
    MergeQueueStatusView,
    MergeQueueVerifyResult,
    MetricsFlakyResult,
    MigrationApplyResult,
    MigrationPlanView,
    Organization,
    OrganizationListResult,
    PackSummary,
    ProjectInitView,
    ProjectView,
    ProviderModelsView,
    ProviderProbeResult,
    ProviderQuotasView,
    ProviderStatusView,
    ResolvedWorkspaceNames,
    RunChanges,
    RunDeleteResult,
    RunPlan,
    RunPruneResult,
    ScheduleEntry,
    ScheduleFireResult,
    String,
    SubscribeResult,
    Team,
    TeamListResult,
    TokenCreatedView,
    TokenView,
    VoiceMessage,
    WebhookEntry,
    WorkDiagnoseResult,
    WorkerClaimResult,
    WorkerControlStreamResult,
    WorkerHeartbeatResult,
    WorkerNodeRecord,
    WorkflowCheckView,
    WorkflowGraphView,
    WorkflowSaveResult,
    WorkflowSourceView,
    WorkflowSummaryView,
    WorkItem,
    Workspace,
    WorkspaceListResult,
    WorkspaceWorkflowsResult,
    Shape,
);

impl ReadBy for ConfigGetResult {
    fn read_by(self, reader: Reader) -> Self {
        (reader.of_what(Method::ConfigSave)).gets(self, Self::without_prices)
    }
}

impl ReadBy for ConfigForm {
    fn read_by(self, reader: Reader) -> Self {
        (reader.of_what(Method::ConfigSave)).gets(self, Self::without_prices)
    }
}

/// What was used is a share of its limit for whoever may save the policy too.
impl ReadBy for PolicyStatusView {
    fn read_by(self, reader: Reader) -> Self {
        let written = (reader.of_what(Method::PolicySave)).gets(self.clone(), Self::without_prices);
        Self {
            policy: written.policy,
            bundle: written.bundle,
            prices_hidden: written.prices_hidden,
            ..reader.gets(self, Self::without_prices)
        }
    }
}

impl ReadBy for Event {
    fn read_by(self, reader: Reader) -> Self {
        reader.gets(self, |mut event| {
            event.body.redact_prices();
            event
        })
    }
}

impl ReadBy for MetricsSummaryView {
    fn read_by(self, reader: Reader) -> Self {
        reader.gets(self, |view| Self {
            economics: None,
            ..view
        })
    }
}

/// The engine writes `prometheus` from a summary that has no economics when the policy keeps them.
impl ReadBy for MetricsExportResult {
    fn read_by(self, reader: Reader) -> Self {
        Self {
            summary: self.summary.read_by(reader),
            ..self
        }
    }
}

impl<T: ReadBy> ReadBy for Page<T> {
    fn read_by(self, reader: Reader) -> Self {
        Self {
            items: self.items.read_by(reader),
            ..self
        }
    }
}

impl<T: ReadBy> ReadBy for Vec<T> {
    fn read_by(self, reader: Reader) -> Self {
        self.into_iter().map(|view| view.read_by(reader)).collect()
    }
}

/// What a method answers, before its reader is known.
pub(super) struct Answer(Box<dyn FnOnce(Reader) -> Result<Value, ProtocolError> + Send>);

impl Answer {
    /// What `reader` gets of it.
    pub(super) fn read_by(self, reader: Reader) -> Result<Value, ProtocolError> {
        (self.0)(reader)
    }

    /// It with `change` made to what its reader gets.
    pub(super) fn and_then(self, change: impl FnOnce(&mut Value) + Send + 'static) -> Self {
        Self(Box::new(move |reader| {
            let mut value = self.read_by(reader)?;
            change(&mut value);
            Ok(value)
        }))
    }
}

/// The answer that says `view`.
pub(super) fn to_val<T>(view: T) -> Result<Answer, ProtocolError>
where
    T: Serialize + ReadBy + Send + 'static,
{
    Ok(Answer(Box::new(move |reader| {
        serde_json::to_value(view.read_by(reader)).map_err(|e| {
            tracing::error!(error = %e, "failed serializing RPC answer");
            ProtocolError::new(
                ErrorCode::Internal,
                Some("serde"),
                "failed encoding server response",
            )
        })
    })))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde::de::DeserializeOwned;
    use serde_json::{json, Map};
    use yunta_domain::event::{FailureKind, RouteRule};
    use yunta_domain::id::{Digest, ProjectId, RunId};
    use yunta_domain::meter::{Meter, Metered};
    use yunta_domain::spend::{Measure, SpendLimit, Usd, Used};
    use yunta_protocol::usage::LimitOrigin;
    use yunta_testkit::plans;

    use super::*;

    /// What every amount of a sample costs, in dollars.
    const AMOUNT: &str = "777.77";

    /// A type whose values say what something costs.
    pub(super) struct View {
        name: &'static str,
        /// A sample of it, read from its JSON and written back as a reader gets it.
        reads: fn(Value, Reader) -> Result<Value, serde_json::Error>,
    }

    impl View {
        pub(super) fn of<T: ReadBy + Serialize + DeserializeOwned>() -> Self {
            let path = std::any::type_name::<T>();
            Self {
                name: path.rsplit("::").next().unwrap_or(path),
                reads: |sample, reader| {
                    let view: T = serde_json::from_value(sample)?;
                    serde_json::to_value(view.read_by(reader))
                },
            }
        }
    }

    /// A schema with its definitions, and the variant of each choice that a sample of it takes.
    struct Sampler<'a> {
        definitions: &'a Map<String, Value>,
        variant: usize,
    }

    impl Sampler<'_> {
        fn sample(&self, schema: &Value, within: &mut Vec<String>, name: &str) -> Value {
            let mut sample = self.alone(schema, within, name);
            // What stands beside a definition or a choice belongs to the same object.
            if let Value::Object(fields) = &mut sample {
                fields.extend(self.properties(schema, within, name));
            }
            sample
        }

        fn alone(&self, schema: &Value, within: &mut Vec<String>, name: &str) -> Value {
            if let Some(definition) = schema["$ref"].as_str() {
                let definition = definition.rsplit('/').next().unwrap();
                if let Some(example) = example_of(definition) {
                    return example;
                }
                within.push(definition.to_owned());
                let sample = self.sample(&self.definitions[definition], within, definition);
                within.pop();
                return sample;
            }
            for choice in ["oneOf", "anyOf"] {
                let Some(variants) = schema[choice].as_array() else {
                    continue;
                };
                let some: Vec<&Value> = (variants.iter())
                    .filter(|variant| variant["type"] != "null")
                    .collect();
                if some.len() < variants.len() && is_nested(within) {
                    return Value::Null;
                }
                // Of its own kind inside itself, the first: it ends there.
                let variant = if is_nested(within) { 0 } else { self.variant };
                return self.sample(some[variant % some.len()], within, name);
            }
            if let Some(constant) = schema.get("const") {
                return constant.clone();
            }
            if let Some(values) = schema["enum"].as_array() {
                return values[self.variant % values.len()].clone();
            }
            let kinds: Vec<&str> = match &schema["type"] {
                Value::Array(kinds) => kinds.iter().filter_map(Value::as_str).collect(),
                kind => kind.as_str().into_iter().collect(),
            };
            match kinds.first() {
                Some(&"object") => Value::Object(Map::new()),
                Some(&"array") => match (&schema["prefixItems"], schema.get("items")) {
                    (Value::Array(parts), _) => parts
                        .iter()
                        .map(|part| self.sample(part, within, name))
                        .collect(),
                    (_, Some(items)) if !is_nested(within) => {
                        json!([self.sample(items, within, name)])
                    }
                    _ => json!([]),
                },
                Some(&"string") => {
                    json!(if name == "cost" { AMOUNT } else { "words" })
                }
                Some(&"boolean") => json!(true),
                Some(&"number") => json!(0.5),
                Some(&"integer") => json!(7),
                _ => Value::Null,
            }
        }

        fn properties(
            &self,
            schema: &Value,
            within: &mut Vec<String>,
            of: &str,
        ) -> Map<String, Value> {
            let named = schema["properties"].as_object().into_iter().flatten();
            let any = schema.get("additionalProperties");
            let any = any.filter(|any| any.is_object() && !is_nested(within));
            let key = match of {
                "secrets" => "WORDS",
                "fallback" => "codex/words",
                _ => "words",
            };
            let any = any.map(|any| (key.to_owned(), self.sample(any, within, key)));
            named
                .map(|(name, schema)| (name.clone(), self.sample(schema, within, name)))
                .chain(any)
                .collect()
        }
    }

    /// Whether the value being written is inside another of its own definition.
    fn is_nested(within: &[String]) -> bool {
        let distinct: BTreeSet<&String> = within.iter().collect();
        distinct.len() < within.len()
    }

    /// A value of a type that takes only some texts, or whose parts say one thing together.
    fn example_of(definition: &str) -> Option<Value> {
        Some(match definition {
            "Usd" => json!(AMOUNT),
            "Meter" => json!(Meter::read(Metered {
                spent: Used {
                    cost: Usd::parse(AMOUNT).unwrap(),
                    tokens: 40_000,
                    unpriced_tokens: 0,
                },
                limit: SpendLimit::only(Measure::Cost, Usd::parse("$1000").unwrap().micros()),
                ..Metered::default()
            })),
            "DecisionId" | "FindingId" | "InitiativeId" | "LeaseId" | "RunId" | "SessionId"
            | "WorkerId" => json!(RunId::example()),
            "Digest" => json!(Digest::example()),
            "PlanDocument" => json!(plans::plan("words", vec![plans::step("words", "words")])),
            "ProjectId" => json!(ProjectId::example()),
            "SecretName" => json!("WORDS"),
            "Fallback" => json!("codex/words:high"),
            "RouteRule" => json!(RouteRule::Failure(FailureKind::Command)),
            // One the person wrote stays for them.
            "LimitOrigin" => json!(LimitOrigin::Organization),
            _ => return None,
        })
    }

    /// Every definition `schema` reaches.
    fn reached(schema: &Value) -> BTreeSet<&str> {
        fn walk<'a>(at: &'a Value, all: &'a Value, seen: &mut BTreeSet<&'a str>) {
            match at {
                Value::Object(fields) => {
                    if let Some(definition) = fields.get("$ref").and_then(Value::as_str) {
                        let definition = definition.rsplit('/').next().unwrap();
                        if seen.insert(definition) {
                            walk(&all["$defs"][definition], all, seen);
                        }
                    }
                    let below = fields.iter().filter(|(name, _)| *name != "$defs");
                    below.for_each(|(_, value)| walk(value, all, seen));
                }
                Value::Array(items) => items.iter().for_each(|item| walk(item, all, seen)),
                _ => {}
            }
        }
        let mut seen = BTreeSet::new();
        walk(schema, schema, &mut seen);
        seen
    }

    /// Whether what `schema` describes can hold a price: an amount, or a cost in words. What a
    /// plan opens under `cost` is neither: it is sentences, which the engine words for their
    /// reader.
    fn holds_a_price(schema: &Value) -> bool {
        fn says_a_cost(at: &Value) -> bool {
            match at {
                Value::Object(fields) => {
                    fields.get("properties").is_some_and(|its| {
                        let sentences = its["cost"]["$ref"] == "#/$defs/CostPane";
                        its["cost"] != Value::Null && !sentences
                    }) || fields.values().any(says_a_cost)
                }
                Value::Array(items) => items.iter().any(says_a_cost),
                _ => false,
            }
        }
        reached(schema).contains("Usd") || says_a_cost(schema)
    }

    /// The most variants a choice of `schema` has: as many samples take each one once.
    fn variants(schema: &Value) -> usize {
        match schema {
            Value::Object(fields) => {
                let here = ["oneOf", "anyOf", "enum"].iter().map(|choice| {
                    fields
                        .get(*choice)
                        .and_then(Value::as_array)
                        .map_or(1, Vec::len)
                });
                let below = fields.values().map(variants);
                here.chain(below).max().unwrap_or(1)
            }
            Value::Array(items) => items.iter().map(variants).max().unwrap_or(1),
            _ => 1,
        }
    }

    /// The type `schema` describes, or the one of each row of a page, with its own schema.
    fn view_of(schema: &Value) -> (&str, &Value) {
        let title = schema["title"].as_str().unwrap_or_default();
        let rows = schema["properties"]["items"]["items"]["$ref"].as_str();
        match rows.filter(|_| title == "Page") {
            Some(row) => {
                let row = row.rsplit('/').next().unwrap();
                (row, &schema["$defs"][row])
            }
            None => (title, schema),
        }
    }

    /// Every amount of dollars `value` says, with where.
    fn amounts(value: &Value, at: &str, found: &mut Vec<String>) {
        match value {
            Value::String(text) => {
                if text.contains(AMOUNT) || text.contains('$') {
                    found.push(format!("{at}: {text}"));
                }
            }
            Value::Array(items) => items.iter().for_each(|item| amounts(item, at, found)),
            Value::Object(fields) => {
                for (name, value) in fields {
                    amounts(value, &format!("{at}.{name}"), found);
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }

    /// No method answers a price, and no notification carries one, to a caller who may not see
    /// them. Each result is written from its schema with an amount in every place that takes one.
    ///
    /// Reached by: `crates/protocol/src/methods.rs`, `crates/protocol/src/views.rs`,
    /// `crates/protocol/src/usage.rs`, `crates/domain/src/event.rs`,
    /// `crates/domain/src/document.rs`, `crates/server/src/dispatch.rs`
    #[test]
    fn no_method_answers_a_price_to_who_may_not_see_them() {
        let mut views = views_with_prices();
        views.extend([
            View::of::<ConfigGetResult>(),
            View::of::<Event>(),
            View::of::<MetricsExportResult>(),
            View::of::<MetricsSummaryView>(),
            View::of::<PolicyStatusView>(),
        ]);
        let document = methods_document();
        let results = document
            .methods
            .iter()
            .map(|m| (&m.method, &m.result_schema));
        let told = document
            .notifications
            .iter()
            .map(|n| (&n.method, &n.params_schema));
        let mut checked = BTreeSet::new();
        for (method, schema) in results.chain(told) {
            if !holds_a_price(schema) {
                continue;
            }
            let (name, view_schema) = view_of(schema);
            if !checked.insert(name) {
                continue;
            }
            let view = views.iter().find(|view| view.name == name).unwrap_or_else(|| {
                panic!("`{method}` answers a `{name}`, which says a price: take it out in `leaves_its_prices!`")
            });
            let definitions = schema["$defs"].as_object().unwrap();
            let mut said = 0;
            for variant in 0..variants(schema) {
                let sampler = Sampler {
                    definitions,
                    variant,
                };
                let sample = sampler.sample(view_schema, &mut vec![name.to_owned()], name);
                let read = |prices| {
                    (view.reads)(sample.clone(), Reader::subscribed(prices))
                        .unwrap_or_else(|err| panic!("{method}: {err} in {sample:#}"))
                };
                let (mut shown, mut hidden) = (Vec::new(), Vec::new());
                amounts(&read(Prices::Shown), name, &mut shown);
                amounts(&read(Prices::Hidden), name, &mut hidden);
                said += shown.len();
                assert_eq!(hidden, Vec::<String>::new(), "{method}");
            }
            assert!(said > 0, "{method}: no sample of `{name}` says a price");
        }
    }
}
