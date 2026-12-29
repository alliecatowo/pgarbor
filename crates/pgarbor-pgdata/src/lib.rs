//! Immutable static PostgreSQL 18.7 reference tables (compile-once leaf crate).
//!
//! Contains pure data descriptor structs/enums, generated catalog tables, raw binary snapshots
//! (`tzdata.bin`, `encoding_mb_data.bin`), Unicode 16.0 range tables, and `contrib/isn` tables.
//! Zero runtime logic: no `OnceLock`, `HashMap`, binary searches, I/O, or mutable state.

pub mod builtin;
pub mod catalog_data;
pub mod encoding_mb_data;
pub mod isn_tables;
pub mod unicode_data;
pub mod zoneinfo;

/// PostgreSQL 18.7 keyword table embedded directly in `pgarbor-pgdata` (kept in sync with
/// `contracts/reference/pg18/pg_keywords.csv` by the unit test below).
pub const PG_KEYWORDS_CSV: &str = include_str!("pg_keywords.csv");

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::PG_KEYWORDS_CSV;

    #[test]
    fn pg_keywords_csv_matches_contract_reference() {
        let ref_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../contracts/reference/pg18/pg_keywords.csv");
        if !ref_path.is_file() {
            // Unpacked `.crate` tarballs do not include workspace-level `contracts/reference/`.
            return;
        }
        let expected = std::fs::read_to_string(&ref_path).expect("read contract pg_keywords.csv");
        assert_eq!(
            PG_KEYWORDS_CSV, expected,
            "crates/pgarbor-pgdata/src/pg_keywords.csv drifted from contracts/reference/pg18/pg_keywords.csv"
        );
    }
}
