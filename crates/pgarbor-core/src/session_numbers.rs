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
    pub(crate) fn take(&mut self, limit: i32) -> Option<i32> {
        if self.never_used < limit {
            self.never_used += 1;
            Some(self.never_used - 1)
        } else {
            self.returned.pop_front()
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
        assert_eq!([n.take(3), n.take(3), n.take(3), n.take(3)], [Some(0), Some(1), Some(2), None]);
        n.give_back(1);
        n.give_back(0);
        assert_eq!([n.take(3), n.take(3), n.take(3)], [Some(1), Some(0), None]);
    }
}
