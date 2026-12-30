//! More tests for the bundled extensions.

use super::{check, failure, session, text};
use crate::support::execute;
use pgarbor::Database;

#[test]
fn trusted_extensions_need_only_create_on_the_database() {
    let db = Database::in_memory().expect("create");
    let mut admin = session(&db, "postgres");
    execute(&mut admin, "CREATE ROLE maker LOGIN");
    let mut maker = session(&db, "maker");
    assert_eq!(failure(&mut maker, "CREATE EXTENSION hstore"), "42501 permission denied to create extension \"hstore\"");
    execute(&mut admin, "GRANT CREATE ON DATABASE postgres TO maker");
    execute(&mut maker, "CREATE EXTENSION hstore");
    assert_eq!(failure(&mut maker, "CREATE EXTENSION xml2"), "42501 permission denied to create extension \"xml2\"");
    let owners = "SELECT extowner::regrole::text || (SELECT proowner::regrole::text FROM pg_proc WHERE proname = 'akeys') \
                  FROM pg_extension WHERE extname = 'hstore'";
    assert_eq!(text(&mut admin, owners), "makerpostgres");
}

#[test]
fn required_extensions_block_a_drop() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "postgres");
    execute(&mut s, "CREATE EXTENSION earthdistance CASCADE");
    let refused = "2BP01 cannot drop extension cube because other objects depend on it";
    assert_eq!(failure(&mut s, "DROP EXTENSION cube"), refused);
    execute(&mut s, "DROP EXTENSION cube CASCADE");
    let left = "SELECT count(*)::text FROM pg_extension WHERE extname IN ('cube', 'earthdistance')";
    assert_eq!(text(&mut s, left), "0");
    assert_eq!(text(&mut s, "SELECT count(*)::text FROM pg_type WHERE typname IN ('cube', 'earth')"), "0");
}

#[test]
fn plpgsql_can_be_dropped_and_installed_again() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "postgres");
    execute(&mut s, "DROP EXTENSION plpgsql");
    assert_eq!(failure(&mut s, "DO $$ BEGIN END $$"), "42704 language \"plpgsql\" does not exist");
    let installed = "SELECT coalesce(installed_version, 'none') FROM pg_available_extensions WHERE name = 'plpgsql'";
    assert_eq!(text(&mut s, installed), "none");
    execute(&mut s, "CREATE EXTENSION plpgsql");
    execute(&mut s, "DO $$ BEGIN END $$");
    assert_eq!(text(&mut s, installed), "1.0");
}

#[test]
fn c_functions_show_their_module() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "postgres");
    execute(&mut s, "CREATE EXTENSION ltree");
    execute(&mut s, "CREATE EXTENSION xml2");
    assert_eq!(
        text(&mut s, "SELECT pg_get_functiondef('nlevel(ltree)'::regprocedure)"),
        "CREATE OR REPLACE FUNCTION public.nlevel(ltree)\n RETURNS integer\n LANGUAGE c\n IMMUTABLE PARALLEL SAFE STRICT\n\
         AS '$libdir/ltree', $function$nlevel$function$\n"
    );
    assert_eq!(text(&mut s, "SELECT probin::text FROM pg_proc WHERE proname = 'xpath_bool'"), "$libdir/pgxml");
}

#[test]
fn unimplemented_extension_functions_say_so() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "postgres");
    execute(&mut s, "CREATE EXTENSION xml2");
    let call = "SELECT xslt_process('<a/>', '<b/>')";
    assert!(failure(&mut s, call).starts_with("0A000 "));
}

/// An extension's SQL script creates in the target schema, `pg_catalog` included.
#[test]
fn extension_scripts_create_in_pg_catalog() {
    check(
        &[
            "CREATE EXTENSION cube",
            "CREATE EXTENSION earthdistance SCHEMA pg_catalog",
            "CREATE EXTENSION xml2 SCHEMA pg_catalog",
        ],
        &[
            (
                "SELECT string_agg(DISTINCT pronamespace::regnamespace::text, ',') FROM pg_proc WHERE proname IN ('earth', 'll_to_earth', 'xpath_list')",
                "pg_catalog",
            ),
            (
                "SELECT typnamespace::regnamespace::text FROM pg_type WHERE typname = 'earth'",
                "pg_catalog",
            ),
            ("SELECT round(latitude(ll_to_earth(10, 20)))::text", "10"),
        ],
        &[],
    );
}

#[test]
fn no_extension_update_path_leads_backwards() {
    check(
        &["CREATE EXTENSION pg_trgm"],
        &[],
        &[(
            "ALTER EXTENSION pg_trgm UPDATE TO '1.3'",
            r#"22023 extension "pg_trgm" has no update path from version "1.6" to version "1.3""#,
        )],
    );
}

#[test]
fn no_btree_index_on_values_holding_a_cube() {
    check(
        &[
            "CREATE EXTENSION cube",
            "CREATE TYPE one AS (c cube)",
            "CREATE TYPE cubes AS RANGE (subtype = cube)",
            "CREATE TABLE held (a cube[], r one, g cubes)",
            "INSERT INTO held VALUES (array['(1)'::cube], row('(1)'), cubes('(1)', '(1)', '[]'))",
            "INSERT INTO held VALUES (array['(-1)'::cube], row('(-1)'), cubes('(-1)', '(-1)', '[]'))",
        ],
        &[
            ("SELECT string_agg(a::text, ' ' ORDER BY a) FROM held", "{(-1)} {(1)}"),
            ("SELECT a::text FROM held WHERE a > array['(0)'::cube]", "{(1)}"),
        ],
        &[
            ("CREATE INDEX ON held (a)", "0A000 btree index on type cube[] is not supported by PGArbor yet"),
            ("CREATE INDEX ON held (r)", "0A000 btree index on type one is not supported by PGArbor yet"),
            ("CREATE INDEX ON held (g)", "0A000 btree index on type cubes is not supported by PGArbor yet"),
        ],
    );
}

#[test]
fn intarray_searches_sets_of_integers() {
    check(
        &[
            "CREATE EXTENSION intarray VERSION '1.2'",
            "ALTER EXTENSION intarray UPDATE",
            "CREATE TABLE held (id int, a int[])",
            "INSERT INTO held VALUES (1, '{1,2}'), (2, '{2,5}'), (3, '{}')",
            "CREATE INDEX ON held USING gin (a gin__int_ops)",
            "CREATE INDEX held_gist ON held USING gist (a gist__int_ops)",
            "SET enable_seqscan = off",
        ],
        &[
            ("SELECT string_agg(id::text, ' ' ORDER BY id) FROM held WHERE a && '{2}'", "1 2"),
            ("SELECT string_agg(id::text, ' ' ORDER BY id) FROM held WHERE a @@ '2&!1'", "2"),
            ("SELECT string_agg(id::text, ' ' ORDER BY id) FROM held WHERE a <@ '{1,2,3}'", "1 3"),
            ("SELECT '(1|2)|3'::query_int::text", "( 1 | 2 ) | 3"),
            ("SELECT subarray('{1,2,3,4,5}', 0, 2)::text", "{1,2}"),
            ("SELECT sort('{3,1,2}', 'desc')::text", "{3,2,1}"),
        ],
        &[
            ("INSERT INTO held VALUES (4, '{1,NULL}')", "22004 array must not contain nulls"),
            (
                "INSERT INTO held SELECT 5, array_agg(g) FROM generate_series(1, 200) g",
                "54000 input array is too big (199 maximum allowed, 200 current), use gist__intbig_ops opclass instead",
            ),
        ],
    );
}

#[test]
fn uuid_ossp() {
    check(
        &[r#"CREATE EXTENSION "uuid-ossp""#, "CREATE TABLE t (id uuid DEFAULT uuid_generate_v4(), n int)", "INSERT INTO t (n) VALUES (1), (2)"],
        &[
            ("SELECT uuid_generate_v3(uuid_ns_dns(), 'www.widgets.com')::text", "3d813cbb-47fb-32ba-91df-831e1593ac29"),
            ("SELECT uuid_generate_v5(uuid_ns_dns(), 'www.widgets.com')::text", "21f7f8de-8051-5b89-8680-0195ef798b6a"),
            ("SELECT uuid_ns_x500()::text", "6ba7b814-9dad-11d1-80b4-00c04fd430c8"),
            ("SELECT count(DISTINCT id)::text FROM t WHERE substr(id::text, 15, 1) = '4'", "2"),
            ("SELECT (uuid_extract_version(uuid_generate_v1()) = 1 AND uuid_extract_timestamp(uuid_generate_v1()) > now() - interval '1 minute')::text", "true"),
            ("SELECT obj_description(oid, 'pg_extension') FROM pg_extension WHERE extname = 'uuid-ossp'", "generate universally unique identifiers (UUIDs)"),
            ("SELECT obj_description(oid, 'pg_extension') FROM pg_extension WHERE extname = 'plpgsql'", "PL/pgSQL procedural language"),
        ],
        &[(
            "CREATE EXTENSION hstore VERSION '1.0'",
            "22023 extension \"hstore\" has no installation script nor update path for version \"1.0\"",
        )],
    );
    check(
        &["CREATE EXTENSION citext"],
        &[("SELECT obj_description(oid, 'pg_extension') FROM pg_extension WHERE extname = 'citext'", "data type for case-insensitive character strings")],
        &[],
    );
}

#[test]
fn fuzzystrmatch_compares_how_words_sound() {
    check(
        &["CREATE EXTENSION fuzzystrmatch"],
        &[
            ("SELECT soundex('Ashcraft') || metaphone('Thompson', 4) || dmetaphone('gumbo') || dmetaphone_alt('schmidt')", "A2260MPSKMPSMT"),
            ("SELECT daitch_mokotoff('Ohrbach')::text", "{097500,097400}"),
            (
                "SELECT concat_ws(',', levenshtein('kitten', 'sitting'), levenshtein('GUMBO', 'GAMBOL', 2, 1, 1), \
                 difference('Anne', 'Andrew'), levenshtein_less_equal('extensive', 'exhaustive', 2))",
                "3,3,2,3",
            ),
        ],
        &[
            ("SELECT metaphone('abc', 0)", "2200F output cannot be empty string"),
            (
                "SELECT levenshtein(repeat('x', 256), 'a')",
                "22023 levenshtein argument exceeds maximum length of 255 characters",
            ),
        ],
    );
}

#[test]
fn the_dictionaries_of_extensions_work_in_text_search() {
    check(
        &[
            "CREATE EXTENSION unaccent",
            "CREATE EXTENSION dict_int",
            "CREATE EXTENSION dict_xsyn",
            "CREATE TEXT SEARCH CONFIGURATION fr (COPY = french)",
            "ALTER TEXT SEARCH CONFIGURATION fr ALTER MAPPING FOR hword, hword_part, word WITH unaccent, french_stem",
            "ALTER TEXT SEARCH DICTIONARY intdict (MAXLEN = 4, REJECTLONG = true)",
            "ALTER TEXT SEARCH DICTIONARY xsyn (RULES = 'xsyn_sample', KEEPORIG = false)",
            "CREATE FUNCTION f_unaccent(text) RETURNS text LANGUAGE sql IMMUTABLE STRICT \
             AS $$ SELECT public.unaccent('public.unaccent', $1) $$",
            "CREATE TABLE names (n text)",
            "CREATE INDEX names_u ON names (f_unaccent(n))",
            "INSERT INTO names VALUES ('Hôtel'), ('Ærø')",
        ],
        &[
            ("SELECT unaccent('Ærøskøbing ℃ 1½')", "AEroskobing °C 1 1/2"),
            ("SELECT n FROM names WHERE f_unaccent(n) = 'AEro'", "Ærø"),
            ("SELECT to_tsvector('fr', 'Hôtels de la Mer')::text", "'hotel':1 'mer':4"),
            ("SELECT ts_lexize('intdict', '12')::text || ts_lexize('intdict', '12345')::text", "{12}{}"),
            ("SELECT ts_lexize('xsyn', 'SuperNova')::text", "{sn,sne,1987a}"),
        ],
        &[
            ("CREATE TEXT SEARCH DICTIONARY bad (TEMPLATE = unaccent)", "22023 missing Rules parameter"),
            (
                "DROP TEXT SEARCH DICTIONARY unaccent",
                "2BP01 cannot drop text search dictionary unaccent because extension unaccent requires it",
            ),
        ],
    );
}

#[test]
fn the_trigger_functions_of_extensions_fill_columns_and_check_keys() {
    check(
        &[
            "CREATE EXTENSION moddatetime",
            "CREATE EXTENSION autoinc",
            "CREATE EXTENSION insert_username",
            "CREATE EXTENSION refint",
            "CREATE EXTENSION lo",
            "CREATE SEQUENCE numbers",
            "CREATE TABLE d (id int PRIMARY KEY, who text, m timestamp, o lo)",
            "CREATE TRIGGER a BEFORE UPDATE ON d FOR EACH ROW EXECUTE FUNCTION moddatetime(m)",
            "CREATE TRIGGER b BEFORE INSERT ON d FOR EACH ROW EXECUTE FUNCTION autoinc(id, 'numbers')",
            "CREATE TRIGGER c BEFORE INSERT ON d FOR EACH ROW EXECUTE FUNCTION insert_username(who)",
            "CREATE CONSTRAINT TRIGGER l AFTER UPDATE OR DELETE ON d DEFERRABLE INITIALLY DEFERRED \
             FOR EACH ROW EXECUTE FUNCTION lo_manage(o)",
            "CREATE TABLE c (d int)",
            "CREATE TRIGGER k AFTER INSERT ON c FOR EACH ROW EXECUTE FUNCTION check_primary_key(d, 'd', id)",
            "SELECT lo_create(5001), lo_create(5002)",
            "INSERT INTO d (o) VALUES (5001)",
            "UPDATE d SET o = 5002",
        ],
        &[
            ("SELECT concat_ws(',', id, who, m IS NOT NULL) FROM d", "1,postgres,t"),
            ("SELECT string_agg(oid::text, ',') FROM pg_largeobject_metadata", "5002"),
        ],
        &[
            ("INSERT INTO c VALUES (7)", "09000 tuple references non-existent key"),
            ("SELECT moddatetime()", "XX000 moddatetime: not fired by trigger manager"),
        ],
    );
}

#[test]
fn tablefunc_turns_rows_into_columns_and_walks_trees() {
    check(
        &[
            "CREATE EXTENSION tablefunc",
            "CREATE TABLE s (k text, c int, v text)",
            "INSERT INTO s VALUES ('a', 1, 'x'), ('a', 3, 'y'), ('b', 2, 'z')",
            "CREATE TABLE t (id int, p int)",
            "INSERT INTO t VALUES (2, 1), (3, 1), (4, 2)",
            "CREATE FUNCTION mine(text) RETURNS SETOF record AS '$libdir/tablefunc', 'crosstab' LANGUAGE c STRICT",
        ],
        &[
            (
                "SELECT string_agg(x::text, ' ') FROM crosstab('SELECT k, c, v FROM s ORDER BY 1, 2') AS x(k text, a text, b text)",
                "(a,x,y) (b,z,)",
            ),
            (
                "SELECT string_agg(x::text, ' ') FROM crosstab('SELECT k, c, v FROM s ORDER BY 1, 2', \
                 'SELECT g FROM generate_series(1, 3) g') AS x(k text, a text, b text, c text)",
                "(a,x,,y) (b,,z,)",
            ),
            ("SELECT string_agg(x::text, ' ') FROM mine('SELECT k, c, v FROM s ORDER BY 1, 2') AS x(k text, a text)", "(a,x) (b,z)"),
            ("SELECT count(*)::text FROM crosstab2('SELECT k, c::text, v FROM s ORDER BY 1, 2')", "2"),
            (
                "SELECT string_agg(branch || ':' || level, ' ') FROM connectby('t', 'id', 'p', '1', 0, '/') \
                 AS x(id int, p int, level int, branch text)",
                "1:0 1/2:1 1/2/4:2 1/3:1",
            ),
            ("SELECT count(*)::text FROM normal_rand(7, 0, 1)", "7"),
        ],
        &[
            ("SELECT * FROM normal_rand(-1, 0, 1)", "22023 number of rows cannot be negative"),
            (
                "SELECT * FROM connectby('t', 'id', 'p', '1', 0) AS x(id int, p int)",
                "42804 invalid connectby return type",
            ),
        ],
    );
    check(&["CREATE EXTENSION tablefunc", "DROP EXTENSION tablefunc", "CREATE EXTENSION tablefunc"], &[], &[]);
}

/// PostgreSQL 18.7: `file_fdw` reads a file and a program's output as COPY FROM does, for a role that
/// only holds SELECT, and refuses every write.
#[test]
fn file_fdw_reads_files_and_programs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("agg.csv");
    std::fs::write(&path, "a,b\n100,99.097\nbad,1\n42,324.78\n").expect("write");
    let path = path.display().to_string().replace('\'', "''");
    let table = format!(
        "CREATE FOREIGN TABLE t (a int, b float4) SERVER s \
         OPTIONS (filename '{path}', format 'csv', header 'match', on_error 'ignore')"
    );
    check(
        &[
            "CREATE EXTENSION file_fdw",
            "CREATE SERVER s FOREIGN DATA WRAPPER file_fdw",
            &table,
            "CREATE FOREIGN TABLE p (line text) SERVER s OPTIONS (program 'printf \"x\\ny\\n\"')",
        ],
        &[
            ("SELECT string_agg(a::text, ',') FROM t", "100,42"),
            ("SELECT string_agg(line, ',' ORDER BY line DESC) FROM p", "y,x"),
            ("SELECT string_agg(a::text || line, ' ' ORDER BY a, line) FROM t, p WHERE a = 42", "42x 42y"),
        ],
        &[
            ("INSERT INTO t VALUES (1, 2)", "0A000 cannot insert into foreign table \"t\""),
            ("TRUNCATE t", "0A000 cannot truncate foreign table \"t\""),
            (
                "CREATE FOREIGN TABLE q (a int) SERVER s OPTIONS (format 'csv')",
                "HV002 either filename or program is required for file_fdw foreign tables",
            ),
            ("ALTER FOREIGN TABLE t OPTIONS (ADD foo 'x')", "HV00D invalid option \"foo\""),
        ],
    );
    check(
        &[
            "CREATE EXTENSION file_fdw",
            "CREATE SERVER s FOREIGN DATA WRAPPER file_fdw",
            "CREATE ROLE u",
            "GRANT USAGE ON FOREIGN SERVER s TO u",
            "GRANT CREATE ON SCHEMA public TO u",
            "SET ROLE u",
        ],
        &[],
        &[(&table, "42501 permission denied to set the \"filename\" option of a file_fdw foreign table")],
    );
}

#[test]
fn pgcrypto_hashes_passwords_and_ciphers() {
    check(
        &["CREATE EXTENSION pgcrypto", "CREATE TABLE u (pw text)", "INSERT INTO u VALUES (crypt('secret', gen_salt('bf')))"],
        &[
            ("SELECT (crypt('secret', pw) = pw AND crypt('Secret', pw) <> pw)::text FROM u", "true"),
            ("SELECT crypt('foox', '$2a$06$RQiOJ.3ELirrXwxIZY8q0O')", "$2a$06$RQiOJ.3ELirrXwxIZY8q0OR3CVJrAfda1z26CCHPnB6mmVZD8p0/C"),
            ("SELECT crypt('foox', 'CC')", "CCNqLyQrDEU/E"),
            ("SELECT crypt('foox', '_J9..j2zz')", "_J9..j2zzAYKMvO2BYRY"),
            ("SELECT crypt('foox', '$1$Szzz0yzz')", "$1$Szzz0yzz$IYL49cd3t9bllsA7Jmz1M1"),
            ("SELECT encode(digest('abc', 'SHA1'), 'hex')", "a9993e364706816aba3e25717850c26c9cd0d89d"),
            ("SELECT encrypt('a', 'key', '3des')::text", "\\xd441fa09c4872e06"),
            ("SELECT encrypt('abc', 'key', 'aes-ecb')::text", "\\xdb5f149a7caf0cd275ca18c203a212c9"),
            ("SELECT encrypt('abc', 'key', 'aes-cfb')::text", "\\xe2bbf5"),
            ("SELECT convert_from(dearmor(armor('hi', ARRAY['k'], ARRAY['v'])), 'utf8')", "hi"),
        ],
        &[
            ("SELECT encrypt('a', 'key', 'des')", "39000 encrypt error: Cipher cannot be initialized"),
            ("SELECT decrypt('\\x00', 'key', 'aes')", "39000 decrypt error: Decryption failed"),
            ("SELECT dearmor('-----BEGIN X-----\n=\n-----END X-----')", "39000 Corrupt ascii-armor"),
            ("SELECT digest('a', 'nope')", "22023 Cannot use \"nope\": No such hash algorithm"),
            ("SELECT gen_salt('bf', 3)", "22023 gen_salt: Incorrect number of rounds"),
        ],
    );
}

#[test]
fn pgcrypto_damaged_input_is_an_error() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "postgres");
    execute(&mut s, "CREATE EXTENSION pgcrypto");
    let armored = text(&mut s, "SELECT armor('some text', ARRAY['k'], ARRAY['v'])");
    for end in 0..armored.len() {
        let cut = &armored[..end];
        for sql in [format!("SELECT dearmor('{cut}')"), format!("SELECT * FROM pgp_armor_headers('{cut}')")] {
            let _ = s.simple_query(&sql);
        }
    }
    for n in 0..40 {
        for kind in ["aes", "aes-cfb", "3des", "aes-ecb/pad:none"] {
            let _ = s.simple_query(&format!("SELECT decrypt(substr(sha512('x'), 1, {n}), 'k', '{kind}')"));
        }
    }
    for salt in ["", "_", "a", "$1$", "$2a$", "$2a$99$", "$5$", "$6$rounds=", "$2x$04$!!!!!!!!!!!!!!!!!!!!!!"] {
        let _ = s.simple_query(&format!("SELECT crypt('x', '{salt}')"));
    }
    assert_eq!(text(&mut s, "SELECT 'alive'::text"), "alive");
}

#[test]
fn only_a_superuser_sets_the_pgcrypto_switch() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "postgres");
    execute(&mut s, "CREATE ROLE someone LOGIN");
    let mut other = session(&db, "someone");
    assert_eq!(
        failure(&mut other, "SET pgcrypto.builtin_crypto_enabled = 'on'"),
        "42501 permission denied to set parameter \"pgcrypto.builtin_crypto_enabled\""
    );
    execute(&mut s, "CREATE EXTENSION pgcrypto");
    execute(&mut s, "SET pgcrypto.builtin_crypto_enabled = off");
    assert_eq!(failure(&mut s, "SELECT gen_salt('bf')"), "XX000 use of built-in crypto functions is disabled");
}

#[test]
fn pgcrypto_openpgp_messages() {
    // A message of pgcrypto's own tests, written with AES, SHA-1 and a modification detection code.
    let armored = "-----BEGIN PGP MESSAGE-----\n\njA0EBwMCci97v0Q6Z0Zg0kQBsVf5Oe3iC+FBzUmuMV9KxmAyOMyjCc/5i8f1Eest\nUTAsG35A1vYs02VARKzGz6xI2UHwFUirP+brPBg3Ee7muOx8pA==\n=XtrP\n-----END PGP MESSAGE-----\n";
    let read = format!("SELECT pgp_sym_decrypt(dearmor('{armored}'), 'foobar')");
    check(
        &["CREATE EXTENSION pgcrypto"],
        &[
            (read.as_str(), "Secret message."),
        ],
        &[
            ("SELECT pgp_sym_encrypt('a', 'k', 'cipher-algo=bf')", "39000 encrypt error: Cipher cannot be initialized"),
            ("SELECT pgp_sym_decrypt(pgp_sym_encrypt('a', 'k'), 'wrong')", "39000 Wrong key or corrupt data"),
            ("SELECT pgp_sym_encrypt('a', 'k', 'nope=1')", "39000 Illegal argument to function"),
        ],
    );
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "postgres");
    execute(&mut s, "CREATE EXTENSION pgcrypto");
    for options in ["", "compress-algo=1", "compress-algo=2,disable-mdc=1", "sess-key=1,cipher-algo=3des", "s2k-mode=0"] {
        let sql = format!(
            "SELECT (pgp_sym_decrypt(pgp_sym_encrypt(repeat('abc', 20000), 'k', '{options}'), 'k') = repeat('abc', 20000))::text"
        );
        assert_eq!(text(&mut s, &sql), "true", "{options}");
    }
    // Damaged messages are errors.
    execute(&mut s, "CREATE TABLE m AS SELECT pgp_sym_encrypt('hello', 'k', 's2k-count=1024') AS b");
    let length = text(&mut s, "SELECT length(b)::text FROM m").parse::<usize>().expect("length");
    for at in 0..length {
        let _ = s.simple_query(&format!("SELECT pgp_sym_decrypt(substr(b, 1, {at}), 'k') FROM m"));
        let _ = s.simple_query(&format!("SELECT pgp_sym_decrypt(set_byte(b, {at}, 255), 'k') FROM m"));
        let _ = s.simple_query(&format!("SELECT pgp_key_id(set_byte(b, {at}, 255)) FROM m"));
    }
    assert_eq!(text(&mut s, "SELECT pgp_key_id(b) FROM m"), "SYMKEY");
}
