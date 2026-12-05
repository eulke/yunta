//! See [`super`]. What a setup shows when the pack it offers is out of reach:
//! the full error returned by the fetch and concrete ways to install on offline
//! or restricted networks.

use surco::components::{Fields, Furrow, Headline, Marked, Said};
use surco::doc::{Block, Doc};
use surco::glyphs::Mark;
use surco::look::Look;
use yunta_core::step::{Arg, NextStep};
use yunta_core::{PackRef, PackScope};

use crate::page::Page;

/// Full error details and recovery options for an unreachable setup pack.
pub struct PackOutOfReach<'a> {
    pub pack: &'a PackRef,
    pub why: &'a str,
}

impl Page for PackOutOfReach<'_> {
    fn document(&self, _look: &Look) -> Doc {
        let details: Vec<String> = self
            .why
            .lines()
            .map(str::trim_end)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect();
        let details = match details.is_empty() {
            true => vec!["fetch failed with no details".to_string()],
            false => details,
        };
        let add = |src: &str| {
            crate::command::line(&NextStep::PackAdd {
                source: Arg::Given(src.to_string()),
                scope: PackScope::Project,
            })
        };
        let ways = Fields::new()
            .push_if(
                "mirrors",
                "set packs.mirrors in ~/.yunta/config.yaml or /etc/yunta/config.yaml",
            )
            .push_if("archive", add("/path/to/pack.tar.gz"))
            .push_if("https archive", add("https://.../pack.tar.gz"))
            .push_if("directory", add("/path/to/unpacked-pack"));
        Doc::new()
            .with(Headline::new(
                Mark::Caution,
                format!("pack {}", self.pack),
                "out of reach",
            ))
            .with(Furrow(Vec::new()))
            .with(Marked {
                mark: Mark::Caution,
                items: details,
            })
            .with(Block::Heading("ways to install".to_string()))
            .with(Said(vec![
                "Write .yunta/config.yaml alone now, or install the pack from a mirror, \
                 archive, or local directory:"
                    .to_string(),
            ]))
            .with(ways)
    }
}
