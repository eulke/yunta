//! Which skill directories a node's sessions mount: the names the node and
//! the config ask for, each read from what the run froze.

use std::path::PathBuf;

use yunta_core::events::Failure;
use yunta_core::port::ProviderRuntime;
use yunta_core::{Node, SkillName};

use crate::frozen::{FrozenError, Source};
use crate::run::node_exec::NodeEnd;

/// Resolved skill directories for one node: `mount` for native adapter
/// mounting (when `Capability::Skills` holds) and `serve` for MCP resource
/// delivery on `SessionTools`.
pub(in crate::run::session_plan) struct ResolvedSkills {
    pub(in crate::run::session_plan) mount: Vec<PathBuf>,
    pub(in crate::run::session_plan) serve: Vec<(SkillName, PathBuf)>,
}

/// The skill directories this node's sessions mount and serve. The names
/// are the node's own plus the config's `skills.always`, and each one
/// resolves through the run's frozen set, so a skill edited mid-run is
/// delivered as it was at birth. A name the run did not freeze, or whose
/// frozen file no longer matches its hash, fails the node; native mounting
/// without the capability degrades with an event rather than failing —
/// MCP resource delivery still serves every resolved skill.
pub(super) async fn mount_skills(
    ctx: &crate::run::RunCtx<'_>,
    node: &Node,
    adapter: &dyn ProviderRuntime,
) -> Result<Result<ResolvedSkills, NodeEnd>, crate::run::RunError> {
    let source = Source::of(ctx.manifest, ctx.run_dir, ctx.worktree, ctx.ambient);
    let mut dirs = Vec::new();
    let mut serve = Vec::new();
    for name in crate::skills::skill_names(&ctx.manifest.config, &ctx.manifest.workflow, node) {
        match source.skill_dir(&name).await {
            Ok(dir) => {
                dirs.push(dir.clone());
                serve.push((name, dir));
            }
            // A name that resolves to no directory is a skill the run does not hold.
            Err(FrozenError::Unresolved(_)) => {
                let searched = searched_roots(ctx, &name);
                let failure = Failure::SkillMissing {
                    missing_skill: name,
                    searched,
                };
                return Ok(Err(crate::run::node_close::fail(ctx, node, failure).await?));
            }
            Err(error) => {
                return Ok(Err(crate::run::session_policy::close_frozen(
                    ctx, node, error,
                )
                .await?))
            }
        }
    }
    // A node that mounts none asked for nothing, so nothing is missing.
    if dirs.is_empty() {
        return Ok(Ok(ResolvedSkills { mount: dirs, serve }));
    }
    let mount =
        match crate::run::capability::require(ctx, adapter, yunta_core::Capability::Skills, node)
            .await?
        {
            crate::run::capability::Decision::Granted => dirs,
            crate::run::capability::Decision::Degraded => Vec::new(),
            crate::run::capability::Decision::Refused(error) => return Err(error),
        };
    Ok(Ok(ResolvedSkills { mount, serve }))
}

/// The directories a skill name that resolves to nothing was searched under.
/// The checkout is the only source whose lookup fails this way, and it
/// searches the roots its config names, the same way again.
fn searched_roots(ctx: &crate::run::RunCtx<'_>, name: &yunta_core::SkillName) -> Vec<PathBuf> {
    match crate::skills::locate(&ctx.manifest.config, ctx.worktree, ctx.ambient, name) {
        Err(crate::skills::SkillsError::NotFound { searched, .. }) => searched,
        Ok(_) => Vec::new(),
    }
}
