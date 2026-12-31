//! What runs use and what limits it, in a run and in the app's lists. Each limit is reachable
//! with the keys alone.

use yunta_domain::id::ProviderId;
use yunta_domain::spend::{CostSource, MeterLevel};
use yunta_protocol::methods::{Method, Role};
use yunta_protocol::usage::{LimitRoom, ModelPriceView, ProviderPricesView};
use yunta_protocol::views::RunView;
use yunta_testkit::run_window::RunWindowScript;

use crate::daemon::ScriptDaemon;
use crate::desk::{primary, Desk, Outcome, TALL};
use crate::window::{Seen, SMALLEST};

/// Longer than what a confirmation waits before it can be signed.
const ARMED: i64 = 500;

/// Longer than what the app waits for the person to stop writing before it asks the daemon.
const STOPPED_WRITING: i64 = 1_000;

fn examples() -> Outcome<Desk> {
    let script = RunWindowScript::load().map_err(|error| error.to_string())?;
    let daemon = ScriptDaemon::new(script, "planning", Role::Admin)?;
    Desk::preview(daemon, TALL)
}

/// The run of the examples that `is` it.
fn run_that(desk: &Desk, is: impl Fn(&RunView) -> bool) -> RunView {
    let run = desk
        .store
        .read_with(&desk.cx, |s, _| s.runs.iter().find(|run| is(run)).cloned());
    run.expect("an example shows it")
}

fn is_near(run: &RunView) -> bool {
    let meter = run.usage.meter.as_ref();
    meter.is_some_and(|meter| meter.level == MeterLevel::Near && !run.status.is_final())
}

/// The same warning follows a run from the list into the box. It appears once in the run.
/// Reached by: `crates/desktop/src/windows/main_window/navigation.rs`
#[test]
fn the_lists_say_what_a_run_uses_and_how_close_it_is() -> Outcome {
    let mut desk = examples()?;
    let run = run_that(&desk, is_near);
    let reads = run.usage.meter.as_ref().map(|meter| meter.reader.clone());
    let reads = reads.ok_or("a run near its limit has a meter")?;

    desk.click("nav-runs")?;
    let of_it = format!("usage-of-{}", run.id);
    assert_eq!(desk.at(&of_it)?.value, reads);
    assert_eq!(desk.level_of(&of_it), MeterLevel::Near);

    desk.click(&format!("sidebar-run-{}", run.id))?;
    assert!(!desk.shows("status-usage"));
    assert!(desk.at("run-usage-button")?.label.contains(&reads));
    assert_eq!(desk.level_of("run-usage-button"), MeterLevel::Near);
    desk.store.update(&mut desk.cx, |store, cx| {
        store.open_file_tab("README.md".to_string(), None);
        cx.notify();
    });
    desk.settle()?;
    assert!(!desk.shows("run-usage-button"));
    assert_eq!(desk.at("status-usage")?.value, reads);
    Ok(())
}

/// Even in a short window the meter stays beside the actions. Its card opens above them.
#[test]
fn the_run_keeps_usage_with_the_actions() -> Outcome {
    let mut seen = Seen::at("spending", TALL)?;
    let desk = &mut seen.desk;
    for small in [false, true] {
        if small {
            desk.is_this_big(SMALLEST.0, SMALLEST.1)?;
        }
        let bar = desk.bounds("run-bar").ok_or("no actions")?;
        let meter = desk.bounds("run-usage-button").ok_or("no usage")?;
        assert!(bar.contains(&meter.center()), "{bar:?} misses {meter:?}");
        assert!(!desk.shows("status-usage"));
        desk.click("run-usage-button")?;
        let card = desk.bounds("run-usage-card").ok_or("no usage card")?;
        assert!(card.bottom() <= meter.top(), "{card:?} covers {meter:?}");
        desk.press("escape")?;
        assert_eq!(desk.focused()?.id, "run-usage-button");
    }
    Ok(())
}

/// Signing keeps the amount in sight and names the same way back as the plan.
/// Reached by: `crates/desktop/src/views/run_window/writing.rs`, `crates/desktop/src/views/run_window/confirming.rs`
#[test]
fn the_plan_says_where_each_choice_goes_and_keeps_the_meter() -> Outcome {
    let mut seen = Seen::after("plan_gate", TALL, |daemon| {
        let spending = daemon.script().moment("spending").expect("a metered run");
        daemon.served().at.run.usage = spending.run.usage;
    })?;
    let desk = &mut seen.desk;
    let used = desk.at("run-usage-button")?.label;
    desk.write("run-text", "Prove attempt 64.")?;
    assert_eq!(
        desk.label("run-option-approve"),
        "Approve plan, goes to build, recommended"
    );
    assert_eq!(
        desk.label("run-option-adjust"),
        "Request changes, returns to plan"
    );
    desk.click("run-option-adjust")?;
    assert_eq!(desk.label("run-confirm"), "Request changes");
    assert_eq!(desk.label("run-usage-button"), used);
    assert!(!desk.shows("status-usage"));
    Ok(())
}

/// Reading the run without permission to write still gives access to its usage.
#[test]
fn a_viewer_can_open_the_meter() -> Outcome {
    let mut seen = Seen::away_as(Role::Viewer, "spending", TALL, |_| {})?;
    seen.goes_to_the_run(&seen.run.clone())?;
    let desk = &mut seen.desk;
    assert!(!desk.shows("run-text"));
    desk.click("run-usage-button")?;
    assert!(desk.shows("run-usage-card"));
    Ok(())
}

/// A run at its own limit says which one and shows it whole. One at the limit of its project says
/// what goes on without it.
#[test]
fn the_inbox_says_which_limit_was_reached() -> Outcome {
    let mut desk = examples()?;
    desk.click("nav-inbox")?;
    let at_a_limit = |desk: &Desk, is_of_the_project: bool| {
        run_that(desk, |run| match &run.limit_reached {
            Some(limit) => is_of_the_project == matches!(limit.room, LimitRoom::NextPeriod { .. }),
            None => {
                let open = run.decisions.iter().filter(|decision| decision.open);
                !is_of_the_project && open.into_iter().any(|open| open.limit_reached.is_some())
            }
        })
    };
    for is_of_the_project in [false, true] {
        let run = at_a_limit(&desk, is_of_the_project);
        let bar = format!("inbox-limit-{}", run.id);
        assert_eq!(desk.level_of(&bar), MeterLevel::Reached, "{}", run.id);
    }
    Ok(())
}

/// A CLI that said nothing the last time says why, also when nothing is known of its plan.
#[test]
fn a_plan_that_could_not_be_read_says_why() -> Outcome {
    let mut script = RunWindowScript::load().map_err(|error| error.to_string())?;
    let plan = script.quotas.providers.first_mut();
    let plan = plan.ok_or("the script has the plan of a provider")?;
    let id = format!("plan-note-{}", plan.provider);
    let note = format!("{} did not answer in time.", plan.provider_name);
    (plan.billing, plan.windows) = (None, Vec::new());
    plan.note = Some(note.clone());

    let daemon = ScriptDaemon::new(script, "planning", Role::Admin)?;
    let mut desk = Desk::open(daemon, TALL)?;
    desk.click("nav-system")?;
    assert_eq!(desk.at(&id)?.value, note);
    Ok(())
}

/// The plan of each account, where the price of each model comes from, and a price of the
/// person's own with the keys alone. An amount nobody can read says why under its field.
#[test]
fn a_price_is_set_beside_the_plans_with_the_keys_alone() -> Outcome {
    let mut desk = examples()?;
    desk.click("nav-system")?;
    let week = desk.find(|at| at.label == "Claude Code, Week, Opus");
    let week = week.ok_or("the plan shows each of its windows")?;
    assert!(week.value.starts_with("84% used"), "{}", week.value);
    assert_eq!(desk.level_of(&week.id), MeterLevel::Near);

    let unpriced = desk.find(|at| at.id.starts_with("price-set-"));
    let set = unpriced.ok_or("a model with no price offers to set it")?.id;
    desk.tabs_to(&set)?;
    desk.press("enter")?;
    assert!(desk.focused()?.is_text(), "the first amount takes the keys");
    desk.cx.simulate_input("2 dollars");
    desk.settle()?;
    desk.press("enter")?;
    assert!(
        desk.shows("price-form"),
        "nothing is saved while it is wrong"
    );

    desk.press(&primary("a"))?;
    desk.cx.simulate_input("2");
    desk.press("tab")?;
    desk.cx.simulate_input("8");
    desk.press("enter")?;
    assert!(!desk.shows("price-form"));
    assert_eq!(
        desk.focused()?.id,
        set,
        "the focus goes back to what opened it"
    );
    assert_eq!(desk.label(&set), "Change price of internal-coder-2");
    Ok(())
}

/// A price with no amount is one the organization hides, or one nobody knows. With one CLI that
/// says what it costs, no list has a price to miss.
#[test]
fn prices_an_organization_hides_are_said_to_be_hidden() -> Outcome {
    let known = |source| ProviderPricesView {
        models: vec![ModelPriceView {
            provider: ProviderId::example(),
            provider_name: "Codex".to_owned(),
            cli: None,
            model: "internal-coder-2".to_owned(),
            model_name: "internal-coder-2".to_owned(),
            over_context: None,
            rate: None,
            source,
        }],
        ..ProviderPricesView::default()
    };
    for (prices, is_hidden) in [
        (known(CostSource::Reported).without_prices(), true),
        (known(CostSource::Unpriced), false),
    ] {
        let script = RunWindowScript::load().map_err(|error| error.to_string())?;
        let daemon = ScriptDaemon::new(script, "planning", Role::Admin)?;
        daemon.served().prices = prices;
        let mut desk = Desk::open(daemon, TALL)?;
        desk.click("nav-system")?;
        assert!(desk.shows("provider-prices-table"));
        assert_eq!(desk.shows("prices-hidden"), is_hidden);
    }
    Ok(())
}

/// The card opens from the box, goes on to the form of the limit, and an amount is granted.
#[test]
fn the_keys_alone_raise_the_limit_of_a_run() -> Outcome {
    let mut seen = Seen::at("spending", TALL)?;
    let desk = &mut seen.desk;
    desk.tabs_to("run-usage-button")?;
    desk.press("enter")?;
    assert_eq!(desk.focused()?.id, "run-usage-body");
    desk.tabs_to("run-raise-the-limit")?;
    desk.press("enter")?;
    assert!(!desk.shows("run-usage-card"));

    let preview = desk.daemon.script().preview("of_the_cost")?;
    let answer = |_: &_| Ok(serde_json::json!(preview));
    desk.daemon.answer(&[Method::RunGrantPreview], answer)?;
    desk.settle()?;
    let painted = desk.painted();
    let last = painted.iter().rfind(|at| at.id.starts_with("run-amount-"));
    let last = last.ok_or("the form has amounts to pick")?;
    desk.tabs_to(&last.id)?;
    desk.press("enter")?;
    assert!(desk.at(&last.id)?.on, "`{}` is picked", last.label);

    desk.passes(ARMED)?;
    desk.daemon.served().sent.clear();
    desk.press(&primary("enter"))?;
    let sent: Vec<_> = desk.daemon.served().sent.drain(..).collect();
    let sent = sent.iter().find(|sent| sent.method == Method::RunGrant);
    let sent = sent.ok_or("nothing was granted")?;
    assert_eq!(sent.params["amount"], serde_json::json!(last.label));
    Ok(())
}

/// The limit of a run that is about to start, from the control under its request.
#[test]
fn the_keys_alone_limit_a_new_run() -> Outcome {
    let mut desk = examples()?;
    desk.press(&primary("n"))?;
    desk.passes(STOPPED_WRITING)?;
    desk.tabs_to("new-run-pill-limit")?;
    desk.press("enter")?;
    assert_eq!(desk.focused()?.label, "Cost");
    desk.press(&primary("a"))?;
    desk.cx.simulate_input("12.50");
    desk.press("tab")?;
    assert_eq!(desk.focused()?.label, "Tokens");
    desk.cx.simulate_input("40M");
    desk.settle()?;
    desk.press("escape")?;
    desk.passes(STOPPED_WRITING)?;
    assert_eq!(desk.focused()?.id, "new-run-pill-limit");
    let said = desk.label("new-run-pill-limit");
    assert!(said.contains("$12.50 or 40M tokens"), "it says `{said}`");
    Ok(())
}

/// Both amounts of a line are written at once, and one that is left empty is no limit.
/// Reached by: `crates/desktop/src/views/factory_views.rs`, `crates/desktop/src/views/factory_views/settings/sections.rs`
#[test]
fn the_keys_alone_change_a_limit_in_settings() -> Outcome {
    let mut desk = examples()?;
    desk.press(&primary(","))?;
    desk.tabs_to("settings-scope-shared")?;
    desk.press("right")?;
    assert_eq!(desk.focused()?.id, "settings-scope-project");
    desk.tabs_to("settings-section")?;
    desk.press("enter l enter")?;
    let edit = "settings-edit-limits.cost_per_run";
    desk.tabs_to(edit)?;
    desk.press("enter")?;
    assert!(desk.focused()?.is_text(), "the first amount takes the keys");
    let first = desk.focused()?.label;
    desk.press(&primary("a"))?;
    desk.cx.simulate_input("a lot");
    desk.tabs_to("settings-apply")?;
    desk.press("enter")?;
    let refused = desk.find(|at| at.role == "Alert");
    let refused = refused.ok_or("an amount nobody can read is told")?;
    let says = refused.says().to_string();
    assert!(
        says.contains("Enter dollars such as $25 or 0.50."),
        "`{says}`"
    );

    desk.tabs_to_the_text(&first)?;
    desk.press(&primary("a"))?;
    desk.cx.simulate_input("30");
    desk.tabs_to("settings-apply")?;
    desk.press("enter")?;
    let amount = desk.label("settings-amount-limits.cost_per_run");
    assert!(amount.ends_with("$30"), "it says `{amount}`");
    Ok(())
}
