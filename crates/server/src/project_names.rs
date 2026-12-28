//! Which names are one project.
//!
//! A project goes by the name somebody registered it under, and two names that people gave to one
//! folder are two projects. The folder the daemon started in has one more, [`DEFAULT`], for a
//! request that names no project. A run keeps the name it started under, so the runs a screen
//! starts there and the ones of a command sent from inside it are of one project under two names:
//! whatever counts by project asks [`ProjectNames`]. The rejected alternative, moving what
//! `default` has to the registered name once there is one, takes runs away from who may read only
//! `default`.

use std::collections::BTreeMap;
use std::path::Path;

use yunta_domain::spend::Used;
use yunta_protocol::error::ProtocolError;
use yunta_store::backend::ControlStore;

/// What a request that names no project is for: the folder the daemon started in.
pub(crate) const DEFAULT: &str = "default";

/// The name a command sent from inside `folder`, a canonical path, goes by. `None` while nobody
/// registered the folder.
pub(crate) fn name_of_folder(
    store: &ControlStore,
    folder: &Path,
) -> Result<Option<String>, ProtocolError> {
    let known = store
        .list_projects()
        .map_err(yunta_engine::engine::store_error_to_protocol)?;
    let mut named = known.into_iter().filter(|(name, _)| name != DEFAULT);
    let its_own = named.find(|(_, root)| std::fs::canonicalize(root).is_ok_and(|it| it == folder));
    Ok(its_own.map(|(name, _)| name))
}

/// The names each project has at one moment.
pub(crate) struct ProjectNames {
    /// The registered name of the folder the daemon started in.
    own: Option<String>,
}

impl ProjectNames {
    pub(crate) fn read(store: &ControlStore, started_in: &Path) -> Result<Self, ProtocolError> {
        let own = name_of_folder(store, started_in)?;
        Ok(Self { own })
    }

    /// The one name that what `project` uses is counted under.
    pub(crate) fn counted_as<'a>(&'a self, project: &'a str) -> &'a str {
        match &self.own {
            Some(own) if project == DEFAULT => own,
            _ => project,
        }
    }

    /// Every name of `project`, the one it is counted under first. Something may be counted under
    /// the others too, from before somebody registered it.
    pub(crate) fn all_of<'a>(&'a self, project: &'a str) -> Vec<&'a str> {
        let counted_as = self.counted_as(project);
        let also = self.own.as_deref().filter(|own| *own == counted_as);
        [counted_as]
            .into_iter()
            .chain(also.map(|_| DEFAULT))
            .collect()
    }

    /// What each project used, by the name it is counted under, of what each name did.
    pub(crate) fn added_up(
        &self,
        by_name: impl IntoIterator<Item = (String, Used)>,
    ) -> BTreeMap<String, Used> {
        let mut by_project = BTreeMap::<String, Used>::new();
        for (name, used) in by_name {
            let all = by_project.entry(self.counted_as(&name).to_owned());
            let all = all.or_default();
            *all = all.plus(used);
        }
        by_project
    }
}
