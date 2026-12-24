//! Session numbers (PostgreSQL's `ProcNumber`): the small number of a session that names its
//! temporary schemas, its virtual transaction ids and its `pg_stat_get_backend_*` entry.
//!
//! As PostgreSQL's free list of process slots, numbers are handed out first in, first out: first
//! the ones never used, lowest first, then the ones sessions gave back, in the order they ended.

use std::collections::VecDeque;

#[derive(Debug, Default)]
pub(crate) struct SessionNumbers {
    never_used: i32,
    returned: VecDeque<i32>,
}

impl SessionNumbers {
    /// A number below `limit` that no live session holds; `None` when all are held.
    /// A number in `avoid` is handed out only when no other is free.
    pub(crate) fn take(&mut self, limit: i32, avoid: &[i32]) -> Option<i32> {
        while self.never_used < limit {
            let number = self.never_used;
            self.never_used += 1;
            if !avoid.contains(&number) {
                return Some(number);
            }
            self.returned.push_back(number);
        }
        match self.returned.iter().position(|n| !avoid.contains(n)) {
            Some(at) => self.returned.remove(at),
            None => self.returned.pop_front(),
        }
    }

    pub(crate) fn give_back(&mut self, number: i32) {
        self.returned.push_back(number);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_reused_in_the_order_sessions_ended() {
        let mut n = SessionNumbers::default();
        assert_eq!([n.take(3, &[]), n.take(3, &[]), n.take(3, &[]), n.take(3, &[])], [Some(0), Some(1), Some(2), None]);
        n.give_back(1);
        n.give_back(0);
        assert_eq!([n.take(3, &[]), n.take(3, &[]), n.take(3, &[])], [Some(1), Some(0), None]);
    }

    #[test]
    fn avoided_numbers_are_handed_out_last() {
        let mut n = SessionNumbers::default();
        assert_eq!([n.take(3, &[0]), n.take(3, &[0]), n.take(3, &[0])], [Some(1), Some(2), Some(0)]);
        n.give_back(2);
        n.give_back(0);
        assert_eq!([n.take(3, &[2]), n.take(3, &[2])], [Some(0), Some(2)]);
    }
}
