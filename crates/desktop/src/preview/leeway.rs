//! How far the runs of the preview go by themselves, under an organization that asks first in one
//! place: the settings of each layer, and a plan that waits for its yes.
//!
//! A daemon reads each layer beside the others and words an approval from all of them. Here the
//! same functions do it, over an organization nobody has to set up.

use yunta_domain::config::{parse_config, ConfigScope as Scope, RunConfig};
use yunta_domain::id::NodeId;
use yunta_domain::outside_plan::Leeway;
use yunta_domain::plan::telling::{Asks, Telling};
use yunta_domain::settings::{layered_form, ConfigForm};
use yunta_domain::workflow::parse_workflow;

use super::run_window::RecordedRun;
use crate::workspace::ConfigScope;

/// The recorded state where a person decides on a plan, and what the example is called.
pub(super) const OF: &str = "plan_gate";
const STATE: &str = "plan_gate_under_an_organization";

const ORGANIZATION: &str = "permissions: { outside_plan: { ask_in: [migrations/**] } }\n";

/// The step that builds the plan, which picks nothing of its own.
const BUILDS: &str = "build";
const WORKFLOW: &str = "version: 1\nnodes:\n  build: { kind: tasks, plan: plan.tasks }\n";

/// Gives `form`, which is the one of the layer `scope`, what the organization lets it pick.
pub(crate) fn under_the_organization(scope: ConfigScope, form: &mut ConfigForm) {
    let scope = match scope {
        ConfigScope::Person => Scope::Person,
        ConfigScope::Project => Scope::Project,
        ConfigScope::Shared => Scope::Shared,
        ConfigScope::Organization => return,
    };
    let above = parse_config(ORGANIZATION, Scope::Organization).ok();
    let layered =
        above.map(|above| layered_form(&form.source, scope, &[], vec![above], None, |_| {}));
    let Some(Ok(layered)) = layered else {
        return;
    };
    for (field, layered) in form.fields.iter_mut().zip(layered.fields) {
        if field.path == layered.path
            && (field.leeway.is_some() || field.kind == "toggle" || !field.options.is_empty())
        {
            *field = layered;
        }
    }
}

/// `run`, which asks for the yes of its plan, under the organization.
pub(super) fn asks_under_the_organization(mut run: RecordedRun) -> RecordedRun {
    run.state = STATE.to_string();
    let Some(decision) = run.decision.as_mut() else {
        return run;
    };
    let (Some(plan), Some(approval)) = (&decision.plan, &mut decision.approval) else {
        return run;
    };
    let above = parse_config(ORGANIZATION, Scope::Organization);
    let above = above.map(|layer| layer.config.run.permissions.outside_plan);
    let mut config = RunConfig::default();
    config.permissions.outside_plan = above.unwrap_or_default();
    let (Ok(workflow), Ok(step)) = (parse_workflow(WORKFLOW), NodeId::parse(BUILDS)) else {
        return run;
    };
    let leeway = Leeway::before_a_run(&config, &workflow, &step);
    let ships = Asks {
        who: "You".to_string(),
        why: "before opening the pull request".to_string(),
        ships: true,
    };
    let told = Telling::alone(plan).approval(&leeway, Some(&ships), approval.yes.clone());
    approval.how_far = told.how_far;
    approval.options = told.options;
    run
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preview::run_window::runs;

    /// The preview shows what nobody can pick and why, in the box and in Settings.
    ///
    /// Reached by: `crates/testkit/data/run_thread.json`, `crates/domain/src/plan/telling/approval.rs`,
    /// `crates/domain/src/settings/leeway.rs`
    #[test]
    fn the_organization_of_the_preview_holds_its_runs_and_its_settings() {
        const HOLDS: &str =
            "Your organization picked “Ask first in some cases”. Here you can only be stricter.";
        let mut runs = runs().iter();
        let run = runs.find(|run| run.state == STATE).expect("a run under it");
        let decision = run.decision.as_ref().expect("it asks");
        let approval = decision.approval.as_ref().expect("the yes of a plan");
        let mut options = approval.options.iter();
        let held = options.find(|option| option.blocked.is_some());
        assert_eq!(held.unwrap().blocked.as_deref(), Some(HOLDS));

        for scope in [ConfigScope::Person, ConfigScope::Project] {
            let mut form = scope.form("version: 1\n", &[]).expect("it reads");
            under_the_organization(scope, &mut form);
            let leeway = form.fields.iter().find_map(|field| field.leeway.as_ref());
            assert_eq!(leeway.unwrap().note.as_deref(), Some(HOLDS), "{scope:?}");
        }
    }
}
