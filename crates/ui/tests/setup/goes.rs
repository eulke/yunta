//! See [`super`]. Where the pack a setup installs goes, its row changed in place: where no
//! store holds fragua, this project by default, and every project installing it among the
//! user's packs, the audit and the confirmation as for this project, written as
//! `yunta pack add --global --yes` then `yunta init` write it; where the user's packs hold it,
//! every project by default, writing the configuration alone, and this project fetching a
//! copy of the project's own, its audit then standing.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use surco::surface::{Markdown, Surface};
use yunta_api::{SetupPack, Stop, Workspace};
use yunta_core::events::Channel;
use yunta_core::PackScope;
use yunta_testkit::reference_pack::ReferencePack;
use yunta_testkit_core::FIXED_VERSION;
use yunta_testkit_ui::driving::{carried_out, drive};
use yunta_testkit_ui::sandbox::now;
use yunta_ui::prompt::Stroke;
use yunta_ui::{Input, InstallsThePack, Operation, Outcome, Performer, Request, State};

use super::{main_region, never_set_up, pressing, reaching};

/// The roles fragua proposes, each a row between the pack's and the one that writes.
const FRAGUAS_ROLES: usize = 5;

/// `state` on the setup's rows, the pointer moved from the row that writes up to the pack's
/// row and its choice opened.
fn on_the_workflow_row(state: &mut State) {
    pressing(state, &[Stroke::Insert('k'); FRAGUAS_ROLES + 1]);
    pressing(state, &[Stroke::Enter]);
}

/// The setup's rows, the pointer on the pack's row, the store `goes` chosen and taken there,
/// then back down on the row that writes.
fn going(state: &mut State, goes: Stroke) {
    on_the_workflow_row(state);
    pressing(state, &[goes, Stroke::Enter]);
    pressing(state, &[Stroke::Insert('j'); FRAGUAS_ROLES + 1]);
}

/// The row of the pack on `state`'s rows, as Markdown writes it.
fn workflow_row(state: &State) -> String {
    let region = main_region(state);
    let row = region.lines().find(|row| row.contains("**workflow**"));
    row.map(str::to_string).unwrap_or(region)
}

/// The setup of a repository never set up under `root`, whose git points the Yunta
/// repository's URL at `reference`, its rows standing; fragua installed among the user's
/// packs first where `among_the_users` says so. With the performer and the workspace.
async fn on_the_rows(
    root: &Path,
    reference: &ReferencePack,
    among_the_users: bool,
) -> (State, Arc<Performer>, Workspace) {
    let repo = never_set_up(root);
    let workspace = reaching(&repo, root, reference.reached());
    if among_the_users {
        installed(&workspace, PackScope::User).await;
    }
    let performer = Arc::new(Performer::new(workspace.clone(), Channel::Tty));
    let (opened, asked) = State::opened(now());
    let (state, _) = drive(opened, asked, &performer, &[]).await;
    (state, performer, workspace)
}

/// The setup's pack installed into the store `scope` names, as `yunta pack add --yes` installs
/// it, with `--global` for the user's.
async fn installed(workspace: &Workspace, scope: PackScope) {
    let stop = Stop::new();
    let quiet = |_: yunta_api::Remark| {};
    let packs = workspace.packs(scope).expect("the store's packs");
    let source = SetupPack::released_with(FIXED_VERSION);
    let fetched = packs.fetch(source.source(), true, &stop).await;
    let fetched = fetched.expect("the setup's pack, fetched");
    fetched.install(&quiet, &stop).await.expect("installed");
}

/// The configuration a repository holds, and the lock and fragua's tree under `store`, the
/// directory a store keeps.
fn left_in(repo: &Path, store: &Path) -> (String, String, BTreeMap<PathBuf, Vec<u8>>) {
    let config = std::fs::read_to_string(repo.join(".yunta/config.yaml")).expect("a config");
    let lock = std::fs::read_to_string(store.join("yunta.lock")).expect("a lock");
    (
        config,
        lock,
        super::work::tree(&store.join("packs/yunta/fragua")),
    )
}

/// Where no store holds fragua, its row offers where it goes, this project standing; every
/// project taken, the row and the row that writes say so, the audit and the confirmation stand
/// as for this project, the confirmation saying where the pack goes and naming `--global`, and
/// its `enter` writes the setup with the pack installed among the user's packs.
#[tokio::test]
async fn every_project_taken_says_where_the_pack_goes_and_confirms_it_there() {
    let root = tempfile::tempdir().expect("a temporary root");
    let reference = ReferencePack::made(&root.path().join("upstream/yunta"), FIXED_VERSION);
    let (mut state, _, _) = on_the_rows(root.path(), &reference, false).await;
    assert!(workflow_row(&state).contains("to install as a pack"));
    on_the_workflow_row(&mut state);
    let row = workflow_row(&state);
    assert!(
        row.contains("this project") && row.contains("every"),
        "{row}"
    );
    pressing(&mut state, &[Stroke::Decline]);
    assert!(workflow_row(&state).contains("to install as a pack"));
    pressing(&mut state, &[Stroke::Insert('j'); FRAGUAS_ROLES + 1]);
    going(&mut state, Stroke::Right);
    let row = workflow_row(&state);
    assert!(row.contains("to install for every project"), "{row}");
    let region = main_region(&state);
    let writes = "write .yunta/config.yaml and install yunta/fragua for every project";
    assert!(region.contains(writes), "{region}");
    pressing(&mut state, &[Stroke::Enter, Stroke::Enter]);
    let overlay = state.screen(&Markdown.look()).overlay;
    let says = Markdown.draw(&overlay.expect("a confirmation").doc);
    let sentence = "It writes .yunta/config.yaml and installs yunta/fragua among the user's \
                    packs, for every project. In this repository nothing outside .yunta/ is \
                    touched but .gitignore.";
    assert!(says.contains(sentence), "{says}");
    assert!(says.contains("yunta pack add --global"), "{says}");
    let asked = state.update(Input::Stroke(Stroke::Enter));
    let [Request::Perform(_, Operation::WriteSetup { pack, .. })] = asked.as_slice() else {
        panic!("{asked:?}");
    };
    assert_eq!(*pack, InstallsThePack::Into(PackScope::User));
}

/// Written for every project, a setup leaves the configuration, the lock and fragua's tree a
/// twin leaves once `yunta pack add --global --yes` and `init` write it, and nothing under the
/// project's own packs.
#[tokio::test]
async fn written_for_every_project_it_leaves_what_pack_add_global_and_init_leave() {
    let root = tempfile::tempdir().expect("a temporary root");
    let reference = ReferencePack::made(&root.path().join("upstream/yunta"), FIXED_VERSION);
    let setting_up = root.path().join("setting-up");
    let (mut state, performer, workspace) = on_the_rows(&setting_up, &reference, false).await;
    going(&mut state, Stroke::Right);
    pressing(&mut state, &[Stroke::Enter, Stroke::Enter]);
    let asked = state.update(Input::Stroke(Stroke::Enter));
    let [Request::Perform(writing, write)] = asked.as_slice() else {
        panic!("{asked:?}");
    };
    let written = carried_out(&performer, *writing, write.clone()).await;
    let Outcome::Initialized {
        installed: Some((_, PackScope::User)),
        ..
    } = &written.outcome
    else {
        panic!("{:?}", written.outcome);
    };
    assert!(!workspace.dir.join(".yunta/packs").exists());
    let twin_root = root.path().join("twin");
    let twin = never_set_up(&twin_root);
    let twin_workspace = reaching(&twin, &twin_root, reference.reached());
    installed(&twin_workspace, PackScope::User).await;
    let stop = Stop::new();
    let detected = twin_workspace.detect_project(false, &stop).await;
    let detected = detected.expect("what setting it up finds");
    let setup = detected.draft.answered("", "", Vec::new());
    detected.write(setup).await.expect("the setup written");
    let left = left_in(&workspace.dir, &setting_up);
    let twins = left_in(&twin, &twin_root);
    assert_eq!(left.0, twins.0, "the config");
    assert_eq!(left.1, twins.1, "the lock");
    assert!(left.2 == twins.2, "fragua's tree");
}

/// Where the user's packs hold fragua, its row says so, every project standing, and the row
/// that writes writes the configuration alone at once; this project taken, the row says the
/// pack is to install as a pack, and the row that writes fetches a copy of the project's own,
/// whose audit then stands.
#[tokio::test]
async fn among_the_users_packs_every_project_writes_alone_and_this_project_fetches_a_copy() {
    let root = tempfile::tempdir().expect("a temporary root");
    let reference = ReferencePack::made(&root.path().join("upstream/yunta"), FIXED_VERSION);
    let (state, performer, _) = on_the_rows(root.path(), &reference, true).await;
    let row = workflow_row(&state);
    assert!(row.contains("among the user's packs"), "{row}");
    let mut alone = state.clone();
    let asked = alone.update(Input::Stroke(Stroke::Enter));
    let [Request::Perform(_, Operation::WriteSetup { pack, .. })] = asked.as_slice() else {
        panic!("{asked:?}");
    };
    assert_eq!(*pack, InstallsThePack::No);

    let mut own = state;
    going(&mut own, Stroke::Left);
    let row = workflow_row(&own);
    assert!(row.contains("to install as a pack"), "{row}");
    let asked = own.update(Input::Stroke(Stroke::Enter));
    let [Request::Perform(fetching, fetch @ Operation::FetchSetupPackForTheProject)] =
        asked.as_slice()
    else {
        panic!("{asked:?}");
    };
    let fetched = carried_out(&performer, *fetching, fetch.clone())
        .await
        .outcome;
    own.update(Input::Outcome(*fetching, fetched));
    let page = main_region(&own);
    assert!(
        page.contains("pack yunta/fragua") && page.contains("installing"),
        "{page}"
    );
}

/// When `yunta/fragua` is already among the user's packs and the upstream git source is
/// unreachable, choosing `this project` promotes locally from the user store without any
/// network clone.
#[tokio::test]
async fn among_the_users_this_project_promotes_locally_when_upstream_is_out_of_reach() {
    let root = tempfile::tempdir().expect("a temporary root");
    let reference = ReferencePack::made(&root.path().join("upstream/yunta"), FIXED_VERSION);
    let repo = never_set_up(root.path());
    let reachable = reaching(&repo, root.path(), reference.reached());
    installed(&reachable, PackScope::User).await;
    let unreachable = super::out_of_reach(&repo, root.path());
    let performer = Arc::new(Performer::new(unreachable, Channel::Tty));
    let (opened, asked) = State::opened(now());
    let (mut state, _) = drive(opened, asked, &performer, &[]).await;
    assert!(workflow_row(&state).contains("among the user's packs"));
    going(&mut state, Stroke::Left);
    let (state, surfaced) = drive(
        state,
        Vec::new(),
        &performer,
        &[Stroke::Enter, Stroke::Enter, Stroke::Enter],
    )
    .await;
    assert!(surfaced.is_empty(), "{surfaced:?}");
    assert!(repo.join(".yunta/packs/yunta/fragua/pack.yaml").is_file());
    assert!(repo.join(".yunta/yunta.lock").is_file());
    assert!(
        main_region(&state).contains("pack yunta/fragua"),
        "{}",
        main_region(&state)
    );
}
