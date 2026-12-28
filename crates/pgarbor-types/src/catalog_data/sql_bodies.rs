//! Lookup helpers over `pgarbor_pgdata::catalog_data::sql_bodies`.

use pgarbor_common::Oid;
pub use pgarbor_pgdata::catalog_data::sql_bodies::{SQL_BODIES, SQL_SOURCES};

/// The body of a builtin SQL-standard function; `None` for the other builtins.
pub fn builtin_sql_body(oid: Oid) -> Option<&'static str> {
    SQL_BODIES.binary_search_by(|(o, _)| o.cmp(&oid)).ok().map(|i| SQL_BODIES[i].1)
}

/// The `prosrc` text of a builtin SQL-language function without a body.
pub fn builtin_sql_source(oid: Oid) -> Option<&'static str> {
    SQL_SOURCES.binary_search_by(|(o, _)| o.cmp(&oid)).ok().map(|i| SQL_SOURCES[i].1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sql_bodies_are_sorted_and_found() {
        assert!(SQL_BODIES.windows(2).all(|w| w[0].0 < w[1].0));
        assert!(SQL_SOURCES.windows(2).all(|w| w[0].0 < w[1].0));
        // age(timestamp with time zone) prints its body after the header (oracle 18.6).
        assert_eq!(builtin_sql_body(1386).map(|b| b.starts_with("RETURN age(")), Some(true));
        // quote_literal(text) has no body; its source text is kept.
        assert_eq!(builtin_sql_body(1285), None);
        assert_eq!(builtin_sql_source(1285), Some("select pg_catalog.quote_literal($1::pg_catalog.text)"));
        assert_eq!(builtin_sql_source(1574), None);
    }
}
