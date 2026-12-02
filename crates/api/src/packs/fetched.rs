//! See [`super`]. A pack materialized and read, not yet vendored: its audit,
//! what a person confirms, and its install from that very copy, into the store
//! it was fetched for, which never fetches again. What it is installed as, a
//! pack new to the store or an update, is `Installing`.

use std::path::Path;

use yunta_core::refusal::{PackRefusal, PackVerb};
use yunta_core::{
    PackAudit, PackLock, PackLockEntry, PackManifest, PackOrigin, PackRef, PackScope, PackStore,
};
use yunta_engine::PackTree;

use super::policy::PackPolicy;
use super::transport::Materialized;
use super::{failed, held, refuse_vendored, refused, vendor, vendor_and_lock, InstalledPack};
use crate::{Error, Remarks, Stop, Workspace};

/// A pack materialized and read, not yet vendored: what a person reads before
/// it is installed.
///
/// Not an installed pack: nothing of it is in its store until
/// [`FetchedPack::install`].
pub struct FetchedPack {
    workspace: Workspace,
    /// The store it is installed into.
    store: PackStore,
    materialized: Materialized,
    pub manifest: PackManifest,
    policy: PackPolicy,
    confirmed: bool,
    installing: Installing,
}

/// What a fetched pack is installed as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Installing {
    /// A pack new to the store.
    Added,
    /// An installed pack updated in place.
    Updated,
}

impl Installing {
    /// What the install is asked to do, as a refusal names it.
    fn verb(self) -> PackVerb {
        match self {
            Installing::Added => PackVerb::Install,
            Installing::Updated => PackVerb::Update,
        }
    }

    /// Refused when `store`, as `lock` read with its packs held and the trees
    /// vendored in it have it now, no longer admits this install: an add of a
    /// pack vendored since, or an update of one no longer locked.
    fn still_admitted(
        self,
        pack: &PackRef,
        lock: &PackLock,
        store: &PackStore,
    ) -> Result<(), Error> {
        match self {
            Installing::Added => refuse_vendored(store, pack),
            Installing::Updated if lock.packs.contains_key(pack) => Ok(()),
            Installing::Updated => Err(refused(PackRefusal::NotInstalled {
                pack: pack.clone(),
                scope: store.scope(),
                found_in: None,
            })),
        }
    }
}

impl FetchedPack {
    /// The pack `materialized`, its manifest read, judged under `policy` with
    /// what it executes `confirmed` ahead or not, to be installed as
    /// `installing` says, into `store`, by `workspace`.
    pub(super) fn new(
        workspace: Workspace,
        store: PackStore,
        materialized: Materialized,
        manifest: PackManifest,
        policy: PackPolicy,
        confirmed: bool,
        installing: Installing,
    ) -> Self {
        FetchedPack {
            workspace,
            store,
            materialized,
            manifest,
            policy,
            confirmed,
            installing,
        }
    }

    /// This fetch with what it executes confirmed by a person who read its
    /// audit: what `--yes` gives ahead on the command line.
    pub fn confirmed(mut self) -> Self {
        self.confirmed = true;
        self
    }

    /// This fetch installed into the store `scope` names instead, where a
    /// person chose it after it was fetched for another: judged as a fetch for
    /// that store is, refused where the store vendors it already, its
    /// publisher is not allowed there or its executors are denied, so it
    /// installs what `yunta pack add` with that store would. A fetch for that
    /// store already is this one.
    pub fn installing_into(self, scope: PackScope) -> Result<Self, Error> {
        if self.store.scope() == scope {
            return Ok(self);
        }
        let store = self.workspace.packs(scope)?.store;
        let pack = self.manifest.reference();
        refuse_vendored(&store, &pack)?;
        let policy = PackPolicy::of(&self.workspace, scope)?;
        policy.admit_publisher(pack.publisher())?;
        policy.refuse_denied(&self.manifest, self.installing.verb())?;
        Ok(FetchedPack {
            store,
            policy,
            ..self
        })
    }

    /// The workspace that installs the pack: the repository whose catalog reads
    /// it once it is in its store.
    pub(crate) fn installs_into(&self) -> &Workspace {
        &self.workspace
    }

    /// The store the pack is installed into.
    pub(crate) fn store(&self) -> &PackStore {
        &self.store
    }

    /// Verified provenance of this fetched pack.
    pub fn origin(&self) -> &PackOrigin {
        self.materialized.origin()
    }

    /// The git ref an update moves the pack to; `None` for new installs or
    /// non-git `--from` updates.
    pub fn updating_to(&self) -> Option<&str> {
        match self.installing {
            Installing::Updated => self.materialized.origin().reference(),
            Installing::Added => None,
        }
    }

    /// The target description (git ref or canonical source specifier) an update
    /// moves the pack to; `None` for new installs.
    pub fn updating_target(&self) -> Option<String> {
        match self.installing {
            Installing::Added => None,
            Installing::Updated => Some(
                self.materialized
                    .origin()
                    .reference()
                    .map(str::to_string)
                    .unwrap_or_else(|| self.materialized.origin().source_spec()),
            ),
        }
    }

    /// Where the copy its audit reads stands, the pack's own directory in its
    /// materialized tree: what it installs from, gone once it is installed or
    /// let go.
    pub fn checkout(&self) -> &Path {
        self.materialized.tree().root()
    }

    /// The pack's tree, walked as it was fetched and found to hold no symbolic
    /// link, hardlink, special file, or limit violation: what its audit, the
    /// roles a setup proposes from it and its install read, and nothing outside
    /// it.
    pub(crate) fn tree(&self) -> &PackTree {
        self.materialized.tree()
    }

    /// The pack's audit, read, never run: the inventory a person confirms
    /// against.
    pub fn audit(&self) -> PackAudit {
        yunta_engine::audit_pack(self.materialized.tree(), self.manifest.clone())
    }

    /// Whether the executors the pack declares wait on a person's
    /// confirmation, which was not given ahead.
    pub fn waits_on_yes(&self) -> bool {
        self.policy.waits_on_yes(&self.manifest, self.confirmed)
    }

    /// Installs the pack: refused when the executors it declares wait on a
    /// confirmation not given, or when, with the packs held, another pack
    /// command has vendored it since an add was fetched or removed it since
    /// an update was; then, with the packs still held, vendored through a
    /// staging directory beside its place and recorded in the lock, read
    /// again and written atomically. A failure leaves the installed tree and
    /// the lock as they were. A replaced tree that stays on disk is said
    /// through `remarks`.
    pub async fn install(self, remarks: &dyn Remarks, stop: &Stop) -> Result<InstalledPack, Error> {
        self.policy
            .admit_executors(&self.manifest, self.confirmed, self.installing.verb())?;
        let store = &self.store;
        let _held = held(store, &self.workspace, stop).await?;
        let lock = vendor::load_lock(store).map_err(failed)?;
        let pack = self.manifest.reference();
        self.installing.still_admitted(&pack, &lock, store)?;
        let origin = self.materialized.origin().clone();
        let entry = |content_hash| PackLockEntry {
            publisher: pack.publisher().clone(),
            name: pack.name().clone(),
            origin: origin.clone(),
            content_hash,
        };
        let tree = self.materialized.tree();
        let (at, content_hash) =
            vendor_and_lock(store, tree, &pack, lock, entry, remarks).map_err(failed)?;
        Ok(InstalledPack {
            workspace: self.workspace,
            pack,
            manifest: self.manifest,
            origin,
            content_hash,
            scope: self.store.scope(),
            dir: at,
        })
    }
}
