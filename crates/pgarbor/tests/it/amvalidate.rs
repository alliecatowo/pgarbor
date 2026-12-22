//! `amvalidate()` for every index access method. Expected messages were taken from PostgreSQL 18.6.
use crate::support;
use pgarbor::{Database, Session};
use pgarbor_common::Severity;
use pgarbor_types::Datum;
use support::{execute, rows, session};

/// Runs `amvalidate` on the class `name` and compares the INFO messages, without the words every one of
/// them starts with: `F` stands for `operator family "<family>" of access method <am>` and `C` for the
/// same of the class.
fn check(s: &mut Session, name: &str, am: &str, valid: bool, want: &[&str]) {
    let sql = format!("SELECT amvalidate(oid) FROM pg_opclass WHERE opcname = '{name}'");
    let output = s.simple_query(&sql).expect(&sql);
    let notices: Vec<_> = output.iter().flat_map(|o| o.notices.iter()).collect();
    assert!(notices.iter().all(|n| n.severity == Severity::Info && n.sqlstate.code() == "42P17"), "{notices:?}");
    let short: Vec<String> = notices
        .iter()
        .map(|n| {
            n.message
                .replace(&format!("operator family \"{}\" of access method {am}", name.replace('c', "f")), "F")
                .replace(&format!("operator class \"{name}\" of access method {am}"), "C")
        })
        .collect();
    assert_eq!(short, want, "{name}");
    assert_eq!(rows(s, &sql), [[Datum::Bool(valid)]], "{name}");
}

#[test]
fn builtin_and_bundled_classes_are_valid() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for name in ["btree_gin", "btree_gist", "citext", "cube", "hstore", "intarray", "ltree", "pg_trgm"] {
        execute(&mut s, &format!("CREATE EXTENSION {name}"));
    }
    let output = s.simple_query("SELECT opcname::text FROM pg_opclass WHERE NOT amvalidate(oid)").unwrap();
    let notices: Vec<_> = output.iter().flat_map(|o| o.notices.iter()).map(|n| n.message.as_str()).collect();
    assert_eq!(notices, Vec::<&str>::new());
    let error = s.simple_query("SELECT amvalidate(1)").unwrap_err();
    assert_eq!((error.sqlstate.code(), error.message.as_str()), ("XX000", "cache lookup failed for operator class 1"));
}

#[test]
fn every_method_reports_its_broken_rules() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE FUNCTION h2(int4) RETURNS int4 IMMUTABLE LANGUAGE sql AS 'SELECT 1'");

    execute(&mut s, "CREATE OPERATOR FAMILY f1 USING btree");
    execute(
        &mut s,
        "CREATE OPERATOR CLASS c1 FOR TYPE int4 USING btree FAMILY f1 AS OPERATOR 1 <, OPERATOR 2 <=, \
         FUNCTION 1 btint4cmp(int4,int4), FUNCTION 4 btequalimage(oid)",
    );
    check(&mut s, "c1", "btree", false, &["F is missing operator(s) for types integer and integer"]);
    execute(
        &mut s,
        "ALTER OPERATOR FAMILY f1 USING btree ADD OPERATOR 1 < (int4,int8), OPERATOR 3 = (int8,int8), \
         FUNCTION 1 (int4,int8) btint48cmp(int4,int8)",
    );
    check(
        &mut s,
        "c1",
        "btree",
        false,
        &[
            "F is missing operator(s) for types bigint and bigint",
            "F is missing support function for types bigint and bigint",
            "F is missing operator(s) for types integer and bigint",
            "F is missing operator(s) for types integer and integer",
            "F is missing cross-type operator(s)",
        ],
    );

    execute(&mut s, "CREATE OPERATOR CLASS h1 FOR TYPE int4 USING hash AS OPERATOR 1 =, FUNCTION 1 h2(int4)");
    check(&mut s, "h1", "hash", true, &[]);
    execute(&mut s, "ALTER OPERATOR FAMILY h1 USING hash ADD OPERATOR 1 = (int4, int8)");
    check(
        &mut s,
        "h1",
        "hash",
        false,
        &["F lacks support function for operator =(integer,bigint)", "F is missing cross-type operator(s)"],
    );

    execute(
        &mut s,
        "CREATE OPERATOR CLASS g1 FOR TYPE int4 USING gist AS OPERATOR 1 =, FUNCTION 1 h2(int4), \
         FUNCTION 12 (int4,int4) gist_translate_cmptype_common(int4), STORAGE box",
    );
    check(
        &mut s,
        "g1",
        "gist",
        false,
        &[
            "F contains function h2(integer) with wrong signature for support number 1",
            "F contains function gist_translate_cmptype_common(integer) with wrong signature for support number 12",
            "C is missing support function 2",
            "C is missing support function 5",
            "C is missing support function 6",
            "C is missing support function 7",
        ],
    );
    execute(
        &mut s,
        "CREATE OPERATOR CLASS g2 FOR TYPE point USING gist AS OPERATOR 1 <-> FOR ORDER BY integer_ops, OPERATOR 2 <<, \
         FUNCTION 1 gist_point_consistent(internal,point,smallint,oid,internal), \
         FUNCTION 3 (point, int4) gist_point_compress(internal)",
    );
    check(
        &mut s,
        "g2",
        "gist",
        false,
        &[
            "F contains support function gist_point_compress(internal) with different left and right input types",
            "F contains unsupported ORDER BY specification for operator <->(point,point)",
            "F contains incorrect ORDER BY opfamily specification for operator <->(point,point)",
            "C is missing support function 2",
            "C is missing support function 5",
            "C is missing support function 6",
            "C is missing support function 7",
        ],
    );

    execute(
        &mut s,
        "CREATE OPERATOR CLASS g4 FOR TYPE int4 USING gin AS OPERATOR 1 =, FUNCTION 2 ginarrayextract(anyarray,internal)",
    );
    check(
        &mut s,
        "g4",
        "gin",
        false,
        &[
            "F contains function ginarrayextract(anyarray,internal) with wrong signature for support number 2",
            "C is missing support function 3",
            "C is missing support function 4 or 6",
        ],
    );

    execute(
        &mut s,
        "CREATE OPERATOR CLASS s2 FOR TYPE polygon USING spgist AS OPERATOR 1 <<, \
         FUNCTION 1 spg_bbox_quad_config(internal,internal), FUNCTION 6 spg_poly_quad_compress(polygon)",
    );
    check(
        &mut s,
        "s2",
        "spgist",
        false,
        &[
            "SP-GiST leaf data type box does not match declared type polygon",
            "F is missing support function 2 for type polygon",
            "F is missing support function 3 for type polygon",
            "F is missing support function 4 for type polygon",
            "F is missing support function 5 for type polygon",
        ],
    );

    execute(
        &mut s,
        "CREATE OPERATOR CLASS b1 FOR TYPE int4 USING brin AS OPERATOR 1 <, FUNCTION 1 brin_minmax_opcinfo(internal), \
         FUNCTION 11 h2(int4), FUNCTION 2 h2(int4)",
    );
    execute(
        &mut s,
        "ALTER OPERATOR FAMILY b1 USING brin ADD OPERATOR 2 < (int8,int8), OPERATOR 7 < (int4,int8), \
         FUNCTION 3 (int8, int8) h2(int4)",
    );
    check(
        &mut s,
        "b1",
        "brin",
        false,
        &[
            "F contains function h2(integer) with wrong signature for support number 3",
            "F contains function h2(integer) with wrong signature for support number 2",
            "F is missing operator(s) for types bigint and bigint",
            "F is missing support function(s) for types bigint and bigint",
            "F is missing operator(s) for types integer and integer",
            "F is missing support function(s) for types integer and integer",
            "C is missing operator(s)",
            "C is missing support function 3",
            "C is missing support function 4",
        ],
    );

    // A user access method follows the rules, and has the name, of its handler.
    execute(&mut s, "CREATE ACCESS METHOD gist2 TYPE INDEX HANDLER gisthandler");
    execute(&mut s, "CREATE OPERATOR CLASS u1 FOR TYPE int4 USING gist2 AS OPERATOR 1 =");
    check(
        &mut s,
        "u1",
        "gist",
        false,
        &[
            "C is missing support function 1",
            "C is missing support function 2",
            "C is missing support function 5",
            "C is missing support function 6",
            "C is missing support function 7",
        ],
    );
}
