//! See [`super`]. What the packs ask for, each where it reads something different: the
//! listing of this project's packs where none is installed and where one is, the user's
//! where none is and where some are, the project's installed one audited and fetched to
//! update and the user's alike, a pack fetched to install into either store, the user's
//! where the walk's place reads the user's packs; then, among the
//! acts, the installed ones removed and a pack installed as the application installs it.
//!
//! The user's packs that hold some are read where the walk's place reads them: in the
//! repository with a pack installed, which holds a copy of its own of one, for the walk of a
//! repository set up; in the repository never set up for its walk; outside any repository for
//! the signpost's walk, where each of them comes to what it asked: nothing the user's packs
//! offer there is refused.

use std::path::Path;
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
use crate::walk::OpenedIn;

/// The ref the user's `acme/demo` is fetched at to update it to: the branch its repository's
/// one commit stands on, which an update reaches as a person would name it.
const UPDATED_TO: &str = "main";

impl Recordings {
    /// The packs listed in each store where the listing reads differently, the one installed
    /// audited, a pack fetched for either store, and the installed one fetched to update; the
    /// user's alike, where they hold packs.
    pub(super) async fn pack_readings(&mut self, home: &Home) {
        let (unworked, set_up) = (home.root(), home.set_up.as_path());
        let packed = home.packed.as_path();
        let project = PackScope::Project;
        for (dir, scope) in [
            (set_up, project),
            (packed, project),
            (set_up, PackScope::User),
        ] {
            self.kept(
                performed(
                    dir,
                    unworked,
                    Operation::Pack(PackOperation::List { scope }),
                )
                .await,
            );
        }
        let demo = "acme/demo".parse::<PackRef>().expect("a pack reference");
        let audit = Operation::Pack(PackOperation::Audit {
            pack: demo.clone(),
            scope: project,
        });
        self.kept(performed(packed, unworked, audit).await);
        let source = home.tools.to_string_lossy().to_string();
        let fetch = |scope| {
            Operation::Pack(PackOperation::Fetch {
                source: source.clone(),
                scope,
            })
        };
        self.kept(performed(set_up, unworked, fetch(project)).await);
        let read_in = self.users_packs_read_in(home);
        let into_the_users = performed(read_in, unworked, fetch(PackScope::User)).await;
        self.kept_unrefused(into_the_users);
        let update = PackOperation::FetchUpdate {
            pack: demo.clone(),
            reference: None,
            from: None,
            scope: project,
        };
        self.kept(performed(packed, unworked, Operation::Pack(update)).await);
        self.user_pack_readings(home, demo).await;
    }

    async fn user_pack_readings(&mut self, home: &Home, demo: PackRef) {
        let user = PackScope::User;
        for work in [
            PackOperation::List { scope: user },
            PackOperation::Audit {
                pack: demo.clone(),
                scope: user,
            },
            PackOperation::FetchUpdate {
                pack: demo,
                reference: Some(UPDATED_TO.to_string()),
                from: None,
                scope: user,
            },
        ] {
            let read_in = self.users_packs_read_in(home);
            let done = performed(read_in, &home.users_packs, Operation::Pack(work)).await;
            self.kept_unrefused(done);
        }
    }

    /// Where the walk's place reads the user's packs that hold some: in the repository with a
    /// pack installed, in the repository never set up, or outside any repository.
    fn users_packs_read_in<'h>(&self, home: &'h Home) -> &'h Path {
        match self.opened_in {
            OpenedIn::SetUp => &home.packed,
            OpenedIn::NeverSetUp => &home.never_set_up,
            OpenedIn::Outside => &home.outside,
        }
    }

    /// What `done` came to, kept; where the walk outside any repository asked it there, held
    /// to have done what it asked, as everything the user's packs offer there must.
    fn kept_unrefused(&mut self, done: (Operation, Vec<News>, Outcome)) {
        let refused = matches!(done.2, Outcome::Refused(_) | Outcome::Failed(_));
        assert!(
            self.opened_in != OpenedIn::Outside || !refused,
            "{:?}, offered by the user's packs outside any repository, came to {:?}",
            done.0,
            done.2
        );
        self.kept(done);
    }

    /// The pack installed removed, the user's alike, and a pack installed: what installing it
    /// was asked as.
    pub(super) async fn pack_acts(&mut self, home: &Home) -> Operation {
        let demo = "acme/demo".parse::<PackRef>().expect("a pack reference");
        let scope = PackScope::Project;
        let pack = demo.clone();
        let removal = Operation::Pack(PackOperation::Remove { pack, scope });
        self.kept(performed(&home.packed, home.root(), removal).await);
        let scope = PackScope::User;
        let removal = Operation::Pack(PackOperation::Remove { pack: demo, scope });
        let read_in = self.users_packs_read_in(home);
        let removed = performed(read_in, &home.users_packs, removal).await;
        self.kept_unrefused(removed);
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
