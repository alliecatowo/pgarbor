use super::*;

#[test]
fn cursor_query_distinguishes_keywords_from_modifying_statements() {
    for sql in [
        "DECLARE c CURSOR FOR SELECT 1 AS update",
        "DECLARE c CURSOR FOR SELECT delete FROM t",
        "DECLARE c CURSOR FOR SELECT update(1) AS into",
        "DECLARE c CURSOR FOR WITH update AS (SELECT 1 AS delete) SELECT delete FROM update",
    ] {
        assert!(parse_simple(sql).is_ok(), "{sql}");
    }
    let err = parse_simple("DECLARE c CURSOR FOR WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d").err().expect("modifying cursor query");
    assert_eq!((err.sqlstate, err.message.as_str()), (pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED, "DECLARE CURSOR must not contain data-modifying statements in WITH"));
    // PG 18.7: nested DML CTEs anywhere below top level are rejected as non-top-level.
    for sql in [
        "DECLARE c CURSOR FOR (WITH d AS (DELETE FROM t RETURNING 1) SELECT * FROM d)",
        "DECLARE c CURSOR FOR ((WITH d AS (INSERT INTO t VALUES (1) RETURNING 1) SELECT * FROM d))",
        "DECLARE c CURSOR FOR WITH d AS (UPDATE t SET a = 1 RETURNING 1) (SELECT * FROM d) UNION SELECT 2",
    ] {
        let e = parse_simple(sql).err().expect(sql);
        assert_eq!((e.sqlstate, e.message.as_str()), (pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED, "DECLARE CURSOR must not contain data-modifying statements in WITH"), "{sql}");
    }
    for sql in [
        "DECLARE c CURSOR FOR SELECT * FROM (WITH d AS (DELETE FROM t RETURNING 1) SELECT * FROM d) s",
        "DECLARE c CURSOR FOR SELECT * FROM t JOIN (WITH d AS (INSERT INTO t VALUES (1) RETURNING 1) SELECT * FROM d) s ON true",
        "DECLARE c CURSOR FOR (SELECT 1) UNION ALL (WITH d AS (DELETE FROM t RETURNING 1) SELECT * FROM d)",
        "DECLARE c CURSOR FOR WITH s AS (SELECT 1) SELECT * FROM s WHERE EXISTS (WITH d AS (DELETE FROM t RETURNING 1) SELECT 1 FROM d)",
        "DECLARE c CURSOR FOR SELECT (WITH d AS (UPDATE t SET a = 1 RETURNING 1) SELECT * FROM d)",
        "DECLARE c CURSOR FOR WITH s AS (WITH d AS (DELETE FROM t RETURNING 1) SELECT * FROM d) SELECT * FROM s",
    ] {
        let e = parse_simple(sql).err().expect(sql);
        assert_eq!((e.sqlstate, e.message.as_str()), (pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED, "WITH clause containing a data-modifying statement must be at the top level"), "{sql}");
    }
    assert!(parse_simple("DECLARE c CURSOR FOR SELECT * FROM (WITH s AS (SELECT 1 AS delete) SELECT delete FROM s) sub").is_ok());
    // PG: SELECT ... INTO inside a cursor is 42601 at the INTO target name.
    let err = parse_simple("DECLARE c CURSOR FOR SELECT 1 INTO t").err().expect("select into in cursor");
    assert_eq!((err.sqlstate.code(), err.message.as_str(), err.position), ("42601", "SELECT ... INTO is not allowed here", Some(36)));
}

#[test]
fn cursor_dml_cte_and_select_into_precedence() {
    for (sql, code, msg) in [
        ("DECLARE c CURSOR FOR WITH d AS (DELETE FROM t RETURNING 1) SELECT 1 INTO t2", "42601", "SELECT ... INTO is not allowed here"),
        ("DECLARE c CURSOR FOR SELECT 1 INTO t2 FROM (WITH d AS (DELETE FROM t RETURNING 1) SELECT 1 FROM d) s", "0A000", "WITH clause containing a data-modifying statement must be at the top level"),
        ("DECLARE c CURSOR FOR WITH s AS (WITH d AS (DELETE FROM t RETURNING 1) SELECT 1 FROM d) SELECT 1 INTO t2 FROM s", "0A000", "WITH clause containing a data-modifying statement must be at the top level"),
        ("DECLARE c CURSOR FOR SELECT * FROM (WITH d AS (DELETE FROM t RETURNING 1) SELECT 1 INTO t2) s", "0A000", "WITH clause containing a data-modifying statement must be at the top level"),
        ("DECLARE c CURSOR FOR WITH d AS (DELETE FROM t RETURNING 1) (SELECT 1 INTO t2) UNION SELECT 2", "42601", "SELECT ... INTO is not allowed here"),
        ("DECLARE c CURSOR FOR SELECT * FROM (SELECT 1 INTO t2) s", "42601", "SELECT ... INTO is not allowed here"),
    ] {
        let e = parse_simple(sql).err().expect(sql);
        assert_eq!((e.sqlstate.code(), e.message.as_str()), (code, msg), "{sql}");
    }
}

#[test]
fn cursor_lock_strength_keeps_postgres_diagnostic() {
    for lock in ["UPDATE", "SHARE", "NO KEY UPDATE", "KEY SHARE"] {
        let sql = format!("DECLARE c SCROLL CURSOR FOR SELECT * FROM t, u FOR {lock} OF t, u");
        let err = parse_simple(&sql).err().expect("locking cursor query");
        assert_eq!(err.sqlstate.code(), "0A000");
        assert_eq!(err.message, format!("DECLARE SCROLL CURSOR ... FOR {lock} is not supported"));
    }
}

#[test]
fn cursor_batch_checks_all_grammar_before_support() {
    for sql in [
        "LOAD 'lib'; CLOSE c; SELECT 1 FROM;",
        "LOAD 'lib'; DECLARE c CURSOR FOR SELECT 1 FROM;",
        "DECLARE c BINARY CURSOR FOR SELECT 1; SELECT 1 FROM;",
        "DECLARE c SCROLL NO SCROLL CURSOR FOR SELECT 1; SELECT 1 FROM;",
        "DECLARE c SCROLL CURSOR FOR SELECT * FROM t FOR UPDATE; SELECT 1 FROM;",
    ] {
        let err = parse_simple(sql).err().expect("invalid SELECT");
        assert_eq!(err.sqlstate.code(), "42601", "{sql}");
    }
    let conflict = parse_simple("DECLARE c SCROLL NO SCROLL CURSOR FOR SELECT 1")
        .err().expect("conflicting options");
    assert_eq!(conflict.sqlstate.code(), "42P11");

    let batch = parse_simple("SELECT 1; DECLARE c CURSOR FOR SELECT 2; CLOSE c; SELECT 3")
        .expect("valid cursor batch");
    assert!(matches!(&batch[0], SimpleStatement::Ordinary(raw) if raw.index == 0));
    assert!(matches!(&batch[1], SimpleStatement::Declare { query, .. } if query.index == 1));
    assert!(matches!(&batch[3], SimpleStatement::Ordinary(raw) if raw.index == 3));
}

#[test]
fn binary_keyword_is_accepted_in_any_order() {
    for sql in [
        "DECLARE c BINARY CURSOR FOR SELECT 1",
        "DECLARE c BINARY INSENSITIVE SCROLL CURSOR FOR SELECT 1",
        "DECLARE c SCROLL ASENSITIVE BINARY CURSOR WITH HOLD FOR SELECT 1",
    ] {
        let batch = parse_simple(sql).expect("BINARY is a cursor option");
        assert!(matches!(&batch[0], SimpleStatement::Declare { binary: true, .. }), "{sql}");
    }
    let plain = parse_simple("DECLARE c CURSOR FOR SELECT 1").expect("plain cursor");
    assert!(matches!(&plain[0], SimpleStatement::Declare { binary: false, .. }));
}

#[cfg(test)]
mod declare_option_tests {
    use super::*;

    #[test]
    fn binary_and_locking_cursors_are_declared() {
        let batch = parse_simple("DECLARE b BINARY CURSOR FOR SELECT 1; DECLARE l CURSOR FOR SELECT * FROM t FOR UPDATE")
            .expect("parses");
        assert!(matches!(&batch[0], SimpleStatement::Declare { binary: true, scroll: None, .. }));
        assert!(matches!(&batch[1], SimpleStatement::Declare { binary: false, scroll: Some(false), .. }));
    }

    #[test]
    fn fast_simple_parse_matches_full_parser_exactly() {
        // Guarantee NON_COLID_KEYWORDS is strictly sorted lowercase for binary_search.
        assert!(
            strict_check::NON_COLID_KEYWORDS.windows(2).all(|w| w[0] < w[1]),
            "NON_COLID_KEYWORDS must be sorted"
        );
        let slow_parse = |sql: &str| -> Vec<RawStatement> {
            let mut warnings = Vec::new();
            let lexing = Lexing::default();
            let src = Arc::new(SourceMap::new(sql).with_encoding(lexing.encoding));
            let tokens = tokenize_client(sql, &src, lexing, &mut warnings).expect("slow tokenize");
            let ranges = split_statements(&tokens);
            let mut staged = Vec::with_capacity(ranges.len());
            for (s, e) in ranges {
                staged.push(stage_statement(&src, &tokens, s, e).expect("slow stage"));
            }
            staged
                .into_iter()
                .enumerate()
                .map(|(i, st)| st.finish(&src, i).expect("slow finish"))
                .collect()
        };
        for sql in [
            "INSERT INTO bench_bulk VALUES (0, 'payload-00000000')",
            "insert into bench_ser (v) values (42);",
            "INSERT INTO t (a, b) VALUES (123, 'hello world');",
            "UPDATE bench_kv SET v = 'u-5-1234' WHERE id = 5234",
            "update bench_kv set a = 1, b = 'ok', data = 'x', name = 'n', value = 7 where id = 0;",
            "SELECT v FROM bench_kv WHERE id = 5234",
            "select a, b, id, v, items, key, text from tbl_1 where id = 99;",
            "BEGIN; INSERT INTO bench_bulk VALUES (1, 'x'); COMMIT; ROLLBACK;",
            "  ;  BEGIN ; INSERT INTO t VALUES (1, 'a') ; COMMIT ;  ",
            // Multi-row INSERT, schema-qualified, newlines, escapes, signed ints, NULL/TRUE/FALSE/DEFAULT.
            "INSERT INTO t VALUES (1, 'a'), (2, 'b')",
            "INSERT INTO public.t (a, b, c, d, e, f) VALUES (1, 'it''s', -42, +7, NULL, TRUE), (2, '''''', 0, -0, false, DEFAULT)",
            "insert into pg_catalog.t (x, y) values (9223372036854775807, -9223372036854775808), (+9223372036854775807, +0)",
            "INSERT INTO t VALUES (1, 'a''b''c'), (2, ''), (3, ''''), (4, 'a'''), (5, '''a')",
            "INSERT INTO t VALUES (1, null), (2, True), (3, fAlSe), (4, default), (5, Default)",
            "\n\n  INSERT INTO public.t\n    (id, v)\n  VALUES\n    (1, 'line1'),\n    (-2, 'it''s'),\n    (3, NULL),\n    (4, TRUE),\n    (5, FALSE),\n    (6, DEFAULT) ;\n",
            "BEGIN;\nINSERT INTO public.t (id, v) VALUES\n  (1, 'a'),\n  (2, 'b''c'),\n  (- 3, +\n4);\nCOMMIT;",
            "INSERT INTO public . t (a, b) VALUES (1, 'x'), (2, 'y');",
            "INSERT INTO t(a,b)VALUES(1,'a'),(2,'b')",
            "\tINSERT\tINTO\tpublic.t\n\t(\ta,\tb\t)\nVALUES\n\t(1,\t'a''b'),\n\t(-9223372036854775808,\tdefault);",
            "INSERT INTO t VALUES (1, 'a');\nSELECT v FROM t WHERE id = 1",
        ] {
            let fast = try_fast_parse_simple(sql, Lexing::default())
                .expect(sql)
                .into_iter()
                .map(|s| match s {
                    SimpleStatement::Ordinary(r) => r,
                    other => panic!("unexpected {other:?}"),
                })
                .collect::<Vec<_>>();
            let slow = slow_parse(sql);
            assert_eq!(fast.len(), slow.len(), "len mismatch for {sql}");
            for (f, s) in fast.iter().zip(slow.iter()) {
                assert_eq!(f, s, "RawStatement mismatch for {sql}");
                assert_eq!(format!("{f:?}"), format!("{s:?}"), "Debug/span mismatch for {sql}");
            }
        }
        // Must fall back cleanly on any non-trivial syntax, keyword ident, escape, or non-SCS.
        for sql in [
            "",
            "; ;",
            "SELECT * FROM t WHERE id = 1",
            "SELECT v FROM t WHERE id = -1",
            "SELECT v FROM t WHERE id = 01",
            "SELECT v FROM t WHERE id = 1.0",
            "SELECT v FROM t WHERE id = 1234567890123456789",
            "SELECT v FROM t WHERE v = E'abc'",
            "SELECT v FROM t WHERE v = 'a''b'",
            "SELECT v FROM t WHERE v = 'a\\b'",
            "SELECT v FROM t WHERE v = 'café'",
            "SELECT v FROM t WHERE id = 1\n",
            "SELECT user FROM t WHERE id = 1",
            "SELECT v FROM public.t WHERE id = 1",
            "UPDATE t SET v = 'a'",
            "UPDATE t SET v = 'a' WHERE id = 1 RETURNING v",
            "SELECT v FROM t WHERE id = 1; DROP TABLE t",
            "BEGIN WORK",
            "COMMIT AND CHAIN",
            "ROLLBACK TO p",
            // Multi-row INSERT edge cases that must fall back cleanly to sqlparser.
            "INSERT INTO t VALUES (1, 9223372036854775808)",
            "INSERT INTO t VALUES (1, -9223372036854775809)",
            "INSERT INTO t VALUES (1, +9223372036854775808)",
            "INSERT INTO t VALUES (1, 01)",
            "INSERT INTO t VALUES (1, -01)",
            "INSERT INTO t VALUES (1, 1.5)",
            "INSERT INTO t VALUES (1, 1e5)",
            "INSERT INTO t VALUES (1, 123::int)",
            "INSERT INTO t VALUES (1, 1 + 2)",
            "INSERT INTO t VALUES (1, --1)",
            "INSERT INTO t VALUES (1, -NULL)",
            "INSERT INTO t VALUES (1, NULL::text)",
            "INSERT INTO t VALUES (1, E'a\\nb')",
            "INSERT INTO t VALUES (1, $$abc$$)",
            "INSERT INTO t VALUES (1, 'café')",
            "INSERT INTO t VALUES (1, 'a\\b')",
            "INSERT INTO t VALUES (1, 'a\nb')",
            "INSERT INTO t VALUES (1, 'a',)",
            "INSERT INTO t VALUES (1, 'a'),",
            "INSERT INTO t (a,) VALUES (1)",
            "INSERT INTO t () VALUES ()",
            "INSERT INTO t VALUES ()",
            "INSERT INTO t VALUES (1, 'a') RETURNING id",
            "INSERT INTO t VALUES (1, 'a') ON CONFLICT DO NOTHING",
            "INSERT INTO t (a, b) OVERRIDING SYSTEM VALUE VALUES (1, 'a')",
            "INSERT INTO t VALUES (1, /* comment */ 'a')",
            "INSERT INTO t VALUES (1, 'a') -- comment",
            "INSERT INTO a.b.c VALUES (1)",
            "INSERT INTO user.t VALUES (1)",
            "INSERT INTO public.user VALUES (1)",
            "INSERT INTO t VALUES (1, 'unterminated",
            "INSERT INTO t VALUES (1, 'a') \r\n",
            "INSERT INTO t VALUES (1, 'a') 'b'",
            "INSERT INTO t VALUES (1, 'a' || 'b')",
        ] {
            assert!(try_fast_parse_simple(sql, Lexing::default()).is_none(), "should fallback: {sql}");
        }
        let non_scs = Lexing { standard_conforming_strings: false, ..Lexing::default() };
        assert!(try_fast_parse_simple("SELECT v FROM t WHERE id = 1", non_scs).is_none());
    }
}
