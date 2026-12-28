//! What a run may use, as New run offers it: the control beside the others, the two fields behind
//! it, what the last runs of the workflow used, and the plans that are nearly used.
//!
//! A person writes a cost, a number of tokens, or both. What they write is held and sent as they
//! wrote it, and the daemon reads it: an amount it refuses keeps its text and gets the daemon's
//! words. A field they empty travels as [`NO_LIMIT`]. A field they never wrote in says nothing, so
//! what is configured holds, even where this screen does not know of it: the daemon tells nothing
//! of a limit in dollars to who may not see prices, and a request that said there is none would
//! lift it.
//!
//! Every amount here is the one the last report names, with who set it. Nothing on this side reads
//! an amount or compares it with another limit.

use std::collections::BTreeMap;

use yunta_domain::breakdown::counted;
use yunta_domain::id::{RunId, Timestamp};
use yunta_domain::spend::{Measure, SpendLimit, WrittenLimit, NO_LIMIT};
use yunta_protocol::methods::WorkflowUsageParams;
use yunta_protocol::usage::{LimitOrigin, LowQuotaView, PastRunUsage, WorkflowUsageView};

use super::{Answer, Call, Field, NewRun, Pill, PillKind};
use crate::usage::{limit_control, limit_says, used_in};
use crate::words::listed;

/// Over the fields of the limit.
const LIMIT_FOR_THIS_RUN: &str = "Limit for this run";
/// What the control reads while an amount in it is refused.
const LIMIT: &str = "Limit";
/// What an empty field reads.
const EMPTY: &str = "No limit";
/// Before when a plan that is nearly used starts again, by the clock of the screen:
/// `It resets on Friday at 18:00.`
pub const IT_RESETS: &str = "It resets";
const START_ANYWAY: &str = "You can start anyway, or pick another model.";

/// What a person wrote as the limit of a workflow's runs, by measure. A measure they never wrote
/// in is not here, and one they emptied is blank.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct OwnLimit(BTreeMap<Measure, String>);

impl OwnLimit {
    pub(super) fn write(&mut self, measure: Measure, text: &str) {
        self.0.insert(measure, text.to_string());
    }

    pub(super) fn text(&self, measure: Measure) -> Option<&str> {
        self.0.get(&measure).map(String::as_str)
    }

    /// The limit as a request says it.
    pub(super) fn written(&self) -> WrittenLimit {
        let of = |measure| self.text(measure).map(written);
        WrittenLimit {
            cost: of(Measure::Cost),
            tokens: of(Measure::Tokens),
        }
    }
}

/// `text` as a request says it. A blank is refused there, and a person who empties a field wants
/// no limit.
fn written(text: &str) -> String {
    let text = if text.is_empty() { NO_LIMIT } else { text };
    text.to_string()
}

fn of(limit: &WrittenLimit, measure: Measure) -> Option<&str> {
    match measure {
        Measure::Cost => limit.cost.as_deref(),
        Measure::Tokens => limit.tokens.as_deref(),
    }
}

/// What the last runs of a workflow used, as `workflow.usage` said it.
#[derive(Debug, Clone)]
pub(super) struct WorkflowUsage {
    workflow: String,
    runs: Vec<PastRunUsage>,
}

/// What opens from [`PillKind::Limit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitPicker {
    pub title: &'static str,
    /// The cost, then the tokens.
    pub fields: [LimitField; 2],
    /// `None` while nobody said what they used, and when none used anything.
    pub past: Option<PastRuns>,
}

/// One measure of the limit, written into with [`Field::Limit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitField {
    pub measure: Measure,
    /// `Cost`, `Tokens`.
    pub label: &'static str,
    /// As the person typed it, else the amount that is configured: `$25`, `40M`. Empty when there
    /// is no limit.
    pub text: String,
    /// What it reads while it is empty.
    pub placeholder: &'static str,
    /// Who set what holds, when it was not the person: `Set by the workflow`.
    pub set_by: Option<String>,
    /// What is wrong with the amount, in the daemon's words.
    pub words: Option<String>,
}

/// What the last runs of the workflow used, on one line with the limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PastRuns {
    /// `What the last 3 runs of fragua cost. None of them finished yet.`
    pub says: String,
    pub measure: Measure,
    /// From the one that used least to the one that used most.
    pub runs: Vec<PastRun>,
    pub limit: Option<PastLimit>,
    /// What the whole line stands for: the largest of the amounts on it.
    pub of: u64,
    /// All of it as sentences, for who hears it.
    pub reader: String,
}

/// Where the limit is on the line of [`PastRuns`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PastLimit {
    pub amount: u64,
    /// `$25`, `40M tokens`.
    pub says: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PastRun {
    pub run: RunId,
    /// In [`PastRuns::measure`].
    pub amount: u64,
    /// `$3.15`, `4.10M tokens`.
    pub says: String,
}

/// The plans that may not have room for the run. They never hold the start back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LowPlans {
    pub plans: Vec<LowPlan>,
    /// What it means, once for all of them: `A run like the last one may not fit. You can start
    /// anyway, or pick another model.`
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LowPlan {
    /// `84% of the week of Fable is used in Claude Code.`
    pub says: String,
    /// When it starts again, for the screen to say after [`IT_RESETS`] by its own clock.
    pub resets_at: Option<Timestamp>,
}

impl NewRun {
    /// The control of the limit. A workflow with no agents uses nothing, so it has none.
    pub(super) fn limit_pill(&self) -> Option<Pill> {
        let (limit, origins) = self.limit_that_holds()?;
        let wrong = Measure::ALL
            .iter()
            .any(|measure| self.words_at(&Field::Limit(*measure)).is_some());
        let own = self.setup().map(|setup| &setup.limit);
        let changed = own.is_some_and(|own| *own != OwnLimit::default());
        if wrong {
            return Some(Pill {
                spoken: LIMIT.to_string(),
                ..Pill::of(PillKind::Limit, LIMIT.to_string(), changed, wrong)
            });
        }
        let mut pill = Pill::of(PillKind::Limit, limit_control(&limit), changed, wrong);
        let says = |measure: &Measure| limit.is_none() || limit.of(*measure).is_some();
        let set_by = origins.iter().filter(|(measure, _)| says(measure));
        let set_by = set_by.filter_map(|(_, origin)| set_by_words(*origin));
        let mut set_by: Vec<String> = set_by.map(str::to_string).collect();
        set_by.dedup();
        if !set_by.is_empty() {
            pill.spoken = format!("{}, set {}", pill.spoken, listed(&set_by));
        }
        Some(pill)
    }

    /// What the run may use and who set it, as the last report says it. `None` while there is no
    /// report, and for a workflow with no agents.
    fn limit_that_holds(&self) -> Option<(SpendLimit, BTreeMap<Measure, LimitOrigin>)> {
        let plan = self.plan().filter(|plan| !plan.steps.is_empty())?;
        Some((plan.limit, plan.limit_from.clone()))
    }

    /// The fields of the limit and what stands beside them. `None` while [`Self::pills`] has no
    /// [`PillKind::Limit`].
    #[must_use]
    pub fn limit_picker(&self) -> Option<LimitPicker> {
        self.limit_that_holds()?;
        Some(LimitPicker {
            title: LIMIT_FOR_THIS_RUN,
            fields: Measure::ALL.map(|measure| self.limit_field(measure)),
            past: self.past_runs(),
        })
    }

    fn limit_field(&self, measure: Measure) -> LimitField {
        let field = Field::Limit(measure);
        LimitField {
            measure,
            label: match measure {
                Measure::Cost => "Cost",
                Measure::Tokens => "Tokens",
            },
            text: self.limit_text(measure),
            placeholder: EMPTY,
            set_by: self.set_by(measure),
            words: self.words_at(&field),
        }
    }

    /// What the field of `measure` shows: what the person typed, else the amount in force.
    pub(super) fn limit_text(&self, measure: Measure) -> String {
        let typed = self.typed(&Field::Limit(measure));
        let own = typed.or_else(|| self.setup()?.limit.text(measure));
        own.map(str::to_string)
            .or_else(|| {
                // An answer about an amount the person wrote does not say what is configured.
                let answer = self.last_answer()?;
                let configured = of(&answer.run.limit, measure).is_none();
                let allowed = answer.report.execution.limit.of(measure)?;
                configured.then(|| measure.write(allowed))
            })
            .unwrap_or_default()
    }

    /// Whether `answer` judged what the field of `measure` holds.
    pub(super) fn judged_limit(&self, answer: &Answer, measure: Measure) -> bool {
        let field = Field::Limit(measure);
        let typed = self.typed(&field).map(str::trim);
        let own = typed.or_else(|| self.setup()?.limit.text(measure));
        own.map(written).as_deref() == of(&answer.run.limit, measure)
    }

    fn set_by(&self, measure: Measure) -> Option<String> {
        let answer = self.last_answer()?;
        if !self.judged_limit(answer, measure) {
            return None;
        }
        let plan = &answer.report.execution;
        let origin = *plan.limit_from.get(&measure)?;
        let own = of(&answer.run.limit, measure).is_some();
        match (origin, plan.limit.of(measure)) {
            // The field shows what the person wrote, so the line says what holds instead.
            (LimitOrigin::Organization, Some(allowed)) if own => Some(format!(
                "Your organization allows {} at most.",
                limit_says(&SpendLimit::only(measure, allowed))
            )),
            _ => set_by_words(origin).map(|by| format!("Set {by}")),
        }
    }

    /// The question about what the last runs of the workflow used, unless one is on its way.
    pub(super) fn read_usage(&mut self) -> Option<Call> {
        let workflow = self.workflow()?.to_string();
        if self.reading_usage.as_ref() == Some(&workflow) {
            return None;
        }
        self.reading_usage = Some(workflow.clone());
        Some(Call::ReadUsage(WorkflowUsageParams {
            project: self.target.project.clone(),
            workflow,
        }))
    }

    /// The answer to the [`Call::ReadUsage`] about `workflow`.
    pub fn usage_read(&mut self, workflow: &str, usage: WorkflowUsageView) {
        self.usage_unread(workflow);
        self.used = Some(WorkflowUsage {
            workflow: workflow.to_string(),
            runs: usage.runs,
        });
    }

    /// The [`Call::ReadUsage`] about `workflow` got an error. What was read stays, and opening the
    /// limit asks again.
    pub fn usage_unread(&mut self, workflow: &str) {
        self.reading_usage.take_if(|reading| reading == workflow);
    }

    fn past_runs(&self) -> Option<PastRuns> {
        let workflow = self.workflow()?;
        let used = self.used.as_ref().filter(|it| it.workflow == workflow)?;
        let limit = self.plan().map(|plan| plan.limit).unwrap_or_default();
        PastRuns::of(workflow, &used.runs, &limit)
    }

    /// The plans that are nearly used and limit a model of the run, as they stand at `now`.
    #[must_use]
    pub fn low_plans(&self, now: Timestamp) -> Option<LowPlans> {
        let answer = self.last_answer()?;
        // Another model may not be under the plan, and nobody said yet.
        if self
            .setup()
            .map(|setup| &setup.models[..])
            .unwrap_or_default()
            != answer.run.models
        {
            return None;
        }
        let low = answer.report.execution.low_quotas.iter();
        let low = low.filter(|low| low.window.holds_at(now));
        let plans: Vec<LowPlan> = low.map(LowPlan::of).collect();
        let ran = |workflow: &str| self.recent.iter().any(|run| run.workflow == workflow);
        let which = match self.workflow().is_some_and(ran) {
            true => "A run like the last one",
            false => "This run",
        };
        (!plans.is_empty()).then(|| LowPlans {
            plans,
            text: format!("{which} may not fit. {START_ANYWAY}"),
        })
    }
}

/// Who set a limit, after `set`. `None` for the person who starts the run.
const fn set_by_words(origin: LimitOrigin) -> Option<&'static str> {
    match origin {
        LimitOrigin::Workflow => Some("by the workflow"),
        LimitOrigin::Configuration => Some("in Settings"),
        LimitOrigin::Organization => Some("by your organization"),
        LimitOrigin::Person => None,
    }
}

impl PastRuns {
    /// The `runs` of `workflow` in the measure `limit` has. With a limit in both they are in
    /// dollars, and so they are with none. Runs with no price have only their tokens.
    fn of(workflow: &str, runs: &[PastRunUsage], limit: &SpendLimit) -> Option<Self> {
        let used = runs.iter().filter_map(|past| {
            let meter = past.meter.as_ref()?;
            Some((past, meter, meter.spent.plus(meter.in_progress)))
        });
        let used: Vec<_> = used.filter(|(.., used)| !used.is_zero()).collect();
        let priced = used.iter().any(|(.., used)| !used.cost.is_zero());
        let measure = if priced && (limit.cost.is_some() || limit.tokens.is_none()) {
            Measure::Cost
        } else {
            Measure::Tokens
        };
        let mut shown: Vec<PastRun> = used
            .iter()
            .map(|(past, meter, used)| {
                let says = used_in(measure, *used);
                PastRun {
                    run: past.run.clone(),
                    amount: used.of(measure),
                    says: if meter.at_least {
                        format!("at least {says}")
                    } else {
                        says
                    },
                }
            })
            .collect();
        shown.sort_by_key(|run| run.amount);
        let most = shown.last()?.amount;
        let limit = limit.of(measure).map(|amount| PastLimit {
            amount,
            says: limit_says(&SpendLimit::only(measure, amount)),
        });
        let going = used.iter().filter(|(past, ..)| !past.status.is_final());
        let (what, finished) = past_words(workflow, measure, used.len(), going.count());
        let amounts: Vec<String> = shown.iter().map(|run| run.says.clone()).collect();
        let mut heard = vec![format!("{what}: {}.", listed(&amounts))];
        heard.extend(finished.clone());
        heard.extend(
            limit
                .as_ref()
                .map(|it| format!("The limit is {}.", it.says)),
        );
        Some(Self {
            says: std::iter::once(format!("{what}."))
                .chain(finished)
                .collect::<Vec<_>>()
                .join(" "),
            measure,
            of: most.max(limit.as_ref().map_or(0, |limit| limit.amount)),
            runs: shown,
            limit,
            reader: heard.join(" "),
        })
    }
}

/// What the amounts of `count` past runs are, with no period, and how many of them, `going`, can
/// still use more.
fn past_words(
    workflow: &str,
    measure: Measure,
    count: usize,
    going: usize,
) -> (String, Option<String>) {
    let verb = match measure {
        Measure::Cost => "cost",
        Measure::Tokens => "used",
    };
    let which = match count {
        1 => "last run".to_string(),
        count => format!("last {}", counted(count, "run", "runs")),
    };
    let finished = match going {
        0 => None,
        1 if count == 1 => Some("It has not finished yet.".to_string()),
        all if all == count => Some("None of them finished yet.".to_string()),
        1 => Some("One of them has not finished yet.".to_string()),
        some => Some(format!("{some} of them have not finished yet.")),
    };
    (format!("What the {which} of {workflow} {verb}"), finished)
}

impl LowPlan {
    fn of(low: &LowQuotaView) -> Self {
        let window = &low.window;
        // A window of some models names them after what it lasts: `Week, Fable`.
        let (lasts, models) = match window.name.split_once(", ") {
            Some((lasts, models)) => (lasts, format!(" of {models}")),
            None => (window.name.as_str(), String::new()),
        };
        Self {
            says: format!(
                "{}% of the {}{models} is used in {}.",
                window.used_percent,
                lasts.to_lowercase(),
                low.provider_name
            ),
            resets_at: window.resets_at,
        }
    }
}
