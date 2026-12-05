//! Verification checklist, delegated to [`surco_core::components`].

#[allow(unused_imports)]
pub use surco_core::components::{Check, Checklist, ChecklistFold as Fold, Fix, Found};

/// Adapts [`Fix::blocks`] into Yunta [`Block`](crate::doc::Block) values.
pub fn fix_blocks(fix: &Fix) -> Vec<crate::doc::Block> {
    fix.blocks()
        .into_iter()
        .filter_map(|block| match block {
            surco_core::Block::Prose(p) => Some(crate::doc::Block::Prose(p)),
            surco_core::Block::Heading(h) => Some(crate::doc::Block::Heading(h)),
            surco_core::Block::Said(s) => Some(crate::doc::Block::Said(s)),
            _ => None,
        })
        .collect()
}
