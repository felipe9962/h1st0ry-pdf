//! Lookup of `u32` keys in ranges given in any order, where later definitions win.

use std::collections::BinaryHeap;

#[derive(Clone, Copy, Debug)]
struct Segment<V> {
    lo: u32,
    hi: u32,
    /// First key of the range this segment was cut from.
    base: u32,
    value: V,
}

/// Immutable map from key ranges to values; memory and build time are linear (times a logarithm) in
/// the number of ranges, whatever their extent.
#[derive(Clone, Debug)]
pub struct RangeMap<V> {
    segments: Vec<Segment<V>>,
}

impl<V> Default for RangeMap<V> {
    fn default() -> Self {
        RangeMap { segments: Vec::new() }
    }
}

impl<V: Copy> RangeMap<V> {
    /// Builds the map from inclusive ranges `(low, high, value)`; ranges with `low > high` are ignored.
    pub fn build(ranges: &[(u32, u32, V)]) -> RangeMap<V> {
        let sorted = ranges.iter().all(|r| r.0 <= r.1) && ranges.is_sorted_by(|a, b| a.1 < b.0);
        if sorted {
            let segments = ranges.iter().map(|&(lo, hi, value)| Segment { lo, hi, base: lo, value }).collect();
            return RangeMap { segments };
        }
        let mut by_start: Vec<usize> = (0..ranges.len()).filter(|&i| ranges[i].0 <= ranges[i].1).collect();
        by_start.sort_by_key(|&i| ranges[i].0);
        // Sweep over the keys where the winning range can change. The heap holds the ranges that have
        // started, the latest definition on top; the ones already over are dropped when they surface.
        let mut segments: Vec<Segment<V>> = Vec::with_capacity(by_start.len());
        let mut active: BinaryHeap<usize> = BinaryHeap::new();
        let mut next = 0usize;
        let mut key = 0u64;
        loop {
            while active.peek().is_some_and(|&i| u64::from(ranges[i].1) < key) {
                active.pop();
            }
            if active.is_empty() {
                match by_start.get(next) {
                    Some(&i) => key = key.max(u64::from(ranges[i].0)),
                    None => break,
                }
            }
            while let Some(&i) = by_start.get(next) {
                if u64::from(ranges[i].0) > key {
                    break;
                }
                active.push(i);
                next += 1;
            }
            let Some(&top) = active.peek() else { break };
            let (base, hi, value) = ranges[top];
            if u64::from(hi) < key {
                continue;
            }
            // The winner holds until it ends or until a later definition starts inside it.
            let mut end = u64::from(hi);
            while let Some(&i) = by_start.get(next) {
                let start = u64::from(ranges[i].0);
                if start > end {
                    break;
                }
                if i > top {
                    end = start - 1;
                    break;
                }
                active.push(i);
                next += 1;
            }
            segments.push(Segment { lo: key as u32, hi: end as u32, base, value });
            key = end + 1;
        }
        RangeMap { segments }
    }

    /// Value of the range holding `key` and the distance from the start of that range.
    pub fn get(&self, key: u32) -> Option<(u32, V)> {
        let i = self.segments.partition_point(|s| s.hi < key);
        let s = self.segments.get(i)?;
        (s.lo <= key).then(|| (key - s.base, s.value))
    }

    pub fn is_empty(&self) -> bool {
        self.segments.is_empty()
    }

    /// The disjoint pieces in key order: `(low, high, offset of low in its range, value)`.
    pub fn iter(&self) -> impl Iterator<Item = (u32, u32, u32, V)> + '_ {
        self.segments.iter().map(|s| (s.lo, s.hi, s.lo - s.base, s.value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn later_ranges_win() {
        let m = RangeMap::build(&[(10, 20, 'a'), (15, 17, 'b'), (0, 12, 'c'), (30, 30, 'd'), (5, 1, 'x')]);
        assert_eq!(m.get(0), Some((0, 'c')));
        assert_eq!(m.get(12), Some((12, 'c')));
        assert_eq!(m.get(13), Some((3, 'a')));
        assert_eq!(m.get(16), Some((1, 'b')));
        assert_eq!(m.get(18), Some((8, 'a')));
        assert_eq!(m.get(21), None);
        assert_eq!(m.get(30), Some((0, 'd')));
        assert_eq!(m.get(u32::MAX), None);
    }

    #[test]
    fn agrees_with_a_table() {
        let mut x = 0x1234_5678u32;
        let mut rnd = |n: u32| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x % n
        };
        for _ in 0..300 {
            let n = rnd(40);
            let ranges: Vec<(u32, u32, u32)> = (0..n)
                .map(|i| {
                    let lo = rnd(100);
                    (lo, (lo + rnd(30)).saturating_sub(rnd(4)), i)
                })
                .collect();
            let m = RangeMap::build(&ranges);
            for key in 0..140 {
                let want = ranges.iter().rev().find(|r| r.0 <= key && key <= r.1).map(|r| (key - r.0, r.2));
                assert_eq!(m.get(key), want, "{key} in {ranges:?}");
            }
        }
    }

    #[test]
    fn extremes() {
        let m = RangeMap::build(&[(0, u32::MAX, 1), (u32::MAX, u32::MAX, 2), (0, 0, 3)]);
        assert_eq!(m.get(0), Some((0, 3)));
        assert_eq!(m.get(7), Some((7, 1)));
        assert_eq!(m.get(u32::MAX), Some((0, 2)));
    }
}
