use crate::support::{execute, rows, session};
use pgarbor::{Database, Session};
use pgarbor_types::Datum;

fn setup() -> (Database, Session) {
    let db=Database::in_memory().expect("database");
    let s=session(&db,"main");
    (db,s)
}

#[test]
fn xmltable_null_document_precedes_all_path_and_namespace_evaluation() {
    let (_db, mut s)=setup();
    assert!(rows(&mut s,"SELECT * FROM XMLTABLE(XMLNAMESPACES(NULL AS x), '/r' PASSING (NULL::xml) COLUMNS n int)").is_empty());
    assert!(rows(&mut s,"SELECT * FROM XMLTABLE(NULL PASSING (NULL::xml) COLUMNS n int PATH NULL)").is_empty());
}

#[test]
fn exclusion_operator_resolves_in_the_named_schema_and_deparses_when_shadowed() {
    let (_db, mut s)=setup();
    assert_eq!(s.simple_query("CREATE TABLE t(id int, EXCLUDE USING btree (id WITH OPERATOR(no_such_schema.=)))").expect_err("missing schema").sqlstate.code(),"3F000");
    execute(&mut s,"CREATE FUNCTION public.no_overlap(int4range,int4range) RETURNS boolean LANGUAGE sql IMMUTABLE STRICT AS 'SELECT false'");
    execute(&mut s,"CREATE OPERATOR public.&& (FUNCTION=no_overlap,LEFTARG=int4range,RIGHTARG=int4range)");
    execute(&mut s,"SET search_path=public,pg_catalog");
    execute(&mut s,"CREATE TABLE t(r int4range, CONSTRAINT x EXCLUDE USING gist (r WITH OPERATOR(pg_catalog.&&)))");
    let definition=rows(&mut s,"SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conname='x'");
    let Datum::Text(definition)=&definition[0][0] else { panic!("expected constraint text") };
    assert!(definition.contains("OPERATOR(pg_catalog.&&)"),"{definition}");
    execute(&mut s,&format!("CREATE TABLE restored(r int4range, {definition})"));
}

#[test]
fn spi_transform_null_equals_preserves_comparison_grammar() {
    let (_db,mut s)=setup();
    execute(&mut s,"SET transform_null_equals=on");
    assert_eq!(s.simple_query("SELECT 1 < 2 = NULL").expect_err("comparison chain").sqlstate.code(),"42601");
    execute(&mut s,"CREATE FUNCTION f(x int) RETURNS bool LANGUAGE plpgsql AS $$BEGIN IF x = NULL THEN RETURN true; END IF; RETURN false; END$$");
    assert_eq!(rows(&mut s,"SELECT f(NULL), f(1)"),vec![vec![Datum::Bool(true),Datum::Bool(false)]]);
    execute(&mut s,"SET transform_null_equals=off");
    // The analysed expression is kept; one analysed now sees the new setting.
    assert_eq!(rows(&mut s,"SELECT f(NULL)"),vec![vec![Datum::Bool(true)]]);
    execute(&mut s,"CREATE FUNCTION g(x int) RETURNS bool LANGUAGE plpgsql AS $$BEGIN IF x = NULL THEN RETURN true; END IF; RETURN false; END$$");
    assert_eq!(rows(&mut s,"SELECT g(NULL)"),vec![vec![Datum::Bool(false)]]);
    execute(&mut s,"SET transform_null_equals=on");
    assert_eq!(rows(&mut s,"SELECT g(NULL), f(NULL)"),vec![vec![Datum::Bool(false),Datum::Bool(true)]]);
}

#[test]
fn plpgsql_expression_is_analysed_again_after_discard_or_a_search_path_change() {
    let (_db,mut s)=setup();
    execute(&mut s,"SET transform_null_equals=on");
    execute(&mut s,"CREATE FUNCTION f(x int, second bool) RETURNS bool LANGUAGE plpgsql AS $$BEGIN IF second THEN IF x = NULL THEN RETURN true; END IF; ELSE IF x = NULL THEN RETURN true; END IF; END IF; RETURN false; END$$");
    let yes=vec![vec![Datum::Bool(true)]];
    let no=vec![vec![Datum::Bool(false)]];
    assert_eq!(rows(&mut s,"SELECT f(NULL,false)"),yes);
    execute(&mut s,"SET transform_null_equals=off");
    assert_eq!(rows(&mut s,"SELECT f(NULL,false)"),yes);
    assert_eq!(rows(&mut s,"SELECT f(NULL,true)"),no);
    execute(&mut s,"SET search_path=public,pg_catalog");
    assert_eq!(rows(&mut s,"SELECT f(NULL,false)"),no);
    execute(&mut s,"SET transform_null_equals=on");
    assert_eq!(rows(&mut s,"SELECT f(NULL,false)"),no);
    execute(&mut s,"DISCARD PLANS");
    assert_eq!(rows(&mut s,"SELECT f(NULL,false)"),yes);
}

#[test]
fn xmltable_defaults_parse_nullable_expressions_and_assignment_casts() {
    let (_db,mut s)=setup();
    assert_eq!(rows(&mut s,"SELECT * FROM XMLTABLE('/r' PASSING ('<r/>'::xml) COLUMNS n integer PATH 'missing' DEFAULT 1.2)"),vec![vec![Datum::Int4(1)]]);
    assert_eq!(rows(&mut s,"SELECT * FROM XMLTABLE('/r' PASSING ('<r/>'::xml) COLUMNS n int NULL DEFAULT 0)"),vec![vec![Datum::Int4(0)]]);
    assert_eq!(rows(&mut s,"SELECT * FROM XMLTABLE('/r' PASSING ('<r/>'::xml) COLUMNS n int DEFAULT 1 + NULL)"),vec![vec![Datum::Null]]);
    assert_eq!(rows(&mut s,"SELECT * FROM XMLTABLE('/r' PASSING ('<r/>'::xml) COLUMNS n int DEFAULT CASE WHEN true THEN 2 ELSE NULL END NOT NULL)"),vec![vec![Datum::Int4(2)]]);
}

#[test]
fn alter_policy_names_are_not_extension_clauses() {
    let (_db,mut s)=setup();
    execute(&mut s,"CREATE TABLE extension(id int)");
    execute(&mut s,"CREATE POLICY depends ON extension USING (true)");
    execute(&mut s,"ALTER POLICY depends ON extension USING (true)");
}

#[test]
fn xmlroot_keyword_clauses_reject_trailing_tokens() {
    let (_db,mut s)=setup();
    for sql in ["SELECT XMLROOT('<r/>'::xml, VERSION NO VALUE, STANDALONE YES + 1)", "SELECT XMLROOT('<r/>'::xml, VERSION NO VALUE + 1)"] {
        assert_eq!(s.simple_query(sql).expect_err(sql).sqlstate.code(),"42601");
    }
}

#[test]
fn xmlexists_syntax_is_not_shadowed_by_user_function() {
    let (_db,mut s)=setup();
    execute(&mut s,"CREATE FUNCTION public.xmlexists(text,xml) RETURNS bool LANGUAGE SQL AS 'SELECT false'");
    execute(&mut s,"SET search_path=public,pg_catalog");
    assert_eq!(rows(&mut s,"SELECT XMLEXISTS('/r' PASSING ('<r/>'::xml))"),vec![vec![Datum::Bool(true)]]);
}

#[test]
fn xmltable_name_is_an_ordinary_ddl_identifier() {
    let (_db,mut s)=setup();
    execute(&mut s,"CREATE TABLE xmltable(id integer)");
    execute(&mut s,"INSERT INTO xmltable(id) VALUES(1)");
    assert_eq!(rows(&mut s,"SELECT id FROM xmltable"),vec![vec![Datum::Int4(1)]]);
    assert_eq!(rows(&mut s,"SELECT n FROM xmltable AS base, XMLTABLE('/r' PASSING ('<r/>'::xml) COLUMNS n int DEFAULT 5)"),vec![vec![Datum::Int4(5)]]);
}

#[test]
fn xpath_boolean_results_are_numeric_only_for_numeric_destinations() {
    let (_db,mut s)=setup();
    assert_eq!(rows(&mut s,"SELECT n,m,t,x::text FROM XMLTABLE('/r' PASSING ('<r/>'::xml) COLUMNS n int PATH 'true()', m int PATH 'false()', t text PATH 'true()', x xml PATH 'true()')"),vec![vec![Datum::Int4(1),Datum::Int4(0),Datum::Text("true".into()),Datum::Text("true".into())]]);
}

#[test]
fn xml_timestamp_separator_follows_five_digit_year() {
    let (_db,mut s)=setup();
    assert_eq!(rows(&mut s,"SELECT XMLELEMENT(NAME r, timestamp '10000-01-01 12:00:00')::text"),vec![vec![Datum::Text("<r>10000-01-01T12:00:00</r>".into())]]);
}

#[test]
fn xmltable_checks_the_domains_of_the_values_it_reads() {
    let (_db,mut s)=setup();
    execute(&mut s,"CREATE DOMAIN positive AS int CHECK (VALUE > 0)");
    execute(&mut s,"CREATE DOMAIN required AS int NOT NULL");
    for sql in [
        "SELECT * FROM XMLTABLE('/r' PASSING xml '<r><n>-1</n></r>' COLUMNS n positive)",
        "SELECT * FROM XMLTABLE('/r' PASSING xml '<r><n>{1,-1}</n></r>' COLUMNS n positive[])",
        "SELECT * FROM XMLTABLE('/r' PASSING xml '<r/>' COLUMNS n positive DEFAULT -3)",
    ] {
        assert_eq!(s.simple_query(sql).expect_err(sql).sqlstate.code(),"23514","{sql}");
    }
    assert_eq!(rows(&mut s,"SELECT * FROM XMLTABLE('/r' PASSING xml '<r><n>7</n></r>' COLUMNS n positive)"),vec![vec![Datum::Int4(7)]]);
    // PG 18 leaves a missing value NULL without asking the domain.
    assert_eq!(rows(&mut s,"SELECT * FROM XMLTABLE('/r' PASSING xml '<r/>' COLUMNS n required)"),vec![vec![Datum::Null]]);
}

#[test]
fn exclusion_conflict_outside_the_transaction_snapshot_is_a_serialization_failure() {
    let (db,mut s)=setup();
    let mut other=session(&db,"main");
    execute(&mut s,"CREATE TABLE t(r int4range, EXCLUDE USING gist (r WITH &&))");
    execute(&mut s,"INSERT INTO t VALUES ('[10,12)')");
    for level in ["REPEATABLE READ","SERIALIZABLE"] {
        execute(&mut s,&format!("BEGIN ISOLATION LEVEL {level}"));
        assert_eq!(rows(&mut s,"SELECT count(*) FROM t WHERE r && '[1,5)'"),vec![vec![Datum::Int8(0)]]);
        execute(&mut other,"INSERT INTO t VALUES ('[2,3)')");
        let error=s.simple_query("INSERT INTO t VALUES ('[1,5)') ON CONFLICT DO NOTHING").expect_err(level);
        assert_eq!((error.sqlstate.code(),error.message.as_str()),("40001","could not serialize access due to concurrent update"));
        execute(&mut s,"ROLLBACK");
        // A row the snapshot does see is still skipped.
        execute(&mut s,&format!("BEGIN ISOLATION LEVEL {level}"));
        execute(&mut s,"INSERT INTO t VALUES ('[11,13)') ON CONFLICT DO NOTHING");
        execute(&mut s,"COMMIT");
        execute(&mut other,"DELETE FROM t WHERE r = '[2,3)'");
    }
    execute(&mut s,"BEGIN");
    assert_eq!(rows(&mut s,"SELECT count(*) FROM t"),vec![vec![Datum::Int8(1)]]);
    execute(&mut other,"INSERT INTO t VALUES ('[2,3)')");
    execute(&mut s,"INSERT INTO t VALUES ('[1,5)') ON CONFLICT DO NOTHING");
    execute(&mut s,"COMMIT");
    assert_eq!(rows(&mut s,"SELECT count(*) FROM t"),vec![vec![Datum::Int8(2)]]);
}

#[test]
fn alter_table_locks_descendants_only_for_commands_that_recurse() {
    let (db,mut s)=setup();
    let mut other=session(&db,"main");
    execute(&mut s,"CREATE TABLE p(id int NOT NULL, a int, CONSTRAINT c CHECK (a > 0), CONSTRAINT u UNIQUE (id))");
    execute(&mut s,"CREATE INDEX pi ON p(a)");
    execute(&mut s,"CREATE TABLE child() INHERITS (p)");
    execute(&mut other,"BEGIN");
    execute(&mut other,"LOCK TABLE ONLY child IN ACCESS EXCLUSIVE MODE");
    execute(&mut s,"SET lock_timeout='50ms'");
    for command in [
        "CLUSTER ON pi","SET WITHOUT CLUSTER","VALIDATE CONSTRAINT c",
        "DROP CONSTRAINT u","RENAME CONSTRAINT u TO uu","REPLICA IDENTITY FULL","ENABLE ROW LEVEL SECURITY",
    ] {
        execute(&mut s,"BEGIN");
        execute(&mut s,&format!("ALTER TABLE p {command}"));
        execute(&mut s,"ROLLBACK");
    }
    for command in [
        "ADD COLUMN z int","ALTER COLUMN a SET DEFAULT 1","ALTER COLUMN a SET STATISTICS 10","DROP CONSTRAINT c",
        "RENAME COLUMN a TO b","ADD CHECK (a > 1)","REPLICA IDENTITY FULL, ALTER COLUMN a SET NOT NULL",
    ] {
        let error=s.simple_query(&format!("ALTER TABLE p {command}")).expect_err(command);
        assert_eq!(error.sqlstate.code(),"55P03","{command}");
    }
    execute(&mut other,"ROLLBACK");
}

#[test]
fn select_into_analyzes_the_query_before_refusing_an_existing_target() {
    let (_db,mut s)=setup();
    execute(&mut s,"CREATE TABLE t(a int)");
    for (sql,code) in [
        ("SELECT missing_column INTO t","42703"),
        ("SELECT 'x'::int INTO t","22P02"),
        ("SELECT 1/0 INTO t","42P07"),
        ("SELECT 1 a, 2 a INTO t","42P07"),
    ] {
        assert_eq!(s.simple_query(sql).expect_err(sql).sqlstate.code(),code,"{sql}");
    }
}

#[test]
fn xml_names_holding_control_characters_keep_their_fields_apart() {
    let (_db,mut s)=setup();
    let name="U&\"a\\0001b\"";
    let sql=format!("SELECT XMLELEMENT(NAME {name}, XMLATTRIBUTES(1 AS {name}))::text, XMLFOREST(2 AS {name})::text, XMLPI(NAME {name})::text");
    let text=|v: &str| Datum::Text(v.into());
    assert_eq!(rows(&mut s,&sql),vec![vec![text("<a_x0001_b a_x0001_b=\"1\"/>"),text("<a_x0001_b>2</a_x0001_b>"),text("<?a_x0001_b?>")]]);
    let table=format!("SELECT {name} FROM XMLTABLE('/r' PASSING ('<r/>'::xml) COLUMNS {name} int PATH 'none' DEFAULT 3)");
    assert_eq!(rows(&mut s,&table),vec![vec![Datum::Int4(3)]]);
}

#[test]
fn deparsed_xml_names_are_the_sql_labels() {
    let (_db,mut s)=setup();
    execute(&mut s,"CREATE VIEW v AS SELECT XMLELEMENT(NAME \"a b\", XMLATTRIBUTES(1 AS \"c d\", 2 AS _xml), 'z') e, XMLFOREST(1 AS \"e f\", 2 AS x_x0041_) f, XMLPI(NAME \"_x0041_\") p");
    let definition=rows(&mut s,"SELECT pg_get_viewdef('v')");
    let Datum::Text(definition)=&definition[0][0] else { panic!("expected view text") };
    for label in ["NAME \"a b\"","1 AS \"c d\", 2 AS _xml","1 AS \"e f\", 2 AS x_x0041_","NAME _x0041_"] {
        assert!(definition.contains(label),"{label}: {definition}");
    }
    execute(&mut s,&format!("CREATE VIEW restored AS {definition}"));
    assert_eq!(rows(&mut s,"SELECT e::text,f::text,p::text FROM restored"),rows(&mut s,"SELECT e::text,f::text,p::text FROM v"));
}

#[test]
fn xmltable_refuses_undeclared_namespace_prefixes() {
    let (_db,mut s)=setup();
    for document in ["<r><p:a/></r>","<r p:a=\"1\"/>"] {
        let sql=format!("SELECT * FROM XMLTABLE('/r' PASSING ('{document}'::xml) COLUMNS n int PATH '1')");
        assert_eq!(s.simple_query(&sql).expect_err(&sql).sqlstate.code(),"2200M","{sql}");
    }
}

#[test]
fn exclusion_check_waits_for_an_uncommitted_delete_or_update_of_the_conflicting_row() {
    for (write, end, conflict) in [
        ("DELETE FROM t", "COMMIT", false),
        ("DELETE FROM t", "ROLLBACK", true),
        ("UPDATE t SET r = '[20,30)'", "COMMIT", false),
        // The writer must be able to use the constraint while the other session waits for it.
        ("DELETE FROM t; INSERT INTO t VALUES ('[5,8)')", "COMMIT", true),
    ] {
        let (db, mut a) = setup();
        execute(&mut a, "CREATE TABLE t(r int4range, EXCLUDE USING gist (r WITH &&))");
        execute(&mut a, "INSERT INTO t VALUES ('[1,10)')");
        execute(&mut a, "BEGIN");
        let (first, rest) = write.split_once(';').unwrap_or((write, ""));
        execute(&mut a, first);
        let result = std::thread::scope(|scope| {
            let insert = scope.spawn(|| session(&db, "main").simple_query("INSERT INTO t VALUES ('[5,8)')").map(|_| ()));
            std::thread::sleep(std::time::Duration::from_millis(200));
            assert!(!insert.is_finished(), "{write}: did not wait");
            if !rest.is_empty() {
                execute(&mut a, rest);
            }
            execute(&mut a, end);
            insert.join().expect("insert thread")
        });
        assert_eq!(result.err().map(|e| e.sqlstate.code().to_string()), conflict.then(|| "23P01".to_string()), "{write} {end}");
    }
}

#[test]
fn renaming_an_index_does_not_lock_its_table_but_dropping_it_does() {
    let (db, mut a) = setup();
    let mut b = session(&db, "main");
    execute(&mut a, "CREATE TABLE t(a int)");
    execute(&mut a, "CREATE INDEX i ON t(a)");
    execute(&mut a, "BEGIN");
    execute(&mut a, "LOCK TABLE t IN SHARE UPDATE EXCLUSIVE MODE");
    execute(&mut b, "SET lock_timeout = '100ms'");
    execute(&mut b, "ALTER INDEX i RENAME TO j");
    execute(&mut b, "ALTER TABLE j RENAME TO k");
    assert_eq!(b.simple_query("DROP INDEX k").expect_err("table is locked").sqlstate.code(), "55P03");
    execute(&mut a, "ROLLBACK");
    execute(&mut b, "DROP INDEX k");
}

#[test]
fn locking_a_view_locks_the_children_of_the_sources_it_reads_with_them() {
    let (db, mut a) = setup();
    let mut b = session(&db, "main");
    execute(&mut a, "CREATE TABLE p(a int)");
    execute(&mut a, "CREATE TABLE c() INHERITS (p)");
    execute(&mut a, "CREATE VIEW v AS SELECT * FROM p");
    execute(&mut a, "CREATE VIEW vs AS SELECT 1 AS x WHERE EXISTS (SELECT 1 FROM p)");
    execute(&mut a, "CREATE VIEW vo AS SELECT * FROM ONLY p");
    execute(&mut a, "CREATE VIEW vn AS SELECT * FROM vo");
    execute(&mut a, "BEGIN");
    execute(&mut a, "LOCK TABLE c");
    for (sql, blocked) in [("v", true), ("ONLY v", true), ("vs", true), ("vo", false), ("vn", false)] {
        execute(&mut b, "BEGIN");
        let result = b.simple_query(&format!("LOCK TABLE {sql} NOWAIT"));
        assert_eq!(result.err().map(|e| e.sqlstate.code().to_string()), blocked.then(|| "55P03".to_string()), "{sql}");
        execute(&mut b, "ROLLBACK");
    }
}

#[test]
fn call_rejects_a_variadic_argument_after_a_named_one() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE PROCEDURE p(a int, VARIADIC b int[]) LANGUAGE sql AS ''");
    for sql in ["CALL p(a => 1, VARIADIC ARRAY[2])", "CALL nosuch(a => 1, VARIADIC ARRAY[2])"] {
        let e = s.simple_query(sql).expect_err(sql);
        assert_eq!((e.sqlstate.code(), e.message.as_str()), ("42601", "positional argument cannot follow named argument"));
        assert_eq!(e.position, Some(sql.find("ARRAY").expect("array") as u32 + 1), "{sql}");
    }
}

#[test]
fn xmltable_operands_may_be_columns_named_like_its_clause_keywords() {
    let (_db, mut s) = setup();
    for sql in [
        "XMLTABLE(d.passing PASSING BY VALUE d.columns BY REF COLUMNS columns int PATH '.')",
        "XMLTABLE(passing PASSING columns COLUMNS x int PATH '.')",
    ] {
        let got = rows(&mut s, &format!("SELECT x.* FROM (SELECT '/r'::text AS passing, '<r>1</r>'::xml AS columns) d, {sql} x"));
        assert_eq!(got, vec![vec![Datum::Int4(1)]], "{sql}");
    }
}

#[test]
fn xmltable_column_type_may_be_named_path() {
    let (_db,mut s)=setup();
    let doc="'<r><p>(1,2),(3,4)</p></r>'::xml";
    for column in ["p path","p path PATH 'p'","x path PATH 'p' NOT NULL","p pg_catalog.path"] {
        let got=rows(&mut s,&format!("SELECT x::text FROM XMLTABLE('/r' PASSING ({doc}) COLUMNS {column}) t(x)"));
        assert_eq!(got,vec![vec![Datum::Text("((1,2),(3,4))".into())]],"{column}");
    }
    assert_eq!(rows(&mut s,"SELECT * FROM XMLTABLE('/r' PASSING ('<r/>'::xml) COLUMNS p path NULL)"),vec![vec![Datum::Null]]);
    let error=s.simple_query("SELECT * FROM XMLTABLE('/r' PASSING ('<r/>'::xml) COLUMNS p DEFAULT NULL)").expect_err("missing type");
    assert_eq!(error.sqlstate.code(),"42601");
}

#[test]
fn xpath_rejects_an_empty_namespace_prefix_even_when_unused() {
    let (_db,mut s)=setup();
    for function in ["xpath","xpath_exists"] {
        let error=s.simple_query(&format!("SELECT {function}('/r','<r/>'::xml,ARRAY[['','urn:example']])")).expect_err("empty prefix");
        assert_eq!(error.sqlstate.code(),"XX000");
        assert_eq!(error.message,"could not register XML namespace with name \"\" and URI \"urn:example\"");
    }
    for (sql,state) in [
        ("SELECT xpath('','<r/>'::xml,ARRAY[['','u']])","10608"),
        ("SELECT xpath('/r[','<r/>'::xml,ARRAY[['','u']])","XX000"),
        ("SELECT xpath('/r','<r/>'::xml,ARRAY[['','u'],[NULL,'v']])","XX000"),
        ("SELECT xpath('/r','<r/>'::xml,ARRAY[[NULL,'u'],['','v']])","22004"),
        ("SELECT xpath('','<r/>'::xml,ARRAY[[NULL,'u']])","10608"),
    ] {
        assert_eq!(s.simple_query(sql).expect_err(sql).sqlstate.code(),state,"{sql}");
    }
}

#[test]
fn parenthesized_column_references_name_xml_values() {
    let (_db,mut s)=setup();
    let got=rows(&mut s,r#"SELECT XMLFOREST((v), ((t."V")))::text, XMLELEMENT(NAME e, XMLATTRIBUTES((v), ((t."V"))))::text FROM (VALUES (1, 2)) t(v, "V")"#);
    assert_eq!(got,vec![vec![Datum::Text("<v>1</v><V>2</V>".into()),Datum::Text(r#"<e v="1" V="2"/>"#.into())]]);
    for sql in ["SELECT XMLFOREST((v+0)) FROM (VALUES (1)) t(v)","SELECT XMLELEMENT(NAME e, XMLATTRIBUTES((1)))"] {
        assert_eq!(s.simple_query(sql).expect_err(sql).sqlstate.code(),"42601","{sql}");
    }
}

#[test]
fn xmlserialize_target_type_may_be_named_indent_or_no() {
    let (_db,mut s)=setup();
    s.simple_query("CREATE DOMAIN public.indent AS text; CREATE DOMAIN public.no AS text").expect("domains");
    for target in [
        "indent","public.indent","indent INDENT","public.indent NO INDENT","indent NO INDENT",
        "no","no INDENT","public.no INDENT","public.no NO INDENT","text NO INDENT","character varying INDENT",
    ] {
        let got=rows(&mut s,&format!("SELECT XMLSERIALIZE(CONTENT '<a/>'::xml AS {target})::text"));
        assert_eq!(got,vec![vec![Datum::Text("<a/>".into())]],"{target}");
    }
}

#[test]
fn xmlexists_operands_may_be_named_passing() {
    let (_db,mut s)=setup();
    let from="FROM (VALUES ('/a', '<a/>'::xml)) d(passing, doc)";
    for call in [
        "XMLEXISTS(d.passing PASSING d.doc)",
        "XMLEXISTS(passing PASSING doc)",
        "XMLEXISTS((d.passing) PASSING BY REF d.doc BY VALUE)",
    ] {
        assert_eq!(rows(&mut s,&format!("SELECT {call} {from}")),vec![vec![Datum::Bool(true)]],"{call}");
    }
    let sql="SELECT XMLEXISTS('/a' PASSING passing) FROM (VALUES ('<a/>'::xml)) d(passing)";
    assert_eq!(rows(&mut s,sql),vec![vec![Datum::Bool(true)]]);
}

#[test]
fn alter_extension_names_the_written_signature_of_a_missing_routine() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE EXTENSION citext");
    execute(&mut s, "CREATE FUNCTION f(int) RETURNS int LANGUAGE sql AS 'SELECT 1'");
    for (member, state, message) in [
        ("PROCEDURE nosuch(integer)", "42883", "procedure nosuch(integer) does not exist"),
        ("PROCEDURE nosuch()", "42883", "procedure nosuch() does not exist"),
        ("PROCEDURE nosuch", "42883", "could not find a procedure named \"nosuch\""),
        ("ROUTINE nosuch(int4, text[])", "42883", "function nosuch(integer, text[]) does not exist"),
        ("ROUTINE nosuch", "42883", "could not find a function named \"nosuch\""),
        ("PROCEDURE f(int)", "42809", "f(integer) is not a procedure"),
    ] {
        let sql = format!("ALTER EXTENSION citext ADD {member}");
        let e = s.simple_query(&sql).expect_err(&sql);
        assert_eq!((e.sqlstate.code(), e.message.as_str()), (state, message), "{sql}");
    }
}

#[test]
fn exclusion_writers_that_could_coexist_do_not_deadlock() {
    for (ty, existing, pending, moved) in [
        ("int", "1", "2", "3"),
        ("int4range", "'[1,2)'", "'[2,3)'", "'[3,4)'"),
    ] {
        let (db, mut a) = setup();
        let op = if ty == "int" { "btree (k WITH =)" } else { "gist (k WITH &&)" };
        execute(&mut a, &format!("CREATE TABLE t(k {ty}, EXCLUDE USING {op})"));
        execute(&mut a, &format!("INSERT INTO t VALUES ({existing})"));
        execute(&mut a, "BEGIN");
        execute(&mut a, &format!("INSERT INTO t VALUES ({pending})"));
        std::thread::scope(|scope| {
            let (updated, wait) = std::sync::mpsc::channel();
            let db = &db;
            let writer = scope.spawn(move || {
                let mut b = session(db, "main");
                // The new value conflicts with nothing: the update must not wait for `a`.
                execute(&mut b, "SET lock_timeout = '2s'");
                execute(&mut b, "BEGIN");
                execute(&mut b, &format!("UPDATE t SET k = {moved} WHERE k = {existing}"));
                updated.send(()).expect("send");
                std::thread::sleep(std::time::Duration::from_millis(200));
                execute(&mut b, "COMMIT");
            });
            wait.recv().expect("update");
            execute(&mut a, &format!("INSERT INTO t VALUES ({existing})"));
            writer.join().expect("writer thread");
        });
        execute(&mut a, "COMMIT");
        assert_eq!(rows(&mut a, "SELECT count(*) FROM t"), vec![vec![Datum::Int8(3)]], "{ty}");
    }
}

#[test]
fn exclusion_check_waits_only_for_pending_rows_that_conflict() {
    for (first, end, conflict) in [
        ("INSERT INTO t VALUES ('[1,10)')", "COMMIT", true),
        ("INSERT INTO t VALUES ('[1,10)')", "ROLLBACK", false),
        ("SAVEPOINT s; INSERT INTO t VALUES ('[1,10)'); ROLLBACK TO s", "", false),
        ("INSERT INTO t VALUES ('[20,30)')", "", false),
    ] {
        let (db, mut a) = setup();
        execute(&mut a, "CREATE TABLE t(r int4range, EXCLUDE USING gist (r WITH &&))");
        execute(&mut a, "BEGIN");
        execute(&mut a, first);
        std::thread::scope(|scope| {
            let db = &db;
            let insert = scope.spawn(move || {
                let mut b = session(db, "main");
                execute(&mut b, "SET lock_timeout = '2s'");
                b.simple_query("INSERT INTO t VALUES ('[5,8)')").map(|_| ()).err().map(|e| e.sqlstate.code().to_string())
            });
            if !end.is_empty() {
                std::thread::sleep(std::time::Duration::from_millis(200));
                assert!(!insert.is_finished(), "{first}: did not wait");
                execute(&mut a, end);
            }
            // With no end, `a` stays open: the insert must finish without it.
            assert_eq!(insert.join().expect("insert thread"), conflict.then(|| "23P01".to_string()), "{first} {end}");
        });
    }
}

#[test]
fn exclusion_on_conflict_probe_waits_for_a_pending_row() {
    for (end, inserted) in [("COMMIT", 0), ("ROLLBACK", 1)] {
        let (db, mut a) = setup();
        execute(&mut a, "CREATE TABLE t(r int4range, EXCLUDE USING gist (r WITH &&))");
        execute(&mut a, "BEGIN");
        execute(&mut a, "INSERT INTO t VALUES ('[1,10)') ON CONFLICT DO NOTHING");
        std::thread::scope(|scope| {
            let db = &db;
            let insert = scope.spawn(move || {
                let mut b = session(db, "main");
                rows(&mut b, "INSERT INTO t VALUES ('[5,8)') ON CONFLICT DO NOTHING RETURNING 1").len()
            });
            std::thread::sleep(std::time::Duration::from_millis(200));
            assert!(!insert.is_finished(), "{end}: did not wait");
            execute(&mut a, end);
            assert_eq!(insert.join().expect("insert thread"), inserted, "{end}");
        });
    }
}

#[test]
fn exclusion_on_conflict_do_nothing_does_not_wait_for_a_locked_row() {
    let (db, mut a) = setup();
    execute(&mut a, "CREATE TABLE t(r int4range, EXCLUDE USING gist (r WITH &&))");
    execute(&mut a, "INSERT INTO t VALUES ('[1,10)')");
    let mut b = session(&db, "main");
    execute(&mut b, "SET lock_timeout = '100ms'");
    execute(&mut a, "BEGIN");
    execute(&mut a, "SELECT * FROM t FOR UPDATE");
    for level in ["READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE"] {
        execute(&mut b, &format!("BEGIN ISOLATION LEVEL {level}"));
        assert!(rows(&mut b, "INSERT INTO t VALUES ('[5,8)') ON CONFLICT DO NOTHING RETURNING 1").is_empty());
        execute(&mut b, "COMMIT");
    }
    execute(&mut a, "COMMIT");
}

#[test]
fn exclusion_on_conflict_skips_a_row_before_evaluating_later_constraints() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE t(id int PRIMARY KEY, y int UNIQUE, x int, EXCLUDE USING btree (x WITH =) WHERE (12 / x > 0))");
    execute(&mut s, "INSERT INTO t VALUES (1, 1, 3)");
    for action in ["(id) DO NOTHING", "DO NOTHING", "(y) DO NOTHING"] {
        assert!(rows(&mut s, &format!("INSERT INTO t VALUES (1, 1, 0) ON CONFLICT {action} RETURNING 1")).is_empty(), "{action}");
    }
    execute(&mut s, "INSERT INTO t VALUES (1, 1, 0) ON CONFLICT (id) DO UPDATE SET x = 3");
    for (row, state) in [("(2, 2, 0)", "22012"), ("(2, 1, 0)", "23505")] {
        let error = s.simple_query(&format!("INSERT INTO t VALUES {row} ON CONFLICT (id) DO NOTHING")).expect_err(row);
        assert_eq!(error.sqlstate.code(), state, "{row}");
    }
}

#[test]
fn exclusion_on_conflict_insert_of_a_row_outside_the_constraint_keeps_no_lock() {
    let (db, mut a) = setup();
    execute(&mut a, "CREATE TABLE t(r int4range, EXCLUDE USING gist (r WITH &&))");
    execute(&mut a, "BEGIN");
    execute(&mut a, "INSERT INTO t VALUES (NULL) ON CONFLICT DO NOTHING");
    let mut b = session(&db, "main");
    execute(&mut b, "SET lock_timeout = '100ms'");
    execute(&mut b, "INSERT INTO t VALUES ('[5,8)')");
    execute(&mut a, "COMMIT");
}

#[test]
fn exclusion_check_stops_waiting_when_the_conflicting_version_is_rolled_back() {
    let changed = "UPDATE t SET k = 2 WHERE k = 1";
    for (begin, write, end) in [
        ("SAVEPOINT s", changed, "ROLLBACK TO s"),
        ("SAVEPOINT s; SAVEPOINT r", "UPDATE t SET k = 2 WHERE k = 1; RELEASE r", "ROLLBACK TO s"),
        ("SAVEPOINT s", "INSERT INTO t VALUES (2)", "ROLLBACK TO s"),
    ] {
        let (db, mut a) = setup();
        execute(&mut a, "CREATE TABLE t(k int, EXCLUDE USING btree (k WITH =))");
        execute(&mut a, "BEGIN");
        execute(&mut a, "INSERT INTO t VALUES (1)");
        execute(&mut a, begin);
        execute(&mut a, write);
        std::thread::scope(|scope| {
            let db = &db;
            let insert = scope.spawn(move || {
                let mut b = session(db, "main");
                execute(&mut b, "SET lock_timeout = '2s'");
                execute(&mut b, "INSERT INTO t VALUES (2)");
            });
            std::thread::sleep(std::time::Duration::from_millis(200));
            assert!(!insert.is_finished(), "{write}: did not wait");
            // `a` stays open: the insert must finish without it.
            execute(&mut a, end);
            insert.join().expect("insert thread");
        });
        execute(&mut a, "ROLLBACK");
    }
}

#[test]
fn exclusion_on_conflict_probe_holds_no_lock_while_it_waits() {
    let two = "CREATE TABLE t(a int, b int, EXCLUDE USING btree (a WITH =), EXCLUDE USING btree (b WITH =))";
    let keyed = "CREATE TABLE t(a int, b int UNIQUE, EXCLUDE USING btree (a WITH =))";
    let reversed = "CREATE TABLE t(a int, b int, EXCLUDE USING btree (b WITH =), CONSTRAINT arb EXCLUDE USING btree (a WITH =))";
    for (table, pending, probe, meanwhile, error) in [
        // The probe waits on the second constraint; the first writer then needs the first.
        (two, "(1, 1)", "(2, 1) ON CONFLICT DO NOTHING", "(3, 2)", None),
        // The same with a unique arbiter, and with the writer needing a key the probe looked up.
        (keyed, "(1, 1)", "(1, 2) ON CONFLICT DO NOTHING", "(3, 2)", None),
        (keyed, "(1, 1)", "(2, 1) ON CONFLICT DO NOTHING", "(3, 2)", None),
        // Constraints that do not arbitrate are waited for by the insert itself.
        (reversed, "(1, 1)", "(2, 1) ON CONFLICT ON CONSTRAINT arb DO NOTHING", "(2, 2)", Some("23P01")),
        (keyed, "(1, 1)", "(2, 1) ON CONFLICT ON CONSTRAINT t_a_excl DO NOTHING", "(2, 2)", Some("23505")),
    ] {
        let (db, mut a) = setup();
        execute(&mut a, table);
        execute(&mut a, "BEGIN");
        execute(&mut a, &format!("INSERT INTO t VALUES {pending}"));
        std::thread::scope(|scope| {
            let db = &db;
            let insert = scope.spawn(move || {
                let mut b = session(db, "main");
                execute(&mut b, "SET lock_timeout = '2s'");
                b.simple_query(&format!("INSERT INTO t VALUES {probe}")).map(|_| ()).map_err(|e| e.sqlstate.code().to_string())
            });
            std::thread::sleep(std::time::Duration::from_millis(200));
            assert!(!insert.is_finished(), "{probe}: did not wait");
            execute(&mut a, &format!("INSERT INTO t VALUES {meanwhile}"));
            execute(&mut a, "COMMIT");
            assert_eq!(insert.join().expect("insert thread").err().as_deref(), error, "{table} {probe}");
        });
        assert_eq!(rows(&mut a, "SELECT count(*) FROM t"), vec![vec![Datum::Int8(2)]], "{table} {probe}");
    }
}

#[test]
fn exclusion_on_conflict_arbitrates_again_after_the_insert_would_wait() {
    // The arbiter comes after the index the insert has to wait on.
    let keyed = "CREATE TABLE t(a int, b int UNIQUE, CONSTRAINT arb EXCLUDE USING btree (a WITH =))";
    let excluded = "CREATE TABLE t(a int, b int, EXCLUDE USING btree (b WITH =), CONSTRAINT arb EXCLUDE USING btree (a WITH =))";
    for (table, pending, meanwhile) in [(keyed, "(1, 1)", "(2, 3)"), (excluded, "(1, 1)", "(2, 2)")] {
        let (db, mut a) = setup();
        let mut c = session(&db, "main");
        execute(&mut a, table);
        execute(&mut a, "BEGIN");
        execute(&mut a, &format!("INSERT INTO t VALUES {pending}"));
        std::thread::scope(|scope| {
            let db = &db;
            let insert = scope.spawn(move || {
                let mut b = session(db, "main");
                execute(&mut b, "SET lock_timeout = '2s'");
                execute(&mut b, "INSERT INTO t VALUES (2, 1) ON CONFLICT ON CONSTRAINT arb DO NOTHING");
            });
            std::thread::sleep(std::time::Duration::from_millis(200));
            assert!(!insert.is_finished(), "{table}: did not wait");
            execute(&mut c, &format!("INSERT INTO t VALUES {meanwhile}"));
            execute(&mut a, "ROLLBACK");
            insert.join().expect("insert thread");
        });
        assert_eq!(rows(&mut a, "SELECT a FROM t"), vec![vec![Datum::Int4(2)]], "{table}");
    }
}

#[test]
fn recursive_lock_table_covers_a_child_committed_while_it_waited() {
    for (create, lock) in [
        ("CREATE TABLE c() INHERITS (p)", "LOCK TABLE p"),
        ("CREATE TABLE c() INHERITS (child)", "LOCK TABLE p"),
        ("CREATE TABLE c() INHERITS (p)", "LOCK TABLE v"),
    ] {
        let (db, mut a) = setup();
        execute(&mut a, "CREATE TABLE p(i int)");
        execute(&mut a, "CREATE TABLE child() INHERITS (p)");
        execute(&mut a, "CREATE VIEW v AS SELECT * FROM p");
        execute(&mut a, "BEGIN");
        execute(&mut a, create);
        std::thread::scope(|scope| {
            let db = &db;
            let (locked, is_locked) = std::sync::mpsc::channel();
            let (release, released) = std::sync::mpsc::channel::<()>();
            scope.spawn(move || {
                let mut b = session(db, "main");
                execute(&mut b, "BEGIN");
                execute(&mut b, lock);
                locked.send(()).expect("locked");
                // Holds the lock until the writer has been refused.
                let _ = released.recv();
            });
            assert!(is_locked.recv_timeout(std::time::Duration::from_millis(200)).is_err(), "{create}: {lock} did not wait");
            execute(&mut a, "COMMIT");
            is_locked.recv().expect("lock thread");
            execute(&mut a, "SET lock_timeout = '50ms'");
            let error = a.simple_query("INSERT INTO c VALUES (1)").expect_err(create);
            assert_eq!(error.sqlstate.code(), "55P03", "{create}: {lock}");
            drop(release);
        });
    }
}

#[test]
fn reindex_concurrently_rebuilds_temporary_exclusion_indexes() {
    let (_db,mut s)=setup();
    execute(&mut s,"CREATE TEMP TABLE t(k int, CONSTRAINT t_ex EXCLUDE USING btree (k WITH =))");
    execute(&mut s,"INSERT INTO t VALUES (1)");
    execute(&mut s,"REINDEX INDEX CONCURRENTLY t_ex");
    execute(&mut s,"REINDEX TABLE CONCURRENTLY t");
    assert_eq!(s.simple_query("INSERT INTO t VALUES (1)").expect_err("conflict").sqlstate.code(),"23P01");
    execute(&mut s,"CREATE TABLE kept(k int, CONSTRAINT kept_ex EXCLUDE USING btree (k WITH =))");
    assert_eq!(s.simple_query("REINDEX INDEX CONCURRENTLY kept_ex").expect_err("permanent").sqlstate.code(),"0A000");
}

#[test]
fn trigger_toggles_do_not_block_readers() {
    let (db, mut s) = setup();
    let mut reader = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a int)");
    execute(&mut reader, "BEGIN");
    execute(&mut reader, "SELECT * FROM t");
    execute(&mut s, "SET lock_timeout = '100ms'");
    for command in ["DISABLE TRIGGER USER", "ENABLE TRIGGER ALL", "DISABLE TRIGGER USER, ENABLE TRIGGER USER"] {
        execute(&mut s, &format!("ALTER TABLE t {command}"));
    }
    // A stronger command of the same statement still decides its lock.
    let error = s.simple_query("ALTER TABLE t DISABLE TRIGGER USER, ADD COLUMN b int").expect_err("stronger");
    assert_eq!(error.sqlstate.code(), "55P03");
    // Writers are kept out.
    execute(&mut reader, "INSERT INTO t VALUES (1)");
    let error = s.simple_query("ALTER TABLE t DISABLE TRIGGER USER").expect_err("writer");
    assert_eq!(error.sqlstate.code(), "55P03");
    execute(&mut reader, "ROLLBACK");
}

#[test]
fn plpgsql_equal_static_statements_are_analysed_each_at_their_own_place() {
    let (_db,mut s)=setup();
    execute(&mut s,"CREATE TABLE t(x int, touched bool DEFAULT false)");
    execute(&mut s,"INSERT INTO t(x) VALUES (NULL)");
    execute(&mut s,"CREATE PROCEDURE p(hit bool, INOUT result bool) LANGUAGE plpgsql AS $$BEGIN result := coalesce(hit, false); END$$");
    let branch="UPDATE t SET touched = true WHERE t.x = NULL; GET DIAGNOSTICS n = ROW_COUNT; CALL p(x = NULL, called); OPEN c(x = NULL); FETCH c INTO opened; CLOSE c;";
    execute(&mut s,&format!("CREATE FUNCTION f(second bool, x int) RETURNS text LANGUAGE plpgsql AS $$DECLARE n int; called bool; opened bool; c CURSOR (v bool) FOR SELECT coalesce(v, false); BEGIN IF second THEN {branch} ELSE {branch} END IF; RETURN format('%s %s %s', n, called, opened); END$$"));
    let text=|v: &str| Datum::Text(v.to_string());
    execute(&mut s,"SET transform_null_equals=off");
    assert_eq!(rows(&mut s,"SELECT f(false, NULL)"),vec![vec![text("0 f f")]]);
    execute(&mut s,"SET transform_null_equals=on");
    assert_eq!(rows(&mut s,"SELECT f(true, NULL), f(false, NULL)"),vec![vec![text("1 t t"),text("0 f f")]]);
}

#[test]
fn plpgsql_analysis_that_failed_does_not_keep_its_transform_null_equals() {
    let (_db,mut s)=setup();
    execute(&mut s,"CREATE TABLE t(x int)");
    execute(&mut s,"INSERT INTO t VALUES (NULL)");
    execute(&mut s,"CREATE FUNCTION h() RETURNS text LANGUAGE plpgsql AS $$DECLARE r record; v int; out text := ''; BEGIN FOR i IN 1..2 LOOP BEGIN SELECT count(*) INTO v FROM t WHERE x = NULL AND r.a IS NULL; out := out || v; EXCEPTION WHEN others THEN out := out || SQLSTATE || ' '; SELECT NULL::int AS a INTO r; PERFORM set_config('transform_null_equals','on',true); END; END LOOP; RETURN out; END$$");
    assert_eq!(rows(&mut s,"SELECT h()"),vec![vec![Datum::Text("55000 1".to_string())]]);
}

#[test]
fn xml_labels_are_not_inferred_from_sql_value_functions() {
    let (_db,mut s)=setup();
    for sql in [
        "SELECT XMLFOREST(CURRENT_SCHEMA)",
        "SELECT XMLFOREST((current_catalog))",
        "SELECT XMLFOREST(CURRENT_USER)",
        "SELECT XMLELEMENT(NAME a, XMLATTRIBUTES(current_schema))",
    ] {
        assert_eq!(s.simple_query(sql).expect_err(sql).sqlstate.code(),"42601","{sql}");
    }
    assert_eq!(rows(&mut s,"SELECT XMLFOREST(\"current_schema\")::text, XMLFOREST(t.current_catalog)::text FROM (SELECT 1 AS \"current_schema\", 2 AS current_catalog) t"),
        vec![vec![Datum::Text("<current_schema>1</current_schema>".into()),Datum::Text("<current_catalog>2</current_catalog>".into())]]);
}

#[test]
fn xmltable_views_deparse_as_postgresql_does_and_reload() {
    let (_db,mut s)=setup();
    execute(&mut s,"CREATE TABLE d(id int, x xml, \"Path\" text)");
    execute(&mut s,"INSERT INTO d VALUES (1, '<x:r xmlns:x=\"http://x\"/>', '')");
    let text=|s: &mut Session, sql: &str| match &rows(s,sql)[0][0] { Datum::Text(v) => v.clone(), v => panic!("expected text: {v:?}") };
    let views=[
        ("SELECT * FROM XMLTABLE('/r/a' PASSING XML '<r><a>1</a></r>' COLUMNS i FOR ORDINALITY, \"A b\" int PATH '.' DEFAULT 1+1 NOT NULL, c text)",
         "XMLTABLE(('/r/a'::text) PASSING ('<r><a>1</a></r>'::xml) COLUMNS i FOR ORDINALITY, \"A b\" integer DEFAULT ((1 + 1)) PATH ('.'::text) NOT NULL, c text);"),
        ("SELECT t.* FROM d, XMLTABLE(XMLNAMESPACES('http://x' AS x, 'u' AS \"Y y\"), ('/x:r' || d.\"Path\") PASSING BY REF d.x BY REF COLUMNS a int, \"from\" text PATH 'b' NULL) AS t",
         "LATERAL XMLTABLE(XMLNAMESPACES ('http://x'::text AS x, 'u'::text AS \"Y y\"), (('/x:r'::text || d.\"Path\")) PASSING (d.x) COLUMNS a integer, \"from\" text PATH ('b'::text)) t;"),
        ("SELECT * FROM XMLTABLE(('/r') PASSING XML '<r/>' COLUMNS a numeric(10,2) PATH 'a'::text DEFAULT '0')",
         "   FROM XMLTABLE(('/r'::text) PASSING ('<r/>'::xml) COLUMNS a numeric(10,2) DEFAULT ('0'::numeric(10,2)) PATH ('a'::text));"),
        ("SELECT * FROM d CROSS JOIN LATERAL XMLTABLE('/r' PASSING x COLUMNS a int) AS t",
         "CROSS JOIN LATERAL XMLTABLE(('/r'::text) PASSING (d.x) COLUMNS a integer) t);"),
        // Implicit casts show, and a value already of the column's type keeps its typmod.
        ("SELECT q.* FROM (VALUES ('a'::varchar)) v(p), XMLTABLE(XMLNAMESPACES(v.p AS n), v.p PASSING XML '<r/>' COLUMNS a int PATH v.p, b numeric(10,2) DEFAULT 5, c varchar(5) DEFAULT 'ab', e numeric(10,2) DEFAULT 1.239, h text DEFAULT 'x'::varchar) q",
         "XMLTABLE(XMLNAMESPACES ((v.p)::text AS n), ((v.p)::text) PASSING ('<r/>'::xml) COLUMNS a integer PATH ((v.p)::text), b numeric(10,2) DEFAULT ((5)::numeric(10,2)), c character varying(5) DEFAULT ('ab'::character varying(5)), e numeric(10,2) DEFAULT (1.239), h text DEFAULT (('x'::character varying)::text)) q;"),
        // PostgreSQL omits a column alias list here, and its text then names a missing column. The
        // list is kept so that the definition reloads, as for JSON_TABLE.
        ("SELECT * FROM XMLTABLE('/r' PASSING XML '<r/>' COLUMNS a int) AS q(z)",
         "XMLTABLE(('/r'::text) PASSING ('<r/>'::xml) COLUMNS a integer) q(z);"),
    ];
    for (n,(query,expected)) in views.iter().enumerate() {
        execute(&mut s,&format!("CREATE VIEW v{n} AS {query}"));
        let definition=text(&mut s,&format!("SELECT pg_get_viewdef('v{n}')"));
        assert!(definition.ends_with(expected),"{definition}");
        execute(&mut s,&format!("CREATE VIEW restored{n} AS {definition}"));
        assert_eq!(text(&mut s,&format!("SELECT pg_get_viewdef('restored{n}')")),definition);
        assert_eq!(rows(&mut s,&format!("SELECT * FROM restored{n}")),rows(&mut s,&format!("SELECT * FROM v{n}")));
    }
    execute(&mut s,"ALTER TABLE d RENAME COLUMN x TO doc");
    assert!(text(&mut s,"SELECT pg_get_viewdef('v1')").contains("PASSING (d.doc)"));
    assert_eq!(rows(&mut s,"SELECT * FROM v1").len(),1);
}

#[test]
fn xmltable_default_of_the_column_type_keeps_its_value() {
    let (_db,mut s)=setup();
    let got=rows(&mut s,"SELECT a::text, b::text, c::text FROM XMLTABLE('/r' PASSING XML '<r/>' COLUMNS a numeric(10,2) DEFAULT 1.239, b numeric(10,2) DEFAULT '1.239', c varchar(2) DEFAULT 'abc'::varchar)");
    assert_eq!(got,vec![vec![Datum::Text("1.239".into()),Datum::Text("1.24".into()),Datum::Text("abc".into())]]);
}

#[test]
fn xml_keywords_still_name_relations_and_aliases() {
    let (_db,mut s)=setup();
    for sql in [
        "CREATE TABLE xmlparse (id int primary key)",
        "CREATE TABLE IF NOT EXISTS xmlpi (id int REFERENCES xmlparse (id))",
        "CREATE INDEX ON xmlparse (id)",
        "INSERT INTO xmlparse (id) VALUES (1)",
        "ANALYZE xmlparse (id)",
        "VACUUM (ANALYZE) xmlparse (id)",
        "CREATE VIEW xmlserialize (a) AS SELECT 1",
        "CREATE TYPE xmlconcat AS (a int)",
    ] {
        execute(&mut s,sql);
    }
    let got=rows(&mut s,"WITH xmlroot(a) AS (SELECT 1) SELECT * FROM xmlroot, (SELECT 2) xmlelement(b), (SELECT 3) AS xmlforest(c), generate_series(4, 4) xmlpi(d)");
    assert_eq!(got,vec![vec![Datum::Int4(1),Datum::Int4(2),Datum::Int4(3),Datum::Int4(4)]]);
    let text=rows(&mut s,"SELECT DISTINCT ON (id) xmlconcat('<a/>')::text FROM (SELECT xmlparse.id FROM xmlparse) q");
    assert_eq!(text,vec![vec![Datum::Text("<a/>".into())]]);
    assert_eq!(rows(&mut s,"SELECT * FROM xmlparse xmlexists(z)"),vec![vec![Datum::Int4(1)]]);
    for sql in ["SELECT xmlparse(id) FROM xmlparse","SELECT 1 FROM xmlparse t JOIN xmlparse u ON xmlparse(u.id)"] {
        assert_eq!(s.simple_query(sql).expect_err(sql).sqlstate.code(),"42601","{sql}");
    }
}

#[test]
fn print_strict_params_lists_record_fields_by_field_name() {
    let (_db,mut s)=setup();
    execute(&mut s,"CREATE TABLE t(id int, k int)");
    execute(&mut s,"CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$
#print_strict_params on
DECLARE z int := 9; rec record; x int; y int := 5;
BEGIN
  SELECT 7 AS id, 'q'::text AS \"Na\" INTO rec;
  SELECT id INTO STRICT x FROM t WHERE id = rec.id AND k = y AND k <> z AND rec.\"Na\" = 'q' AND rec.id = 7;
END$$");
    let error=s.simple_query("SELECT f()").expect_err("no rows");
    assert_eq!(error.sqlstate.code(),"P0002");
    assert_eq!(error.detail.as_deref(),Some("parameters: z = '9', y = '5', id = '7', Na = 'q'"));
}

#[test]
fn print_strict_params_details_dml_returning_too_many_rows() {
    let (_db,mut s)=setup();
    execute(&mut s,"CREATE TABLE t(id int, k int)");
    execute(&mut s,"INSERT INTO t VALUES (1,1),(1,2)");
    execute(&mut s,"CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$
#print_strict_params on
DECLARE x int; y int := 1; r record;
BEGIN SELECT 1 AS id INTO r; UPDATE t SET k = k WHERE id = y AND id = r.id RETURNING k INTO x; END$$");
    let error=s.simple_query("SELECT f()").expect_err("two rows");
    assert_eq!(error.sqlstate.code(),"P0003");
    assert_eq!(error.detail.as_deref(),Some("parameters: y = '1', id = '1'"));
}

/// PostgreSQL's `get_namespace_oid` knows no `pg_temp`: only a reference to an object inside a
/// schema (`LookupExplicitNamespace`) and a creation target do, whether or not it exists.
#[test]
fn pg_temp_names_no_schema_of_its_own() {
    let (_db,mut s)=setup();
    let refused=[
        "CREATE EXTENSION hstore WITH SCHEMA pg_temp",
        "COMMENT ON SCHEMA pg_temp IS 'x'",
        "GRANT USAGE ON SCHEMA pg_temp TO public",
        "ALTER SCHEMA pg_temp RENAME TO zz",
        "ALTER SCHEMA pg_temp OWNER TO current_user",
        "REINDEX SCHEMA pg_temp",
        "SELECT has_schema_privilege('pg_temp', 'usage')",
        "SELECT 'pg_temp'::regnamespace",
        "DROP SCHEMA pg_temp",
    ];
    let mut wrong=Vec::new();
    for round in ["before the temporary namespace exists", "after it exists"] {
        for sql in refused {
            match s.simple_query(sql) {
                Err(e) if e.sqlstate.code()=="3F000" && e.message=="schema \"pg_temp\" does not exist" => {}
                other => wrong.push(format!("{round}: {sql}: {:?}", other.err().map(|e| (e.sqlstate.code().to_string(), e.message.clone())))),
            }
        }
        execute(&mut s,"CREATE TEMP TABLE IF NOT EXISTS z()");
    }
    assert!(wrong.is_empty(),"{wrong:#?}");
    assert_eq!(rows(&mut s,"SELECT to_regnamespace('pg_temp') IS NULL"),vec![vec![Datum::Bool(true)]]);
    for sql in [
        "CREATE TABLE public.t(a int, b int)",
        "CREATE TYPE pg_temp.e AS ENUM ('a')",
        "ALTER TYPE pg_temp.e RENAME TO e2",
        "COMMENT ON TYPE pg_temp.e2 IS 'x'",
        "SELECT 'a'::pg_temp.e2, 'pg_temp.e2'::regtype",
        "CREATE FUNCTION pg_temp.f() RETURNS int LANGUAGE sql AS 'select 1'",
        "ALTER FUNCTION pg_temp.f() RENAME TO g",
        "GRANT EXECUTE ON FUNCTION pg_temp.g() TO public",
        "SELECT pg_temp.g(), 'pg_temp.g'::regproc",
        "DROP FUNCTION pg_temp.g()",
        "CREATE OPERATOR pg_temp.=== (function = int4eq, leftarg = int4, rightarg = int4)",
        "DROP OPERATOR pg_temp.=== (int4, int4)",
        "CREATE TEXT SEARCH CONFIGURATION pg_temp.c (COPY = simple)",
        "DROP TEXT SEARCH CONFIGURATION pg_temp.c",
        "CREATE COLLATION pg_temp.co FROM \"C\"",
        "DROP COLLATION pg_temp.co",
        "CREATE STATISTICS pg_temp.st ON a, b FROM public.t",
        "DROP STATISTICS pg_temp.st",
        "GRANT SELECT ON ALL TABLES IN SCHEMA pg_temp TO public",
        "CREATE FUNCTION public.h() RETURNS int LANGUAGE sql AS 'select 1'",
        "CREATE DOMAIN public.d AS int",
    ] {
        if let Err(e)=s.simple_query(sql) { wrong.push(format!("{sql}: {} {}", e.sqlstate.code(), e.message)); }
    }
    for sql in ["CREATE SEQUENCE public.q", "CREATE VIEW public.v AS SELECT 1", "CREATE MATERIALIZED VIEW public.m AS SELECT 1", "CREATE TYPE public.e AS ENUM ('a')", "CREATE PROCEDURE public.pr() LANGUAGE sql AS 'select 1'"] {
        execute(&mut s,sql);
    }
    for object in ["FUNCTION public.h()", "PROCEDURE public.pr()", "DOMAIN public.d", "TYPE public.e", "TABLE public.t", "SEQUENCE public.q", "VIEW public.v", "MATERIALIZED VIEW public.m"] {
        let sql=format!("ALTER {object} SET SCHEMA pg_temp");
        match s.simple_query(&sql) {
            Err(e) if e.message=="cannot move objects into or out of temporary schemas" => {}
            other => wrong.push(format!("{sql}: {:?}", other.err().map(|e| e.message.clone()))),
        }
    }
    assert!(wrong.is_empty(),"{wrong:#?}");
}

/// PostgreSQL reanalyses when the path's schemas or its creation schema change, not when the
/// `search_path` text does (`SearchPathMatchesCurrentEnvironment`).
#[test]
fn plpgsql_analysis_follows_the_resolved_search_path() {
    let (_db,mut s)=setup();
    for sql in [
        "CREATE ROLE a", "CREATE ROLE b",
        "CREATE SCHEMA a AUTHORIZATION a", "CREATE SCHEMA b AUTHORIZATION b",
        "CREATE SCHEMA x", "GRANT USAGE ON SCHEMA x TO public",
        "CREATE FUNCTION x.f() RETURNS boolean LANGUAGE plpgsql AS 'BEGIN RETURN 1 = NULL; END'",
        "SET search_path = \"$user\", public",
        "SET transform_null_equals = off",
        "SET ROLE a",
    ] {
        execute(&mut s,sql);
    }
    let unknown=vec![vec![Datum::Null]];
    let no=vec![vec![Datum::Bool(false)]];
    assert_eq!(rows(&mut s,"SELECT x.f()"),unknown);
    execute(&mut s,"SET transform_null_equals = on");
    execute(&mut s,"SET ROLE b");
    assert_eq!(rows(&mut s,"SELECT x.f()"),no,"$user names another schema");
    execute(&mut s,"SET transform_null_equals = off");
    for path in ["b, public", "b, public, nothing", "nothing, b, public"] {
        execute(&mut s,&format!("SET search_path = {path}"));
        assert_eq!(rows(&mut s,"SELECT x.f()"),no,"{path}");
    }
    // Naming pg_catalog first makes it the creation schema.
    execute(&mut s,"SET search_path = pg_catalog, b, public");
    assert_eq!(rows(&mut s,"SELECT x.f()"),unknown);
}

/// PostgreSQL's function cache holds one compiled function per set of input types and per trigger,
/// so each takes `transform_null_equals` from its own first analysis.
#[test]
fn plpgsql_analysis_is_per_input_types_and_trigger() {
    let (_db,mut s)=setup();
    for sql in [
        "CREATE FUNCTION f(x anyelement) RETURNS boolean LANGUAGE plpgsql AS 'BEGIN RETURN x = NULL; END'",
        "CREATE TABLE t(a int)",
        "CREATE TABLE seen(name text, is_null boolean)",
        "CREATE FUNCTION tg() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN INSERT INTO seen VALUES (tg_name, (new.a = NULL) IS NULL); RETURN new; END'",
        "CREATE TRIGGER tr1 BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION tg()",
        "SET transform_null_equals = off",
    ] {
        execute(&mut s,sql);
    }
    let unknown=vec![vec![Datum::Null]];
    let no=vec![vec![Datum::Bool(false)]];
    assert_eq!(rows(&mut s,"SELECT f(1)"),unknown);
    execute(&mut s,"INSERT INTO t VALUES (1)");
    execute(&mut s,"CREATE TRIGGER tr2 BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION tg()");
    execute(&mut s,"SET transform_null_equals = on");
    assert_eq!(rows(&mut s,"SELECT f('a'::text)"),no,"text is analysed now");
    assert_eq!(rows(&mut s,"SELECT f(1)"),unknown,"integer keeps its plan");
    execute(&mut s,"INSERT INTO t VALUES (1)");
    let text=|v: &str| Datum::Text(v.to_string());
    assert_eq!(rows(&mut s,"SELECT name, is_null FROM seen ORDER BY name, is_null"),vec![
        vec![text("tr1"),Datum::Bool(true)],
        vec![text("tr1"),Datum::Bool(true)],
        vec![text("tr2"),Datum::Bool(false)],
    ]);
}

/// `ONLY XMLCONCAT(..)` with no `ON` before it is a syntax error, not an index relation.
#[test]
fn leading_only_before_an_xml_keyword_is_a_syntax_error() {
    let (_db,mut s)=setup();
    for sql in ["ONLY XMLCONCAT(1)", "ONLY xmlelement(NAME a)"] {
        assert_eq!(s.simple_query(sql).expect_err(sql).sqlstate.code(),"42601","{sql}");
    }
}

/// An XML keyword may be the bare alias of a function scan `WITH ORDINALITY`.
#[test]
fn xml_keyword_aliases_a_scan_with_ordinality() {
    let (_db,mut s)=setup();
    let one=vec![vec![Datum::Int4(1),Datum::Int8(1)]];
    for sql in [
        "SELECT * FROM generate_series(1,1) WITH ORDINALITY xmlconcat(value, n)",
        "SELECT value, n FROM ROWS FROM (generate_series(1,1)) WITH ORDINALITY xmlforest(value, n)",
        "SELECT * FROM pg_catalog.generate_series(1,1) WITH ORDINALITY xmlelement(value, n)",
    ] {
        assert_eq!(rows(&mut s,sql),one,"{sql}");
    }
}

/// The item before a bare XML-keyword alias may be named by a keyword (`UNNEST`, `COALESCE`, `data`).
#[test]
fn xml_keyword_aliases_an_item_named_by_a_keyword() {
    let (_db,mut s)=setup();
    execute(&mut s,"CREATE TABLE data (id int)");
    execute(&mut s,"INSERT INTO data VALUES (1)");
    for sql in [
        "SELECT n FROM unnest(ARRAY[1]) xmlparse(n)",
        "SELECT n FROM pg_catalog.unnest(ARRAY[1]) xmlconcat(n)",
        "SELECT n FROM data d, unnest(ARRAY[d.id]) xmlelement(n)",
        "SELECT n FROM coalesce(1) xmlforest(n)",
        "SELECT n FROM nullif(1, 2) xmlpi(n)",
        "SELECT n FROM generate_series(1, 1) xmlroot(n)",
        "SELECT n FROM data xmlserialize(n)",
        "SELECT n FROM public.data xmlexists(n)",
        "SELECT n FROM ONLY data xmlparse(n)",
    ] {
        assert_eq!(rows(&mut s,sql),vec![vec![Datum::Int4(1)]],"{sql}");
    }
    // A construct after `IS DISTINCT FROM NOT` is still an expression.
    assert_eq!(rows(&mut s,"SELECT true IS DISTINCT FROM NOT xmlexists('/a' PASSING xml '<a/>')"),vec![vec![Datum::Bool(true)]]);
}

#[test]
fn xmltable_is_the_first_source_of_delete_using_and_merge_using() {
    let (_db,mut s)=setup();
    execute(&mut s,"CREATE TABLE t(id int)");
    execute(&mut s,"INSERT INTO t VALUES (1),(2),(3)");
    assert_eq!(rows(&mut s,"DELETE FROM t USING XMLTABLE('/r' PASSING xml '<r><id>2</id></r>' COLUMNS id int) AS x WHERE t.id = x.id RETURNING t.id"),vec![vec![Datum::Int4(2)]]);
    execute(&mut s,"MERGE INTO t USING XMLTABLE('/r' PASSING xml '<r><id>1</id></r>' COLUMNS id int) AS x ON t.id = x.id WHEN MATCHED THEN DELETE");
    assert_eq!(rows(&mut s,"SELECT id FROM t"),vec![vec![Datum::Int4(3)]]);
}

#[test]
fn is_document_is_a_complete_predicate_for_what_follows_it() {
    let (_db,mut s)=setup();
    let t=|v:&str| Datum::Text(v.into());
    assert_eq!(rows(&mut s,"SELECT xml '<r/>' IS DOCUMENT::text, xml '<r/>' IS NOT DOCUMENT::int, xml '<r/>' IS DOCUMENT::text || 'x'"),vec![vec![t("true"),Datum::Int4(0),t("truex")]]);
    assert_eq!(rows(&mut s,"SELECT xml '<r/>' IS DOCUMENT AND false, xml '<r/>' IS DOCUMENT OR false, xml '<r/>' IS DOCUMENT = false, xml '<r/>' IS DOCUMENT IN (true), xml '<r/>' IS DOCUMENT IS TRUE, 'a<r/>'::xml IS DOCUMENT"),
        vec![vec![Datum::Bool(false),Datum::Bool(true),Datum::Bool(false),Datum::Bool(true),Datum::Bool(true),Datum::Bool(false)]]);
    execute(&mut s,"CREATE VIEW v AS SELECT (xml '<r/>' IS NOT DOCUMENT)::text AS c");
    assert_eq!(rows(&mut s,"SELECT c FROM v"),vec![vec![t("false")]]);
}

#[test]
fn only_folding_an_inlined_sql_body_fails_during_inlining() {
    let (_db, mut s) = setup();
    for (name, body) in [
        ("runtime", "SELECT $1 / (random() * 0)::integer"),
        ("folded", "SELECT (random() * 0)::integer + 1 / $1"),
        ("arm", "SELECT CASE WHEN random() < 2 THEN 1 / $1 ELSE 0 END"),
    ] {
        execute(&mut s, &format!("CREATE FUNCTION {name}(int) RETURNS int LANGUAGE sql AS '{body}'"));
    }
    for (call, inlining) in [("runtime(1)", false), ("folded(0)", true), ("arm(0)", true), ("folded((random() * 0)::integer)", false)] {
        let e = s.simple_query(&format!("SELECT {call}")).unwrap_err();
        assert_eq!(e.sqlstate.code(), "22012", "{call}");
        assert_eq!(e.context.clone().is_some_and(|c| c.contains("during inlining")), inlining, "{call}");
    }
}

#[test]
fn xmlexists_and_xmltable_operands_are_c_expr() {
    let (_db,mut s)=setup();
    // The oracle reports each at the first token that cannot continue a `c_expr`.
    for (sql, near) in [
        ("SELECT xmlexists('/' || 'r' PASSING ('<r/>'::xml))", "||"),
        ("SELECT xmlexists('/r'::text PASSING xml '<r/>')", "::"),
        ("SELECT xmlexists('/r' COLLATE \"C\" PASSING xml '<r/>')", "COLLATE"),
        ("SELECT xmlexists(-1 PASSING xml '<r/>')", "-"),
        ("SELECT xmlexists('/r' PASSING '<r/>'::xml)", "::"),
        ("SELECT xmlexists('/r' PASSING BY REF '<r/>' || '' BY REF)", "||"),
        ("SELECT * FROM xmltable('/' || 'r' PASSING xml '<r/>' COLUMNS a text)", "||"),
        ("SELECT * FROM xmltable('/r' PASSING '<r/>'::xml COLUMNS a text)", "::"),
    ] {
        let error=s.simple_query(sql).expect_err(sql);
        assert_eq!(error.sqlstate.code(),"42601","{sql}");
        assert_eq!(error.message,format!("syntax error at or near \"{near}\""),"{sql}");
    }
    execute(&mut s,"CREATE TABLE d(at text, between xml)");
    execute(&mut s,"INSERT INTO d VALUES ('/r', '<r/>')");
    for sql in [
        "SELECT xmlexists(('/' || 'r') PASSING ('<r/>'::xml))",
        "SELECT xmlexists(at PASSING between) FROM d",
        "SELECT xmlexists(d.at PASSING BY REF d.between BY REF) FROM d",
        "SELECT xmlexists(CASE WHEN 1 = 1 THEN '/r' END PASSING xmlparse(DOCUMENT '<r/>'))",
        "SELECT xmlexists(cast('/r' AS text) PASSING xml '<r/>')",
    ] {
        assert_eq!(rows(&mut s,sql),vec![vec![Datum::Bool(true)]],"{sql}");
    }
}

#[test]
fn xml_constructors_may_be_aliased_materialized() {
    let (_db,mut s)=setup();
    for sql in [
        "SELECT XMLELEMENT(NAME r) AS materialized",
        "SELECT xmlserialize(content XMLELEMENT(NAME r) AS text) AS materialized, 1",
        "SELECT * FROM XMLELEMENT(NAME r) AS materialized(x)",
        "SELECT x FROM (SELECT 1) a, XMLELEMENT(NAME r) AS materialized(x)",
    ] {
        assert_eq!(rows(&mut s,sql).len(),1,"{sql}");
    }
    // The same words still name a query of a `WITH` list.
    for sql in [
        "WITH xmlforest(a) AS MATERIALIZED (SELECT 2) SELECT a FROM xmlforest",
        "WITH c AS (SELECT 1), xmlforest(a) AS NOT MATERIALIZED (SELECT 2) SELECT a FROM xmlforest",
        "WITH RECURSIVE time AS (SELECT 1), xmlforest(a) AS (SELECT 2) SELECT a FROM xmlforest",
    ] {
        assert_eq!(rows(&mut s,sql),vec![vec![Datum::Int4(2)]],"{sql}");
    }
    execute(&mut s,"PREPARE xmlforest(int) AS (SELECT $1)");
}

#[test]
fn a_qualified_field_named_is_takes_a_bare_alias() {
    let (_db,mut s)=setup();
    for sql in [
        "SELECT t.is document FROM (SELECT 42 AS \"is\") AS t",
        "SELECT (t).is document FROM (SELECT 42 AS \"is\") AS t",
    ] {
        assert_eq!(rows(&mut s,sql),vec![vec![Datum::Int4(42)]],"{sql}");
    }
    let error=s.simple_query("SELECT t.is not document FROM (SELECT 42 AS \"is\") AS t").expect_err("not an alias");
    assert_eq!(error.sqlstate.code(),"42601");
    assert_eq!(rows(&mut s,"SELECT t.x IS DOCUMENT FROM (SELECT XMLELEMENT(NAME r) AS x) AS t"),vec![vec![Datum::Bool(true)]]);
}

/// DDL on what a statement uses, or on a schema, has PostgreSQL analyse it again under the current
/// `transform_null_equals`; other DDL leaves the analysis alone.
#[test]
fn plpgsql_analysis_is_redone_after_ddl_invalidates_the_statement() {
    let (_db,mut s)=setup();
    for sql in [
        "CREATE TABLE t(n int)", "INSERT INTO t VALUES (NULL)", "CREATE TABLE u(x int)",
        "CREATE VIEW v AS SELECT * FROM t",
        "CREATE FUNCTION g() RETURNS int LANGUAGE sql VOLATILE AS 'SELECT NULL::int'",
        "CREATE FUNCTION q(which text) RETURNS text LANGUAGE plpgsql AS $$DECLARE b bool; k int; BEGIN IF which = 't' THEN SELECT n = NULL INTO b FROM t; ELSIF which = 'v' THEN SELECT n = NULL INTO b FROM v; ELSIF which = 'g' THEN b := g() = NULL; ELSIF which = 'u' THEN UPDATE t SET n = n WHERE false; b := k = NULL; ELSE b := k = NULL; END IF; RETURN coalesce(b::text, '-'); END$$",
        "CREATE VIEW calls AS SELECT q('t') AS t, q('v') AS v, q('g') AS g, q('u') AS u, q('s') AS s",
    ] {
        execute(&mut s,sql);
    }
    let answers=|values: [&str; 5]| vec![values.iter().map(|v| Datum::Text(v.to_string())).collect::<Vec<_>>()];
    assert_eq!(rows(&mut s,"SELECT * FROM calls"),answers(["-","-","-","-","-"]));
    execute(&mut s,"SET transform_null_equals = on");
    execute(&mut s,"ALTER TABLE u ADD COLUMN y int");
    assert_eq!(rows(&mut s,"SELECT * FROM calls"),answers(["-","-","-","-","-"]));
    execute(&mut s,"CREATE OR REPLACE FUNCTION g() RETURNS int LANGUAGE sql VOLATILE AS 'SELECT NULL::int -- again'");
    assert_eq!(rows(&mut s,"SELECT * FROM calls"),answers(["-","-","true","-","-"]));
    execute(&mut s,"CREATE OR REPLACE VIEW v AS SELECT n FROM t WHERE true");
    assert_eq!(rows(&mut s,"SELECT * FROM calls"),answers(["-","true","true","-","-"]));
    execute(&mut s,"ALTER TABLE t ADD COLUMN extra int");
    assert_eq!(rows(&mut s,"SELECT * FROM calls"),answers(["true","true","true","-","-"]));
    execute(&mut s,"CREATE SCHEMA other");
    assert_eq!(rows(&mut s,"SELECT * FROM calls"),answers(["true","true","true","true","true"]));
}

/// A MERGE that waited for a non-key UPDATE and then chooses DELETE over the newer row must still
/// wait for a FOR KEY SHARE holder before its row trigger, which here skips the row: the delete's
/// own write, which would also wait, never happens.
#[test]
fn merge_restarted_into_delete_upgrades_its_row_lock() {
    let (db, mut a) = setup();
    let mut c = session(&db, "main");
    execute(&mut a, "CREATE TABLE t(id int PRIMARY KEY, v int)");
    execute(&mut a, "INSERT INTO t VALUES (1, 0)");
    execute(&mut a, "CREATE FUNCTION skip() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NULL; END'");
    execute(&mut a, "CREATE TRIGGER skip BEFORE DELETE ON t FOR EACH ROW EXECUTE FUNCTION skip()");
    execute(&mut c, "BEGIN");
    execute(&mut c, "SELECT * FROM t WHERE id = 1 FOR KEY SHARE");
    execute(&mut a, "BEGIN");
    execute(&mut a, "UPDATE t SET v = 1 WHERE id = 1");
    std::thread::scope(|scope| {
        let merge = scope.spawn(|| {
            session(&db, "main").simple_query(
                "MERGE INTO t USING (VALUES (1)) x(id) ON t.id = x.id \
                 WHEN MATCHED AND t.v = 0 THEN UPDATE SET v = 2 WHEN MATCHED THEN DELETE",
            )
            .map(|_| ())
        });
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(!merge.is_finished(), "did not wait for the update");
        execute(&mut a, "COMMIT");
        std::thread::sleep(std::time::Duration::from_millis(200));
        let waited = !merge.is_finished();
        execute(&mut c, "COMMIT");
        merge.join().expect("merge thread").expect("merge");
        assert!(waited, "did not take the FOR UPDATE lock");
    });
    assert_eq!(rows(&mut a, "SELECT v FROM t"), vec![vec![pgarbor_types::Datum::Int4(1)]]);
}

#[test]
fn column_definitions_inside_rows_from_take_no_alias_name() {
    let (_db,mut s)=setup();
    let row=vec![vec![Datum::Int4(1),Datum::Int4(2)]];
    let got=rows(&mut s,"SELECT * FROM ROWS FROM (json_to_record('{\"a\":1}') AS (a int), json_to_record('{\"b\":2}') AS (b int))");
    assert_eq!(got,row);
    // After the list, a comma separates FROM items again.
    let got=rows(&mut s,"SELECT * FROM ROWS FROM (generate_series(1,1), generate_series(2,2)), json_to_record('{\"c\":3}') AS (c int)");
    assert_eq!(got,vec![vec![Datum::Int4(1),Datum::Int4(2),Datum::Int4(3)]]);
}

/// A comma inside `[..]` separates array elements, not FROM items. Results from PostgreSQL 18.6.
#[test]
fn array_commas_in_a_join_condition_start_no_from_item() {
    let db = pgarbor::Database::in_memory().unwrap();
    let mut s = crate::support::session(&db, "main");
    let one = pgarbor::Datum::Int4(1);
    let from = "SELECT * FROM (VALUES (1)) AS t(x) JOIN (VALUES (1)) AS u(x) ON";
    assert_eq!(
        crate::support::rows(&mut s, &format!("{from} ARRAY[t.x, CAST(2 AS integer)] = ARRAY[u.x, 2]")),
        vec![vec![one.clone(), one.clone()]]
    );
    assert_eq!(
        crate::support::rows(&mut s, &format!("{from} (ARRAY[t.x, COALESCE(NULL, 2)])[2] = 2, CAST(7 AS int) AS v")),
        vec![vec![one.clone(), one, pgarbor::Datum::Int4(7)]]
    );
}
