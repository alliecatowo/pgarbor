//! Ported from PostgreSQL's `src/backend/optimizer/plan/analyzejoins.c` under the PostgreSQL License (THIRD_PARTY_NOTICES.md),
//! as far as it is done with the lists of joins; [`crate::self_join`] and the pull-up do the rest before.
use pgarbor_common::Result;

use super::initsplan::Kind;
use super::pathnodes::PlannerInfo;
use crate::context::PlannerState;

impl PlannerInfo {
    /// PG `reduce_unique_semijoins`: a semijoin whose right side is one relation with at most one row for each row of the
    /// left side is an inner join.
    pub(crate) fn reduce_unique_semijoins(&mut self, st: &PlannerState) -> Result<()> {
        // The rows of an UPDATE, DELETE or a locking clause are read again when another transaction changed them, and
        // that recheck only knows how to ask a semijoin for a partner.
        if self.p.entries.iter().flatten().any(|e| e.scan().is_some_and(|s| s.with_rowid)) {
            return Ok(());
        }
        let mut at = 0;
        while let Some(special) = self.p.specials.get(at) {
            let (kind, x, y) = (special.kind, special.min_left, special.min_right);
            let Some(id) = y.single().filter(|_| kind == Kind::Semi) else {
                at += 1;
                continue;
            };
            let both = x.or(y);
            let mut clauses = self.p.entry(id).map(|e| e.joins.clone()).unwrap_or_default();
            clauses.retain(|c| self.p.clauses[*c].required.within(both));
            clauses.extend(self.p.join_equalities(st, both, x, y, false));
            let mut keys = Vec::new();
            for c in clauses.iter().map(|c| &self.p.clauses[*c]) {
                if !c.joins || c.families.is_empty() {
                    continue;
                }
                let (Some(outer_is_left), Some((a, b))) = (c.sides(x, y), c.operands()) else { continue };
                keys.push((self.p.plain(&c.compared(if outer_is_left { b } else { a }))?, c.families.to_vec()));
            }
            match self.p.entry(id) {
                Some(entry) if !keys.is_empty() && crate::join::is_unique_by(st, &entry.plan, &keys) => {
                    self.p.specials.remove(at);
                }
                _ => at += 1,
            }
        }
        Ok(())
    }
}
