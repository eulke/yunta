//! See [`super`]. The pack a setup installs ([`SetupPack`]): the Yunta repository's
//! reference pack, `yunta/fragua`, from the directory the repository holds it in, at
//! the tag that marks the binary's version, so a setup offers the workflows released
//! with the binary that sets the repository up. The repository's URL is the package
//! definition's, and the source is written here once, in the form a person gives
//! `yunta pack add`.
//!
//! The version is the one the workspace says its binary has
//! ([`Workspace::binary_version`]), so a binary built between two releases asks for the
//! tag of the version it was built at: the last release's until the version moves, then
//! one that stands only once that release is tagged. Fetching it reaches the network,
//! for the tag alone, at depth one, never the repository's whole history; a pack
//! fetched is cloned into a directory of its own, and nothing of it reaches the
//! repository until it is installed. The setup knows its pack's name before any clone,
//! so the stores the repository reads are read first, locally, in the order it reads
//! them: a repository that vendors it already, or whose user's packs, which every
//! project reads, hold it, fetches nothing ([`SetupPack::found`]).

use yunta_core::{BinaryVersion, PackName, PackRef, PackScope, PackStore, Publisher};

use crate::{Error, FetchedPack, Stop, Workspace};

/// The Yunta repository's URL, as the package definition names it.
const YUNTA_REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");

/// Where the reference pack stands in the Yunta repository.
const DIRECTORY: &str = "packs/fragua";

/// The pack a setup installs, and where it is fetched from.
///
/// Not a pack a person names: the one a setup offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupPack {
    pack: PackRef,
    source: String,
}

impl SetupPack {
    /// `yunta/fragua`, from the Yunta repository's `packs/fragua` at the tag `version`
    /// is released with (`v` and the version).
    pub fn released_with(version: BinaryVersion) -> SetupPack {
        let pack = PackRef::new(
            Publisher::from_static("yunta"),
            PackName::from_static("fragua"),
        );
        let tag = version.tag();
        SetupPack {
            pack,
            source: format!("{YUNTA_REPOSITORY}//{DIRECTORY}@{tag}"),
        }
    }

    /// The pack, as its manifest names it.
    pub fn pack(&self) -> &PackRef {
        &self.pack
    }

    /// Where it is fetched from, `<repository>//<directory>@<ref>`: what
    /// [`Packs::fetch`](crate::Packs::fetch) takes.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Where the pack stands for `workspace`'s repository, its stores read first, locally,
    /// so nothing is cloned and no network asked where one holds it: vendored in the
    /// project's store; among the user's packs, where the project's holds no copy, at the
    /// version its manifest names, as the catalog reads it; or, in neither, fetched to
    /// install into the project's store, as [`Packs::fetch`](crate::Packs::fetch) fetches
    /// it, its tag alone cloned, at depth one. Not `Packs::fetch` alone, which clones first,
    /// since a source does not say its pack's name, and clones the whole repository, since a
    /// ref a person names can be a commit.
    pub async fn found(&self, workspace: &Workspace, stop: &Stop) -> Result<SetupPackFound, Error> {
        let packs = workspace.packs(PackScope::Project)?;
        if packs.vendors(&self.pack) {
            return Ok(SetupPackFound::Vendored);
        }
        let read = yunta_engine::packs_for_publisher(
            &workspace.dir,
            Some(&workspace.env),
            self.pack.publisher(),
        );
        let users = read.installed.into_iter().find(|stored| {
            stored.store.scope() == PackScope::User && stored.manifest.reference() == self.pack
        });
        if let Some(users) = users {
            let version = users.manifest.version;
            return Ok(SetupPackFound::AmongTheUsers { version });
        }
        let fetched = self.fetched_for_the_project(workspace, stop).await?;
        Ok(SetupPackFound::Fetched(Box::new(fetched)))
    }

    /// The pack fetched to install into `workspace`'s repository, its project's store:
    /// when the user's packs already hold `yunta/fragua`, it is promoted locally through
    /// the same validation, policy, audit, and lock pipeline with zero network calls;
    /// otherwise its tag alone is fetched from the configured source/mirror.
    pub async fn fetched_for_the_project(
        &self,
        workspace: &Workspace,
        stop: &Stop,
    ) -> Result<FetchedPack, Error> {
        let packs = workspace.packs(PackScope::Project)?;
        if let Some(user_store) = PackStore::of_user(&workspace.env) {
            if yunta_engine::store_holds(&user_store, &self.pack) {
                return packs.promote_local_user_pack(&self.pack, &user_store).await;
            }
        }
        packs.fetch_tagged(&self.source, stop).await
    }
}

/// Where the pack a setup installs stands for a repository, its stores read before anything
/// is fetched: in a store the repository reads already, which a setup installs nothing into,
/// or fetched to install.
pub enum SetupPackFound {
    /// Vendored in the repository's own store.
    Vendored,
    /// Among the user's packs, which every project reads, and not in the repository's own
    /// store: what the repository reads, at `version`, as its manifest names it.
    AmongTheUsers { version: String },
    /// In neither, fetched to install into the repository's store; on the heap, since it
    /// is far the largest of what the stores come to.
    Fetched(Box<FetchedPack>),
}
