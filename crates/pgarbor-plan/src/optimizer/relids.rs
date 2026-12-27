//! Sets of the members of a FROM clause: its range entries and its outer joins (PG `Relids`).

/// Members are numbered below this.
pub(crate) const LIMIT: u32 = 256;

/// The member that stands for what is above all joins, such as the target list. No range entry has the number 0.
pub(crate) const ABOVE: u32 = 0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct Relids([u64; 4]);

impl Relids {
    pub const EMPTY: Relids = Relids([0; 4]);

    pub fn one(id: u32) -> Relids {
        Relids::EMPTY.with(id)
    }

    fn place(id: u32) -> (usize, u64) {
        ((id / 64) as usize, 1 << (id % 64))
    }

    pub fn has(self, id: u32) -> bool {
        let (word, bit) = Relids::place(id);
        self.0.get(word).is_some_and(|w| w & bit != 0)
    }

    pub fn with(mut self, id: u32) -> Relids {
        let (word, bit) = Relids::place(id);
        if let Some(w) = self.0.get_mut(word) {
            *w |= bit;
        }
        self
    }

    pub fn without(self, id: u32) -> Relids {
        self.minus(Relids::one(id))
    }

    fn zip(self, other: Relids, f: impl Fn(u64, u64) -> u64) -> Relids {
        let mut out = self;
        for (a, b) in out.0.iter_mut().zip(other.0) {
            *a = f(*a, b);
        }
        out
    }

    pub fn or(self, other: Relids) -> Relids {
        self.zip(other, |a, b| a | b)
    }

    pub fn and(self, other: Relids) -> Relids {
        self.zip(other, |a, b| a & b)
    }

    pub fn minus(self, other: Relids) -> Relids {
        self.zip(other, |a, b| a & !b)
    }

    pub fn is_empty(self) -> bool {
        self == Relids::EMPTY
    }

    pub fn meets(self, other: Relids) -> bool {
        !self.and(other).is_empty()
    }

    pub fn within(self, other: Relids) -> bool {
        self.minus(other).is_empty()
    }

    pub fn len(self) -> u32 {
        self.0.iter().map(|w| w.count_ones()).sum()
    }

    /// The member of a set of one.
    pub fn single(self) -> Option<u32> {
        if self.len() == 1 { self.iter().next() } else { None }
    }

    pub fn iter(self) -> impl Iterator<Item = u32> {
        (0..LIMIT).filter(move |id| self.has(*id))
    }
}

impl FromIterator<u32> for Relids {
    fn from_iter<T: IntoIterator<Item = u32>>(ids: T) -> Relids {
        ids.into_iter().fold(Relids::EMPTY, Relids::with)
    }
}

/// The outer joins that may have made a column NULL are part of its range index within the join planner: the low half
/// names the range entry, the high half a set of joins. So two columns are equal only if they have the same values
/// (PG `varnullingrels`).
#[derive(Debug)]
pub(crate) struct NullSets(Vec<Relids>);

const SHIFT: u32 = 16;

impl NullSets {
    pub fn new() -> NullSets {
        NullSets(vec![Relids::EMPTY])
    }

    pub fn entry(rt_index: u32) -> u32 {
        rt_index & ((1 << SHIFT) - 1)
    }

    pub fn joins(&self, rt_index: u32) -> Relids {
        self.0.get((rt_index >> SHIFT) as usize).copied().unwrap_or_default()
    }

    /// The range index of entry `entry` as it is above the outer joins `joins`.
    pub fn index(&mut self, entry: u32, joins: Relids) -> u32 {
        let at = self.0.iter().position(|s| *s == joins).unwrap_or_else(|| {
            self.0.push(joins);
            self.0.len() - 1
        });
        entry | ((at as u32) << SHIFT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sets_combine_across_words() {
        let a: Relids = [1, 64, 200].into_iter().collect();
        let b: Relids = [64, 3].into_iter().collect();
        assert_eq!(a.or(b).len(), 4);
        assert_eq!(a.and(b).single(), Some(64));
        assert!(a.minus(b).within(a) && !b.within(a) && a.meets(b));
        assert_eq!(a.iter().collect::<Vec<u32>>(), vec![1, 64, 200]);
    }

    #[test]
    fn a_column_remembers_the_joins_above_it() {
        let mut sets = NullSets::new();
        let plain = sets.index(7, Relids::EMPTY);
        let nulled = sets.index(7, Relids::one(9));
        assert_eq!(plain, 7);
        assert_ne!(plain, nulled);
        assert_eq!(NullSets::entry(nulled), 7);
        assert_eq!(sets.joins(nulled), Relids::one(9));
        assert_eq!(sets.index(7, Relids::one(9)), nulled);
    }
}
