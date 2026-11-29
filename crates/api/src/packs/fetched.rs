//! See [`super`]. A pack cloned and read, not yet vendored: its audit, what a
//! person confirms, and its install from that very copy, into the store it was
//! fetched for, which never fetches again. What it is installed as, a pack new
//! to the store or an update, is `Installing`.

use std::path::Path;

use yunta_core::refusal::{PackRefusal, PackVerb};
use yunta_core::{PackAudit, PackLock, PackLockEntry, PackManifest, PackRef, PackScope, PackStore};
use yunta_engine::PackTree;

use super::policy::PackPolicy;
use super::source::Cloned;
use super::{failed, held, refuse_vendored, refused, vendor, vendor_and_lock, InstalledPack};
use crate::{Error, Remarks, Stop, Workspace};

/// A pack cloned and read, not yet vendored: what a person reads before it
/// is installed.
///
/// Not an installed pack: nothing of it is in its store until
/// [`FetchedPack::install`].
pub struct FetchedPack {
    workspace: Workspace,
    /// The store it is installed into.
    store: PackStore,
    cloned: Cloned,
    pub manifest: PackManifest,
    policy: PackPolicy,
    confirmed: bool,
    installing: Installing,
}

/// What a fetched pack is installed as.
pub(super) enum Installing {
    /// A pack new to the store, from `source` as the lock records it (its
    /// repository, and the directory there where one is named), at
    /// `reference` when one was asked for, else on the branch its clone lands
    /// on.
    Added {
        source: String,
        reference: Option<String>,
    },
    /// An installed pack moved to `reference`, from the `source` its lock
    /// entry records.
    Updated { source: String, reference: String },
}

impl Installing {
    /// What the install is asked to do, as a refusal names it.
    fn verb(&self) -> PackVerb {
        match self {
            Installing::Added { .. } => PackVerb::Install,
            Installing::Updated { .. } => PackVerb::Update,
        }
    }

    /// Refused when `store`, as `lock` read with its packs held and the trees
    /// vendored in it have it now, no longer admits this install: an add of a
    /// pack vendored since, or an update of one no longer locked.
    fn still_admitted(
        &self,
        pack: &PackRef,
        lock: &PackLock,
        store: &PackStore,
    ) -> Result<(), Error> {
        match self {
            Installing::Added { .. } => refuse_vendored(store, pack),
            Installing::Updated { .. } if lock.packs.contains_key(pack) => Ok(()),
            Installing::Updated { .. } => Err(refused(PackRefusal::NotInstalled {
                pack: pack.clone(),
                scope: store.scope(),
                found_in: None,
            })),
        }
    }
}

impl FetchedPack {
    /// The pack `cloned`, its manifest read, judged under `policy` with what it
    /// executes `confirmed` ahead or not, to be installed as `installing` says,
    /// into `store`, by `workspace`.
    pub(super) fn new(
        workspace: Workspace,
        store: PackStore,
        cloned: Cloned,
        manifest: PackManifest,
        policy: PackPolicy,
        confirmed: bool,
        installing: Installing,
    ) -> Self {
        FetchedPack {
            workspace,
            store,
            cloned,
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

    /// The ref an update moves the pack to; none for a pack new to the
    /// store.
    pub fn updating_to(&self) -> Option<&str> {
        match &self.installing {
            Installing::Updated { reference, .. } => Some(reference),
            Installing::Added { .. } => None,
        }
    }

    /// Where the copy its audit reads stands, the pack's own directory in its
    /// repository's clone: what it installs from, gone once it is installed or
    /// let go.
    pub fn checkout(&self) -> &Path {
        self.cloned.tree().root()
    }

    /// The pack's tree in its clone, walked as it was fetched and found to
    /// hold no symbolic link: what its audit, the roles a setup proposes from
    /// it and its install read, and nothing outside it.
    pub(crate) fn tree(&self) -> &PackTree {
        self.cloned.tree()
    }

    /// The pack's audit, read, never run: the inventory a person confirms
    /// against.
    pub fn audit(&self) -> PackAudit {
        yunta_engine::audit_pack(self.cloned.tree(), self.manifest.clone())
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
        let supervision = self.workspace.supervision(stop);
        let clone = self.cloned.root();
        let commit = vendor::head_commit(clone, supervision)
            .await
            .map_err(failed)?;
        let (source, reference) = match &self.installing {
            Installing::Added {
                source,
                reference: Some(reference),
            } => (source.clone(), reference.clone()),
            Installing::Added {
                source,
                reference: None,
            } => {
                let branch = vendor::current_branch(clone, supervision).await;
                (source.clone(), branch.map_err(failed)?)
            }
            Installing::Updated { source, reference } => (source.clone(), reference.clone()),
        };
        let store = &self.store;
        // Held from the read of the lock to its write, so an entry another
        // pack command writes meanwhile is read, never written over. Read
        // before anything is written: a lock that cannot be read stops the
        // install before it starts.
        let _held = held(store, &self.workspace, stop).await?;
        let lock = vendor::load_lock(store).map_err(failed)?;
        let pack = self.manifest.reference();
        // The fetch judged the store before its packs were held; another pack
        // command may have installed or removed this pack since.
        self.installing.still_admitted(&pack, &lock, store)?;
        let entry = |content_hash| PackLockEntry {
            publisher: pack.publisher().clone(),
            name: pack.name().clone(),
            source,
            r#ref: reference.clone(),
            commit: commit.clone(),
            content_hash,
        };
        let from = self.cloned.tree();
        let at = vendor_and_lock(store, from, &pack, lock, entry, remarks).map_err(failed)?;
        Ok(InstalledPack {
            workspace: self.workspace,
            pack,
            manifest: self.manifest,
            commit,
            reference,
            dir: at,
        })
    }
}
