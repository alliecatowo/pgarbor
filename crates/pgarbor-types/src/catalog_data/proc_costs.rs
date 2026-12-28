//! Lookup helpers over `pgarbor_pgdata::catalog_data::proc_costs`.

use pgarbor_common::Oid;
pub use pgarbor_pgdata::catalog_data::proc_costs::{COSTLY, LEAKPROOF, PARALLEL_RESTRICTED, PARALLEL_UNSAFE, ROWS};

/// `proleakproof`.
pub fn builtin_leakproof(oid: Oid) -> bool {
    LEAKPROOF.binary_search(&oid).is_ok()
}

/// `proparallel`: `b'u'` unsafe, `b'r'` restricted, `b's'` safe. The builtins not listed are safe.
pub fn builtin_parallel(oid: Oid) -> u8 {
    if PARALLEL_UNSAFE.binary_search(&oid).is_ok() {
        b'u'
    } else if PARALLEL_RESTRICTED.binary_search(&oid).is_ok() {
        b'r'
    } else {
        b's'
    }
}

/// `prorows`: the builtin's own estimate, or the default of its kind.
pub fn builtin_rows(oid: Oid, retset: bool) -> f32 {
    match ROWS.binary_search_by(|(o, _)| o.cmp(&oid)) {
        Ok(i) => ROWS[i].1,
        Err(_) if retset => 1000.0,
        Err(_) => 0.0,
    }
}

/// `procost`.
pub fn builtin_cost(oid: Oid) -> f32 {
    COSTLY.binary_search_by_key(&oid, |c| c.0).map_or(1.0, |i| COSTLY[i].1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_safety_and_rows_match_the_oracle() {
        assert!(PARALLEL_UNSAFE.windows(2).all(|w| w[0] < w[1]));
        assert!(ROWS.windows(2).all(|w| w[0].0 < w[1].0));
        // nextval is parallel unsafe; quote_literal is safe; unnest returns 100 rows (oracle 18.6).
        assert_eq!(builtin_parallel(1574), b'u');
        assert_eq!(builtin_parallel(1285), b's');
        assert_eq!(builtin_rows(13294, true), 100.0);
        assert_eq!(builtin_rows(1285, false), 0.0);
    }
}
