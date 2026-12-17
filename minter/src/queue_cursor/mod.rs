//! Bounded queue selection that continues past entries which need to be retried.

use std::{
    collections::BTreeMap,
    ops::Bound::{self, Excluded, Included, Unbounded},
};

#[cfg(test)]
mod tests;

/// Transient selection position and upper bound of the current retry rotation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct QueueCursor<K> {
    last: Option<K>,
    rotation_end: Option<K>,
}

impl<K> Default for QueueCursor<K> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K> QueueCursor<K> {
    pub const fn new() -> Self {
        Self {
            last: None,
            rotation_end: None,
        }
    }

    pub fn clear(&mut self) {
        self.last = None;
        self.rotation_end = None;
    }
}

impl<K: Copy + Ord> QueueCursor<K> {
    /// Selects at most `limit` entries, wrapping once within a fixed upper key.
    /// Higher keys arriving during a rotation wait until it finishes.
    pub fn round<'a, V>(
        &mut self,
        queue: &'a impl KeyRange<K, V>,
        limit: usize,
    ) -> Vec<(&'a K, &'a V)> {
        if limit == 0 {
            return Vec::new();
        }
        // Read the largest key in case we need to start a new rotation.
        let Some((largest_key, _)) = queue.range((Unbounded, Unbounded)).next_back() else {
            // The queue is empty. Clear the cursor and return no entries.
            self.clear();
            return Vec::new();
        };
        // Find the last key still in the queue at or below the saved end key.
        // The entry at the saved end key may have been removed.
        let remaining_end = self.rotation_end.and_then(|end| {
            queue
                .range((Unbounded, Included(end)))
                .next_back()
                .map(|(key, _)| *key)
        });
        let end = match remaining_end {
            // Some keys remain after the cursor and at or below the saved end key.
            // Keep the current rotation. Higher new keys must wait.
            Some(end) if self.last.is_none_or(|last| last < end) => end,
            _ => {
                // Start a rotation if none is active or no keys remain after the cursor
                // within the saved end key.
                if self.rotation_end.is_some() {
                    // The old rotation is done. Start at the first key again.
                    self.last = None;
                }
                // Use the largest key now in the queue as the new end key.
                let end = *largest_key;
                // A batch that wrapped may have left a saved position but no end key.
                // Clear that position if no keys remain after it.
                if self.last.is_some_and(|last| last >= end) {
                    self.last = None;
                }
                end
            }
        };
        // Keep this end key between rounds until advance() finishes the rotation.
        self.rotation_end = Some(end);
        // Start after the last selected key, or at the first key if the cursor is clear.
        let start = self.last.map_or(Unbounded, Excluded);
        let suffix = queue.range((start, Included(end)));
        let batch_size = queue.len().min(limit);

        let Some(last) = self.last else {
            // Selection already starts at the first key, so there is no need to wrap.
            return suffix.take(batch_size).collect();
        };

        // Wrap only through keys at or before the starting cursor. This range does
        // not overlap the suffix, so each entry is selected at most once.
        let wrapped_prefix = queue.range((Unbounded, Included(last)));
        suffix.chain(wrapped_prefix).take(batch_size).collect()
    }

    pub fn advance(&mut self, key: K) {
        if self.rotation_end.is_some_and(|end| key >= end) {
            // Restart at the first key before selecting higher new keys.
            self.clear();
        } else {
            // Finalization advances once for the whole batch. A last key at or below
            // the previous cursor means the batch wrapped past the end key.
            if self.last.is_some_and(|last| key <= last) {
                self.rotation_end = None;
            }
            self.last = Some(key);
        }
    }
}

/// A queue ordered by key. Ranges yield entries in ascending key order, and
/// `len` reports the number of entries in the full queue.
pub(crate) trait KeyRange<K, V> {
    fn range<'a>(
        &'a self,
        bounds: (Bound<K>, Bound<K>),
    ) -> impl DoubleEndedIterator<Item = (&'a K, &'a V)>
    where
        K: 'a,
        V: 'a;
    fn len(&self) -> usize;
}

impl<K: Ord, V> KeyRange<K, V> for BTreeMap<K, V> {
    fn range<'a>(
        &'a self,
        bounds: (Bound<K>, Bound<K>),
    ) -> impl DoubleEndedIterator<Item = (&'a K, &'a V)>
    where
        K: 'a,
        V: 'a,
    {
        BTreeMap::range(self, bounds)
    }

    fn len(&self) -> usize {
        BTreeMap::len(self)
    }
}
