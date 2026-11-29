//! The packs installed, as a person moves through them, in every environment: the
//! rows `pack list` prints, the pointer on one; and the user's packs, which every
//! project reads, headed as theirs.

use std::path::{Path, PathBuf};

use surco::golden::{assert_golden, ENVIRONMENTS};
use surco::look::Look;
use surco::surface::{Markdown, Surface, Terminal};
use yunta_core::{PackLockEntry, PackRef, PackScope};

use crate::page::pack::{Listed, PointedPacks, VendoredPack, VendoredTree};
use crate::page::Page;

fn goldens() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("goldens/packs")
}

/// The pack `reference`, locked at `v1.0.0`, its tree standing as `tree` says.
fn vendored(reference: &str, name: &str, tree: VendoredTree) -> VendoredPack {
    let entry = format!(
        "publisher: acme\nname: {name}\nsource: /home/me/packs/{name}\nref: v1.0.0\n\
         commit: 3f9c2e1a0b4d5c6e7f8091a2b3c4d5e6f7a8b9c0\n\
         content_hash: 0000000000000000000000000000000000000000000000000000000000000000\n"
    );
    VendoredPack {
        pack: reference.parse::<PackRef>().expect("a pack reference"),
        locked: yunta_core::yaml::parse::<PackLockEntry>(&entry).expect("a lock entry"),
        tree,
        shadowed: false,
    }
}

/// Two packs installed, one as its lock records it and one modified since.
fn listed() -> Listed {
    Listed::Locked {
        scope: PackScope::Project,
        packs: vec![
            vendored("acme/lint", "lint", VendoredTree::AsLocked),
            vendored("acme/review", "review", VendoredTree::Modified),
        ],
        lock: ".yunta/yunta.lock".to_string(),
    }
}

#[test]
fn the_packs_pointed_at_match_their_goldens_in_every_environment() {
    let listed = listed();
    let pointed = "acme/review".parse::<PackRef>().expect("a pack reference");
    let page = PointedPacks {
        listed: &listed,
        pointed: &pointed,
    };
    for environment in &ENVIRONMENTS {
        let look = Look::of(environment);
        let drawn = Terminal::on(look).draw(&page.document(&look));
        assert_golden(&environment.golden(&goldens(), "pointed"), &drawn);
    }
}

/// The user's packs, as `pack list --global` prints them: the headline says whose
/// they are, and the lock is the one under the state root.
#[test]
fn the_users_packs_match_their_goldens_in_every_environment() {
    let listed = Listed::Locked {
        scope: PackScope::User,
        packs: vec![vendored("acme/lint", "lint", VendoredTree::AsLocked)],
        lock: "~/.yunta/yunta.lock".to_string(),
    };
    for environment in &ENVIRONMENTS {
        let look = Look::of(environment);
        let drawn = Terminal::on(look).draw(&listed.document(&look));
        assert_golden(&environment.golden(&goldens(), "user"), &drawn);
    }
}

/// The packs `pack list` prints carry no pointer.
#[test]
fn the_packs_listed_whole_carry_no_pointer() {
    let drawn = Markdown.draw(&listed().document(&Markdown.look()));
    assert!(!drawn.contains('▸'), "{drawn}");
}

/// A user's pack the project holds a copy of too, listed in that project: its row ends
/// saying the project reads its own, after whatever its tree says, and what the row finds
/// stays what its tree says.
#[test]
fn a_users_pack_the_project_shadows_says_the_project_reads_its_own_copy() {
    let shadowed = |pack: VendoredPack| VendoredPack {
        shadowed: true,
        ..pack
    };
    let listed = Listed::Locked {
        scope: PackScope::User,
        packs: vec![
            shadowed(vendored("acme/lint", "lint", VendoredTree::AsLocked)),
            shadowed(vendored("acme/review", "review", VendoredTree::Modified)),
            vendored("acme/docs", "docs", VendoredTree::AsLocked),
        ],
        lock: "~/.yunta/yunta.lock".to_string(),
    };
    let drawn = Markdown.draw(&listed.document(&Markdown.look()));
    let row = |pack: &str| {
        drawn
            .lines()
            .find(|line| line.contains(pack))
            .unwrap_or_else(|| panic!("no row of {pack}: {drawn}"))
            .to_string()
    };
    assert!(
        row("acme/lint").ends_with(
            "v1.0.0 (3f9c2e1a0b4d), as its lock records it; this project reads its own copy"
        ),
        "{drawn}"
    );
    assert!(
        row("acme/review").ends_with(
            "modified: its files no longer match its lock; this project reads its own copy"
        ),
        "{drawn}"
    );
    assert!(
        row("acme/docs").ends_with("as its lock records it"),
        "{drawn}"
    );
    assert!(
        drawn.contains("1 thing worth a look") && !drawn.contains("problem"),
        "a shadowed pack is no caution: {drawn}"
    );
}
