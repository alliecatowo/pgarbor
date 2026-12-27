//! Integration tests for Lane 14H: extended-query protocol, binary bind/result encoding across
//! core types, portals, prepared statements across ALTER TABLE, COPY IN/OUT (text/CSV/binary),
//! LISTEN/NOTIFY, and nondeterministic collation GROUP BY/DISTINCT/set operations.
use std::collections::VecDeque;

use pgarbor::{CopyChannel, CopyDirection, Database, FormatCode, OpenOptions, PortalStatus, Session, SessionOptions, TxnStatus};
use pgarbor_common::Result;
use pgarbor_types::Datum;

fn setup_session(db: &Database) -> Session {
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("SET TimeZone = 'UTC'; SET DateStyle = 'ISO, YMD'; SET IntervalStyle = 'postgres';")
        .expect("settings");
    s
}

fn fetch_binary_literal(s: &mut Session, sql: &str) -> Vec<u8> {
    s.parse("", sql, &[]).expect("parse lit");
    s.bind("", "", &[], &[], &[FormatCode::Binary]).expect("bind lit");
    let out = s.execute("", 0).expect("exec lit");
    s.sync().expect("sync lit");
    out.rows[0][0].clone().expect("non-null binary literal")
}

#[test]
fn binary_param_bind_and_result_encode_roundtrip_core_types() {
    let db = Database::in_memory().expect("db");
    let mut s = setup_session(&db);

    let cases: &[(&str, &str)] = &[
        ("int2", "'-32768'::int2"),
        ("int2", "'32767'::int2"),
        ("int4", "'-2147483648'::int4"),
        ("int4", "42::int4"),
        ("int8", "'-9223372036854775808'::int8"),
        ("int8", "1234567890123::int8"),
        ("float4", "'-0.0'::float4"),
        ("float4", "'1.5'::float4"),
        ("float4", "'NaN'::float4"),
        ("float4", "'Infinity'::float4"),
        ("float4", "'-Infinity'::float4"),
        ("float8", "'-0.0'::float8"),
        ("float8", "'3.141592653589793'::float8"),
        ("float8", "'NaN'::float8"),
        ("float8", "'Infinity'::float8"),
        ("numeric", "'0'::numeric"),
        ("numeric", "'12345.6789'::numeric"),
        ("numeric", "'-0.0001'::numeric"),
        ("numeric", "'123456789012345678901234567890.000123456'::numeric"),
        ("numeric", "'NaN'::numeric"),
        ("text", "''::text"),
        ("text", "'héllo 🚀'::text"),
        ("bytea", "''::bytea"),
        ("bytea", "'\\x0001feff'::bytea"),
        ("uuid", "'550e8400-e29b-41d4-a716-446655440000'::uuid"),
        ("bool", "true"),
        ("bool", "false"),
        ("date", "'1970-01-01'::date"),
        ("date", "'2000-01-01'::date"),
        ("date", "'2026-12-25'::date"),
        ("date", "'infinity'::date"),
        ("date", "'-infinity'::date"),
        ("timestamp", "'2000-01-01 00:00:00'::timestamp"),
        ("timestamp", "'2026-12-25 11:35:56.123456'::timestamp"),
        ("timestamptz", "'2026-12-25 19:35:56.654321+00'::timestamptz"),
        ("interval", "'1 year 2 mons 3 days 04:05:06.789012'::interval"),
        ("interval", "'-2 days -01:30:00'::interval"),
        ("interval", "'0'::interval"),
        ("json", "'{\"a\":1,\"b\":[true,null,\"x\"]}'::json"),
        ("jsonb", "'{\"a\":1,\"b\":[true,null,\"x\"]}'::jsonb"),
        ("int4[]", "'{}'::int4[]"),
        ("int4[]", "'{1,NULL,-3}'::int4[]"),
        ("int4[]", "'{{1,2},{3,4}}'::int4[]"),
        ("text[]", "'{}'::text[]"),
        ("text[]", "'{\"hello\",NULL,\"a,b\",\"\"}'::text[]"),
    ];

    for &(ty, lit) in cases {
        let raw = fetch_binary_literal(&mut s, &format!("SELECT {lit}"));
        let sql = format!("SELECT $1::{ty} AS v");
        s.parse("", &sql, &[]).expect("parse");
        s.bind("", "", &[FormatCode::Binary], &[Some(raw.clone())], &[FormatCode::Binary]).expect("bind");
        let out = s.execute("", 0).expect("exec");
        s.sync().expect("sync");
        assert_eq!(out.rows, vec![vec![Some(raw)]], "binary roundtrip failed for {ty} ({lit})");

        s.parse("", &sql, &[]).expect("parse null");
        s.bind("", "", &[FormatCode::Binary], &[None], &[FormatCode::Binary]).expect("bind null");
        let out_null = s.execute("", 0).expect("exec null");
        s.sync().expect("sync null");
        assert_eq!(out_null.rows, vec![vec![None]], "binary NULL failed for {ty}");
    }

    // Numeric Infinity/-Infinity: PG 18.7 numeric_send emits dscale = 0x0020 (PG numeric.c quirk),
    // and PGArbor's numeric_recv accepts it cleanly.
    for expected_sign in [[0xd0, 0x00], [0xf0, 0x00]] {
        let pg_bytes = [0x00, 0x00, 0x00, 0x00, expected_sign[0], expected_sign[1], 0x00, 0x20];
        s.parse("", "SELECT $1::numeric", &[]).expect("parse inf");
        s.bind("", "", &[FormatCode::Binary], &[Some(pg_bytes.to_vec())], &[FormatCode::Binary]).expect("bind inf");
        let out = s.execute("", 0).expect("exec inf");
        s.sync().expect("sync inf");
        let got = out.rows[0][0].as_deref().expect("inf bytes");
        assert_eq!(&got[4..6], &expected_sign);
    }

    // Mixed parameter & result formats.
    s.parse("", "SELECT $1::int4, $2::text, $3::bool, $4::bytea", &[]).expect("parse mixed");
    s.bind(
        "",
        "",
        &[FormatCode::Binary, FormatCode::Text, FormatCode::Text, FormatCode::Binary],
        &[Some(42i32.to_be_bytes().to_vec()), Some(b"hi".to_vec()), Some(b"t".to_vec()), Some(vec![0x00, 0x01, 0xfe, 0xff])],
        &[FormatCode::Text, FormatCode::Binary, FormatCode::Binary, FormatCode::Text],
    )
    .expect("bind mixed");
    let mixed = s.execute("", 0).expect("exec mixed");
    s.sync().expect("sync mixed");
    assert_eq!(
        mixed.rows,
        vec![vec![Some(b"42".to_vec()), Some(b"hi".to_vec()), Some(vec![1]), Some(b"\\x0001feff".to_vec())]]
    );

    // Malformed binary int4 parameter fails with 08P01 and skips until sync.
    s.parse("", "SELECT $1::int4", &[]).expect("parse bad bin");
    let err = s
        .bind("", "", &[FormatCode::Binary], &[Some(vec![1, 2])], &[])
        .expect_err("short int4 binary must fail");
    assert_eq!(err.sqlstate.code(), "08P01");
    s.sync().expect("sync after error");
    assert_eq!(s.txn_status(), TxnStatus::Idle);
}

#[test]
fn portal_max_rows_suspends_completes_and_closes() {
    let db = Database::in_memory().expect("db");
    let mut s = setup_session(&db);
    s.simple_query("BEGIN").expect("begin");
    s.parse("p_gen", "SELECT g FROM generate_series(1, 5) g", &[]).expect("parse");
    s.bind("pg", "p_gen", &[], &[], &[FormatCode::Text]).expect("bind");

    let b1 = s.execute("pg", 2).expect("batch 1");
    assert_eq!(b1.rows, vec![vec![Some(b"1".to_vec())], vec![Some(b"2".to_vec())]]);
    assert_eq!(b1.status, PortalStatus::Suspended);

    let b2 = s.execute("pg", 2).expect("batch 2");
    assert_eq!(b2.rows, vec![vec![Some(b"3".to_vec())], vec![Some(b"4".to_vec())]]);
    assert_eq!(b2.status, PortalStatus::Suspended);

    let b3 = s.execute("pg", 2).expect("batch 3");
    assert_eq!(b3.rows, vec![vec![Some(b"5".to_vec())]]);
    assert_eq!(b3.status, PortalStatus::Complete { tag: "SELECT 1".into() });

    s.close_portal("pg").expect("close");
    let missing = s.describe_portal("pg").expect_err("closed portal");
    assert_eq!(missing.sqlstate.code(), "34000");
    s.sync().expect("sync");
    s.simple_query("COMMIT").expect("commit");
}

#[test]
fn prepared_statements_revalidate_across_alter_table() {
    let db = Database::in_memory().expect("db");
    let mut s = setup_session(&db);
    s.simple_query("CREATE TABLE alt_t (id int4, val text); INSERT INTO alt_t VALUES (1, 'one'), (2, 'two');")
        .expect("setup");
    s.parse("alt_sel", "SELECT * FROM alt_t ORDER BY id", &[]).expect("parse sel");
    s.parse("alt_col", "SELECT id, val FROM alt_t WHERE id = $1", &[23]).expect("parse col");

    s.simple_query("ALTER TABLE alt_t ADD COLUMN extra int4 DEFAULT 99").expect("add col");
    assert_eq!(s.describe_statement("alt_sel").expect_err("sel result changed").sqlstate.code(), "0A000");
    s.sync().expect("sync");

    let desc = s.describe_statement("alt_col").expect("describe col");
    assert_eq!(desc.param_oids, vec![23]);
    s.bind("", "alt_col", &[FormatCode::Binary], &[Some(2i32.to_be_bytes().to_vec())], &[FormatCode::Binary])
        .expect("bind col");
    let out = s.execute("", 0).expect("exec col");
    s.sync().expect("sync col");
    assert_eq!(out.rows, vec![vec![Some(2i32.to_be_bytes().to_vec()), Some(b"two".to_vec())]]);

    s.simple_query("ALTER TABLE alt_t ALTER COLUMN id TYPE int8").expect("alter type");
    assert_eq!(s.describe_statement("alt_col").expect_err("type changed").sqlstate.code(), "0A000");
    s.sync().expect("sync");

    s.simple_query("ALTER TABLE alt_t DROP COLUMN extra").expect("drop col");
    assert_eq!(s.describe_statement("alt_sel").expect_err("dropped col").sqlstate.code(), "0A000");
    s.sync().expect("sync");
}

struct BufCopyChannel {
    input: VecDeque<Vec<u8>>,
    started: Option<(CopyDirection, bool, usize)>,
}

impl BufCopyChannel {
    fn for_in(chunks: Vec<Vec<u8>>) -> Self {
        Self { input: VecDeque::from(chunks), started: None }
    }
}

impl CopyChannel for BufCopyChannel {
    fn start(&mut self, direction: CopyDirection, binary: bool, column_count: usize) -> Result<()> {
        self.started = Some((direction, binary, column_count));
        Ok(())
    }
    fn read_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        Ok(self.input.pop_front())
    }
    fn write_chunk(&mut self, _data: &[u8]) -> Result<()> {
        Ok(())
    }
}

#[test]
fn copy_in_and_out_text_csv_and_binary_via_simple_and_extended() {
    let db = Database::in_memory().expect("db");
    let mut s = setup_session(&db);
    s.simple_query("CREATE TABLE cp_t (a int4, b text)").expect("create");

    // Text COPY IN (simple) -> COPY OUT (extended).
    s.set_copy_channel(Some(Box::new(BufCopyChannel::for_in(vec![b"1\thello\n2\t\\N\n".to_vec()]))));
    s.simple_query("COPY cp_t FROM STDIN").expect("copy in text");

    let out_shared = std::rc::Rc::new(std::cell::RefCell::new(Vec::<u8>::new()));
    struct SharedOut(std::rc::Rc<std::cell::RefCell<Vec<u8>>>, Option<bool>);
    impl CopyChannel for SharedOut {
        fn start(&mut self, _d: CopyDirection, binary: bool, _c: usize) -> Result<()> {
            self.1 = Some(binary);
            Ok(())
        }
        fn read_chunk(&mut self) -> Result<Option<Vec<u8>>> {
            Ok(None)
        }
        fn write_chunk(&mut self, data: &[u8]) -> Result<()> {
            self.0.borrow_mut().extend_from_slice(data);
            Ok(())
        }
    }

    s.set_copy_channel(Some(Box::new(SharedOut(std::rc::Rc::clone(&out_shared), None))));
    s.parse("", "COPY (SELECT a, b FROM cp_t ORDER BY a) TO STDOUT", &[]).expect("parse copy out");
    s.bind("", "", &[], &[], &[]).expect("bind copy out");
    let res = s.execute("", 0).expect("exec copy out");
    s.sync().expect("sync copy out");
    assert_eq!(res.status, PortalStatus::Complete { tag: "COPY 2".into() });
    assert_eq!(out_shared.borrow().as_slice(), b"1\thello\n2\t\\N\n");

    // CSV COPY IN (extended) -> CSV COPY OUT (simple).
    s.simple_query("TRUNCATE cp_t").expect("truncate");
    s.set_copy_channel(Some(Box::new(BufCopyChannel::for_in(vec![b"a,b\n10,\"a,b\"\n20,\n".to_vec()]))));
    s.parse("", "COPY cp_t FROM STDIN WITH (FORMAT csv, HEADER true)", &[]).expect("parse csv in");
    s.bind("", "", &[], &[], &[]).expect("bind csv in");
    let csv_in = s.execute("", 0).expect("exec csv in");
    s.sync().expect("sync csv in");
    assert_eq!(csv_in.status, PortalStatus::Complete { tag: "COPY 2".into() });

    out_shared.borrow_mut().clear();
    s.set_copy_channel(Some(Box::new(SharedOut(std::rc::Rc::clone(&out_shared), None))));
    s.simple_query("COPY (SELECT a, b FROM cp_t ORDER BY a) TO STDOUT WITH (FORMAT csv, HEADER true)")
        .expect("copy out csv");
    assert_eq!(out_shared.borrow().as_slice(), b"a,b\n10,\"a,b\"\n20,\n");

    // Binary COPY OUT -> TRUNCATE -> Binary COPY IN (extended).
    out_shared.borrow_mut().clear();
    s.set_copy_channel(Some(Box::new(SharedOut(std::rc::Rc::clone(&out_shared), None))));
    s.simple_query("COPY (SELECT a, b FROM cp_t ORDER BY a) TO STDOUT WITH (FORMAT binary)")
        .expect("copy out bin");
    let bin_bytes = out_shared.borrow().clone();
    assert!(bin_bytes.starts_with(b"PGCOPY\n\xff\r\n\0"));

    s.simple_query("TRUNCATE cp_t").expect("truncate 2");
    s.set_copy_channel(Some(Box::new(BufCopyChannel::for_in(vec![bin_bytes]))));
    s.parse("", "COPY cp_t FROM STDIN WITH (FORMAT binary)", &[]).expect("parse bin in");
    s.bind("", "", &[], &[], &[]).expect("bind bin in");
    let bin_in = s.execute("", 0).expect("exec bin in");
    s.sync().expect("sync bin in");
    assert_eq!(bin_in.status, PortalStatus::Complete { tag: "COPY 2".into() });

    let rows = s.simple_query("SELECT a, b FROM cp_t ORDER BY a").expect("select back");
    assert_eq!(
        rows[0].result.rows(),
        &[vec![Datum::Int4(10), Datum::Text("a,b".into())], vec![Datum::Int4(20), Datum::Null]]
    );
}

#[test]
fn listen_notify_delivers_cross_session_and_defers_in_transaction() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("notify.pga");
    let db = Database::create(&db_path, OpenOptions::default()).expect("create");
    let mut listener = setup_session(&db);
    let mut sender = setup_session(&db);
    let sender_pid = sender.pid();

    listener.simple_query("LISTEN ch_14h").expect("listen");
    sender.simple_query("NOTIFY ch_14h, 'hello'").expect("notify 1");
    let got = listener.take_notifications();
    assert_eq!(got.len(), 1);
    assert_eq!((got[0].pid, got[0].channel.as_str(), got[0].payload.as_str()), (sender_pid, "ch_14h", "hello"));

    // Deferred inside an open transaction block until COMMIT.
    listener.simple_query("BEGIN").expect("begin");
    sender.simple_query("NOTIFY ch_14h, 'deferred'").expect("notify 2");
    assert_eq!(listener.txn_status(), TxnStatus::InTransaction);
    listener.simple_query("COMMIT").expect("commit");
    assert_eq!(listener.txn_status(), TxnStatus::Idle);
    let got2 = listener.take_notifications();
    assert_eq!(got2.len(), 1);
    assert_eq!((got2[0].channel.as_str(), got2[0].payload.as_str()), ("ch_14h", "deferred"));

    drop(listener);
    drop(sender);
    db.close().unwrap();
    drop(db);
}

#[test]
fn nondeterministic_collation_seed_99007_35_groups_and_matches_pg187_semantics() {
    let db = Database::in_memory().expect("db");
    let mut s = setup_session(&db);
    let setup = "\
        create type cmp as (x int, y text);\n\
        create collation ci (provider = icu, locale = 'und-u-ks-level2', deterministic = false);\n\
        create table t1 (id int not null, k int, v bigint, n numeric(12,3), f float8, s text, c text collate ci, d date, o boolean, a int[], p cmp);\n\
        create table t2 (id int not null, k int, v bigint, n numeric(12,3), f float8, s text, c text collate ci, d date, o boolean, a int[], p cmp) partition by range (id);\n\
        create table t3 () inherits (t1);\n\
        insert into t1 values (5, 4, 0, 1.500, -0.0, 'a', 'b', '2020-01-07', NULL, '{}', ROW(NULL,'y')::cmp);\n\
        insert into t1 values (13, 1, 1, 0.000, 1.25, 'a', '', '2021-06-01', NULL, '{}', ROW(2,NULL)::cmp);\n\
        insert into t3 values (3001, 0, NULL, NULL, 3, 'ab', 'B', '2019-12-31', true, NULL, ROW(2,NULL)::cmp);\n\
        insert into t3 values (3009, 1, 1, 1.500, -0.0, 'a', NULL, '2019-12-31', NULL, '{}', ROW(2,NULL)::cmp);\n";
    s.simple_query(setup).expect("setup");
    let query = "select b.k is null, coalesce(b.c, 'none'), count(*), count(b.v), max(a.v) \
                 from t1 b right join t1 a on a.s = b.s left join t2 c on b.k = c.v \
                 where c.id is null or a.s like 'a%' group by 1, 2";
    for setting in ["SET enable_hashagg = on", "SET enable_hashagg = off"] {
        s.simple_query(setting).expect("setting");
        let res = s.simple_query(query).expect("query");
        let mut norm: Vec<(bool, String, i64, i64, i64)> = res[0]
            .result
            .rows()
            .iter()
            .map(|r| {
                let c = r[1].as_str().expect("text").to_ascii_lowercase();
                (r[0].as_bool().expect("bool"), c, r[2].as_i64().expect("c*"), r[3].as_i64().expect("cv"), r[4].as_i64().expect("max"))
            })
            .collect();
        norm.sort();
        assert_eq!(
            norm,
            vec![
                (false, "".into(), 3, 3, 1),
                (false, "b".into(), 4, 3, 1),
                (false, "none".into(), 3, 3, 1),
            ],
            "unexpected result under {setting}"
        );
    }
}
