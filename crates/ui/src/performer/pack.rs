//! See [`super`]. The work the packs ask for: the listing, an audit, a removal, a
//! new pack, and a pack fetched then installed or updated, each as its `yunta pack`
//! command does it, on the store the work names. A fetched pack's copy is held under
//! the fetch's ticket, so its install vendors the commit its audit read, never
//! fetched again, into the store it was fetched for.

use std::sync::Arc;

use yunta_api::{Error, FetchedPack, InstalledPack, Project, Remarks, Stop};
use yunta_core::step::{Arg, NextStep};
use yunta_core::{PackRef, PackScope};
use yunta_render::refusal::Refused;

use super::held::Found;
use super::Performer;
use crate::{
    Outcome, PackFetched, PackInstalled, PackOperation, PackOutcome, PackScaffolded, Ticket,
};

impl Performer {
    /// What `work`, under `ticket`, comes to, through the API, what it says said
    /// through `remarks`.
    pub(super) async fn pack_performed(
        &self,
        project: &Project,
        ticket: Ticket,
        work: PackOperation,
        remarks: &dyn Remarks,
        stop: &Stop,
    ) -> Result<Outcome, Error> {
        let workspace = &project.workspace;
        let outcome = match work {
            PackOperation::Fetch { source, scope } => {
                let fetched = workspace.packs(scope)?.fetch(&source, false, stop).await?;
                let installs_as = NextStep::PackAdd {
                    source: Arg::Given(source),
                    scope,
                };
                self.kept_fetched(ticket, fetched, installs_as)?
            }
            PackOperation::FetchUpdate {
                pack,
                reference,
                from,
                scope,
            } => {
                let packs = workspace.packs(scope)?;
                let fetched = packs
                    .fetch_update(&pack, reference.as_deref(), from.as_deref(), false, stop)
                    .await?;
                let installs_as = NextStep::PackUpdate {
                    pack,
                    reference: reference.map(Arg::Given),
                    from: from.map(Arg::Given),
                    scope,
                };
                self.kept_fetched(ticket, fetched, installs_as)?
            }
            PackOperation::Install { held, confirmed } => {
                let fetched = self.held().take_pack(held);
                let Some(fetched) = fetched else {
                    let said = yunta_render::screen::PACK_LET_GO.to_string();
                    return Ok(Outcome::Failed(said));
                };
                installed(project, fetched, confirmed, remarks, stop).await?
            }
            other => other_performed(project, other, remarks, stop).await?,
        };
        Ok(Outcome::Pack(outcome))
    }

    /// `fetched` kept under `ticket` for its install, and what a person confirms
    /// that install against, which `installs_as` does at a shell; stopped where the
    /// ticket was let go first.
    fn kept_fetched(
        &self,
        ticket: Ticket,
        fetched: FetchedPack,
        installs_as: NextStep,
    ) -> Result<PackOutcome, Error> {
        let seen = PackFetched {
            held: ticket,
            installs_as,
            pack: fetched.manifest.reference(),
            audit: fetched.audit(),
            waits_on_yes: fetched.waits_on_yes(),
            updating_to: fetched.updating_target(),
            checkout: fetched.checkout().to_path_buf(),
        };
        match self.held().keep(ticket, Found::Pack(Box::new(fetched))) {
            true => Ok(PackOutcome::Fetched(Arc::new(seen))),
            false => Err(Error::Stopped),
        }
    }
}

/// The pack `fetched` installed from its copy, with what it executes `confirmed`: an
/// update said as `yunta pack update` says it, and a pack new to its store as
/// `yunta pack add` does, its cases counted and what its workflows need read.
async fn installed(
    project: &Project,
    fetched: FetchedPack,
    confirmed: bool,
    remarks: &dyn Remarks,
    stop: &Stop,
) -> Result<PackOutcome, Error> {
    let fetched = match confirmed {
        true => fetched.confirmed(),
        false => fetched,
    };
    let updating_to = fetched.updating_target();
    let installed = fetched.install(remarks, stop).await?;
    if let Some(to) = updating_to {
        let (pack, origin) = (installed.pack, installed.origin);
        return Ok(PackOutcome::Updated { pack, to, origin });
    }
    let said = said_installed(project, installed, stop).await;
    Ok(PackOutcome::Installed(Arc::new(said)))
}

/// `installed`, a pack new to the store it was installed in, this project's or the user's,
/// as `yunta pack add` says it: where it was vendored, its cases counted, and what its
/// workflows need of the configuration of `project`, the one it was installed from, or what
/// stopped reading that.
pub(super) async fn said_installed(
    project: &Project,
    installed: InstalledPack,
    stop: &Stop,
) -> PackInstalled {
    let needs = installed
        .needs(project, stop)
        .await
        .map_err(|unread| unread.to_string());
    PackInstalled {
        at: project.workspace.shown(&installed.dir),
        cases: installed.shipped_cases(),
        needs,
        manifest: installed.manifest,
        origin: installed.origin,
    }
}

/// What the rest of the packs' work comes to: the listing, an audit, a removal and
/// a new pack, none of which holds anything.
async fn other_performed(
    project: &Project,
    work: PackOperation,
    remarks: &dyn Remarks,
    stop: &Stop,
) -> Result<PackOutcome, Error> {
    let packs = |scope: PackScope| project.workspace.packs(scope);
    let outcome = match work {
        PackOperation::List { scope } => {
            PackOutcome::Listed(Arc::new(packs(scope)?.list(stop).await?))
        }
        PackOperation::Audit { pack, scope } => {
            let audited = packs(scope)?.audit(&pack, remarks, stop).await?;
            let audited = Arc::new(audited);
            PackOutcome::Audited { pack, audited }
        }
        PackOperation::Remove { pack, scope } => {
            packs(scope)?.remove(&pack, remarks, stop).await?;
            PackOutcome::Removed { pack }
        }
        PackOperation::Scaffold { pack } => pack_scaffolded(project, &pack, remarks, stop).await?,
        PackOperation::Fetch { .. }
        | PackOperation::FetchUpdate { .. }
        | PackOperation::Install { .. } => return Err(Error::Stopped),
    };
    Ok(outcome)
}

/// The new pack `typed` names written and checked, as `yunta pack new` does: refused
/// where it names no pack or a directory stands there already. What stops its
/// check is said beside it, its files written whatever did.
async fn pack_scaffolded(
    project: &Project,
    typed: &str,
    remarks: &dyn Remarks,
    stop: &Stop,
) -> Result<PackOutcome, Error> {
    let pack: PackRef = typed.parse().map_err(Refused::InvalidId)?;
    let scaffolded = project.workspace.scaffold_pack(&pack).await?;
    let checked = scaffolded
        .check(remarks, stop)
        .await
        .map_err(|unchecked| unchecked.to_string());
    Ok(PackOutcome::Scaffolded(Arc::new(PackScaffolded {
        at: project.workspace.shown(&scaffolded.dir),
        pack,
        checked,
    })))
}
