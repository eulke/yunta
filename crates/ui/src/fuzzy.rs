//! Fuzzy search and ranking powered by `nucleo-matcher`.
//!
//! Reuses a thread-local `Matcher` slab so rendering frames avoid repeated
//! heap allocations, preserves exact canonical ordering on empty queries,
//! and ranks non-empty queries by best fuzzy score (descending), breaking
//! ties by original index.

use std::cell::RefCell;
use std::cmp::Reverse;

use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};

thread_local! {
    static REUSED_MATCHER: RefCell<Matcher> = RefCell::new(Matcher::new(Config::DEFAULT));
}

/// Filters and ranks `items` against `query` using `nucleo-matcher` smart-case fuzzy scoring.
///
/// When `query.trim()` is empty, returns all items in their original order.
/// Otherwise scores each item across every string returned by `fields` (plus the
/// space-joined combined text so multi-word queries match across fields) and returns
/// matches sorted by descending score with ties preserving original order.
#[must_use]
pub fn fuzzy_rank<T, F>(items: Vec<T>, query: &str, mut fields: F) -> Vec<T>
where
    F: FnMut(&T) -> Vec<String>,
{
    let q = query.trim();
    if q.is_empty() {
        return items;
    }

    let pattern = Pattern::parse(q, CaseMatching::Smart, Normalization::Smart);
    REUSED_MATCHER.with(|cell| {
        let mut matcher = cell.borrow_mut();
        let mut buf = Vec::new();
        let mut scored: Vec<(u32, usize, T)> = Vec::new();

        for (idx, item) in items.into_iter().enumerate() {
            let candidate_fields = fields(&item);
            let mut best: Option<u32> = None;
            for field in &candidate_fields {
                if field.is_empty() {
                    continue;
                }
                buf.clear();
                let hay = Utf32Str::new(field, &mut buf);
                if let Some(score) = pattern.score(hay, &mut matcher) {
                    best = Some(best.map_or(score, |cur| cur.max(score)));
                }
            }
            if candidate_fields.len() > 1 {
                let joined = candidate_fields.join(" ");
                buf.clear();
                let hay = Utf32Str::new(&joined, &mut buf);
                if let Some(score) = pattern.score(hay, &mut matcher) {
                    best = Some(best.map_or(score, |cur| cur.max(score)));
                }
            }
            if let Some(score) = best {
                scored.push((score, idx, item));
            }
        }

        scored.sort_by_key(|(score, idx, _)| (Reverse(*score), *idx));
        scored.into_iter().map(|(_, _, item)| item).collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_query_preserves_exact_order_and_non_empty_ranks_fuzzy_matches() {
        let items = vec!["alpha-build", "payments-service", "api-gateway", "payroll"];
        assert_eq!(
            fuzzy_rank(items.clone(), "   ", |s| vec![(*s).to_string()]),
            items
        );

        let ranked = fuzzy_rank(items.clone(), "pmt", |s| vec![(*s).to_string()]);
        assert_eq!(ranked, vec!["payments-service"]);

        let multi = fuzzy_rank(
            vec![
                ("run-1", "payments", "waiting"),
                ("run-2", "payments", "finished"),
                ("run-3", "billing", "waiting"),
            ],
            "pay wait",
            |t| vec![t.0.to_string(), t.1.to_string(), t.2.to_string()],
        );
        assert_eq!(multi, vec![("run-1", "payments", "waiting")]);
    }
}
