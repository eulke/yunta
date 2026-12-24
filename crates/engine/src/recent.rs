//! What the views of a run read again and again, kept in memory up to a size.
//!
//! Everything kept here is named by its content: a document by its digest, a diff by the two
//! commits it compares. So nothing kept is ever out of date, and nobody has to say that it
//! changed. What a name can point to at two moments does not belong here.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};

/// The last things read, by name. The least recently used go first when they outgrow the budget.
/// The last one read always stays, however large: asking for it twice reads it once.
pub(crate) struct Recent<K, V> {
    budget: usize,
    kept: Mutex<VecDeque<Kept<K, V>>>,
}

struct Kept<K, V> {
    name: K,
    size: usize,
    value: Arc<V>,
}

impl<K: PartialEq, V> Recent<K, V> {
    pub(crate) fn within(budget: usize) -> Self {
        Self {
            budget,
            kept: Mutex::new(VecDeque::new()),
        }
    }

    /// What `name` is, from memory or as `read` returns it with its size in bytes. A read that
    /// fails keeps nothing, so the next caller tries again.
    pub(crate) fn get<E>(
        &self,
        name: K,
        read: impl FnOnce(&K) -> Result<(V, usize), E>,
    ) -> Result<Arc<V>, E> {
        if let Some(value) = self.take_to_front(&name) {
            return Ok(value);
        }
        // Read outside the lock: one slow read holds nobody who asks for something else.
        let (value, size) = read(&name)?;
        let value = Arc::new(value);
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        if kept.iter().all(|other| other.name != name) {
            kept.push_front(Kept {
                name,
                size,
                value: Arc::clone(&value),
            });
        }
        let mut total: usize = kept.iter().map(|kept| kept.size).sum();
        while total > self.budget && kept.len() > 1 {
            total -= kept.pop_back().map_or(0, |oldest| oldest.size);
        }
        Ok(value)
    }

    fn take_to_front(&self, name: &K) -> Option<Arc<V>> {
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        let found = kept.iter().position(|kept| kept.name == *name)?;
        let used = kept.remove(found)?;
        let value = Arc::clone(&used.value);
        kept.push_front(used);
        Some(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_least_used_leaves_when_the_budget_is_spent_and_the_last_one_never_does() {
        let recent = Recent::within(10);
        let mut reads = Vec::new();
        for (name, size) in [
            ("a", 4),
            ("b", 4),
            ("a", 4),
            ("c", 4),
            ("a", 4),
            ("b", 4),
            ("big", 99),
            ("big", 99),
        ] {
            let value = recent.get(name, |name| {
                reads.push(*name);
                Ok::<_, ()>((name.len(), size))
            });
            assert_eq!(value.map(|len| *len), Ok(name.len()));
        }
        assert_eq!(reads, ["a", "b", "c", "b", "big"]);
    }

    #[test]
    fn a_failed_read_is_tried_again() {
        let recent = Recent::within(10);
        assert_eq!(recent.get("a", |_| Err("gone")), Err("gone"));
        assert_eq!(recent.get("a", |_| Ok::<_, &str>((7, 1))), Ok(Arc::new(7)));
    }
}
