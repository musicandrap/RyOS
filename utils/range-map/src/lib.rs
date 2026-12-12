//! Adapted from MankorOS

#![no_std]
#![cfg_attr(not(test), no_main)]
#![feature(map_try_insert)]
#![feature(allocator_api)]
#![feature(btreemap_alloc)]
#![feature(btree_cursors)]

use alloc::{
    alloc::{Allocator, Global},
    collections::BTreeMap,
};
use core::ops::{Add, Bound, Range};

extern crate alloc;

#[derive(Clone, Debug)]
struct Node<U, V> {
    pub end: U,
    pub value: V,
}

/// A range map that stores range as key.
///
/// # Panic
///
/// Range is clipped or range is empty.
#[derive(Clone)]
pub struct RangeMap<U: Ord + Copy + Add<usize>, V, A: Allocator + Clone = Global>(
    BTreeMap<U, Node<U, V>, A>,
);

impl<U: Ord + Copy + Add<usize, Output = U>, V> RangeMap<U, V, Global> {
    pub const fn new() -> Self {
        Self(BTreeMap::new())
    }
}

impl<U: Ord + Copy + Add<usize, Output = U>, V, A: Allocator + Clone> RangeMap<U, V, A> {
    pub const fn new_in(alloc: A) -> Self {
        Self(BTreeMap::new_in(alloc))
    }

    pub fn try_insert(&mut self, range: Range<U>, value: V) -> Result<&mut V, V> {
        debug_assert!(!range.is_empty());
        if let Some((_xstart, Node { end: xend, .. })) = self.0.range(..range.end).next_back() {
            // if this happens:
            // xstart.......xend
            //        start.........end
            if *xend > range.start {
                return Err(value);
            }
        }
        let start = range.start;
        let end = range.end;
        let node = self.0.try_insert(start, Node { end, value }).ok().unwrap();
        Ok(&mut node.value)
    }

    /// Find range which satisfies that `key` is in [start, end).
    pub fn get(&self, key: U) -> Option<&V> {
        // A point lookup needs only the predecessor of `key`. `range(..=key)`
        // also resolves the opposite range edge, which made this helper one
        // of the largest Phase2 kernel hotspots.
        let (_, Node { end, value }) = self.0.upper_bound(Bound::Included(&key)).peek_prev()?;
        if *end > key {
            return Some(value);
        }
        None
    }

    /// Find range which satisfies that `key` is in [start, end).
    pub fn get_mut(&mut self, key: U) -> Option<&mut V> {
        let value = {
            let mut cursor = self.0.upper_bound_mut(Bound::Included(&key));
            let (_, Node { end, value }) = cursor.peek_prev()?;
            if *end <= key {
                return None;
            }
            value as *mut V
        };
        // SAFETY: `value` came from the unique `&mut self` borrow above. The
        // cursor is dropped before this reference is formed, and the map is
        // neither structurally modified nor otherwise accessed afterwards.
        // The returned lifetime is therefore exactly the original map borrow.
        unsafe {
            return Some(&mut *value);
        }
    }

    /// Find range which satisfies that `key` is in [start, end).
    pub fn get_key_value(&self, key: U) -> Option<(Range<U>, &V)> {
        let (&start, Node { end, value }) =
            self.0.upper_bound(Bound::Included(&key)).peek_prev()?;
        if *end > key {
            return Some((start..*end, value));
        }
        None
    }

    /// Find range which satisfies that `key` is in [start, end).
    pub fn get_key_value_mut(&mut self, key: U) -> Option<(Range<U>, &mut V)> {
        let (start, end, value) = {
            let mut cursor = self.0.upper_bound_mut(Bound::Included(&key));
            let (&start, Node { end, value }) = cursor.peek_prev()?;
            if *end <= key {
                return None;
            }
            (start, *end, value as *mut V)
        };
        // SAFETY: identical to `get_mut`: no map operation occurs between
        // taking the unique value pointer and returning it to the caller.
        unsafe {
            return Some((start..end, &mut *value));
        }
    }

    /// Find a free range in [start, end).
    pub fn find_free_range(&self, range: Range<U>, size: usize) -> Option<Range<U>> {
        debug_assert!(!range.is_empty());
        debug_assert!(size != 0);
        let first_end = range.start + size;
        // `U` is deliberately generic.  Address wrappers such as VirtPageNum
        // implement Add by masking to the architectural width, so arithmetic
        // at the top of the address space wraps instead of panicking.  Treat a
        // result below its base as overflow; otherwise a tail allocation can
        // become a reversed range spanning the VPN zero boundary.
        if first_end < range.start || first_end > range.end {
            return None;
        }

        // mmap 的常见形态是从窗口底部连续向上追加 VMA。旧 first-fit 每次都从最低地址
        // 重扫，连续 V 次映射累计 O(V²)。先用 BTreeMap 尾节点 O(log V) 尝试末端空洞；
        // 只有窗口尾部放不下时才回退原 first-fit，以保留碎片复用能力。
        let tail_start = self
            .0
            .range(..range.end)
            .next_back()
            .map(|(_, node)| node.end)
            .filter(|end| *end > range.start)
            .unwrap_or(range.start);
        let tail_end = tail_start + size;
        if tail_end >= tail_start && tail_end <= range.end {
            return Some(tail_start..tail_end);
        }

        let mut start = range.start;
        if let Some((&n_start, node)) = self.0.range(..=start).next_back() {
            if node.end > start {
                // if node satisfies n_start <= start < n_end
                start = start.min(n_start);
            }
        }
        let mut last_end = start;
        for (&n_start, node) in self.0.range(start..range.end) {
            let candidate_end = last_end + size;
            if candidate_end < last_end {
                return None;
            }
            if candidate_end <= n_start {
                break;
            }
            let node_end = node.end + size;
            if node_end < node.end || node_end > range.end {
                return None;
            }
            last_end = node.end;
        }
        let end = last_end + size;
        if end < last_end || end > range.end {
            return None;
        }
        Some(last_end..end)
    }

    /// Check whether range is free.
    pub fn is_range_free(&self, range: Range<U>) -> Result<(), ()> {
        if range.is_empty() {
            return Err(());
        }
        if let Some((_, node)) = self.0.range(..=range.start).next_back() {
            if node.end > range.start {
                return Err(());
            }
        }
        if self.0.range(range).next().is_some() {
            return Err(());
        }
        Ok(())
    }

    /// Return the value whose key is a range that contains the `range` passed
    /// in.
    pub fn range_contain(&self, range: Range<U>) -> Option<&V> {
        let (_, Node { end, value }) = self.0.range(..=range.start).next_back()?;
        if *end >= range.end {
            return Some(value);
        }
        None
    }

    /// Return the key and value whose key is a range that contains the `range` passed
    /// in.
    pub fn range_contain_key_value(&self, range: Range<U>) -> Option<(Range<U>, &V)> {
        let (start, Node { end, value }) = self.0.range(..=range.start).next_back()?;
        if *end >= range.end {
            return Some((*start..*end, value));
        }
        None
    }

    /// Return the mut value whose key has a range that contains the `range`
    /// passed in.
    pub fn range_contain_mut(&mut self, range: Range<U>) -> Option<&mut V> {
        let (_, Node { end, value }) = self.0.range_mut(..=range.start).next_back()?;
        if *end >= range.end {
            return Some(value);
        }
        None
    }

    /// Return the key and mut value whose key has a range that contains the `range`
    /// passed in.
    pub fn range_contain_key_value_mut(&mut self, range: Range<U>) -> Option<(Range<U>, &mut V)> {
        let (start, Node { end, value }) = self.0.range_mut(..=range.start).next_back()?;
        if *end >= range.end {
            return Some((*start..*end, value));
        }
        None
    }

    /// Return the value whose key has a range that matches the `range` passed
    /// in.
    pub fn range_match(&self, range: Range<U>) -> Option<&V> {
        let (start, Node { end, value }) = self.0.range(..=range.start).next_back()?;
        if *start == range.start && *end == range.end {
            return Some(value);
        }
        None
    }

    /// Force remove by specify a range.
    ///
    /// # Panic
    ///
    /// Panic if the range is not exactly match.
    pub fn force_remove_one(&mut self, range: Range<U>) -> V {
        let Node { end: n_end, value } = self.0.remove(&range.start).unwrap();
        assert!(n_end == range.end);
        value
    }

    /// Extend a segment from back.
    ///
    /// # Panic
    ///
    /// The segment pointed by `start` must exist.
    pub fn extend_back(&mut self, range: Range<U>) -> Result<&mut V, ()> {
        let node = self.0.get(&range.start).unwrap();
        self.is_range_free(node.end..range.end)?;

        let node = self.0.get_mut(&range.start).unwrap();
        node.end = range.end;
        Ok(&mut node.value)
    }

    /// Reduce a segment backwards. Return the range reduced when success, or
    /// error when fail.
    ///
    /// Will automatically remove the range when its length becomes zero.
    ///
    /// # Panic
    ///
    /// The segment pointed by `start` must exist.
    pub fn reduce_back(&mut self, range: Range<U>) -> Result<(), ()> {
        let node = self.0.get_mut(&range.start).unwrap();
        let _node_end = node.end;
        if range.start <= range.end && range.end < node.end {
            if range.start == range.end {
                self.0.remove(&range.start).unwrap();
            } else {
                node.end = range.end;
            }
            Ok(())
        } else {
            Err(())
        }
    }

    pub fn range_intersect(&self, range: Range<U>) -> Option<&V> {
        if let Some((_, Node { end, value })) = self.0.range(..range.end).next_back() {
            if *end > range.start {
                return Some(value);
            }
        }
        None
    }

    pub fn range_intersect_key_value(&self, range: Range<U>) -> Option<(Range<U>, &V)> {
        if let Some((start, Node { end, value })) = self.0.range(..range.end).next_back() {
            if *end > range.start {
                return Some((*start..*end, value));
            }
        }
        None
    }

    pub fn range_intersect_mut(&mut self, range: Range<U>) -> Option<&mut V> {
        if let Some((_, Node { end, value })) = self.0.range_mut(..range.end).next_back() {
            if *end > range.start {
                return Some(value);
            }
        }
        None
    }

    pub fn range_intersect_key_value_mut(&mut self, range: Range<U>) -> Option<(Range<U>, &mut V)> {
        if let Some((start, Node { end, value })) = self.0.range_mut(..range.end).next_back() {
            if *end > range.start {
                return Some((*start..*end, value));
            }
        }
        None
    }

    pub fn iter(&self) -> impl Iterator<Item = (Range<U>, &V)> {
        self.0.iter().map(|(&s, n)| {
            let r = s..n.end;
            (r, &n.value)
        })
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = (Range<U>, &mut V)> {
        self.0.iter_mut().map(|(&s, n)| {
            let r = s..n.end;
            (r, &mut n.value)
        })
    }

    pub fn range(&self, r: Range<U>) -> impl Iterator<Item = (Range<U>, &V)> {
        self.0.range(r).map(|(&s, n)| {
            let r = s..n.end;
            (r, &n.value)
        })
    }

    pub fn range_mut(&mut self, r: Range<U>) -> impl Iterator<Item = (Range<U>, &mut V)> {
        self.0.range_mut(r).map(|(&s, n)| {
            let r = s..n.end;
            (r, &mut n.value)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::RangeMap;

    #[test]
    fn predecessor_lookup_obeys_half_open_ranges() {
        let mut map = RangeMap::new();
        assert!(map.get(0).is_none());
        map.try_insert(10usize..20, 1).unwrap();
        map.try_insert(30usize..40, 2).unwrap();

        assert!(map.get(9).is_none());
        assert_eq!(map.get(10), Some(&1));
        assert_eq!(map.get(19), Some(&1));
        assert!(map.get(20).is_none());
        assert!(map.get(29).is_none());
        assert_eq!(map.get(30), Some(&2));
        assert_eq!(map.get(39), Some(&2));
        assert!(map.get(40).is_none());

        let (range, value) = map.get_key_value(35).unwrap();
        assert_eq!(range, 30..40);
        assert_eq!(*value, 2);
    }

    #[test]
    fn mutable_predecessor_lookup_returns_the_unique_value() {
        let mut map = RangeMap::new();
        map.try_insert(10usize..20, 1).unwrap();
        *map.get_mut(15).unwrap() = 7;
        let (range, value) = map.get_key_value_mut(10).unwrap();
        assert_eq!(range, 10..20);
        *value = 9;
        assert_eq!(map.get(15), Some(&9));
        assert!(map.get_mut(20).is_none());
    }
}
