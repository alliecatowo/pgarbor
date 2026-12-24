//! NOT NULL facts of a snapshot.
//!
//! PostgreSQL 18 sets `attnotnull` as soon as a NOT NULL constraint exists, even when it is
//! `NOT VALID` (its `pg_constraint.convalidated` is false). Only a validated constraint proves that
//! no row holds NULL, so any reader that wants a fact (planning, pruning, join removal, replica
//! identity) must ask through [`CatalogSnapshot::not_null_proven`]. `Column::not_null` remains the
//! storage-level flag that enforcement and the catalog views read.

use pgarbor_common::Oid;

use super::core::CatalogSnapshot;
use crate::model::{Constraint, ConstraintKind};

impl CatalogSnapshot {
    /// The NOT NULL constraint of column `attnum` of `table`, valid or not.
    pub fn not_null_constraint(&self, table: Oid, attnum: i16) -> Option<&Constraint> {
        self.constraints_of(table)
            .into_iter()
            .find(|c| c.kind == ConstraintKind::NotNull && c.columns.contains(&attnum))
    }

    /// True when column `attnum` of `table` has a validated NOT NULL constraint, so that no row can
    /// hold NULL in it. A `NOT VALID` constraint is not such a proof.
    pub fn not_null_proven(&self, table: Oid, attnum: i16) -> bool {
        self.constraints_of(table)
            .into_iter()
            .any(|c| c.kind == ConstraintKind::NotNull && c.validated && c.columns.contains(&attnum))
    }
}
