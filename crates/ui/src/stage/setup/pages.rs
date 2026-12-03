//! See [`super`]. What a setup shows of a repository: the rows of what was found, under the
//! answers given so far, who git commits as and the pack the setup installs as fetching it
//! went and where it goes, each role on the candidates they write it with, in order, and the
//! row being changed opened in place; the audit of the pack the write installs; and the page
//! of what was written.

use std::path::Path;

use surco::components::Survey;
use surco::doc::Doc;
use surco::look::Look;
use yunta_api::{
    Committer, FieldReach, InitializedProject, ProjectDraft, ProjectSetup, RunnerDeclaration,
};
use yunta_core::{PackScope, RunnerName};
use yunta_render::page::pack::Inventory;
use yunta_render::page::{
    Candidates, Choosing, CommitsAs, OfferedPack, Page, Pointed, ProposedCandidate, ProposedRole,
    RepositoryPast, Setup, Typing,
};

use super::rows::{Changing, Rows, SetupRow};
use super::Found;
use crate::{FollowedRuns, PackInstalled, SetupPackFetch};

/// The cells inside a screen's margins from which a role's candidates after its first stand
/// on its row: a screen 100 cells wide inside its margins, 102 columns, as every region beside
/// another stands from.
const EVERY_CANDIDATE_FROM: usize = 100;

/// The rows of what was `found`, the pack going where `goes` says, as the setup's screen lays
/// them out at `look`'s width, naming the candidates it has room for: under the name and
/// base branch `setup` stands on and the sentence `past` opens, where it is known; who git
/// commits as, the pack the setup installs once fetching it landed, each role as `setup`
/// writes it; the pointer on the row `pointed` where it stands, and `changing` opened in place
/// there.
pub(super) fn found(
    (found, goes): (&Found, Option<PackScope>),
    setup: &ProjectSetup,
    past: Option<RepositoryPast>,
    (pointed, changing): (Option<&SetupRow>, Option<&Changing>),
    look: &Look,
) -> Survey {
    let candidates = match look.width.cells() >= EVERY_CANDIDATE_FROM {
        true => Candidates::Every,
        false => Candidates::First,
    };
    let draft = found.proposing(goes);
    let roles = proposed_roles(&draft, setup);
    let answering = found.draft.answering();
    let typing = |line: &crate::prompt::TypedLine| {
        let (before, after) = line.split();
        Typing { before, after }
    };
    let typed = match changing {
        Some(Changing::Typed(line)) => Some(typing(line)),
        Some(Changing::Role { .. } | Changing::Workflow { .. }) | None => None,
    };
    let choosing = match changing {
        Some(Changing::Role {
            chosen,
            model,
            on_the_model,
        }) => Choosing::among(&answering, *chosen, typing(model), *on_the_model),
        Some(Changing::Typed(_) | Changing::Workflow { .. }) | None => None,
    };
    let going = match changing {
        Some(Changing::Workflow { chosen }) => Some(*chosen),
        Some(Changing::Typed(_) | Changing::Role { .. }) | None => None,
    };
    let pointed = pointed.map(|row| match row {
        SetupRow::Name => Pointed::Name(typed),
        SetupRow::Base => Pointed::Base(typed),
        SetupRow::Workflow => Pointed::Workflow(going),
        SetupRow::Role(runner) => Pointed::Role(runner, choosing),
        SetupRow::Write => Pointed::Write,
    });
    Setup {
        past,
        name: &setup.name,
        base_branch: &setup.base_branch,
        detected: &draft.detected,
        committer: commits_as(&found.committer),
        pack: found.pack.as_deref().map(|pack| offered(pack, found, goes)),
        probed: &draft.probed,
        roles: &roles,
        pointed,
    }
    .survey(look, candidates)
}

/// Whether the rows' pointer, and the row it opened in place, stand on them: on the rows, where
/// a person moves along them; not while a copy of the project's own is fetched for them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Pointer {
    Shown,
    Hidden,
}

/// The rows of what `rows` found and answered, the pack going where they say, as [`found`]
/// lays them out, the pointer as `pointer` says.
pub(super) fn rows_found(
    rows: &Rows,
    pointer: Pointer,
    past: Option<RepositoryPast>,
    look: &Look,
) -> Survey {
    let opened = match pointer {
        Pointer::Shown => (Some(&rows.pointed), rows.changing.as_ref()),
        Pointer::Hidden => (None, None),
    };
    let answered = (&rows.found, rows.goes());
    found(answered, &rows.setup(), past, opened, look)
}

/// Who git commits as, as a setup's row says it: by name, or what git said where it names no
/// one.
fn commits_as(committer: &Committer) -> CommitsAs<'_> {
    match committer {
        Committer::Named(who) => CommitsAs::Named(&who.name),
        Committer::Unnamed { git_said } => CommitsAs::Unnamed { git_said },
    }
}

/// The pack a setup installs as its row says it, as `fetched`, what reading the stores and
/// fetching it came to for what was `found`, went, and where it `goes`: where the user's packs
/// hold it and this project was chosen, as the copy of the project's own went, to install as a
/// pack until it is fetched.
fn offered<'a>(
    fetched: &'a SetupPackFetch,
    found: &'a Found,
    goes: Option<PackScope>,
) -> OfferedPack<'a> {
    let goes = found.goes(goes).unwrap_or(PackScope::Project);
    let copy = found.copy.as_deref();
    match (fetched, goes) {
        (SetupPackFetch::Fetched { pack, .. }, goes) => OfferedPack::InReach { pack, goes },
        (SetupPackFetch::AmongTheUsers { pack, version }, PackScope::User) => {
            OfferedPack::AmongTheUsers { pack, version }
        }
        (SetupPackFetch::AmongTheUsers { pack, .. }, PackScope::Project) => match copy {
            Some(copy @ (SetupPackFetch::Installed { .. } | SetupPackFetch::OutOfReach { .. })) => {
                offered(copy, found, Some(PackScope::Project))
            }
            Some(SetupPackFetch::Fetched { .. } | SetupPackFetch::AmongTheUsers { .. }) | None => {
                OfferedPack::InReach {
                    pack,
                    goes: PackScope::Project,
                }
            }
        },
        (SetupPackFetch::Installed { pack }, _) => OfferedPack::Installed(pack),
        (SetupPackFetch::OutOfReach { pack, why }, _) => OfferedPack::OutOfReach { pack, why },
    }
}

/// Each role `draft` proposes, on the candidates `setup` writes it with, in the order a run
/// tries them: the adapter answered first, with the model typed where one was, then every
/// other adapter this machine answers for; on none where no adapter answers.
fn proposed_roles<'a>(draft: &'a ProjectDraft, setup: &'a ProjectSetup) -> Vec<ProposedRole<'a>> {
    let declared = |runner: &RunnerName| match setup.runners() {
        RunnerDeclaration::Declared(declared) => (declared.iter())
            .find(|declared| &declared.runner == runner)
            .map(|declared| declared.candidates.as_slice()),
        RunnerDeclaration::Proposed => None,
    };
    draft
        .proposed
        .roles()
        .iter()
        .map(|runner| ProposedRole {
            runner,
            candidates: declared(runner)
                .unwrap_or_default()
                .iter()
                .map(|candidate| ProposedCandidate {
                    adapter: &candidate.provider,
                    model: candidate.model.as_ref(),
                })
                .collect(),
        })
        .collect()
}

/// The audit of the copy `found` installs where the pack `goes`, as `yunta pack add` shows it
/// before it installs: what it declares, then each workflow, node by node, every prompt whole.
/// Its headline says it is installing, as the setup asks its own confirmation of every install.
/// Nothing where no copy is installed.
pub(super) fn audited(found: &Found, goes: Option<PackScope>, look: &Look) -> Doc {
    match found.fetched(goes) {
        Some(SetupPackFetch::Fetched { audit, .. }) => Inventory::Installing {
            audit,
            waits_on_yes: false,
        }
        .document(look),
        Some(
            SetupPackFetch::Installed { .. }
            | SetupPackFetch::AmongTheUsers { .. }
            | SetupPackFetch::OutOfReach { .. },
        )
        | None => Doc::new(),
    }
}

/// The page of what was written into `repo`: where the pack was `installed` with it, the page
/// `yunta pack add` ends with, what the pack still needs from the project among it; the page
/// `init` ends with otherwise.
pub(super) fn written(
    repo: &Path,
    initialized: &InitializedProject,
    installed: Option<&PackInstalled>,
    look: &Look,
) -> Doc {
    match installed {
        Some(installed) => installed.page(look),
        None => initialized.page(repo).document(look),
    }
}

/// What the repository did with yunta before, as the field of its runs that `followed` keeps
/// holds them: none until that field is read here.
pub(super) fn past(followed: &FollowedRuns) -> Option<RepositoryPast> {
    let field = followed.field.as_ref();
    let here = field.filter(|field| field.reach == FieldReach::Here)?;
    Some(match here.holds_a_run() {
        true => RepositoryPast::Used,
        false => RepositoryPast::NeverUsed,
    })
}
