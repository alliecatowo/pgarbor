//! End-to-end tests for Wave 65 closures (`TYPE-TYPMOD-IDENT`, `CAT-EXT-07`, `C-P2-3`, `SQL-25`, `SQL-42`).

use super::{scalar_text, Database, Result, SessionOptions};
use crate::{MemChannel, Session};

#[path = "session_utility_wave66_tests.rs"]
mod session_utility_wave66_tests;

fn copy_in(s: &mut Session, sql: &str, data: &[u8]) -> Result<String> {
    s.set_copy_channel(Some(Box::new(MemChannel { input: Some(data.to_vec()), output: Vec::new() })));
    let res = s.simple_query(sql);
    s.set_copy_channel(None);
    Ok(res?.into_iter().last().map(|r| r.result.tag().to_string()).unwrap_or_default())
}

#[test]
fn wave65_typmod_ident_cat_ext_07_and_copy_closures() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;

    // TYPE-TYPMOD-IDENT: PG 18.7 pg_strtoint32_safe 22P02 for typmodin types via regtype, 42601 for non-typmodin.
    for (sql, want_msg) in [
        ("SELECT 'bpchar(foo)'::regtype", "invalid input syntax for type integer: \"foo\""),
        ("SELECT 'numeric(10, foo)'::regtype", "invalid input syntax for type integer: \"foo\""),
        ("SELECT 'bit(foo)'::regtype", "invalid input syntax for type integer: \"foo\""),
        ("SELECT 'bit varying(foo)'::regtype", "invalid input syntax for type integer: \"foo\""),
        ("SELECT 'timetz(foo)'::regtype", "invalid input syntax for type integer: \"foo\""),
        ("SELECT 'timestamptz(foo)'::regtype", "invalid input syntax for type integer: \"foo\""),
        ("SELECT 'pg_catalog.varchar(foo)'::regtype", "invalid input syntax for type integer: \"foo\""),
        ("SELECT 'bpchar(\"Foo\")'::regtype", "invalid input syntax for type integer: \"Foo\""),
    ] {
        let err = s.simple_query(sql).expect_err(sql);
        assert_eq!((err.sqlstate.code(), err.message.as_str()), ("22P02", want_msg), "{sql}");
    }
    for sql in [
        "SELECT 'bit(1+1)'::regtype",
        "SELECT 'bit varying(1+1)'::regtype",
        "SELECT 'numeric(foo, 1+1)'::regtype",
    ] {
        let err = s.simple_query(sql).expect_err(sql);
        assert_eq!((err.sqlstate.code(), err.message.as_str()), ("42601", "type modifiers must be simple constants or identifiers"), "{sql}");
    }
    let err = s.simple_query("SELECT 'int4(foo)'::regtype").expect_err("int4(foo)");
    assert_eq!((err.sqlstate.code(), err.message.as_str()), ("42601", "type modifier is not allowed for type \"int4\""));

    // CAT-EXT-07 / C-P2-3: ALTER EXTENSION plpgsql SET SCHEMA precedence before & after materialization.
    s.simple_query("CREATE ROLE w65_u; CREATE SCHEMA w65_s AUTHORIZATION w65_u;")?;
    s.simple_query("SET ROLE w65_u;")?;
    let e = s.simple_query("ALTER EXTENSION no_such_ext SET SCHEMA no_such_schema;").expect_err("42704");
    assert_eq!(e.sqlstate.code(), "42704");
    let e = s.simple_query("ALTER EXTENSION plpgsql SET SCHEMA no_such_schema;").expect_err("3F000");
    assert_eq!(e.sqlstate.code(), "3F000");
    let e = s.simple_query("ALTER EXTENSION plpgsql SET SCHEMA pg_catalog;").expect_err("42501 schema");
    assert_eq!((e.sqlstate.code(), e.message.as_str()), ("42501", "permission denied for schema pg_catalog"));
    let e = s.simple_query("ALTER EXTENSION plpgsql SET SCHEMA w65_s;").expect_err("42501 owner");
    assert_eq!((e.sqlstate.code(), e.message.as_str()), ("42501", "must be owner of extension plpgsql"));
    s.simple_query("RESET ROLE;")?;
    s.simple_query("ALTER EXTENSION plpgsql SET SCHEMA pg_catalog;")?;
    let e = s.simple_query("ALTER EXTENSION plpgsql SET SCHEMA w65_s;").expect_err("0A000 non-relocatable");
    assert_eq!((e.sqlstate.code(), e.message.as_str()), ("0A000", "extension \"plpgsql\" does not support SET SCHEMA"));

    // Materialize plpgsql via ADD/DROP VIEW and FUNCTION and re-check SET SCHEMA order.
    s.simple_query("CREATE VIEW w65_v_ext AS SELECT 1 AS a; CREATE FUNCTION w65_f_ext() RETURNS int LANGUAGE sql AS 'SELECT 1';")?;
    s.simple_query("ALTER EXTENSION plpgsql ADD VIEW w65_v_ext; ALTER EXTENSION plpgsql ADD FUNCTION w65_f_ext();")?;
    s.simple_query("SET ROLE w65_u;")?;
    let e = s.simple_query("ALTER EXTENSION plpgsql SET SCHEMA no_such_schema;").expect_err("3F000 materialized");
    assert_eq!(e.sqlstate.code(), "3F000");
    let e = s.simple_query("ALTER EXTENSION plpgsql SET SCHEMA pg_catalog;").expect_err("42501 schema materialized");
    assert_eq!((e.sqlstate.code(), e.message.as_str()), ("42501", "permission denied for schema pg_catalog"));
    let e = s.simple_query("ALTER EXTENSION plpgsql SET SCHEMA w65_s;").expect_err("42501 owner materialized");
    assert_eq!((e.sqlstate.code(), e.message.as_str()), ("42501", "must be owner of extension plpgsql"));
    s.simple_query("RESET ROLE;")?;
    s.simple_query("ALTER EXTENSION plpgsql SET SCHEMA pg_catalog;")?;
    let e = s.simple_query("ALTER EXTENSION plpgsql SET SCHEMA w65_s;").expect_err("0A000 non-relocatable materialized");
    assert_eq!((e.sqlstate.code(), e.message.as_str()), ("0A000", "extension \"plpgsql\" does not support SET SCHEMA"));
    s.simple_query("ALTER EXTENSION plpgsql DROP VIEW w65_v_ext; ALTER EXTENSION plpgsql DROP FUNCTION w65_f_ext();")?;
    // C-P2-4: DROP OWNED BY a role must not delete a materialized builtin membership override row.
    s.simple_query("GRANT pg_read_all_stats TO pg_monitor WITH ADMIN OPTION; DROP OWNED BY w65_u;")?;
    assert_eq!(
        scalar_text(&mut s, "SELECT count(*)::text || '|' || string_agg(admin_option::text, ',') FROM pg_auth_members WHERE roleid = 'pg_read_all_stats'::regrole AND member = 'pg_monitor'::regrole")?,
        "1|true"
    );
    // DROP OWNED BY w65_u already dropped w65_s, which w65_u owned.
    s.simple_query("DROP VIEW w65_v_ext; DROP FUNCTION w65_f_ext(); DROP ROLE w65_u;")?;

    // SQL-25: COPY view(a) FROM STDIN with INSTEAD OF INSERT trigger, view default, WHERE, and RETURN NULL.
    s.simple_query("CREATE TABLE w65_vb(a int, b text); CREATE VIEW w65_vv AS SELECT a, b FROM w65_vb;")?;
    s.simple_query("ALTER VIEW w65_vv ALTER COLUMN b SET DEFAULT 'def_b';")?;
    s.simple_query(
        "CREATE FUNCTION w65_vv_ins() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN IF NEW.a < 0 THEN RETURN NULL; END IF; \
         INSERT INTO w65_vb VALUES (NEW.a, upper(NEW.b)); RETURN NEW; END $$;",
    )?;
    s.simple_query("CREATE TRIGGER w65_vv_t INSTEAD OF INSERT ON w65_vv FOR EACH ROW EXECUTE FUNCTION w65_vv_ins();")?;
    assert_eq!(copy_in(&mut s, "COPY w65_vv(a) FROM STDIN WHERE a <> 0;", b"-1\n0\n2\n")?, "COPY 2");
    assert_eq!(copy_in(&mut s, "COPY w65_vv FROM STDIN;", b"3\thi\n")?, "COPY 1");
    assert_eq!(scalar_text(&mut s, "SELECT string_agg(a::text || ':' || b, ',' ORDER BY a) FROM w65_vb")?, "2:DEF_B,3:HI");
    s.simple_query("CREATE VIEW w65_plain_v AS SELECT a, b FROM w65_vb;")?;
    let err = copy_in(&mut s, "COPY w65_plain_v FROM STDIN;", b"1\tx\n").expect_err("plain view 42809");
    assert_eq!(err.sqlstate.code(), "42809");

    // SQL-42: COPY FROM WHERE ctid = '(4294967295,0)'::tid, short-circuit xmin, runtime 0A000 with COPY line context.
    s.simple_query("CREATE TABLE w65_cp(a int);")?;
    assert_eq!(copy_in(&mut s, "COPY w65_cp FROM STDIN WHERE ctid = '(4294967295,0)'::tid;", b"10\n")?, "COPY 1");
    assert_eq!(copy_in(&mut s, "COPY w65_cp FROM STDIN WHERE false AND xmin::text = '1';", b"20\n")?, "COPY 0");
    for col in ["xmin", "xmax", "cmin", "cmax"] {
        let q = format!("COPY w65_cp FROM STDIN WHERE a = 1 OR {col}::text <> '';");
        let err = copy_in(&mut s, &q, b"1\n30\n").expect_err(col);
        assert_eq!((err.sqlstate.code(), err.message.as_str()), ("0A000", "cannot retrieve a system column in this context"), "{col}");
        assert!(err.context.as_deref().unwrap_or("").contains("COPY w65_cp, line 2"), "{col} unexpected context: {:?}", err.context);
    }
    assert_eq!(scalar_text(&mut s, "SELECT string_agg(a::text, ',' ORDER BY a) FROM w65_cp")?, "10");
    Ok(())
}
