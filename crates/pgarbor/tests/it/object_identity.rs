//! `pg_identify_object` of the classes around operators and access methods. Expected values come from
//! PostgreSQL 18.6.
use pgarbor::{Database, Session, SessionOptions, StatementResult};

const OBJECTS: &str = r#"
    CREATE SCHEMA "My S";
    CREATE TYPE "My S".ty AS (a int);
    CREATE FUNCTION bf("My S".ty) RETURNS bool LANGUAGE sql IMMUTABLE AS 'SELECT true';
    CREATE OPERATOR "My S".!!! (rightarg = "My S".ty, procedure = bf);
    CREATE CAST ("My S".ty AS bool) WITH FUNCTION bf("My S".ty);
    CREATE COLLATION "My S"."Co" (provider = libc, locale = 'C');
    CREATE ACCESS METHOD "My Am" TYPE INDEX HANDLER hashhandler;
    CREATE OPERATOR FAMILY "My S"."Fam" USING "My Am";
    CREATE OPERATOR CLASS "My S"."Cls" FOR TYPE int4 USING "My Am" FAMILY "My S"."Fam"
        AS OPERATOR 1 =, FUNCTION 1 hashint4(int4);"#;

fn session() -> Session {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(OBJECTS).expect("objects");
    s
}

/// `(type,schema,name,identity) (type,names,args)` of the newest object of a catalog.
fn identity(s: &mut Session, catalog: &str) -> String {
    let sql = format!(
        "SELECT pg_identify_object('{catalog}'::regclass, oid, 0)::text || ' '
                || pg_identify_object_as_address('{catalog}'::regclass, oid, 0)::text
         FROM {catalog} ORDER BY oid DESC LIMIT 1"
    );
    let out = s.simple_query(&sql).unwrap_or_else(|e| panic!("{sql}: {} {}", e.sqlstate.code(), e.message));
    match &out.last().expect("a statement").result {
        StatementResult::Rows { rows, .. } => rows[0][0].as_str().unwrap_or("NULL").to_string(),
        other => panic!("expected rows: {other:?}"),
    }
}

#[test]
fn objects_around_an_access_method_have_identities() {
    let mut s = session();
    let expected = [
        ("pg_operator", r#"(operator,"""My S""",,"""My S"".!!!(NONE,""My S"".ty)") (operator,"{""My S"",!!!}","{""\\""My S\\"".ty""}")"#),
        ("pg_cast", r#"(cast,,,"(""My S"".ty AS boolean)") (cast,"{""\\""My S\\"".ty""}",{boolean})"#),
        ("pg_collation", r#"(collation,"""My S""","""Co""","""My S"".""Co""") (collation,"{""My S"",Co}",{})"#),
        ("pg_am", r#"("access method",,"""My Am""","""My Am""") ("access method","{""My Am""}",{})"#),
        ("pg_opfamily", r#"("operator family","""My S""","""Fam""","""My S"".""Fam"" USING My Am") ("operator family","{""My Am"",""My S"",Fam}",{})"#),
        ("pg_opclass", r#"("operator class","""My S""","""Cls""","""My S"".""Cls"" USING ""My Am""") ("operator class","{""My Am"",""My S"",Cls}",{})"#),
        ("pg_amop", r#"("operator of access method",,,"operator 1 (integer, integer) of ""My S"".""Fam"" USING My Am") ("operator of access method","{""My Am"",""My S"",Fam,1}","{integer,integer}")"#),
        ("pg_amproc", r#"("function of access method",,,"function 1 (integer, integer) of ""My S"".""Fam"" USING My Am") ("function of access method","{""My Am"",""My S"",Fam,1}","{integer,integer}")"#),
    ];
    for (catalog, text) in expected {
        assert_eq!(identity(&mut s, catalog), text, "{catalog}");
    }
}

#[test]
fn only_a_superuser_comments_on_an_access_method() {
    let mut s = session();
    s.simple_query(r#"COMMENT ON ACCESS METHOD "My Am" IS 'mine'"#).expect("comment");
    s.simple_query("CREATE ROLE plain; SET ROLE plain").expect("role");
    let error = s.simple_query(r#"COMMENT ON ACCESS METHOD "My Am" IS 'x'"#).err().expect("not a superuser");
    assert_eq!((error.sqlstate.code(), error.message.as_str()), ("42501", "must be superuser"));
}
