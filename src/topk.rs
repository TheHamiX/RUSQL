use std::cmp::Ordering;
use std::collections::BinaryHeap;

/// Orders fallible input, optionally retaining only its first `retain` items.
///
/// Equal items preserve encounter order. Every input item is evaluated until
/// the first error, including when retention is zero or an item is discarded.
/// The comparator must define a total order, as required by slice sorting.
pub(crate) fn ordered_limit<T, E, F>(
    items: impl IntoIterator<Item = Result<T, E>>,
    compare: F,
    retain: Option<usize>,
) -> Result<Vec<T>, E>
where
    F: Fn(&T, &T) -> Ordering,
{
    let Some(retain) = retain else {
        let mut ordered = items.into_iter().collect::<Result<Vec<_>, _>>()?;
        ordered.sort_by(compare);
        return Ok(ordered);
    };

    if retain == 0 {
        for item in items {
            item?;
        }
        return Ok(Vec::new());
    }

    // Grow only for actual input: a caller-provided bound may be usize::MAX.
    let mut heap = BinaryHeap::new();
    for (ordinal, item) in items.into_iter().enumerate() {
        let entry = HeapEntry {
            value: item?,
            ordinal,
            compare: &compare,
        };
        if heap.len() < retain {
            heap.push(entry);
        } else if heap.peek().is_some_and(|worst| entry < *worst) {
            // The max heap puts the last (worst) retained item at its root.
            *heap.peek_mut().expect("a full nonzero heap is nonempty") = entry;
        }
    }

    Ok(heap
        .into_sorted_vec()
        .into_iter()
        .map(|entry| entry.value)
        .collect())
}

struct HeapEntry<'a, T, F> {
    value: T,
    ordinal: usize,
    compare: &'a F,
}

impl<T, F> PartialEq for HeapEntry<'_, T, F>
where
    F: Fn(&T, &T) -> Ordering,
{
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl<T, F> Eq for HeapEntry<'_, T, F> where F: Fn(&T, &T) -> Ordering {}

impl<T, F> PartialOrd for HeapEntry<'_, T, F>
where
    F: Fn(&T, &T) -> Ordering,
{
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<T, F> Ord for HeapEntry<'_, T, F>
where
    F: Fn(&T, &T) -> Ordering,
{
    fn cmp(&self, other: &Self) -> Ordering {
        (self.compare)(&self.value, &other.value).then_with(|| self.ordinal.cmp(&other.ordinal))
    }
}

#[cfg(test)]
mod tests {
    use super::ordered_limit;
    use std::cell::Cell;
    use std::cmp::{Ordering, Reverse};
    use std::rc::Rc;

    #[derive(Debug, PartialEq, Eq)]
    struct Row {
        key: i32,
        label: &'static str,
    }

    fn rows() -> impl Iterator<Item = Result<Row, &'static str>> {
        [(2, "a"), (1, "b"), (2, "c"), (0, "d"), (1, "e"), (1, "f")]
            .into_iter()
            .map(|(key, label)| Ok(Row { key, label }))
    }

    #[test]
    fn bounded_order_keeps_earliest_equal_keys_at_the_cutoff() {
        let actual = ordered_limit(rows(), |a, b| a.key.cmp(&b.key), Some(4)).unwrap();
        let labels: Vec<_> = actual.into_iter().map(|row| row.label).collect();
        assert_eq!(labels, ["d", "b", "e", "f"]);
    }

    #[test]
    fn full_order_is_stable_without_requiring_ord_or_clone() {
        let actual = ordered_limit(rows(), |a, b| a.key.cmp(&b.key), None).unwrap();
        let labels: Vec<_> = actual.into_iter().map(|row| row.label).collect();
        assert_eq!(labels, ["d", "b", "e", "f", "a", "c"]);
    }

    #[test]
    fn all_equal_keys_keep_the_first_encountered_items() {
        let actual =
            ordered_limit((0..100).map(Ok::<_, ()>), |_, _| Ordering::Equal, Some(3)).unwrap();
        assert_eq!(actual, [0, 1, 2]);
    }

    #[test]
    fn zero_retention_consumes_successful_input_without_comparing() {
        let consumed = Cell::new(0);
        let items = (0..20).map(|value| {
            consumed.set(consumed.get() + 1);
            Ok::<_, ()>(value)
        });
        let actual = ordered_limit(
            items,
            |_, _| panic!("zero retention compared rows"),
            Some(0),
        )
        .unwrap();
        assert!(actual.is_empty());
        assert_eq!(consumed.get(), 20);
    }

    #[test]
    fn late_errors_survive_zero_or_satisfied_retention() {
        for retain in [Some(0), Some(2), None] {
            let consumed = Cell::new(0);
            let items = [Ok(1), Ok(2), Ok(99), Err("late error")]
                .into_iter()
                .inspect(|_| consumed.set(consumed.get() + 1));
            let actual = ordered_limit(items, i32::cmp, retain);
            assert_eq!(actual, Err("late error"), "retain={retain:?}");
            assert_eq!(consumed.get(), 4, "retain={retain:?}");
        }
    }

    #[test]
    fn enormous_retention_allocates_for_actual_items_only() {
        let actual =
            ordered_limit([Ok::<_, ()>(3), Ok(1), Ok(2)], i32::cmp, Some(usize::MAX)).unwrap();
        assert_eq!(actual, [1, 2, 3]);
    }

    #[test]
    fn bounded_order_matches_independent_stable_sorts_of_permutations() {
        for length in [0, 1, 2, 5, 31, 64] {
            for seed in 0..12 {
                let mut input: Vec<_> = (0..length).map(|id| (id % 5, id)).collect();
                shuffle(&mut input, seed);
                for descending in [false, true] {
                    let mut expected = input.clone();
                    if descending {
                        expected.sort_by_key(|&(key, _)| Reverse(key));
                    } else {
                        expected.sort_by_key(|&(key, _)| key);
                    }
                    for retain in [
                        None,
                        Some(0),
                        Some(1),
                        Some(2),
                        Some(7),
                        Some(17),
                        Some(64),
                        Some(65),
                        Some(usize::MAX),
                    ] {
                        let actual = ordered_limit(
                            input.iter().copied().map(Ok::<_, ()>),
                            |a, b| {
                                if descending {
                                    b.0.cmp(&a.0)
                                } else {
                                    a.0.cmp(&b.0)
                                }
                            },
                            retain,
                        )
                        .unwrap();
                        let end = retain.unwrap_or(expected.len()).min(expected.len());
                        assert_eq!(actual, expected[..end], "length={length}, seed={seed}, descending={descending}, retain={retain:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn descending_input_returns_the_smallest_ten() {
        let actual = ordered_limit((0..10_000).rev().map(Ok::<_, ()>), i32::cmp, Some(10)).unwrap();
        assert_eq!(actual, (0..10).collect::<Vec<_>>());
    }

    #[test]
    fn small_retention_uses_less_comparison_work_on_scrambled_input() {
        let mut input: Vec<_> = (0..10_000).collect();
        shuffle(&mut input, 17);
        let full_comparisons = Cell::new(0);
        let mut expected = input.clone();
        expected.sort_by(|a, b| {
            full_comparisons.set(full_comparisons.get() + 1);
            a.cmp(b)
        });
        let bounded_comparisons = Cell::new(0);
        let actual = ordered_limit(
            input.into_iter().map(Ok::<_, ()>),
            |a, b| {
                bounded_comparisons.set(bounded_comparisons.get() + 1);
                a.cmp(b)
            },
            Some(10),
        )
        .unwrap();
        assert_eq!(actual, expected[..10]);
        eprintln!(
            "scrambled n=10000 k=10: bounded={}, stable_full={}",
            bounded_comparisons.get(),
            full_comparisons.get()
        );
        assert!(bounded_comparisons.get() * 4 < full_comparisons.get());
    }

    #[test]
    fn bounded_order_drops_discarded_items_as_they_arrive() {
        struct Tracked {
            key: usize,
            live: Rc<Cell<usize>>,
        }
        impl Drop for Tracked {
            fn drop(&mut self) {
                self.live.set(self.live.get() - 1);
            }
        }
        let live = Rc::new(Cell::new(0));
        let peak = Cell::new(0);
        let input = (0..1_000).rev().map(|key| {
            live.set(live.get() + 1);
            peak.set(peak.get().max(live.get()));
            Ok::<_, ()>(Tracked {
                key,
                live: Rc::clone(&live),
            })
        });
        let actual = ordered_limit(input, |a, b| a.key.cmp(&b.key), Some(5)).unwrap();
        assert_eq!(
            actual.iter().map(|item| item.key).collect::<Vec<_>>(),
            [0, 1, 2, 3, 4]
        );
        assert_eq!(live.get(), 5);
        assert!(
            peak.get() <= 6,
            "heap retained too many items: {} live",
            peak.get()
        );
        drop(actual);
        assert_eq!(live.get(), 0);
    }

    fn shuffle<T>(items: &mut [T], mut state: u64) {
        for index in (1..items.len()).rev() {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            items.swap(index, (state % (index as u64 + 1)) as usize);
        }
    }
}
