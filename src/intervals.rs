use std::fmt::{self, Debug};

/// Index into the sorted list of distinct release timestamps.
pub(crate) type Time = u32;

/// Upper bound of an interval that never ends.
pub(crate) const FOREVER: Time = Time::MAX;

/// A set of points in time, represented as a sorted list of disjoint,
/// non-adjacent, non-empty half-open ranges `[start, end)`.
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct Intervals {
    ranges: Vec<(Time, Time)>,
}

impl Intervals {
    pub(crate) const fn new() -> Self {
        Intervals { ranges: Vec::new() }
    }

    pub(crate) fn from_range(start: Time, end: Time) -> Self {
        let mut intervals = Intervals::new();
        intervals.insert(start, end);
        intervals
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (Time, Time)> + '_ {
        self.ranges.iter().copied()
    }

    /// Adds the range `[start, end)` to the set.
    pub(crate) fn insert(&mut self, start: Time, end: Time) {
        if start >= end {
            return;
        }

        // Fast path: appending in increasing order.
        match self.ranges.last_mut() {
            None => {
                self.ranges.push((start, end));
                return;
            }
            Some(last) if last.1 < start => {
                self.ranges.push((start, end));
                return;
            }
            Some(last) if last.0 <= start => {
                last.1 = last.1.max(end);
                return;
            }
            Some(_) => {}
        }

        // First range whose end is >= start (overlapping or adjacent).
        let lo = self.ranges.partition_point(|&(_, e)| e < start);
        // First range whose start is > end (strictly after, not adjacent).
        let hi = self.ranges.partition_point(|&(s, _)| s <= end);
        if lo == hi {
            self.ranges.insert(lo, (start, end));
        } else {
            let merged = (start.min(self.ranges[lo].0), end.max(self.ranges[hi - 1].1));
            self.ranges.splice(lo..hi, [merged]);
        }
    }

    /// Adds every point in `other` to `self`. Returns whether `self` changed.
    pub(crate) fn union_with(&mut self, other: &Intervals) -> bool {
        if other.is_subset_of(self) {
            return false;
        }
        if self.ranges.is_empty() {
            self.ranges.clone_from(&other.ranges);
            return true;
        }
        let mut merged = Intervals {
            ranges: Vec::with_capacity(self.ranges.len() + other.ranges.len()),
        };
        let mut a = self.ranges.iter().peekable();
        let mut b = other.ranges.iter().peekable();
        loop {
            let next = match (a.peek(), b.peek()) {
                (Some(x), Some(y)) => {
                    if x.0 <= y.0 {
                        a.next()
                    } else {
                        b.next()
                    }
                }
                (Some(_), None) => a.next(),
                (None, Some(_)) => b.next(),
                (None, None) => break,
            };
            let &(start, end) = next.unwrap();
            merged.insert(start, end);
        }
        *self = merged;
        true
    }

    /// Whether every point of `self` is contained in `other`.
    pub(crate) fn is_subset_of(&self, other: &Intervals) -> bool {
        let mut j = 0;
        for &(start, end) in &self.ranges {
            while j < other.ranges.len() && other.ranges[j].1 < end {
                j += 1;
            }
            match other.ranges.get(j) {
                Some(&(s, e)) if s <= start && end <= e => {}
                _ => return false,
            }
        }
        true
    }

    /// Adds into `out` the intersection of `self` with `[start, end)`.
    pub(crate) fn intersect_into(&self, start: Time, end: Time, out: &mut Intervals) {
        if start >= end {
            return;
        }
        let lo = self.ranges.partition_point(|&(_, e)| e <= start);
        for &(s, e) in &self.ranges[lo..] {
            if s >= end {
                break;
            }
            out.insert(s.max(start), e.min(end));
        }
    }

    /// The intersection of `self` with `[start, end)`.
    pub(crate) fn intersect(&self, start: Time, end: Time) -> Intervals {
        let mut out = Intervals::new();
        self.intersect_into(start, end, &mut out);
        out
    }
}

impl Debug for Intervals {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        let mut list = formatter.debug_list();
        for &(start, end) in &self.ranges {
            if end == FOREVER {
                list.entry(&format_args!("{}..", start));
            } else {
                list.entry(&(start..end));
            }
        }
        list.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(ranges: &[(Time, Time)]) -> Intervals {
        let mut intervals = Intervals::new();
        for &(start, end) in ranges {
            intervals.insert(start, end);
        }
        intervals
    }

    #[test]
    fn test_insert() {
        assert_eq!(set(&[(5, 10), (1, 3)]).ranges, [(1, 3), (5, 10)]);
        assert_eq!(set(&[(5, 10), (1, 5)]).ranges, [(1, 10)]);
        assert_eq!(set(&[(5, 10), (10, 12)]).ranges, [(5, 12)]);
        assert_eq!(
            set(&[(1, 2), (4, 5), (7, 8), (3, 7)]).ranges,
            [(1, 2), (3, 8)],
        );
        assert_eq!(
            set(&[(1, 2), (4, 5), (7, 8), (2, 4)]).ranges,
            [(1, 5), (7, 8)],
        );
        assert_eq!(set(&[(1, 2), (4, 5), (0, 9)]).ranges, [(0, 9)]);
        assert_eq!(set(&[(4, 4)]).ranges, []);
        assert_eq!(set(&[(4, 9), (5, 6)]).ranges, [(4, 9)]);
        assert_eq!(
            set(&[(4, 9), (10, 12), (0, 1)]).ranges,
            [(0, 1), (4, 9), (10, 12)],
        );
    }

    #[test]
    fn test_union() {
        let mut a = set(&[(1, 3), (8, 10)]);
        assert!(!a.union_with(&set(&[(1, 2), (9, 10)])));
        assert!(a.union_with(&set(&[(3, 5), (12, FOREVER)])));
        assert_eq!(a.ranges, [(1, 5), (8, 10), (12, FOREVER)]);
        assert!(a.union_with(&set(&[(0, 20)])));
        assert_eq!(a.ranges, [(0, FOREVER)]);
    }

    #[test]
    fn test_intersect() {
        let a = set(&[(1, 3), (5, 8), (10, FOREVER)]);
        assert_eq!(a.intersect(2, 6).ranges, [(2, 3), (5, 6)]);
        assert_eq!(a.intersect(3, 5).ranges, []);
        assert_eq!(a.intersect(7, 12).ranges, [(7, 8), (10, 12)]);
        assert_eq!(a.intersect(0, FOREVER), a);
    }
}
