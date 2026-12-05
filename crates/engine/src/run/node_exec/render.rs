//! Rendering a node's template variables, opaque artifact names, and
//! session permission profile.

use std::collections::BTreeMap;

use yunta_core::events::Failure;
use yunta_core::port::PermissionProfile;
use yunta_core::template::{render_template, TemplateVar};
use yunta_core::Node;

use super::super::node_close::fail;
use super::super::step::Step;
use super::super::{RunCtx, RunError};

/// Template variables for one node's own rendering: the run's own places
/// and this node's identity are always present; `runner.name` is the
/// name the node declares under `runner:` (known from the workflow
/// alone, never the adapter or model a later resolution picks, so no
/// ordering dependency on `resolve_node_runner`); `project.*` mirrors
/// whatever the merged config's `project:` group declares; an input is
/// its already-resolved-and-validated value, read straight from the
/// frozen manifest — never re-resolved per node, since that would make a
/// `default` non-deterministic across nodes.
pub(in crate::run) fn template_vars(
    ctx: &RunCtx<'_>,
    node: &Node,
) -> BTreeMap<TemplateVar, String> {
    let mut vars = BTreeMap::from([
        (TemplateVar::RunDir, ctx.run_dir.display().to_string()),
        (TemplateVar::Worktree, ctx.worktree.display().to_string()),
        // The reference example (`external.branch:
        // "{{run.branch}}"`) — a fresh push target derived from the
        // run id, not necessarily the worktree's own local checkout
        // branch (which `isolation: none` never creates one of at all,
        // `worktree.rs`'s own doc comment).
        (TemplateVar::RunBranch, ctx.run_id.branch()),
        (TemplateVar::RunBase, ctx.manifest.base_commit.to_string()),
        (
            TemplateVar::Staging,
            crate::run_dir::staging_root(ctx.run_dir)
                .display()
                .to_string(),
        ),
        // Where this node's own files go. A command node has no run tool
        // to be told through, so the one way it can write what it
        // declares is to render this.
        (
            TemplateVar::NodeArtifacts,
            crate::run_dir::staging(ctx.run_dir, &node.id)
                .display()
                .to_string(),
        ),
        (TemplateVar::NodeId, node.id.to_string()),
    ]);
    if let Some(runner) = &node.runner {
        vars.insert(TemplateVar::RunnerName, runner.to_string());
    }
    if let Some(project) = &ctx.manifest.config.project {
        for (variable, declared) in [
            (TemplateVar::ProjectName, &project.name),
            (TemplateVar::ProjectBaseBranch, &project.base_branch),
            (TemplateVar::ProjectBranchPrefix, &project.branch_prefix),
        ] {
            if let Some(value) = declared {
                vars.insert(variable, value.clone());
            }
        }
    }
    for (name, value) in &ctx.manifest.inputs {
        vars.insert(TemplateVar::Input(name.clone()), value.clone());
    }
    vars
}

/// Renders `input` or fails the node with a diagnostic naming the
/// variable — a prompt with `{{run.dir}}` left verbatim must never reach
/// an agent.
pub(in crate::run) async fn render_or_fail(
    ctx: &RunCtx<'_>,
    node: &Node,
    input: &str,
) -> Result<Step<String>, RunError> {
    match render_template(input, &template_vars(ctx, node)) {
        Ok(rendered) => Ok(Step::Value(rendered)),
        Err(template) => Ok(Step::Ended(fail(ctx, node, Failure::from(template)).await?)),
    }
}

/// The node's rung on the permissions ladder mapped onto the
/// adapter's session profile — absent means the engine's long-standing
/// default, `edit`.
pub(in crate::run) fn session_profile(node: &Node) -> PermissionProfile {
    node.permissions.map_or(
        PermissionProfile::Edit,
        yunta_core::NodePermissions::profile,
    )
}

/// The artifacts a node declares, with every templated opaque name
/// rendered.
///
/// These are the specs the node's close will verify, so they are also the
/// ones a session is allowed to check against: a check that looked at a
/// different file than the close would be worse than no check at all. A
/// name that does not render yields nothing rather than a template — the
/// node fails at close with the template error naming the variable.
pub(crate) fn declared_artifacts(ctx: &RunCtx<'_>, node: &Node) -> Vec<yunta_core::ArtifactSpec> {
    render_artifact_names(ctx, node)
        .ok()
        .and_then(|rendered| rendered.artifacts.map(|artifacts| artifacts.produces))
        .unwrap_or_default()
}

/// Where this node's own files land, when it declares any.
///
/// This node's staging, never the worktree and never the run's
/// `artifacts/`: the worktree is the work and its diff is what the scope
/// check reads, and `artifacts/` is the view the run writes from what it
/// already holds. A directory of its own is what keeps two nodes that
/// declare the same name out of each other's way. Only an artifact the
/// session writes itself needs this — an interpreted one the engine
/// writes from what the session submits — so a node that declares none
/// needs no write access outside the worktree at all, and saying so
/// keeps an adapter from widening a sandbox for nothing.
pub(crate) fn artifact_dir(ctx: &RunCtx<'_>, node: &Node) -> Option<std::path::PathBuf> {
    declared_artifacts(ctx, node)
        .iter()
        .any(|spec| matches!(spec, yunta_core::ArtifactSpec::Opaque(_)))
        .then(|| crate::run_dir::staging(ctx.run_dir, &node.id))
}

/// `node` with every opaque artifact name rendered against its own
/// template vars, so a fan-out sibling that names its file
/// `report-{{runner.name}}.md` declares — and verifies — its own.
///
/// Only an opaque name: an interpreted artifact is identified by its
/// kind, which is a closed vocabulary with nothing in it to render, and
/// the run holds one per node whatever the runner is called.
pub(crate) fn render_artifact_names(ctx: &RunCtx<'_>, node: &Node) -> Result<Node, Failure> {
    if node.artifacts.is_none() {
        return Ok(node.clone());
    }
    let vars = template_vars(ctx, node);
    let mut rendered = node.clone();
    if let Some(artifacts) = &mut rendered.artifacts {
        for spec in &mut artifacts.produces {
            if let yunta_core::ArtifactSpec::Opaque(name) = spec {
                *name = render_template(name, &vars).map_err(Failure::from)?;
                // What a template renders to is a name like any other,
                // and this is where it is first known: a name checked
                // as written says nothing about what its variables
                // stand for.
                yunta_core::ArtifactName::parse(name).map_err(|problem| Failure::ArtifactName {
                    name: name.clone(),
                    problem,
                })?;
            }
        }
    }
    Ok(rendered)
}
