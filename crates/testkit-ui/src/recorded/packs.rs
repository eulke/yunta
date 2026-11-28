//! See [`super`]. What the packs ask for, each where it reads something different: the
//! listing of this project's packs where none is installed and where one is, the user's
//! where none is, that one audited, a pack fetched to install into either store and the
//! installed one fetched to update; then, among the acts, the installed one removed and a
//! pack installed as the application installs it.

use std::sync::Arc;

use yunta_api::{Repository, Workspace};
use yunta_core::events::Channel;
use yunta_core::{PackRef, PackScope};
use yunta_ui::{
    Input, News, Operation, Outcome, PackOperation, PackOutcome, Performer, Request, State,
};

use super::followed::read_as;
use super::{performed, Recordings};
use crate::driving::carried_out;
use crate::home::Home;
use crate::sandbox::{now, workspace};

impl Recordings {
    /// The packs listed in each store where the listing reads differently, the one installed
    /// audited, a pack fetched for either store, and the installed one fetched to update.
    pub(super) async fn pack_readings(&mut self, home: &Home) {
        let (unworked, set_up) = (home.root(), home.set_up.as_path());
        let packed = home.packed.as_path();
        let project = PackScope::Project;
        for (dir, scope) in [
            (set_up, project),
            (packed, project),
            (set_up, PackScope::User),
        ] {
            let listing = Operation::Pack(PackOperation::List { scope });
            self.kept(performed(dir, unworked, listing).await);
        }
        let demo = "acme/demo".parse::<PackRef>().expect("a pack reference");
        let pack = demo.clone();
        let audit = Operation::Pack(PackOperation::Audit {
            pack,
            scope: project,
        });
        self.kept(performed(packed, unworked, audit).await);
        for scope in [project, PackScope::User] {
            let source = home.tools.to_string_lossy().to_string();
            let fetch = Operation::Pack(PackOperation::Fetch { source, scope });
            self.kept(performed(set_up, unworked, fetch).await);
        }
        let update = PackOperation::FetchUpdate {
            pack: demo,
            reference: String::new(),
            scope: project,
        };
        self.kept(performed(packed, unworked, Operation::Pack(update)).await);
    }

    /// The pack installed removed, and a pack installed: what installing it was asked as.
    pub(super) async fn pack_acts(&mut self, home: &Home) -> Operation {
        let demo = "acme/demo".parse::<PackRef>().expect("a pack reference");
        let scope = PackScope::Project;
        let removal = Operation::Pack(PackOperation::Remove { pack: demo, scope });
        self.kept(performed(&home.packed, home.root(), removal).await);
        let source = home.tools.to_string_lossy().to_string();
        let install = installed(workspace(&home.set_up, home.root()), source).await;
        let installing = install.0.clone();
        self.kept(install);
        installing
    }
}

/// The pack `source` names installed as the application installs it, by one
/// performer: fetched under a ticket of the application's own, then installed from
/// the copy held under it, its executors confirmed, under another.
async fn installed(workspace: Workspace, source: String) -> (Operation, Vec<News>, Outcome) {
    let (mut state, requests) = State::opened(now());
    let [Request::Perform(opening, _)] = requests.as_slice() else {
        panic!("the application asks where it stands as it opens");
    };
    let dir = workspace.dir.clone();
    let never_set_up = read_as(&workspace, Repository::NeverSetUp { dir });
    let requests = state.update(Input::Outcome(*opening, never_set_up));
    let [Request::Perform(fetching, _), Request::Perform(_, _), Request::Follow(_)] =
        requests.as_slice()
    else {
        panic!(
            "a repository never set up asks what setting it up finds and its pack fetched, \
             following its field: {requests:?}"
        );
    };
    let performer = Arc::new(Performer::new(workspace, Channel::Tty));
    let scope = PackScope::Project;
    let fetch = Operation::Pack(PackOperation::Fetch { source, scope });
    let held = match carried_out(&performer, *fetching, fetch).await.outcome {
        Outcome::Pack(PackOutcome::Fetched(fetched)) => fetched.held,
        other => panic!("the pack is not fetched: {other:?}"),
    };
    let install = Operation::Pack(PackOperation::Install {
        held,
        confirmed: true,
    });
    let installed = carried_out(&performer, *opening, install.clone()).await;
    (install, Vec::new(), installed.outcome)
}
