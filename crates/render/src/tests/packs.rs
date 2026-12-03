//! The packs installed, as a person moves through them, in every environment: the
//! rows `pack list` prints, the pointer on one; and the user's packs, which every
//! project reads, headed as theirs.

use std::path::{Path, PathBuf};

use surco::golden::{assert_golden, ENVIRONMENTS};
use surco::look::Look;
use surco::surface::{Markdown, Surface, Terminal};
use yunta_core::{
    CommitSha, ContentHash, PackLockEntry, PackManifest, PackOrigin, PackRef, PackScope,
};

use crate::page::pack::{
    Cases, Installed, Listed, Needs, PointedPacks, Updated, VendoredPack, VendoredTree,
};
use crate::page::Page;

fn goldens() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("goldens/packs")
}

/// The pack `reference`, locked at `v1.0.0`, its tree standing as `tree` says.
fn vendored(reference: &str, name: &str, tree: VendoredTree) -> VendoredPack {
    let entry = format!(
        "publisher: acme\nname: {name}\n\
         origin:\n  kind: git\n  source: /home/me/packs/{name}\n  ref: v1.0.0\n  \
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

#[test]
fn archive_and_directory_origins_render_in_installed() {
    let archive_sha = ContentHash::from_static(
        "abcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890",
    );
    let archive_origin = PackOrigin::Archive {
        source: "https://example.com/pack.tar.gz".to_string(),
        directory: None,
        archive_sha256: archive_sha,
    };
    let dir_origin = PackOrigin::Directory {
        path: PathBuf::from("/opt/packs/local"),
    };
    let manifest = PackManifest::read(
        "name: lint\npublisher: acme\nversion: 1.2.0\n\
         declares:\n  permissions: read-only\n  network: false\n  executors: []\n",
    )
    .expect("a manifest");
    let look = Markdown.look();
    let (cases, needs) = (Cases::NoneShipped, Needs::default());
    let installed_archive = Markdown.draw(
        &Installed {
            manifest: &manifest,
            origin: &archive_origin,
            at: ".yunta/packs/acme/lint",
            cases: &cases,
            needs: &needs,
        }
        .document(&look),
    );
    assert!(
        installed_archive.contains("archive sha256:abcdef123456"),
        "{installed_archive}"
    );
    let installed_dir = Markdown.draw(
        &Installed {
            manifest: &manifest,
            origin: &dir_origin,
            at: ".yunta/packs/acme/lint",
            cases: &cases,
            needs: &needs,
        }
        .document(&look),
    );
    assert!(
        installed_dir.contains("directory /opt/packs/local"),
        "{installed_dir}"
    );
}

#[test]
fn all_pack_origins_render_in_updated() {
    let archive_sha = ContentHash::from_static(
        "abcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890",
    );
    let archive_origin = PackOrigin::Archive {
        source: "https://example.com/pack.tar.gz".to_string(),
        directory: None,
        archive_sha256: archive_sha,
    };
    let dir_origin = PackOrigin::Directory {
        path: PathBuf::from("/opt/packs/local"),
    };
    let git_origin = PackOrigin::Git {
        source: "https://github.com/acme/lint".to_string(),
        directory: None,
        r#ref: "v1.2.0".to_string(),
        commit: CommitSha::from_static("3f9c2e1a0b4d5c6e7f8091a2b3c4d5e6f7a8b9c0"),
    };
    let pack = "acme/lint".parse::<PackRef>().expect("pack ref");
    let look = Markdown.look();
    let updated_archive = Markdown.draw(
        &Updated {
            pack: &pack,
            to: "https://example.com/pack.tar.gz",
            origin: &archive_origin,
        }
        .document(&look),
    );
    assert!(
        updated_archive.contains("archive sha256:abcdef123456"),
        "{updated_archive}"
    );
    let updated_dir = Markdown.draw(
        &Updated {
            pack: &pack,
            to: "/opt/packs/local",
            origin: &dir_origin,
        }
        .document(&look),
    );
    assert!(updated_dir.contains("directory"), "{updated_dir}");
    let updated_git = Markdown.draw(
        &Updated {
            pack: &pack,
            to: "v1.2.0",
            origin: &git_origin,
        }
        .document(&look),
    );
    assert!(updated_git.contains("3f9c2e1a0b4d"), "{updated_git}");
}

#[test]
fn listed_renders_archive_and_directory_lock_summaries() {
    let lock_hash = ContentHash::from_static(
        "0000000000000000000000000000000000000000000000000000000000000000",
    );
    let archive_yaml = format!(
        "publisher: acme\nname: tar-pack\n\
         origin:\n  kind: archive\n  source: https://example.com/tar-pack.tgz\n  \
         archive_sha256: \"1111111111111111111111111111111111111111111111111111111111111111\"\n\
         content_hash: \"{}\"\n",
        lock_hash
    );
    let dir_yaml = format!(
        "publisher: acme\nname: dir-pack\n\
         origin:\n  kind: directory\n  path: /opt/packs/dir-pack\n\
         content_hash: \"{}\"\n",
        lock_hash
    );
    let listed = Listed::Locked {
        scope: PackScope::Project,
        packs: vec![
            VendoredPack {
                pack: "acme/tar-pack".parse().expect("pack ref"),
                locked: yunta_core::yaml::parse(&archive_yaml).expect("archive lock entry"),
                tree: VendoredTree::AsLocked,
                shadowed: false,
            },
            VendoredPack {
                pack: "acme/dir-pack".parse().expect("pack ref"),
                locked: yunta_core::yaml::parse(&dir_yaml).expect("dir lock entry"),
                tree: VendoredTree::AsLocked,
                shadowed: false,
            },
        ],
        lock: ".yunta/yunta.lock".to_string(),
    };
    let drawn = Markdown.draw(&listed.document(&Markdown.look()));
    assert!(
        drawn.contains("archive (sha256:111111111111), as its lock records it"),
        "{drawn}"
    );
    assert!(
        drawn.contains("directory (/opt/packs/dir-pack), as its lock records it"),
        "{drawn}"
    );
}
