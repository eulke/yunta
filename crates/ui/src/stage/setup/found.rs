//! See [`super`]. What setting a repository up found, and what follows from where its pack
//! goes: the store's default as fetching it went, the copy the write installs, the roles the
//! project proposes then, the command that does the same at a shell, and whether the write
//! installs the pack and into which store.

use std::sync::Arc;

use yunta_api::{Committer, ProjectDraft};
use yunta_core::step::NextStep;
use yunta_core::{PackRef, PackScope};

use crate::{InstallsThePack, SetupPackFetch, Ticket};

/// What setting the repository up found: the project as detected, who git commits a run's
/// work as there, the ticket the performer holds them under, and the pack the setup installs
/// once fetching it lands, with the copy of the project's own fetched later where the user's
/// packs hold it.
#[derive(Debug, Clone)]
pub(super) struct Found {
    pub(super) draft: ProjectDraft,
    /// The ticket the performer holds the project detected under.
    pub(super) held: Ticket,
    pub(super) committer: Committer,
    /// What reading the stores and fetching the pack came to; none while it is fetched.
    pub(super) pack: Option<Arc<SetupPackFetch>>,
    /// What fetching a copy of the project's own came to, where the user's packs hold the
    /// pack and this project was chosen; none before.
    pub(super) copy: Option<Arc<SetupPackFetch>>,
}

impl Found {
    /// Where the pack goes, `answered` where a person changed its row: this project where no
    /// store holds it, the user's packs where those hold it; none where its row offers no
    /// choice, the project's store holding it, or nothing fetched.
    pub(super) fn goes(&self, answered: Option<PackScope>) -> Option<PackScope> {
        let default = match self.pack.as_deref()? {
            SetupPackFetch::Fetched { .. } => PackScope::Project,
            SetupPackFetch::AmongTheUsers { .. } => PackScope::User,
            SetupPackFetch::Installed { .. } | SetupPackFetch::OutOfReach { .. } => return None,
        };
        Some(answered.unwrap_or(default))
    }

    /// The copy the write installs where the pack goes as `goes` says: the one fetched as the
    /// setup opened, for either store; the project's own fetched since, where the user's
    /// packs hold it and this project was chosen; none where nothing is installed.
    pub(super) fn fetched(&self, goes: Option<PackScope>) -> Option<&SetupPackFetch> {
        let copy = match (self.pack.as_deref()?, goes?) {
            (SetupPackFetch::AmongTheUsers { .. }, PackScope::Project) => self.copy.as_deref()?,
            (SetupPackFetch::AmongTheUsers { .. }, PackScope::User) => return None,
            (pack, _) => pack,
        };
        matches!(copy, SetupPackFetch::Fetched { .. }).then_some(copy)
    }

    /// The project as the setup proposes it where the pack goes as `goes` says: proposing the
    /// roles of the copy its write installs, where it installs one; as detected otherwise,
    /// which reads the user's copy where those hold it.
    pub(super) fn proposing(&self, goes: Option<PackScope>) -> ProjectDraft {
        let mut draft = self.draft.clone();
        if let Some(SetupPackFetch::Fetched { proposed, .. }) = self.fetched(goes) {
            draft.proposed = proposed.clone();
        }
        draft
    }

    /// The command that fetches and installs the copy the write installs into the store
    /// `scope` names, as at a shell: `yunta pack add` from the source it was fetched from,
    /// with `--global` for the user's; none where no copy is installed there.
    pub(super) fn installs_as(&self, scope: PackScope) -> Option<NextStep> {
        let Some(SetupPackFetch::Fetched {
            installs_as: NextStep::PackAdd { source, .. },
            ..
        }) = self.fetched(Some(scope))
        else {
            return None;
        };
        let source = source.clone();
        Some(NextStep::PackAdd { source, scope })
    }

    /// Whether the setup's pack ended out of reach (either initially or when promoting/fetching
    /// for `this project`), returning the pack reference and verbatim failure details.
    pub(super) fn out_of_reach(&self, goes: Option<PackScope>) -> Option<(&PackRef, &str)> {
        match (self.pack.as_deref()?, goes) {
            (SetupPackFetch::OutOfReach { pack, why }, _) => Some((pack, why.as_str())),
            (SetupPackFetch::AmongTheUsers { .. }, Some(PackScope::Project)) => {
                match self.copy.as_deref()? {
                    SetupPackFetch::OutOfReach { pack, why } => Some((pack, why.as_str())),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Whether the write installs the pack where it goes as `goes` says, and into which store:
    /// where a copy was fetched to install, or is to be fetched, this project chosen where the
    /// user's packs hold it.
    pub(super) fn installs(&self, goes: Option<PackScope>) -> InstallsThePack {
        let to_fetch = matches!(
            (self.pack.as_deref(), self.copy.as_deref()),
            (Some(SetupPackFetch::AmongTheUsers { .. }), None)
        );
        match (self.fetched(goes), goes) {
            (Some(_), Some(scope)) => InstallsThePack::Into(scope),
            (None, Some(PackScope::Project)) if to_fetch => {
                InstallsThePack::Into(PackScope::Project)
            }
            (Some(_) | None, _) => InstallsThePack::No,
        }
    }
}
