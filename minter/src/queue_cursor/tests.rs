use super::QueueCursor;
use std::collections::{BTreeMap, BTreeSet};

fn queue(keys: impl IntoIterator<Item = u64>) -> BTreeMap<u64, ()> {
    keys.into_iter().map(|key| (key, ())).collect()
}

fn keys(cursor: &mut QueueCursor<u64>, queue: &BTreeMap<u64, ()>, limit: usize) -> Vec<u64> {
    cursor
        .round(queue, limit)
        .into_iter()
        .map(|(key, _)| *key)
        .collect()
}

#[test]
fn should_start_at_the_first_entry_and_respect_the_limit() {
    let queue = queue([1, 2, 3]);
    let mut cursor = QueueCursor::new();
    assert_eq!(keys(&mut cursor, &queue, 2), [1, 2]);
    assert_eq!(keys(&mut cursor, &queue, 10), [1, 2, 3]);
    assert!(keys(&mut cursor, &queue, 0).is_empty());
    assert!(keys(&mut cursor, &BTreeMap::new(), 10).is_empty());
}

#[test]
fn should_continue_after_the_last_key_and_wrap_without_duplicates() {
    let queue = queue([1, 2, 3, 4, 5]);
    let mut cursor = QueueCursor::new();
    cursor.advance(3);
    assert_eq!(keys(&mut cursor, &queue, 3), [4, 5, 1]);
    assert_eq!(keys(&mut cursor, &queue, 10), [4, 5, 1, 2, 3]);
    cursor.advance(5);
    assert_eq!(keys(&mut cursor, &queue, 2), [1, 2]);
}

#[test]
fn should_continue_after_a_removed_key_and_defer_higher_new_entries() {
    let mut queue = queue([1, 2, 4, 5]);
    let mut cursor = QueueCursor::new();
    cursor.advance(3);
    assert_eq!(keys(&mut cursor, &queue, 2), [4, 5]);
    queue.insert(3, ());
    queue.insert(6, ());
    assert_eq!(keys(&mut cursor, &queue, 10), [4, 5, 1, 2, 3]);
}

#[test]
fn should_retry_older_entries_despite_higher_arrivals_between_every_round() {
    let mut queue = queue([1, 2, 3, 4]);
    let mut cursor = QueueCursor::new();
    let expected_rounds = [[1, 2], [3, 4], [1, 2], [3, 4], [5, 6], [7, 8], [1, 2]];
    for (index, expected) in expected_rounds.into_iter().enumerate() {
        let round = keys(&mut cursor, &queue, 2);
        assert_eq!(round, expected, "round {index}");
        for key in round {
            cursor.advance(key);
        }
        // A full round of higher keys arrives even though all previous entries remain.
        let next = *queue.last_key_value().unwrap().0 + 1;
        queue.insert(next, ());
        queue.insert(next + 1, ());
    }
}

#[test]
fn should_finish_a_rotation_even_if_its_boundary_entry_is_removed() {
    let mut queue = queue([1, 2, 3, 4, 5]);
    let mut cursor = QueueCursor::new();
    assert_eq!(keys(&mut cursor, &queue, 2), [1, 2]);
    cursor.advance(2);
    queue.remove(&5);
    queue.insert(6, ());

    assert_eq!(keys(&mut cursor, &queue, 2), [3, 4]);
    cursor.advance(4);
    assert_eq!(keys(&mut cursor, &queue, 10), [1, 2, 3, 4, 6]);
}

#[test]
fn should_restart_if_all_entries_after_the_cursor_in_the_rotation_are_removed() {
    let mut queue = queue([1, 2, 3, 4, 5]);
    let mut cursor = QueueCursor::new();
    assert_eq!(keys(&mut cursor, &queue, 2), [1, 2]);
    cursor.advance(2);
    for key in [3, 4, 5] {
        queue.remove(&key);
    }
    queue.insert(6, ());

    assert_eq!(keys(&mut cursor, &queue, 2), [1, 2]);
    cursor.advance(2);
    assert_eq!(keys(&mut cursor, &queue, 2), [6, 1]);
}

#[test]
fn should_admit_higher_keys_after_advancing_a_whole_wrapped_batch() {
    let mut queue = queue([1, 2, 3, 4, 5]);
    let mut cursor = QueueCursor::new();
    cursor.advance(3);
    assert_eq!(keys(&mut cursor, &queue, 3), [4, 5, 1]);
    // Finalization advances only to the last key in its selected batch.
    cursor.advance(1);
    queue.insert(6, ());
    assert_eq!(keys(&mut cursor, &queue, 10), [2, 3, 4, 5, 6, 1]);
}

#[test]
fn should_restart_from_the_first_entry_after_clear() {
    let queue = queue([1, 2, 3]);
    let mut cursor = QueueCursor::new();
    cursor.advance(2);
    cursor.clear();
    assert_eq!(keys(&mut cursor, &queue, 2), [1, 2]);
}

#[test]
fn should_visit_every_entry_within_one_rotation_for_sparse_queues() {
    for mask in 0u16..256 {
        let queue = queue(
            (0..8)
                .filter(|key| mask & (1 << key) != 0)
                .map(|key| key * 3),
        );
        for limit in 1..=10 {
            for start in 0..=25 {
                let mut cursor = QueueCursor::new();
                cursor.advance(start);
                let mut seen = BTreeSet::new();
                for _ in 0..queue.len().div_ceil(limit) {
                    let round = keys(&mut cursor, &queue, limit);
                    assert_eq!(round.len(), queue.len().min(limit));
                    assert_eq!(round.iter().collect::<BTreeSet<_>>().len(), round.len());
                    if let Some(last) = round.last() {
                        cursor.advance(*last);
                    }
                    seen.extend(round);
                }
                assert_eq!(seen, queue.keys().copied().collect());
            }
        }
    }
}
