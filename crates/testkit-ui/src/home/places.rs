//! See [`super`]. The home's places made one by one: a repository never set up, one set up
//! with a workflow and a case of it, and one set up with runs, each as the whole home and a
//! place made alone build it.

use std::path::{Path, PathBuf};

use yunta_core::RunId;
use yunta_testkit::workflows::{FINISHES, GREETS};
use yunta_testkit::Bench;

use super::{CHECKOUTS_KEEP, FINISHED, GREETS_CASE, NO_SESSIONS, PARKED, PARKS, SET_UP};

/// A repository set up with runs, its state kept beside it: one finished, and one parked on a
/// gate, whose id it hands back; its config keeps for its checkouts what [`CHECKOUTS_KEEP`]
/// says and declares no runner.
pub(super) async fn worked() -> (Bench, RunId) {
    let worked = Bench::with_run_id(FINISHED);
    worked.run(FINISHES, NO_SESSIONS).await;
    let parked = worked.beside(PARKED);
    parked.run(PARKS, NO_SESSIONS).await;
    let yunta = worked.worktree.join(".yunta");
    tokio::fs::create_dir_all(&yunta)
        .await
        .expect("the worked repository's .yunta");
    tokio::fs::write(yunta.join("config.yaml"), CHECKOUTS_KEEP)
        .await
        .expect("its config");
    (worked, parked.run_id.clone())
}

/// A git repository named `name` under `root`, which Yunta was never set up in.
pub(super) async fn repository(root: &Path, name: &str) -> PathBuf {
    let repo = root.join(name);
    tokio::fs::create_dir_all(&repo)
        .await
        .expect("a repository's directory");
    yunta_testkit::init_repo(&repo);
    repo
}

/// A git repository under `root` set up for Yunta, its runners on both adapters this binary
/// builds ([`SET_UP`]), with one workflow, a case of it, and no run.
pub(super) async fn set_up_with_a_case(root: &Path) -> PathBuf {
    let set_up = root.join("set-up");
    tokio::fs::create_dir_all(set_up.join(".yunta/workflows"))
        .await
        .expect("a repository's catalog");
    yunta_testkit::init_repo(&set_up);
    tokio::fs::write(set_up.join(".yunta/config.yaml"), SET_UP)
        .await
        .expect("its config");
    tokio::fs::write(set_up.join(".yunta/workflows/greet.yaml"), GREETS)
        .await
        .expect("its workflow");
    tokio::fs::create_dir_all(set_up.join(".yunta/tests/fixtures"))
        .await
        .expect("its cases");
    tokio::fs::write(set_up.join(".yunta/tests/fixtures/none.yaml"), NO_SESSIONS)
        .await
        .expect("its fixture");
    tokio::fs::write(set_up.join(".yunta/tests/greets.yaml"), GREETS_CASE)
        .await
        .expect("its case");
    set_up
}
