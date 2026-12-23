//! The relations that the running queries and the open cursors of a session read or write. A command
//! that would change one under them is refused (PG `CheckTableNotInUse`, `rd_refcnt`).
use std::cell::RefCell;
use std::collections::HashMap;

use pgarbor_common::Oid;

use crate::context::SessionKey;

thread_local! {
    /// How many plans use a relation, by session.
    static USES: RefCell<HashMap<(SessionKey, Oid), u32>> = RefCell::new(HashMap::new());
}

/// The relations one plan uses, for as long as this lives.
#[derive(Debug)]
pub(crate) struct InUse {
    session: SessionKey,
    relations: Vec<Oid>,
}

impl InUse {
    pub(crate) fn new(session: SessionKey, relations: Vec<Oid>) -> InUse {
        USES.with(|uses| {
            let mut uses = uses.borrow_mut();
            for &relation in &relations {
                *uses.entry((session, relation)).or_insert(0) += 1;
            }
        });
        InUse { session, relations }
    }
}

impl Drop for InUse {
    fn drop(&mut self) {
        // While the thread ends the map may be gone already, and nothing asks any more.
        let _ = USES.try_with(|uses| {
            let mut uses = uses.borrow_mut();
            for &relation in &self.relations {
                if let Some(n) = uses.get_mut(&(self.session, relation)) {
                    *n -= 1;
                    if *n == 0 {
                        uses.remove(&(self.session, relation));
                    }
                }
            }
        });
    }
}

pub(crate) fn is_used(session: SessionKey, relation: Oid) -> bool {
    USES.with(|uses| uses.borrow().contains_key(&(session, relation)))
}
