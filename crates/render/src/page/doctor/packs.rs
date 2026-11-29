//! See [`super`]. The rows doctor says of an installed pack, each about the pack as it was
//! read, from this project's store or the user's, which a row about a user's pack says after
//! the pack: what its `requires:` lacks here, what a run of one of its workflows would be
//! refused for, and what it would be cautioned about.

use surco::components::{Check, Fix, Found};
use yunta_core::caution::Caution;
use yunta_core::check::CheckError;
use yunta_core::{PackRef, PackScope};

use super::finding::PackLack;

/// What a workflow of `pack`, read from the store `store` names, would be refused for here,
/// as its row: the fact a lacking key says with its remedy, or the refusal's line, and `fix`
/// where this repository answers for it.
pub(super) fn refused(
    pack: &PackRef,
    store: PackScope,
    error: &CheckError,
    fix: Option<&Fix>,
) -> Check {
    let (said, remedy) = match crate::refusal::check::lacking(error) {
        Some((fact, remedy)) => (fact, Some(Fix::said(remedy))),
        None => (crate::refusal::check::line(error), None),
    };
    Check {
        fix: fix.cloned().or(remedy),
        ..Check::new(Found::Problem, subject(pack, store), said)
    }
}

/// What a workflow of `pack`, read from the store `store` names, would be cautioned about
/// here, as its row.
pub(super) fn cautioned(pack: &PackRef, store: PackScope, caution: &Caution) -> Check {
    Check::new(
        Found::Caution,
        subject(pack, store),
        crate::caution::line(caution),
    )
}

/// What the `requires:` of `pack`, read from the store `store` names, lacks here, as its row.
pub(super) fn lacks(pack: &PackRef, store: PackScope, lack: &PackLack) -> Check {
    lack_check(subject(pack, store), lack)
}

/// The subject of a row about `pack`, read from the store `store` names: the pack, and
/// after it, where it is the user's, that it is among the user's packs.
fn subject(pack: &PackRef, store: PackScope) -> String {
    match store {
        PackScope::Project => format!("pack {pack}"),
        PackScope::User => format!("pack {pack} {}", crate::page::pack::AMONG_THE_USERS_PACKS),
    }
}

/// What an installed pack's `requires:` lacks here, as its row under `subject`.
fn lack_check(subject: String, lack: &PackLack) -> Check {
    match lack {
        PackLack::Runner { runner, declare } => Check::new(
            Found::Problem,
            subject,
            format!(
                "requires runner `{runner}`, which `runners:` does not define, or defines with \
                 zero candidates"
            ),
        )
        .fix(declare.clone()),
        PackLack::RetiredPermissions { said } => Check::new(Found::Problem, subject, said.as_str()),
        PackLack::McpServer { server } => Check::new(
            Found::Problem,
            subject,
            format!("requires mcp_server `{server}`, not defined under `mcp_servers:`"),
        ),
        PackLack::Program { program } => Check::new(
            Found::Problem,
            subject,
            format!("requires program `{program}`, not found on PATH"),
        ),
    }
}
