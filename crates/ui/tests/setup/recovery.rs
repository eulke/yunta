//! F17 tests: explicit fetch-in-flight indicator during setup detection/rows
//! and selectable `OutOfReach` recovery rows + detail page.

use std::sync::Arc;

use surco::glyphs::Glyphs;
use surco::look::{Look, Width};
use surco::motion::Motion;
use surco::paint::Paint;
use surco::surface::{Markdown, Surface, Terminal};
use yunta_core::events::Channel;
use yunta_testkit_ui::driving::drive;
use yunta_testkit_ui::sandbox::now;
use yunta_ui::prompt::Stroke;
use yunta_ui::{Performer, State};

use super::{
    draft, found_by_hand, main_region, never_set_up, on_the_setup_fetching, out_of_reach, pressed,
    pressing,
};

#[test]
fn in_flight_fetch_is_shown_while_finding_and_on_setup_rows() {
    let (mut state, detecting, _) = on_the_setup_fetching();
    let finding = main_region(&state);
    assert!(
        finding.contains(yunta_render::screen::FINDING_WHAT_IT_RUNS)
            && finding.contains("fetching yunta/fragua"),
        "{finding}"
    );
    found_by_hand(&mut state, detecting, draft());
    let rows = main_region(&state);
    assert!(rows.contains("yunta/fragua, fetching"), "{rows}");
}

#[tokio::test]
async fn out_of_reach_offers_recovery_row_and_opens_details_on_enter() {
    let root = tempfile::tempdir().expect("a temporary root");
    std::fs::create_dir_all(root.path().join(super::NOWHERE)).expect("missing upstream dir");
    let repo = never_set_up(root.path());
    let performer = Arc::new(Performer::new(
        out_of_reach(&repo, root.path()),
        Channel::Tty,
    ));
    let (opened, asked) = State::opened(now());
    let (mut state, _) = drive(opened, asked, &performer, &[]).await;
    let rows = main_region(&state);
    assert!(rows.contains("out of reach: fatal:"), "{rows}");
    assert!(rows.contains("**recover**"), "{rows}");
    pressing(&mut state, &[Stroke::Insert('k'), Stroke::Insert('k')]);
    let on_recover = main_region(&state);
    let legend = state.screen(&Markdown.look()).legend;
    assert!(
        legend.0.iter().any(|b| b.does == "details"),
        "expected details legend on recover row"
    );
    pressed(&mut state, Stroke::Enter);
    let screen = state.screen(&Markdown.look());
    assert_eq!(
        screen.trail.last().map(String::as_str),
        Some("yunta/fragua")
    );
    let details = Markdown.draw(&screen.main.doc);
    assert!(
        details.contains("Please make sure you have the correct access rights")
            && details.contains("packs.mirrors")
            && details.contains(".tar.gz"),
        "{details}"
    );
    pressed(&mut state, Stroke::Decline);
    assert_eq!(main_region(&state), on_recover);
}

#[tokio::test]
async fn out_of_reach_workflow_and_recover_fit_60x14_terminal_window() {
    let root = tempfile::tempdir().expect("a temporary root");
    std::fs::create_dir_all(root.path().join(super::NOWHERE)).expect("missing upstream dir");
    let repo = never_set_up(root.path());
    let performer = Arc::new(Performer::new(
        out_of_reach(&repo, root.path()),
        Channel::Tty,
    ));
    let (opened, asked) = State::opened(now());
    let (mut state, _) = drive(opened, asked, &performer, &[]).await;
    let look = Look {
        glyphs: Glyphs::Unicode,
        paint: Paint::Plain,
        width: Width::exact(58),
        motion: Motion::Still,
    };
    let pane_text = |s: &State| {
        let screen = s.screen(&look);
        Terminal::on(look)
            .pane(&screen.main, 10)
            .lines
            .iter()
            .map(|l| l.text())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let initial = pane_text(&state);
    assert!(initial.contains("recover"), "{initial}");
    pressing(&mut state, &[Stroke::Insert('k'); 3]);
    let on_workflow = pane_text(&state);
    assert!(on_workflow.contains("out of reach:"), "{on_workflow}");
}

async fn install_user_fragua(repo: &std::path::Path, root: &std::path::Path) {
    let reference = yunta_testkit::reference_pack::ReferencePack::made(
        &root.join("upstream/yunta"),
        yunta_testkit_core::FIXED_VERSION,
    );
    let ws = super::reaching(repo, root, reference.reached());
    let stop = yunta_api::Stop::new();
    let quiet = |_: yunta_api::Remark| {};
    ws.packs(yunta_core::PackScope::User)
        .unwrap()
        .fetch(
            yunta_api::SetupPack::released_with(yunta_testkit_core::FIXED_VERSION).source(),
            true,
            &stop,
        )
        .await
        .unwrap()
        .install(&quiet, &stop)
        .await
        .unwrap();
}

fn step_to(state: &mut State, key: char, needle: &str) {
    for _ in 0..20 {
        let region = main_region(state);
        if region
            .lines()
            .any(|l| l.contains('▸') && l.contains(needle))
        {
            return;
        }
        pressed(state, Stroke::Insert(key));
    }
    panic!("never reached `{needle}`:\n{}", main_region(state));
}

#[tokio::test]
async fn out_of_reach_copy_allows_toggling_workflow_row_back_to_every_project() {
    let root = tempfile::tempdir().expect("a temporary root");
    let repo = never_set_up(root.path());
    install_user_fragua(&repo, root.path()).await;
    let performer = Arc::new(Performer::new(
        out_of_reach(&repo, root.path()),
        Channel::Tty,
    ));
    let (opened, asked) = State::opened(now());
    let (mut state, _) = drive(opened, asked, &performer, &[]).await;
    assert!(main_region(&state).contains("among the user's packs"));
    step_to(&mut state, 'k', "**workflow**");
    pressing(&mut state, &[Stroke::Enter, Stroke::Left, Stroke::Enter]);
    step_to(&mut state, 'j', "**write");
    let asked = state.update(yunta_ui::Input::Stroke(Stroke::Enter));
    let [yunta_ui::Request::Perform(ticket, _)] = asked.as_slice() else {
        panic!("expected FetchSetupPackForTheProject: {asked:?}");
    };
    let copy_err = Arc::new(yunta_ui::SetupPackFetch::OutOfReach {
        pack: "yunta/fragua".parse().unwrap(),
        why: "fatal: simulated offline failure".to_string(),
    });
    let _ = state.update(yunta_ui::Input::Outcome(
        *ticket,
        yunta_ui::Outcome::SetupPack {
            fetched: copy_err,
            held: *ticket,
        },
    ));
    assert!(main_region(&state).contains("**recover**"));
    step_to(&mut state, 'k', "**workflow**");
    pressing(&mut state, &[Stroke::Enter, Stroke::Right, Stroke::Enter]);
    let region = main_region(&state);
    assert!(region.contains("among the user's packs"), "{region}");
    assert!(!region.contains("**recover**"), "{region}");
}
