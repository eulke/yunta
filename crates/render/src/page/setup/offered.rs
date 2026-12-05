//! See [`super`]. The pack a setup installs, as its `workflow` row says it: in reach, to
//! install into this project or for every project, installed already, among the user's
//! packs, or out of reach; and, where the row offers where the pack goes, the stores it is
//! changed among in place.

use surco::components::WordChoice;
use surco::glyphs::Mark;
use yunta_core::{PackRef, PackScope};

use super::{Fact, FactRow, Setup};

/// The pack a setup installs, as fetching it went: fetching in flight, in reach to
/// install into the store chosen, installed in the repository already, among the user's
/// packs, or out of reach with what fetching it said.
#[derive(Debug, Clone, Copy)]
pub enum OfferedPack<'a> {
    /// Fetch in flight while the setup's rows already stand.
    Fetching(&'a PackRef),
    /// Fetched, or to fetch for a copy of the project's own: writing the setup installs it
    /// into the store `goes` names, this project's or the user's, which every project reads.
    InReach { pack: &'a PackRef, goes: PackScope },
    /// Vendored in the repository already: writing the setup installs nothing, and the
    /// roles proposed are the installed pack's.
    Installed(&'a PackRef),
    /// Among the user's packs, which every project reads, at `version`, and not in the
    /// repository: writing the setup installs nothing, and the roles proposed are the user's
    /// copy's.
    AmongTheUsers { pack: &'a PackRef, version: &'a str },
    /// Not fetched: why, whose full compact message its `workflow` row says beside a
    /// `recover` guidance row, both opening full details on Enter.
    OutOfReach { pack: &'a PackRef, why: &'a str },
}

/// Concise recovery guidance displayed below an unreachable pack's `workflow` row.
const RECOVER_GUIDANCE: &str =
    "set packs.mirrors, or yunta pack add a .tar.gz/.tgz archive or local directory";

/// Joins non-empty lines of a fetch error so every line stays readable in a wrapped survey row.
fn compact_why(why: &str) -> String {
    let lines: Vec<&str> = why
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        "fetch failed".to_string()
    } else {
        lines.join("; ")
    }
}

impl OfferedPack<'_> {
    /// Its rows: fetching in flight, the pack in reach or installed or among the user's packs,
    /// or out of reach with a `workflow` row and a `recover` guidance row.
    pub(super) fn facts(self) -> Vec<Fact> {
        if let OfferedPack::OutOfReach { pack, why } = self {
            return out_of_reach_facts(pack, why);
        }
        let (mark, said, row) = match self {
            OfferedPack::Fetching(pack) => (Mark::Running, format!("{pack}, fetching"), None),
            OfferedPack::InReach {
                pack,
                goes: PackScope::Project,
            } => (
                Mark::Done,
                format!("{pack}, to install as a pack"),
                Some(FactRow::Workflow),
            ),
            OfferedPack::InReach {
                pack,
                goes: PackScope::User,
            } => (
                Mark::Done,
                format!("{pack}, to install {FOR_EVERY_PROJECT}"),
                Some(FactRow::Workflow),
            ),
            OfferedPack::Installed(pack) => {
                (Mark::Done, format!("{pack}, installed as a pack"), None)
            }
            OfferedPack::AmongTheUsers { pack, version } => (
                Mark::Done,
                format!(
                    "{pack} {version}, {}",
                    crate::page::pack::AMONG_THE_USERS_PACKS
                ),
                Some(FactRow::Workflow),
            ),
            OfferedPack::OutOfReach { .. } => unreachable!(),
        };
        vec![Fact {
            mark,
            label: Setup::WORKFLOW,
            said,
            row,
        }]
    }
}

/// Emits the two selectable rows (`workflow` + `recover`) for an unreachable pack.
fn out_of_reach_facts(pack: &PackRef, why: &str) -> Vec<Fact> {
    vec![
        Fact {
            mark: Mark::Caution,
            label: Setup::WORKFLOW,
            said: format!("{pack}, out of reach: {}", compact_why(why)),
            row: Some(FactRow::Workflow),
        },
        Fact {
            mark: Mark::Absent,
            label: Setup::RECOVER,
            said: RECOVER_GUIDANCE.to_string(),
            row: Some(FactRow::Recover),
        },
    ]
}

/// Where the pack a setup installs can go, as its row offers them while it is changed: this
/// project's store, then the user's, which every project reads, `goes` the one chosen.
pub(super) fn where_it_goes(goes: PackScope) -> WordChoice {
    WordChoice {
        words: vec![THIS_PROJECT.to_string(), EVERY_PROJECT.to_string()],
        chosen: match goes {
            PackScope::Project => 0,
            PackScope::User => 1,
        },
        focused: true,
    }
}

/// The store of the project set up, as the pack's row offers it.
const THIS_PROJECT: &str = "this project";

/// The user's store, which every project reads, as the pack's row offers it.
const EVERY_PROJECT: &str = "every project";

/// What the pack's row and the row that writes say after the pack where it goes among the
/// user's packs.
pub(super) const FOR_EVERY_PROJECT: &str = "for every project";
