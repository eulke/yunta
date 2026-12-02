//! How Yunta speaks MCP: what every MCP result it serves is shaped like.
//!
//! Two servers answer MCP: the per-run tool listener the engine starts for
//! one session, and the control plane `yunta-mcp` answers on whatever
//! transport an interface serves it (`yunta mcp`, stdio). Both
//! announce the same set of protocol revisions, so both owe their clients
//! the same result shape, and the decision lives below both rather than
//! once per server: a second copy is a second chance for one of them to
//! drift out of the era its own clients speak. A crate of its own, so a
//! server reads the shape without reaching into the other's.

pub use rmcp::model::{
    CacheScope, ListResourcesResult, ListToolsResult, ReadResourceRequestParams,
    ReadResourceResult, Resource, ResourceContents, Tool,
};

/// `tools`, as a list result every client this server admits to serving
/// can read.
///
/// Revision `2026-07-28` makes the cache hints mandatory on every list
/// result: a client of that era validates the shape and drops the whole
/// list when one is missing, which leaves the session holding no tool at
/// all. A client of an earlier revision ignores a field it does not
/// know, so this one shape answers both eras and neither server has to
/// ask which one it is talking to.
///
/// `ttl_ms: 0` says the list is stale the moment it is read: it is built
/// per session and per node, so a client that caches must re-ask rather
/// than reuse another session's tools. `private` because the list names
/// what one authenticated caller may do, and a shared cache must never
/// hand it to a different one.
pub fn tool_list(tools: Vec<Tool>) -> ListToolsResult {
    ListToolsResult::with_all_items(tools)
        .with_ttl_ms(0)
        .with_cache_scope(CacheScope::Private)
}

/// `resources`, as a list result with immediate-staleness and private-scope
/// cache hints for per-session resources.
pub fn resource_list(resources: Vec<Resource>) -> ListResourcesResult {
    ListResourcesResult::with_all_items(resources)
        .with_ttl_ms(0)
        .with_cache_scope(CacheScope::Private)
}

/// `contents`, as a read-resource result with immediate-staleness and
/// private-scope cache hints for per-session resources.
pub fn resource_read(contents: Vec<ResourceContents>) -> ReadResourceResult {
    ReadResourceResult::new(contents)
        .with_ttl_ms(0)
        .with_cache_scope(CacheScope::Private)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resource_list_and_read_carry_private_zero_ttl_cache_hints() {
        let listed = resource_list(vec![Resource::new(
            "skill://demo/SKILL.md",
            "demo/SKILL.md",
        )]);
        assert_eq!(listed.resources.len(), 1);
        assert_eq!(listed.ttl_ms, Some(0));
        assert_eq!(listed.cache_scope, Some(CacheScope::Private));

        let read = resource_read(vec![ResourceContents::text(
            "body",
            "skill://demo/SKILL.md",
        )]);
        assert_eq!(read.contents.len(), 1);
        assert_eq!(read.ttl_ms, Some(0));
        assert_eq!(read.cache_scope, Some(CacheScope::Private));
    }
}
