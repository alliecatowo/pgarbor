//! BRIN bloom and minmax-multi operator classes. Expected values are PostgreSQL 18.6's.

use crate::support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn bloom_and_multi_minmax_indexes_search_and_describe_themselves() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int4, b text)");
    execute(&mut s, "INSERT INTO t SELECT i % 500, 'v' || i FROM generate_series(1, 2000) i");
    execute(
        &mut s,
        "CREATE INDEX t_a ON t USING brin (a int4_minmax_multi_ops(values_per_range = 8), \
         b text_bloom_ops(false_positive_rate = 0.05)) WITH (pages_per_range = 1)",
    );
    execute(&mut s, "INSERT INTO t VALUES (100000, 'later'), (NULL, NULL)");
    execute(&mut s, "SET enable_seqscan = 0");
    for (filter, want) in [
        ("a = 7", 4),
        ("a >= 499", 5),
        ("a > 499::int8", 1),
        ("b = 'v77'", 1),
        ("b = 'later'", 1),
        ("b = 'absent'", 0),
        ("a IS NULL", 1),
    ] {
        let got = rows(&mut s, &format!("SELECT count(*)::int8 FROM t WHERE {filter}"));
        assert_eq!(got, vec![vec![Datum::Int8(want)]], "{filter}");
    }
    let text = |s: &mut _, q: &str| rows(s, q).concat();
    assert_eq!(
        text(&mut s, "SELECT pg_get_indexdef('t_a'::regclass)"),
        vec![Datum::Text(
            "CREATE INDEX t_a ON public.t USING brin (a int4_minmax_multi_ops (values_per_range='8'), \
             b text_bloom_ops (false_positive_rate='0.05')) WITH (pages_per_range='1')"
                .to_string()
        )]
    );
}
