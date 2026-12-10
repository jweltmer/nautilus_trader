// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2026 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
//
//  Unless required by applicable law or agreed to in writing, software
//  distributed under the License is distributed on an "AS IS" BASIS,
//  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
//  See the License for the specific language governing permissions and
//  limitations under the License.
// -------------------------------------------------------------------------------------------------

//! A bounded FIFO deque that automatically evicts the oldest entry when at capacity.

use std::collections::VecDeque;

use nautilus_core::correctness::{CorrectnessResultExt, FAILED};

use super::config::check_cache_data_capacity;

/// The first allocation of a growing [`BoundedVecDeque`], capped at its capacity.
///
/// std uses the same minimum for elements up to 1 KiB.
const MIN_ALLOCATION: usize = 4;

/// A bounded deque that maintains at most `capacity` elements.
///
/// Uses a `VecDeque` internally with runtime-configured capacity, allocating storage as elements
/// arrive, up to `capacity`.
/// At capacity, `push_front` and `insert` evict the oldest entry (back).
#[derive(Clone, Debug)]
pub(super) struct BoundedVecDeque<T> {
    inner: VecDeque<T>,
    capacity: usize,
}

impl<T> BoundedVecDeque<T> {
    /// Creates a new [`BoundedVecDeque`] with the given maximum capacity.
    ///
    /// # Panics
    ///
    /// Panics if `capacity` is outside `[1, 1_000_000]`.
    #[must_use]
    pub(super) fn new(capacity: usize) -> Self {
        check_cache_data_capacity(capacity, stringify!(capacity)).expect_display(FAILED);

        Self {
            inner: VecDeque::new(),
            capacity,
        }
    }

    /// Makes room for one more element, doubling storage up to `capacity` rather than past it.
    ///
    /// Left to itself, `VecDeque` doubles past the bound: a deque capped at 10,000 would grow to
    /// 16,384 slots. The bound relies on `reserve_exact` allocating exactly what it is asked for,
    /// which std implements but does not guarantee.
    fn reserve_one(&mut self) {
        let len = self.inner.len();

        if len == self.inner.capacity() {
            let target = len.saturating_mul(2).max(MIN_ALLOCATION).min(self.capacity);
            self.inner.reserve_exact(target - len);
        }
    }

    /// Pushes an item to the front. If at capacity, the oldest item (back) is evicted.
    pub(super) fn push_front(&mut self, item: T) {
        if self.inner.len() >= self.capacity {
            self.inner.pop_back();
        } else {
            self.reserve_one();
        }

        self.inner.push_front(item);
    }

    /// Replaces the front (newest) element in place without changing the length.
    ///
    /// Does nothing when the deque is empty.
    pub(super) fn replace_front(&mut self, item: T) {
        if let Some(front) = self.inner.front_mut() {
            *front = item;
        }
    }

    /// Returns the index of the first element for which `predicate` is false.
    #[must_use]
    pub(super) fn partition_point<P>(&self, predicate: P) -> usize
    where
        P: FnMut(&T) -> bool,
    {
        self.inner.partition_point(predicate)
    }

    /// Replaces the element at `index` in place without changing the length.
    ///
    /// Does nothing when `index` is out of bounds.
    pub(super) fn replace(&mut self, index: usize, item: T) {
        if let Some(slot) = self.inner.get_mut(index) {
            *slot = item;
        }
    }

    /// Inserts an item at `index`, shifting following items toward the back.
    ///
    /// If at capacity, the oldest item (back) is evicted, which may be `item` itself.
    ///
    /// # Panics
    ///
    /// Panics if `index` is greater than the number of elements.
    pub(super) fn insert(&mut self, index: usize, item: T) {
        let len = self.inner.len();
        assert!(index <= len, "index {index} out of bounds for len {len}");

        if len >= self.capacity {
            // A full deque evicts the oldest item, which is the new item at the back
            if index == len {
                return;
            }

            self.inner.pop_back();
        } else {
            self.reserve_one();
        }

        self.inner.insert(index, item);
    }

    /// Returns the number of elements.
    #[must_use]
    pub(super) fn len(&self) -> usize {
        self.inner.len()
    }

    /// Returns a reference to the front (newest) element.
    #[must_use]
    pub(super) fn front(&self) -> Option<&T> {
        self.inner.front()
    }

    /// Returns a reference to the element at the given index.
    #[must_use]
    pub(super) fn get(&self, index: usize) -> Option<&T> {
        self.inner.get(index)
    }

    /// Returns an iterator over the elements.
    pub(super) fn iter(&self) -> std::collections::vec_deque::Iter<'_, T> {
        self.inner.iter()
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use rstest::rstest;

    use super::*;
    use crate::cache::config::MAX_CACHE_DATA_CAPACITY;

    #[rstest]
    fn test_new_deque_is_empty_with_correct_capacity() {
        let deque: BoundedVecDeque<i32> = BoundedVecDeque::new(100);

        assert_eq!(deque.len(), 0);
        assert_eq!(deque.front(), None);
        assert_eq!(deque.get(0), None);
    }

    #[rstest]
    #[should_panic(expected = "invalid usize for 'capacity' not in range")]
    fn test_new_rejects_zero_capacity() {
        let _deque: BoundedVecDeque<i32> = BoundedVecDeque::new(0);
    }

    #[rstest]
    #[should_panic(expected = "invalid usize for 'capacity' not in range")]
    fn test_new_rejects_oversized_capacity() {
        let _deque: BoundedVecDeque<i32> = BoundedVecDeque::new(MAX_CACHE_DATA_CAPACITY + 1);
    }

    #[rstest]
    fn test_new_accepts_maximum_capacity_without_allocating() {
        let deque: BoundedVecDeque<i32> = BoundedVecDeque::new(MAX_CACHE_DATA_CAPACITY);

        assert_eq!(deque.inner.capacity(), 0);
    }

    #[rstest]
    #[case(1, false, vec![1])]
    #[case(3, false, vec![3])]
    #[case(8, false, vec![4, 8])]
    #[case(100, false, vec![4, 8, 16, 32, 64, 100])]
    #[case(
        10_000,
        false,
        vec![4, 8, 16, 32, 64, 128, 256, 512, 1_024, 2_048, 4_096, 8_192, 10_000],
    )]
    #[case(1, true, vec![1])]
    #[case(100, true, vec![4, 8, 16, 32, 64, 100])]
    fn test_allocation_doubles_up_to_capacity(
        #[case] capacity: usize,
        #[case] by_insert: bool,
        #[case] expected: Vec<usize>,
    ) {
        let mut deque = BoundedVecDeque::new(capacity);
        let mut allocations = Vec::new();

        for i in 0..capacity * 2 {
            if by_insert {
                deque.insert(0, i);
            } else {
                deque.push_front(i);
            }

            if allocations.last() != Some(&deque.inner.capacity()) {
                allocations.push(deque.inner.capacity());
            }
        }

        assert_eq!(allocations, expected);
        assert_eq!(deque.len(), capacity);
    }

    #[rstest]
    fn test_push_front_maintains_newest_first_ordering() {
        let mut deque = BoundedVecDeque::new(5);
        for i in 1..=5 {
            deque.push_front(i * 10);
        }

        assert_eq!(deque.len(), 5);
        assert_eq!(deque.front(), Some(&50)); // newest
        assert_eq!(deque.get(0), Some(&50));
        assert_eq!(deque.get(1), Some(&40));
        assert_eq!(deque.get(2), Some(&30));
        assert_eq!(deque.get(3), Some(&20));
        assert_eq!(deque.get(4), Some(&10)); // oldest
        assert_eq!(deque.get(5), None); // out of bounds

        let items: Vec<_> = deque.iter().copied().collect();
        assert_eq!(items, vec![50, 40, 30, 20, 10]);
    }

    #[rstest]
    fn test_eviction_drops_oldest_and_preserves_order() {
        let mut deque = BoundedVecDeque::new(3);

        // Fill to capacity: front=[30, 20, 10]=back
        deque.push_front(10);
        deque.push_front(20);
        deque.push_front(30);
        assert_eq!(deque.len(), 3);

        // Push 40: evicts 10 (oldest) -> front=[40, 30, 20]=back
        deque.push_front(40);
        assert_eq!(deque.len(), 3);
        assert_eq!(deque.front(), Some(&40));
        let items: Vec<_> = deque.iter().copied().collect();
        assert_eq!(items, vec![40, 30, 20]);

        // Push 50: evicts 20 -> front=[50, 40, 30]=back
        deque.push_front(50);
        assert_eq!(deque.len(), 3);
        let items: Vec<_> = deque.iter().copied().collect();
        assert_eq!(items, vec![50, 40, 30]);

        // Push 60: evicts 30 -> front=[60, 50, 40]=back
        deque.push_front(60);
        assert_eq!(deque.len(), 3);
        let items: Vec<_> = deque.iter().copied().collect();
        assert_eq!(items, vec![60, 50, 40]);
    }

    #[rstest]
    fn test_capacity_one_always_holds_latest() {
        let mut deque = BoundedVecDeque::new(1);
        for i in 1..=100 {
            deque.push_front(i);
            assert_eq!(deque.len(), 1);
            assert_eq!(deque.front(), Some(&i));
        }
    }

    #[rstest]
    fn test_len_never_exceeds_capacity_under_sustained_load() {
        let capacity = 50;
        let mut deque = BoundedVecDeque::new(capacity);
        for i in 0..10_000 {
            deque.push_front(i);
            assert!(
                deque.len() <= capacity,
                "len {} exceeded capacity {} after {} pushes",
                deque.len(),
                capacity,
                i + 1,
            );
        }

        assert_eq!(deque.len(), capacity);
        assert_eq!(deque.front(), Some(&9_999));
        assert_eq!(deque.iter().last(), Some(&(10_000 - capacity as i32)));
    }

    #[rstest]
    fn test_partition_point_returns_first_index_failing_predicate() {
        let mut deque = BoundedVecDeque::new(5);
        for i in 1..=5 {
            deque.push_front(i * 10);
        }
        // front=[50, 40, 30, 20, 10]=back

        assert_eq!(deque.partition_point(|&item| item > 35), 2);
        // an equal item fails a strictly-greater predicate at its own index
        assert_eq!(deque.partition_point(|&item| item > 40), 1);
        assert_eq!(deque.partition_point(|&item| item > 50), 0);
        assert_eq!(deque.partition_point(|&item| item > 0), 5);
    }

    #[rstest]
    fn test_replace_updates_element_in_place() {
        let mut deque = BoundedVecDeque::new(5);
        for i in 1..=3 {
            deque.push_front(i * 10);
        }
        // front=[30, 20, 10]=back

        deque.replace(1, 99);

        let items: Vec<_> = deque.iter().copied().collect();
        assert_eq!(items, vec![30, 99, 10]);
        assert_eq!(deque.len(), 3);

        // out of bounds leaves the deque unchanged
        deque.replace(3, 77);
        let items: Vec<_> = deque.iter().copied().collect();
        assert_eq!(items, vec![30, 99, 10]);
    }

    #[rstest]
    fn test_insert_shifts_following_items_toward_back() {
        let mut deque = BoundedVecDeque::new(6);
        for i in 1..=4 {
            deque.push_front(i * 10);
        }
        // front=[40, 30, 20, 10]=back

        deque.insert(2, 25);
        // an equal item inserts before existing equals
        deque.insert(2, 25);

        let items: Vec<_> = deque.iter().copied().collect();
        assert_eq!(items, vec![40, 30, 25, 25, 20, 10]);
        assert_eq!(deque.len(), 6);
    }

    #[rstest]
    fn test_insert_at_capacity_evicts_oldest() {
        let mut deque = BoundedVecDeque::new(3);
        for i in 1..=3 {
            deque.push_front(i * 10);
        }
        // front=[30, 20, 10]=back

        deque.insert(1, 25);

        let items: Vec<_> = deque.iter().copied().collect();
        assert_eq!(items, vec![30, 25, 20]);
        assert_eq!(deque.len(), 3);
    }

    #[rstest]
    fn test_insert_at_capacity_evicts_before_inserting() {
        let mut deque = BoundedVecDeque::new(100);
        for i in 0..100 {
            deque.push_front(i * 10);
        }
        // front=[990, ..., 0]=back
        let allocated = deque.inner.capacity();

        deque.insert(50, 495);
        deque.insert(100, 1);

        let mut expected: Vec<_> = (1..100).rev().map(|i| i * 10).collect();
        expected.insert(50, 495);
        let items: Vec<_> = deque.iter().copied().collect();
        assert_eq!(items, expected);
        assert_eq!(deque.inner.capacity(), allocated);
    }

    #[rstest]
    fn test_insert_beyond_len_at_capacity_panics_before_any_change() {
        let mut deque = BoundedVecDeque::new(2);
        deque.push_front(1);
        deque.push_front(2);

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            deque.insert(3, 0);
        }));

        let message = result.unwrap_err().downcast::<String>().unwrap();
        assert_eq!(*message, "index 3 out of bounds for len 2");
        let items: Vec<_> = deque.iter().copied().collect();
        assert_eq!(items, vec![2, 1]);
    }

    proptest! {
        #[rstest]
        fn prop_len_never_exceeds_capacity(
            capacity in 1_usize..64,
            items in proptest::collection::vec(any::<u16>(), 0..256),
        ) {
            let mut deque = BoundedVecDeque::new(capacity);

            for item in items {
                deque.push_front(item);
                prop_assert!(deque.len() <= capacity);
            }
        }

        #[rstest]
        fn prop_retains_latest_items_in_newest_first_order(
            capacity in 1_usize..64,
            items in proptest::collection::vec(any::<u16>(), 0..256),
        ) {
            let mut deque = BoundedVecDeque::new(capacity);
            for item in &items {
                deque.push_front(*item);
            }

            let actual: Vec<_> = deque.iter().copied().collect();
            let expected: Vec<_> = items.iter().rev().take(capacity).copied().collect();

            prop_assert_eq!(actual, expected);
        }

        #[rstest]
        fn prop_storage_never_exceeds_capacity(
            capacity in 1_usize..64,
            ops in proptest::collection::vec((any::<bool>(), any::<usize>()), 0..256),
        ) {
            let mut deque = BoundedVecDeque::new(capacity);
            let mut model = Vec::new();

            for (item, (by_insert, seed)) in ops.into_iter().enumerate() {
                if by_insert {
                    let index = seed % (deque.len() + 1);
                    deque.insert(index, item);
                    model.insert(index, item);
                } else {
                    deque.push_front(item);
                    model.insert(0, item);
                }
                model.truncate(capacity);

                prop_assert!(deque.iter().eq(model.iter()));
                prop_assert!(deque.inner.capacity() <= capacity);
            }
        }
    }
}
