//! PostgreSQL 18.7 (values from the 18.7 server): restoring statistics for a column whose type is a
//! domain over a range, multirange or tsvector type looks through the domain to the base type.
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn range_statistics_apply_through_domains() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE DOMAIN dom_range AS int4range");
    execute(&mut s, "CREATE DOMAIN dom_multirange AS int4multirange");
    execute(&mut s, "CREATE TABLE test_dom (drange dom_range, mrange dom_multirange)");
    for column in ["drange", "mrange"] {
        let restore = format!(
            "SELECT pg_restore_attribute_stats('schemaname', 'public', 'relname', 'test_dom', \
             'attname', '{column}', 'inherited', false, 'range_length_histogram', '{{2,4,4}}', \
             'range_empty_frac', 0::real, 'range_bounds_histogram', \
             '{{\"[1,3)\",\"[5,9)\",\"[11,15)\"}}')"
        );
        assert_eq!(rows(&mut s, &restore), vec![vec![Datum::Bool(true)]]);
    }
    let sql = "SELECT attname, null_frac::text, range_length_histogram::text, range_empty_frac::text, \
               range_bounds_histogram::text FROM pg_stats WHERE tablename = 'test_dom' ORDER BY attname";
    let bounds = Datum::Text("{\"[1,3)\",\"[5,9)\",\"[11,15)\"}".into());
    let stored = |name: &str| {
        vec![
            Datum::Text(name.into()),
            Datum::Text("0".into()),
            Datum::Text("{2,4,4}".into()),
            Datum::Text("0".into()),
            bounds.clone(),
        ]
    };
    assert_eq!(rows(&mut s, sql), vec![stored("drange"), stored("mrange")]);
}

#[test]
fn tsvector_domain_takes_element_statistics() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE DOMAIN dom_tsv AS tsvector");
    execute(&mut s, "CREATE TABLE test_tsv (v dom_tsv)");
    let restore = "SELECT pg_restore_attribute_stats('schemaname', 'public', 'relname', 'test_tsv', \
                   'attname', 'v', 'inherited', false, 'most_common_elems', '{a,b}', \
                   'most_common_elem_freqs', '{0.5,0.1,0.2}'::real[])";
    assert_eq!(rows(&mut s, restore), vec![vec![Datum::Bool(true)]]);
    let sql = "SELECT most_common_elems::text, most_common_elem_freqs::text FROM pg_stats \
               WHERE tablename = 'test_tsv'";
    let expected = vec![vec![Datum::Text("{a,b}".into()), Datum::Text("{0.5,0.1,0.2}".into())]];
    assert_eq!(rows(&mut s, sql), expected);
}
