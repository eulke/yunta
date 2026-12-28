//! What `Space g` does to the run a list stands on: it grants the amount the daemon proposes, or
//! opens the dialog that raises a limit where the person has to choose.
//!
//! The line of the menu and the key read the same [`QuickGrant`], so the key does what the line
//! names. `Space` asks the daemon what it would propose, and until it answers the line offers the
//! dialog. A run with two limits, with none, or that stopped at a limit that is not its own goes
//! there too: one amount does not say which of them it raises.

use yunta_domain::event::{CapKind, RunStatus};
use yunta_domain::id::RunId;
use yunta_domain::spend::Measure;
use yunta_protocol::usage::LimitRoom;
use yunta_protocol::views::{GrantProposalView, RunView};

use super::{StartsAt, TuiApp, UpdateOutcome};
use crate::inbox::limits_reached;
use crate::intent::Effect;

/// The line of the menu while the key opens the dialog.
const CHOOSE_AN_AMOUNT: &str = "Raise the limit";

/// The amount one key grants a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickGrant {
    run_id: RunId,
    cap: CapKind,
    amount: String,
    /// The amount with what it raises: `Grant the run $7 more`.
    label: String,
}

impl QuickGrant {
    /// The proposal of the daemon for `run_id`. `None` when it names no amount, as it does for who
    /// may not see prices.
    fn of(run_id: RunId, proposal: GrantProposalView) -> Option<Self> {
        let mut choices = proposal.choices.into_iter();
        let proposed = choices.find(|choice| choice.amount == proposal.amount)?;
        Some(Self {
            run_id,
            cap: proposal.cap,
            amount: proposed.amount,
            label: proposed.label,
        })
    }
}

/// The one limit of `run` that a grant raises and that keeps it from going on, if any limit does.
fn only_limit(run: &RunView) -> Option<CapKind> {
    let limit = run.usage.meter.as_ref()?.limit;
    let mut limited = Measure::ALL
        .into_iter()
        .filter(|it| limit.of(*it).is_some());
    let cap = match (limited.next()?, limited.next()) {
        (Measure::Cost, None) => CapKind::Cost,
        (Measure::Tokens, None) => CapKind::Tokens,
        (_, Some(_)) => return None,
    };
    let is_it = |room: &LimitRoom| matches!(room, LimitRoom::Grant { cap: reached, node: None, .. } if *reached == cap);
    limits_reached(run)
        .all(|limit| is_it(&limit.room))
        .then_some(cap)
}

/// Whether a grant means anything to `run`: one that ended uses nothing more.
fn goes_on(run: &RunView) -> bool {
    !matches!(run.status, RunStatus::Finished | RunStatus::Closed)
}

impl TuiApp {
    /// Opens the menu of `Space`, and asks what its grant would be.
    pub(super) fn open_space_menu(&mut self) -> UpdateOutcome {
        self.space_chord = true;
        self.quick_grant = None;
        let run = self.selected_run().filter(|run| goes_on(run));
        let asked = run.and_then(|run| {
            Some(Effect::PreviewGrant {
                run_id: run.id.clone(),
                cap: only_limit(run)?,
            })
        });
        UpdateOutcome::handled(asked.into_iter().collect())
    }

    pub(super) fn quick_grant_proposed(&mut self, run_id: RunId, proposal: GrantProposalView) {
        self.quick_grant = QuickGrant::of(run_id, proposal);
    }

    /// The line of the grant in the menu of `Space`. `None` when no run takes one.
    #[must_use]
    pub fn quick_grant_line(&self) -> Option<&str> {
        let run = self.selected_run().filter(|run| goes_on(run))?;
        let proposed = self.proposed_for(&run.id);
        Some(proposed.map_or(CHOOSE_AN_AMOUNT, |grant| &grant.label))
    }

    fn proposed_for(&self, run: &RunId) -> Option<&QuickGrant> {
        self.quick_grant.as_ref().filter(|it| it.run_id == *run)
    }

    /// Does what [`Self::quick_grant_line`] says.
    pub(super) fn grant_or_choose(&mut self) -> UpdateOutcome {
        let Some(run) = self.selected_run() else {
            return UpdateOutcome::handled(Vec::new());
        };
        if !goes_on(run) {
            self.notice = Some("This run ended, so it takes no grant.".to_string());
            return UpdateOutcome::handled(Vec::new());
        }
        let id = run.id.clone();
        match self.proposed_for(&id).cloned() {
            Some(grant) => UpdateOutcome::handled(vec![Effect::GrantRun {
                run_id: grant.run_id,
                cap: grant.cap,
                amount: grant.amount,
            }]),
            None => self.open_run(&id, StartsAt::RaiseLimit),
        }
    }
}

#[cfg(test)]
mod tests {
    use surco_tty::{KeyCode, KeyEvent};
    use yunta_domain::id::Timestamp;
    use yunta_domain::meter::{Meter, Metered};
    use yunta_domain::project_limit::{LimitPeriod, ProjectLimit};
    use yunta_domain::spend::SpendLimit;
    use yunta_protocol::usage::{LimitReachedView, UsageView};
    // The script comes from a crate that builds on Unix alone.
    #[cfg(unix)]
    use yunta_testkit::run_window::RunWindowScript;

    use super::*;
    use crate::intent::News;
    use crate::state::ScreenId;
    use crate::usage_cases::{limit, priced, run};
    use crate::views::render_app_to_text;
    use crate::TuiTheme;

    fn key(app: &mut TuiApp, code: KeyCode) -> Vec<Effect> {
        app.handle_key(KeyEvent::plain(code), false).effects
    }

    /// The line of the grant that the menu paints.
    fn line(app: &mut TuiApp) -> Option<String> {
        let grid = render_app_to_text(app, 100, 24, &TuiTheme::plain_unicode());
        let mut rows = grid.lines().filter_map(|row| row.split_once("│g  "));
        let (said, _) = rows.next()?.1.split_once('│')?;
        Some(said.trim().to_string())
    }

    fn on(run: RunView) -> TuiApp {
        let mut app = TuiApp::new();
        app.connection.connected = true;
        app.connected_role = Some(yunta_protocol::methods::Role::Admin);
        app.apply_news(News::RunsLoaded(vec![run]));
        app.screen = ScreenId::Runs;
        app
    }

    fn limited(limit: SpendLimit) -> RunView {
        let usage = UsageView {
            meter: Meter::read(Metered {
                spent: priced("22.31", 16_900_000),
                limit,
                ..Metered::default()
            }),
            ..UsageView::default()
        };
        run("000A40", RunStatus::Running, "Cap the retry delay", usage)
    }

    #[cfg(unix)]
    #[test]
    fn the_key_grants_what_the_line_of_the_menu_names() {
        let script = RunWindowScript::load().expect("the script of a run's window parses");
        let proposal = script.preview("of_the_cost").expect("a proposal");
        let mut app = on(limited(limit("25")));
        let run_id = app.runs[0].id.clone();

        let asked = key(&mut app, KeyCode::Char(' '));
        let cap = CapKind::Cost;
        let asks = Effect::PreviewGrant {
            run_id: run_id.clone(),
            cap,
        };
        assert_eq!(asked, [asks]);
        assert_eq!(line(&mut app).as_deref(), Some(CHOOSE_AN_AMOUNT));

        app.apply_news(News::GrantPreviewed {
            run_id: run_id.clone(),
            answer: Ok(Box::new(proposal)),
        });
        assert_eq!(line(&mut app).as_deref(), Some("Grant the run $7 more"));
        let amount = "$7".to_string();
        let grants = Effect::GrantRun {
            run_id,
            cap,
            amount,
        };
        assert_eq!(key(&mut app, KeyCode::Char('g')), [grants]);
    }

    #[test]
    fn a_grant_that_has_to_be_chosen_opens_the_dialog() {
        let both = SpendLimit {
            tokens: Some(40_000_000),
            ..limit("25")
        };
        let of_the_project = |mut run: RunView| {
            let reached = ProjectLimit::reached(
                LimitPeriod::Day,
                priced("101", 90_000_000),
                limit("100"),
                Timestamp(1),
            );
            let reached = reached.expect("the project reached its limit");
            run.limit_reached = Some(LimitReachedView::of_project(&reached));
            run
        };
        let runs = [
            ("two limits", limited(both), false),
            ("no limit", limited(SpendLimit::NONE), false),
            (
                "the project's limit",
                of_the_project(limited(limit("25"))),
                false,
            ),
            ("before the daemon answers", limited(limit("25")), true),
        ];
        for (why, run, asks) in runs {
            let mut app = on(run);
            let asked = key(&mut app, KeyCode::Char(' '));
            assert_eq!(!asked.is_empty(), asks, "{why}: {asked:?}");
            assert_eq!(line(&mut app).as_deref(), Some(CHOOSE_AN_AMOUNT), "{why}");
            let sent = key(&mut app, KeyCode::Char('g'));
            let grants = sent.iter().any(|it| matches!(it, Effect::GrantRun { .. }));
            assert!(!grants, "{why}: {sent:?}");
            assert_eq!(app.screen, ScreenId::Run, "{why}");
        }
    }

    #[test]
    fn a_run_that_ended_takes_no_grant() {
        let ended = RunView {
            status: RunStatus::Finished,
            ..limited(limit("25"))
        };
        let mut app = on(ended);
        app.show_all_runs = true;
        assert!(key(&mut app, KeyCode::Char(' ')).is_empty());
        assert_eq!(line(&mut app), None);
        assert!(key(&mut app, KeyCode::Char('g')).is_empty());
        assert_eq!(app.screen, ScreenId::Runs);
    }
}
