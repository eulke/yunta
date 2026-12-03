//! See [`super`]. What a setup shows of a repository: the rows of what was found, under the
//! answers given so far, who git commits as and the pack the setup installs as fetching it
//! went and where it goes, each role on the candidates they write it with, in order, and the
//! row being changed opened in place; the audit of the pack the write installs; and the page
//! of what was written.

use std::path::Path;

use surco::components::{Horizon, Measure, Note, Region, Survey, Wordmark};
use surco::doc::{Block, Doc};
use surco::line::Tone;
use surco::look::Look;
use yunta_api::{
    Committer, FieldReach, InitializedProject, ProjectDraft, ProjectSetup, RunnerDeclaration,
};
use yunta_core::{PackName, PackRef, PackScope, Publisher, RunnerName};
use yunta_render::page::pack::Inventory;
use yunta_render::page::{
    Candidates, Choosing, CommitsAs, OfferedPack, PackOutOfReach, Page, Pointed, ProposedCandidate,
    ProposedRole, RepositoryPast, Setup, Typing,
};

use super::rows::{Changing, Rows, SetupRow};
use super::Found;
use crate::{FollowedRuns, PackInstalled, SetupPackFetch};

/// The cells the setup's rows stand in, centred on a wider screen: a role's first candidate
/// in its own column of 32 and the others after it, beside the widest label, as the design
/// sets them.
const MEASURE: usize = 92;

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
    opened: (Option<&SetupRow>, Option<&Changing>),
    look: &Look,
    show_fetching: bool,
) -> Survey {
    let candidates = match look.width.cells() >= EVERY_CANDIDATE_FROM {
        true => Candidates::Every,
        false => Candidates::First,
    };
    let draft = found.proposing(goes);
    let roles = proposed_roles(&draft, setup);
    let answering = found.draft.answering();
    let pointed = pointed_row(opened, &answering);
    let fragua = PackRef::new(
        Publisher::from_static("yunta"),
        PackName::from_static("fragua"),
    );
    let pack = match (found.pack.as_deref(), show_fetching) {
        (Some(pack), _) => Some(offered(pack, found, goes)),
        (None, true) => Some(OfferedPack::Fetching(&fragua)),
        (None, false) => None,
    };
    Setup {
        past,
        name: &setup.name,
        base_branch: &setup.base_branch,
        detected: &draft.detected,
        committer: commits_as(&found.committer),
        pack,
        probed: &draft.probed,
        roles: &roles,
        pointed,
    }
    .survey(look, candidates)
}

/// Maps the pointed setup row and any in-place editor state into render's `Pointed`.
fn pointed_row<'a>(
    (pointed, changing): (Option<&'a SetupRow>, Option<&'a Changing>),
    answering: &'a [&'a yunta_core::ProviderId],
) -> Option<Pointed<'a>> {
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
        }) => Choosing::among(answering, *chosen, typing(model), *on_the_model),
        Some(Changing::Typed(_) | Changing::Workflow { .. }) | None => None,
    };
    let going = match changing {
        Some(Changing::Workflow { chosen }) => Some(*chosen),
        Some(Changing::Typed(_) | Changing::Role { .. }) | None => None,
    };
    pointed.map(|row| match row {
        SetupRow::Name => Pointed::Name(typed),
        SetupRow::Base => Pointed::Base(typed),
        SetupRow::Workflow => Pointed::Workflow(going),
        SetupRow::Recover => Pointed::Recover,
        SetupRow::Role(runner) => Pointed::Role(runner, choosing),
        SetupRow::Write => Pointed::Write,
    })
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
    found(answered, &rows.setup(), past, opened, look, true)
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

/// Full error details and recovery commands for an unreachable setup pack.
pub(super) fn out_of_reach_page(found: &Found, goes: Option<PackScope>, look: &Look) -> Doc {
    match found.out_of_reach(goes) {
        Some((pack, why)) => PackOutOfReach { pack, why }.document(look),
        None => Doc::new(),
    }
}

/// Builds the `Setting::Finding` document with an explicit fetch-in-flight note when the pack
/// fetch has not landed yet.
pub(super) fn finding_doc(fetch_in_flight: bool, said: impl Iterator<Item = Note>) -> Doc {
    let finding = Note(yunta_render::screen::FINDING_WHAT_IT_RUNS.to_string());
    let fetching = fetch_in_flight.then(|| Note(yunta_render::screen::fetching("yunta/fragua")));
    Doc::new()
        .with(finding)
        .with_all(fetching.into_iter().map(Into::into))
        .with_all(said.map(Into::into))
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

/// Frames the setup's survey and notes between the wordmark and faint horizon at [`MEASURE`].
pub(super) fn survey_region(survey: Survey, said: Vec<Note>) -> Region {
    let doc = Doc::new()
        .with(Wordmark)
        .with(Block::Survey(survey))
        .with_all(said.into_iter().map(Into::into))
        .with(Horizon { tone: Tone::Faint });
    Region::new(doc).measured(Measure::of(MEASURE))
}

/// Prepends the pack-fetching note ahead of any prior messages while fetching a local copy.
pub(super) fn fetching_notes(
    pack: Option<&SetupPackFetch>,
    said: impl Iterator<Item = Note>,
) -> Vec<Note> {
    let fetching = pack
        .map(SetupPackFetch::pack)
        .map(|pack| Note(yunta_render::screen::fetching(&pack.to_string())));
    fetching.into_iter().chain(said).collect()
}
