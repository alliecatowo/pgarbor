//! Lookup helpers over `pgarbor_pgdata::catalog_data::estimators`.

use pgarbor_common::Oid;
pub use pgarbor_pgdata::catalog_data::estimators::{SELECTIVITY, SORT_OPERATORS};

/// The restriction and join estimators of a built-in operator, 0 for none.
pub fn operator_selectivity(oid: Oid) -> (Oid, Oid) {
    SELECTIVITY.binary_search_by_key(&oid, |r| r.0).map_or((0, 0), |i| (SELECTIVITY[i].1, SELECTIVITY[i].2))
}

/// The sort operator of a built-in `min`-like aggregate, 0 for the others.
pub fn aggregate_sort_operator(oid: Oid) -> Oid {
    SORT_OPERATORS.binary_search_by_key(&oid, |r| r.0).map_or(0, |i| SORT_OPERATORS[i].1)
}
