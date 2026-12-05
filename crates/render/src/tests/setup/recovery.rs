//! Unit tests for in-flight setup fetch and `PackOutOfReach` details page.

use surco::glyphs::Glyphs;
use surco::surface::{Surface, Terminal};
use yunta_core::{Detected, PackRef};

use super::{at, rows, GIT_UNREACHABLE};
use crate::page::{
    Candidates, CommitsAs, OfferedPack, PackOutOfReach, Page, Pointed, RepositoryPast, Setup,
};

#[test]
fn fetching_offered_pack_and_out_of_reach_detail_page_render_cleanly() {
    let pack = "yunta/fragua".parse::<PackRef>().expect("a pack");
    let detected = Detected::default();
    let setup = Setup {
        past: Some(RepositoryPast::NeverUsed),
        name: "web",
        base_branch: "main",
        detected: &detected,
        committer: CommitsAs::Named("Marta Ruiz"),
        pack: Some(OfferedPack::Fetching(&pack)),
        probed: &[],
        roles: &[],
        pointed: Some(Pointed::Write),
    };
    let drawn = rows(&setup, at(92, Glyphs::Unicode), Candidates::Every).join("\n");
    assert!(drawn.contains("yunta/fragua, fetching"), "{drawn}");
    assert_eq!(setup.writes(), "write .yunta/config.yaml");

    let details = PackOutOfReach {
        pack: &pack,
        why: GIT_UNREACHABLE,
    };
    let look = at(78, Glyphs::Unicode);
    let rendered = Terminal::on(look).draw(&details.document(&look));
    assert!(rendered.contains("pack yunta/fragua"), "{rendered}");
    assert!(rendered.contains("out of reach"), "{rendered}");
    assert!(
        rendered.contains("Please make sure you have the correct access rights"),
        "{rendered}"
    );
    assert!(rendered.contains("packs.mirrors"), "{rendered}");
    assert!(rendered.contains("pack.tar.gz"), "{rendered}");
    assert!(rendered.contains("unpacked-pack"), "{rendered}");
}
