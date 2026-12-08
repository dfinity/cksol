//! Bounded queue selection that continues past entries which need to be retried.

use std::{
    collections::BTreeMap,
    ops::Bound::{self, Excluded, Unbounded},
};

#[cfg(test)]
mod tests;

/// The last selected key. This cursor is transient and resets after an upgrade.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct QueueCursor<K>(Option<K>);

impl<K> Default for QueueCursor<K> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K> QueueCursor<K> {
    pub const fn new() -> Self {
        Self(None)
    }

    pub fn clear(&mut self) {
        self.0 = None;
    }
}

impl<K: Copy + Ord> QueueCursor<K> {
    /// Selects at most `limit` entries after the cursor, wrapping once.
    pub fn round<'a, V>(
        &self,
        queue: &'a impl KeyRange<K, V>,
        limit: usize,
    ) -> Vec<(&'a K, &'a V)> {
        let start = self.0.map_or(Unbounded, Excluded);
        queue
            .range_from(start)
            .chain(queue.range_from(Unbounded))
            .take(queue.len().min(limit))
            .collect()
    }

    pub fn advance(&mut self, key: K) {
        self.0 = Some(key);
    }
}

/// A queue ordered by key. Ranges yield entries in ascending key order, and
/// `len` reports the number of entries in the full queue.
pub(crate) trait KeyRange<K, V> {
    fn range_from<'a>(&'a self, start: Bound<K>) -> impl Iterator<Item = (&'a K, &'a V)>
    where
        K: 'a,
        V: 'a;
    fn len(&self) -> usize;
}

impl<K: Ord, V> KeyRange<K, V> for BTreeMap<K, V> {
    fn range_from<'a>(&'a self, start: Bound<K>) -> impl Iterator<Item = (&'a K, &'a V)>
    where
        K: 'a,
        V: 'a,
    {
        self.range((start, Unbounded))
    }

    fn len(&self) -> usize {
        BTreeMap::len(self)
    }
}
