//! See [`crate`]. The packs of a store: vendored under its `packs/` and
//! recorded in its `yunta.lock`, fetched and installed, updated, removed,
//! listed and audited. A store is this project's, `.yunta` in the repository a
//! workspace works in, or the user's, the state root, whose packs every project
//! reads after its own ([`PackScope`]); each command acts on the one it is
//! handed, and asks the [`PackStore`] for every path.
//!
//! A pack is installed in the order that keeps a person in charge: the
//! policy the config sets (`permissions.packs`: a publisher allow-list, and
//! `executors: allow|prompt|deny`) refuses first, then the audit is read for
//! a person, then their confirmation, then the pack is vendored through a
//! staging directory and recorded in the lock, written atomically. Nothing
//! of the pack runs here, and a failure at any step leaves the store as it was.

mod fetched;
mod held;
mod installed;
mod mirrors;
mod needs;
mod policy;
mod scaffold;
mod source;
mod transport;
mod vendor;

use std::path::{Path, PathBuf};

use yunta_core::refusal::{NonGitOrigin, PackRefusal, PackVerb};
use yunta_core::{PackLockEntry, PackManifest, PackOrigin, PackRef, PackScope, PackStore};
use yunta_render::page::pack::{Listed, VendoredPack};
use yunta_render::refusal::Refused;

use crate::project::ProjectError;
use crate::{Error, Failure, Remarks, Stop, Workspace};
pub use fetched::FetchedPack;
use fetched::Installing;
use held::held;
use installed::{vendor_and_lock, vendored_tree};
pub use installed::{AuditedPack, InstalledPack};
use policy::PackPolicy;
use source::PackSource;
use transport::{copy_local_directory, Materialized};
use vendor::{PackError, Swap};

pub use scaffold::ScaffoldedPack;

impl Workspace {
    /// The packs of the store `scope` names: this project's, in the repository
    /// this workspace works in, or the user's, under the state root its
    /// environment names, which fails when it names none.
    pub fn packs(&self, scope: PackScope) -> Result<Packs<'_>, Error> {
        let store = match scope {
            PackScope::Project => PackStore::of_project(&self.dir),
            PackScope::User => PackStore::of_user(&self.env)
                .ok_or_else(|| Error::Failed(Failure::new(ProjectError::NoStateRoot)))?,
        };
        Ok(Packs {
            workspace: self,
            store,
        })
    }
}

/// The packs of one store: what it has vendored, and what can be installed
/// into it, updated or removed from it.
pub struct Packs<'w> {
    workspace: &'w Workspace,
    store: PackStore,
}

impl<'w> Packs<'w> {
    /// Fetches the pack `source` names (`<source>[//<directory>][@<ref>]`)
    /// through the matching transport (`Git`, `Archive`, or `Directory`) after
    /// applying machine-only `packs.mirrors`, validates its tree and manifest,
    /// checks store presence and policy, and returns a [`FetchedPack`].
    pub async fn fetch(
        &self,
        source: &str,
        confirmed: bool,
        stop: &Stop,
    ) -> Result<FetchedPack, Error> {
        let (parsed, reference) = PackSource::named_at(
            source,
            &self.workspace.dir,
            self.workspace.env.home.as_deref(),
        )?;
        let reference = reference.map(str::to_string);
        let resolved = parsed.resolve(
            reference.as_deref(),
            &self.workspace.dir,
            &self.workspace.env,
        )?;
        self.fetch_resolved(resolved, false, confirmed, stop).await
    }

    /// Fetches `source` with a known release tag cloned at depth one.
    pub(crate) async fn fetch_tagged(
        &self,
        source: &str,
        stop: &Stop,
    ) -> Result<FetchedPack, Error> {
        let (parsed, reference) = PackSource::named_at(
            source,
            &self.workspace.dir,
            self.workspace.env.home.as_deref(),
        )?;
        let reference = reference.map(str::to_string);
        let resolved = parsed.resolve(
            reference.as_deref(),
            &self.workspace.dir,
            &self.workspace.env,
        )?;
        self.fetch_resolved(resolved, true, false, stop).await
    }

    /// Promotes an already-installed user pack directory into this store
    /// locally without any network call, reusing verified lock provenance when
    /// its content hash still matches.
    pub(crate) async fn promote_local_user_pack(
        &self,
        pack: &PackRef,
        user_store: &PackStore,
    ) -> Result<FetchedPack, Error> {
        let user_pack_dir = user_store.pack_dir(pack);
        let named = pack.to_string();
        let origin = verified_user_origin(user_store, pack, &user_pack_dir);
        let dir_for_task = user_pack_dir.clone();
        let (temp, tree) =
            transport::join_blocking(move || copy_local_directory(&dir_for_task, &named)).await?;
        let materialized = Materialized::new(temp, tree, origin);
        let manifest = vendor::read_manifest(materialized.tree().root()).map_err(failed)?;
        if manifest.reference() != *pack {
            return Err(refused(PackRefusal::AnotherPack {
                pack: pack.clone(),
                reference: "local".to_string(),
                cloned_from: user_pack_dir.display().to_string(),
                is: manifest.reference(),
            }));
        }
        self.admit_install(materialized, manifest, false)
    }

    async fn fetch_resolved(
        &self,
        resolved: source::ResolvedSource,
        tagged: bool,
        confirmed: bool,
        stop: &Stop,
    ) -> Result<FetchedPack, Error> {
        let supervision = self.workspace.supervision(stop);
        let materialized =
            transport::materialize(resolved, tagged, &self.workspace.dir, supervision, stop)
                .await?;
        let manifest = vendor::read_manifest(materialized.tree().root()).map_err(failed)?;
        self.admit_install(materialized, manifest, confirmed)
    }

    fn admit_install(
        &self,
        materialized: Materialized,
        manifest: PackManifest,
        confirmed: bool,
    ) -> Result<FetchedPack, Error> {
        let pack = manifest.reference();
        refuse_vendored(&self.store, &pack)?;
        policy::admit_schema(&manifest)?;
        let policy = PackPolicy::of(self.workspace, self.store.scope())?;
        policy.admit_publisher(&manifest.publisher)?;
        policy.refuse_denied(&manifest, PackVerb::Install)?;
        Ok(self.fetched(materialized, manifest, policy, confirmed, Installing::Added))
    }

    /// Fetches an update for installed `pack`, using an optional target
    /// `reference` and/or `--from <source>` replacement across `Git`,
    /// `Archive`, `Directory`, and relocated mirrors.
    pub async fn fetch_update(
        &self,
        pack: &PackRef,
        reference: Option<&str>,
        from: Option<&str>,
        confirmed: bool,
        stop: &Stop,
    ) -> Result<FetchedPack, Error> {
        let lock = vendor::load_lock(&self.store).map_err(failed)?;
        let Some(entry) = lock.packs.get(pack).cloned() else {
            return Err(refused(PackRefusal::NotInstalled {
                pack: pack.clone(),
                scope: self.store.scope(),
                found_in: found_elsewhere(self.workspace, &self.store, pack),
            }));
        };
        let (resolved, label) = self.resolve_update_source(pack, &entry, reference, from)?;
        let source_label = resolved.named.clone();
        let supervision = self.workspace.supervision(stop);
        let materialized =
            transport::materialize(resolved, false, &self.workspace.dir, supervision, stop).await?;
        let manifest = vendor::read_manifest(materialized.tree().root()).map_err(failed)?;
        if manifest.reference() != *pack {
            return Err(refused(PackRefusal::AnotherPack {
                pack: pack.clone(),
                reference: label,
                cloned_from: source_label,
                is: manifest.reference(),
            }));
        }
        policy::admit_schema(&manifest)?;
        let policy = PackPolicy::of(self.workspace, self.store.scope())?;
        policy.admit_publisher(pack.publisher())?;
        policy.refuse_denied(&manifest, PackVerb::Update)?;
        Ok(self.fetched(
            materialized,
            manifest,
            policy,
            confirmed,
            Installing::Updated,
        ))
    }

    fn resolve_update_source(
        &self,
        pack: &PackRef,
        entry: &PackLockEntry,
        reference: Option<&str>,
        from: Option<&str>,
    ) -> Result<(source::ResolvedSource, String), Error> {
        if let Some(raw_from) = from {
            let (parsed, from_ref) = PackSource::named_at(
                raw_from,
                &self.workspace.dir,
                self.workspace.env.home.as_deref(),
            )?;
            let from_ref = from_ref.map(str::to_string);
            let effective = merge_update_refs(pack, &parsed, reference, from_ref.as_deref())?;
            let label = effective.clone().unwrap_or_else(|| raw_from.to_string());
            let resolved = parsed.resolve(
                effective.as_deref(),
                &self.workspace.dir,
                &self.workspace.env,
            )?;
            return Ok((resolved, label));
        }
        let (source, directory) = match &entry.origin {
            PackOrigin::Git {
                source, directory, ..
            } => (source, directory.as_deref()),
            PackOrigin::Archive { .. } => {
                return Err(refused(PackRefusal::UpdateNeedsSource {
                    pack: pack.clone(),
                    origin: NonGitOrigin::Archive,
                }))
            }
            PackOrigin::Directory { .. } => {
                return Err(refused(PackRefusal::UpdateNeedsSource {
                    pack: pack.clone(),
                    origin: NonGitOrigin::Directory,
                }))
            }
        };
        let Some(ref_str) = reference else {
            return Err(refused(PackRefusal::UpdateRequiresRef {
                pack: pack.clone(),
            }));
        };
        let parsed = PackSource::from_lock_at(
            source,
            directory,
            Some(&self.workspace.dir),
            self.workspace.env.home.as_deref(),
        )?;
        let ref_checked = parsed.reference(ref_str)?.to_string();
        let resolved =
            parsed.resolve(Some(&ref_checked), &self.workspace.dir, &self.workspace.env)?;
        Ok((resolved, ref_checked))
    }

    /// Removes the installed `pack`: its lock entry first, then its tree,
    /// moved aside and deleted only once the lock without it is written, so
    /// a failed write puts it back.
    pub async fn remove(
        &self,
        pack: &PackRef,
        remarks: &dyn Remarks,
        stop: &Stop,
    ) -> Result<(), Error> {
        let store = &self.store;
        let _held = held(store, self.workspace, stop).await?;
        let mut lock = vendor::load_lock(store).map_err(failed)?;
        if lock.packs.remove(pack).is_none() {
            return Err(refused(PackRefusal::NothingToRemove {
                pack: pack.clone(),
                scope: store.scope(),
                found_in: found_elsewhere(self.workspace, store, pack),
            }));
        }
        let aside = Swap::aside(&store.pack_dir(pack)).map_err(failed)?;
        if let Err(cause) = vendor::save_lock(store, &lock) {
            let undone = aside.map_or(Ok(()), Swap::undo);
            return Err(failed(vendor::with_cleanup(cause, undone)));
        }
        if let Some(swap) = aside {
            swap.commit(remarks);
        }
        Ok(())
    }

    /// The packs the lock holds, each as its vendored tree stands against
    /// the content the lock recorded, hashed again rather than trusted.
    pub async fn list(&self, stop: &Stop) -> Result<Listed, Error> {
        let store = &self.store;
        let (scope, lock) = (store.scope(), vendor::load_lock(store).map_err(failed)?);
        if lock.packs.is_empty() {
            let looked_in = self.workspace.shown(&store.packs_dir());
            return Ok(Listed::Empty { scope, looked_in });
        }
        let shadowing = self.shadowing(stop).await?;
        let packs = lock
            .packs
            .iter()
            .map(|(pack, entry)| VendoredPack {
                pack: pack.clone(),
                locked: entry.clone(),
                tree: vendored_tree(&store.pack_dir(pack), entry),
                shadowed: shadowing
                    .as_ref()
                    .is_some_and(|project| yunta_engine::store_holds(project, pack)),
            })
            .collect();
        let lock = self.workspace.shown(&store.lock_file());
        Ok(Listed::Locked { scope, packs, lock })
    }

    /// The installed `pack`'s audit, read, never run.
    pub async fn audit(
        &self,
        pack: &PackRef,
        remarks: &dyn Remarks,
        stop: &Stop,
    ) -> Result<AuditedPack, Error> {
        let pack_dir = self.store.pack_dir(pack);
        if !pack_dir.is_dir() {
            return Err(refused(PackRefusal::NotVendored {
                pack: pack.clone(),
                root: self.store.packs_dir(),
                scope: self.store.scope(),
                found_in: found_elsewhere(self.workspace, &self.store, pack),
            }));
        }
        let tree = vendor::walked(&pack_dir).map_err(failed)?;
        let manifest = vendor::read_manifest(&pack_dir).map_err(failed)?;
        let audit = yunta_engine::audit_pack(&tree, manifest);
        let cases = self.workspace.cases_run(&pack_dir, remarks, stop).await;
        Ok(AuditedPack { audit, cases })
    }

    async fn shadowing(&self, stop: &Stop) -> Result<Option<PackStore>, Error> {
        if self.store.scope() == PackScope::Project {
            return Ok(None);
        }
        let project = PackStore::of_project(&self.workspace.dir);
        if project.packs_dir() == self.store.packs_dir() {
            return Ok(None);
        }
        let in_a_repository = crate::field::git_common_dir(self.workspace, stop).await?;
        Ok(in_a_repository.map(|_| project))
    }

    /// Whether this store vendors `pack` already, read here with nothing fetched.
    pub fn vendors(&self, pack: &PackRef) -> bool {
        vendored(&self.store, pack).is_some()
    }

    fn fetched(
        &self,
        materialized: Materialized,
        manifest: PackManifest,
        policy: PackPolicy,
        confirmed: bool,
        installing: Installing,
    ) -> FetchedPack {
        let (workspace, store) = (self.workspace.clone(), self.store.clone());
        FetchedPack::new(
            workspace,
            store,
            materialized,
            manifest,
            policy,
            confirmed,
            installing,
        )
    }
}

fn merge_update_refs(
    pack: &PackRef,
    parsed: &PackSource,
    reference: Option<&str>,
    from_ref: Option<&str>,
) -> Result<Option<String>, Error> {
    if let Some(r) = reference {
        parsed.reference(r)?;
    }
    match (reference, from_ref) {
        (Some(r1), Some(r2)) if r1 != r2 => Err(refused(PackRefusal::ConflictingUpdateRef {
            pack: pack.clone(),
            reference: r1.to_string(),
            from_reference: r2.to_string(),
        })),
        (Some(r), _) => Ok(Some(r.to_string())),
        (None, Some(r)) => Ok(Some(r.to_string())),
        (None, None) => Ok(None),
    }
}

fn verified_user_origin(
    user_store: &PackStore,
    pack: &PackRef,
    user_pack_dir: &Path,
) -> PackOrigin {
    if let Ok(lock) = vendor::load_lock(user_store) {
        if let Some(entry) = lock.packs.get(pack) {
            if vendor::hash_tree(user_pack_dir).ok() == Some(entry.content_hash.clone()) {
                return entry.origin.clone();
            }
        }
    }
    PackOrigin::Directory {
        path: user_pack_dir.to_path_buf(),
    }
}

/// Refused when `pack` is vendored in `store` already.
fn refuse_vendored(store: &PackStore, pack: &PackRef) -> Result<(), Error> {
    match vendored(store, pack) {
        Some(at) => Err(refused(PackRefusal::AlreadyInstalled {
            pack: pack.clone(),
            at,
            scope: store.scope(),
        })),
        None => Ok(()),
    }
}

fn vendored(store: &PackStore, pack: &PackRef) -> Option<PathBuf> {
    let at = store.pack_dir(pack);
    at.exists().then_some(at)
}

fn found_elsewhere(workspace: &Workspace, store: &PackStore, pack: &PackRef) -> Option<PackScope> {
    let other = match store.scope() {
        PackScope::Project => PackStore::of_user(&workspace.env)?,
        PackScope::User => PackStore::of_project(&workspace.dir),
    };
    other.pack_dir(pack).is_dir().then(|| other.scope())
}

fn refused(refusal: PackRefusal) -> Error {
    Refused::Pack(Box::new(refusal)).into()
}

fn failed(error: PackError) -> Error {
    match error {
        PackError::Git(git) => git.into(),
        error => Failure::new(error).into(),
    }
}
