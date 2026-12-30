//! End-to-end tests for Wave 69 closures (`TYP-40` builtin hashing, `CAT-49` TOAST table ACLs,
//! `SQL-EXT-01`/`SQL-EXT-02` extension member & comment parity).

use super::{scalar_text, Database, Result, SessionOptions};
use crate::OpenOptions;

#[path = "session_utility_wave70_tests.rs"]
mod session_utility_wave70_tests;

#[test]
fn wave69_hash_toast_acl_and_ext_comment_closures() -> Result<()> {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("wave69.pga");
    let toast_oid: String;
    let toast_name: String;
    {
        let db = Database::create(&db_path, OpenOptions::default())?;
        let mut s = db.session("main", SessionOptions::default())?;

        // TYP-40: hash_record(_extended) & hash_array(_extended) match PG 18.7 oracle bit-for-bit.
        assert_eq!(
            scalar_text(&mut s, "SELECT hash_record(ROW(1.5::float4, 2.5::float8, 3.25::numeric))::text")?,
            "-1194988257"
        );
        assert_eq!(
            scalar_text(&mut s, "SELECT hash_record_extended(ROW(1.5::float4, 2.5::float8, 3.25::numeric), 42)::text")?,
            "8209932432509010971"
        );
        assert_eq!(
            scalar_text(&mut s, "SELECT hash_record(ROW('1 day 2 hours'::interval, '12:34:56+02'::timetz))::text")?,
            "353439913"
        );
        assert_eq!(
            scalar_text(
                &mut s,
                "SELECT hash_record(ROW('192.168.1.1/24'::inet, '10.0.0.0/8'::cidr, '08:00:2b:01:02:03'::macaddr, '08:00:2b:01:02:03:04:05'::macaddr8))::text",
            )?,
            "-2093263732"
        );
        assert_eq!(
            scalar_text(
                &mut s,
                "SELECT hash_record(ROW('0/16B3748'::pg_lsn, '42'::xid, '100'::xid8, '7'::cid, '(1,2)'::tid))::text",
            )?,
            "-503681092"
        );
        assert_eq!(
            scalar_text(&mut s, "SELECT hash_record(ROW('{\"a\":1}'::jsonb, '1 2 3'::oidvector))::text")?,
            "-219144781"
        );
        assert_eq!(
            scalar_text(&mut s, "SELECT hash_array(ARRAY['1 day'::interval, '2 hours'::interval])::text")?,
            "-1280557289"
        );
        assert_eq!(
            scalar_text(&mut s, "SELECT hash_array(ARRAY['192.168.1.1'::inet, '10.0.0.1'::inet])::text")?,
            "31024680"
        );
        assert_eq!(
            scalar_text(&mut s, "SELECT hash_array(ARRAY['0/16B3748'::pg_lsn])::text")?,
            "-486117215"
        );
        assert_eq!(
            scalar_text(&mut s, "SELECT hash_array(ARRAY['(1,2)'::tid])::text")?,
            "-1827449941"
        );
        assert_eq!(
            scalar_text(&mut s, "SELECT hash_array(ARRAY['1 2'::oidvector])::text")?,
            "456323531"
        );
        assert_eq!(
            scalar_text(&mut s, "SELECT hash_record(ROW('1 2'::int2vector))::text")?,
            "-2087800271"
        );
        assert_eq!(
            scalar_text(&mut s, "SELECT hash_array(ARRAY['1 2'::int2vector])::text")?,
            "-2087800240"
        );
        s.simple_query("CREATE TYPE w69_comp_h AS (a int, b text);")?;
        assert_eq!(
            scalar_text(&mut s, "SELECT hash_array(ARRAY[(1,'x')::w69_comp_h, (2,'y')::w69_comp_h])::text")?,
            "-1301171728"
        );
        assert_eq!(
            scalar_text(&mut s, "SELECT hash_array_extended(ARRAY[(1,'x')::w69_comp_h, (2,'y')::w69_comp_h], 7)::text")?,
            "2469830512849674430"
        );
        assert_eq!(
            scalar_text(&mut s, "SELECT hash_record(ROW(1.5::float4, '1 day'::interval, '{\"a\":1}'::jsonb)::record)::text")?,
            "-1555326320"
        );
        assert_eq!(
            scalar_text(&mut s, "SELECT hash_array(ARRAY['=r/postgres'::aclitem, 'postgres=ar*w/postgres'::aclitem])::text")?,
            "1360"
        );
        let err = s.simple_query("SELECT hash_record(ROW('1'::json)::record);").expect_err("json unhashable");
        assert_eq!(err.sqlstate.code(), "42883");
        assert_eq!(err.message, "could not identify a hash function for type json");
        s.simple_query("CREATE TYPE w69_jr AS RANGE (subtype = jsonb);")?;
        assert_eq!(
            scalar_text(&mut s, "SELECT hash_range(w69_jr('{\"a\":1}', '{\"b\":2}'))::text")?,
            "-1681587677"
        );

        // CAT-49: TOAST table & column GRANT / REVOKE and reload persistence.
        s.simple_query("CREATE ROLE w69_r; CREATE TABLE w69_toast(id int, body text);")?;
        toast_oid = scalar_text(&mut s, "SELECT reltoastrelid::text FROM pg_class WHERE relname = 'w69_toast'")?;
        toast_name = scalar_text(&mut s, &format!("SELECT relname FROM pg_class WHERE oid = {toast_oid}::oid"))?;
        s.simple_query(&format!("GRANT SELECT ON pg_toast.{toast_name} TO w69_r;"))?;
        s.simple_query(&format!("GRANT SELECT (chunk_id) ON pg_toast.{toast_name} TO w69_r;"))?;
        assert_eq!(scalar_text(&mut s, &format!("SELECT has_table_privilege('w69_r', {toast_oid}::oid, 'SELECT')::text"))?, "true");
        assert_eq!(scalar_text(&mut s, &format!("SELECT has_column_privilege('w69_r', {toast_oid}::oid, 'chunk_id', 'SELECT')::text"))?, "true");
        assert!(scalar_text(&mut s, &format!("SELECT coalesce(relacl::text, '') FROM pg_class WHERE oid = {toast_oid}::oid"))?.contains("w69_r=r/postgres"));
        assert!(scalar_text(&mut s, &format!("SELECT coalesce(attacl::text, '') FROM pg_attribute WHERE attrelid = {toast_oid}::oid AND attname = 'chunk_id'"))?.contains("w69_r=r/postgres"));

        // SQL-EXT-01 & SQL-EXT-02: PG 18.7 errors for non-member extension targets & COMMENT ON TRANSFORM.
        for kind_sql in [
            "ALTER EXTENSION plpgsql ADD TABLESPACE pg_default;",
            "ALTER EXTENSION plpgsql ADD DATABASE postgres;",
            "ALTER EXTENSION plpgsql ADD ROLE postgres;",
            "ALTER EXTENSION no_such_w69_ext DROP DATABASE no_such_w69_db;",
        ] {
            let err = s.simple_query(kind_sql).expect_err(kind_sql);
            assert_eq!(err.sqlstate.code(), "42P17", "sql={kind_sql} msg={}", err.message);
            assert_eq!(err.message, "cannot add an object of this type to an extension", "sql={kind_sql}");
        }
        let err = s.simple_query("ALTER EXTENSION plpgsql ADD POLICY p ON w69_toast;").expect_err("policy syntax");
        assert_eq!(err.sqlstate.code(), "42601");
        let err = s.simple_query("SECURITY LABEL ON TRANSFORM FOR int LANGUAGE plpgsql IS 'x';").expect_err("seclabel transform syntax");
        assert_eq!(err.sqlstate.code(), "42601");
        let err = s.simple_query("COMMENT ON TRANSFORM FOR int LANGUAGE plpgsql IS 'hello';").expect_err("missing transform");
        assert_eq!(err.sqlstate.code(), "42704");
        assert!(err.message.contains("transform for type"), "msg={}", err.message);
    }

    // Reopen persisted DB and verify TOAST ACLs survive reload, block DROP ROLE, and REVOKE cascades.
    let db = Database::open(&db_path, OpenOptions::default())?;
    let mut s = db.session("main", SessionOptions::default())?;
    assert_eq!(scalar_text(&mut s, &format!("SELECT has_table_privilege('w69_r', {toast_oid}::oid, 'SELECT')::text"))?, "true");
    assert_eq!(scalar_text(&mut s, &format!("SELECT has_column_privilege('w69_r', {toast_oid}::oid, 'chunk_id', 'SELECT')::text"))?, "true");
    let err = s.simple_query("DROP ROLE w69_r;").expect_err("role has TOAST table ACL");
    assert_eq!(err.sqlstate.code(), "2BP01");
    s.simple_query(&format!("REVOKE SELECT ON pg_toast.{toast_name} FROM w69_r;"))?;
    assert_eq!(scalar_text(&mut s, &format!("SELECT has_table_privilege('w69_r', {toast_oid}::oid, 'SELECT')::text"))?, "false");
    assert_eq!(scalar_text(&mut s, &format!("SELECT has_column_privilege('w69_r', {toast_oid}::oid, 'chunk_id', 'SELECT')::text"))?, "false");
    s.simple_query("DROP ROLE w69_r;")?;
    Ok(())
}
