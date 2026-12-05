//! Git transport: clones via hardened `GitMode::PackFetch`, verifies
//! `//<directory>` and `PackTree::walk`, and records `PackOrigin::Git`.

use std::path::Path;

use yunta_core::PackOrigin;
use yunta_engine::process::Supervision;

use super::{join_blocking, pack_in, walk_pack_tree, Materialized, TempDirUncreated};
use crate::packs::failed;
use crate::packs::source::Checkout;
use crate::packs::vendor;
use crate::{Error, Failure};

#[allow(clippy::too_many_arguments)]
pub(super) async fn fetch(
    named: &str,
    canonical_repo: &str,
    canonical_directory: Option<String>,
    url: &str,
    effective_directory: Option<&str>,
    checkout: Checkout<'_>,
    from: &Path,
    supervision: Supervision<'_>,
) -> Result<Materialized, Error> {
    let clone = tempfile::tempdir().map_err(|e| Failure::new(TempDirUncreated(e)))?;
    vendor::clone_pack(url, checkout, from, clone.path(), supervision)
        .await
        .map_err(failed)?;
    let commit = vendor::head_commit(clone.path(), supervision)
        .await
        .map_err(failed)?;
    let r#ref = match checkout {
        Checkout::Ref(r) | Checkout::Tag(r) => r.to_string(),
        Checkout::Landed => vendor::current_branch(clone.path(), supervision)
            .await
            .map_err(failed)?,
    };
    let eff_dir = effective_directory.map(str::to_string);
    let named_owned = named.to_string();
    let (clone, tree) = join_blocking(move || {
        let pack_dir = pack_in(clone.path(), eff_dir.as_deref(), &named_owned)?;
        let tree = walk_pack_tree(&pack_dir, &named_owned)?;
        Ok((clone, tree))
    })
    .await?;
    let origin = PackOrigin::Git {
        source: canonical_repo.to_string(),
        directory: canonical_directory,
        r#ref,
        commit,
    };
    Ok(Materialized::new(clone, tree, origin))
}
