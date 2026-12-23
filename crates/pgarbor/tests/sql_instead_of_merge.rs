//! MERGE, and rules that still run the statement, on views with INSTEAD OF triggers.

use pgarbor::{Database, SessionOptions};

#[test]
fn merge_and_also_rules_reach_instead_of_triggers() {
    let db = Database::in_memory().unwrap();
    let mut session = db.session("main", SessionOptions::default()).unwrap();
    session
        .simple_query(
            "CREATE TABLE t(id int, v text);
             CREATE TABLE log(n int);
             CREATE VIEW w AS SELECT * FROM t;
             CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
               IF TG_OP = 'INSERT' THEN INSERT INTO t VALUES (NEW.id, NEW.v); RETURN NEW;
               ELSIF TG_OP = 'UPDATE' THEN UPDATE t SET v = NEW.v WHERE id = OLD.id; RETURN NEW;
               ELSE DELETE FROM t WHERE id = OLD.id; RETURN OLD; END IF;
             END $$;
             CREATE TRIGGER io INSTEAD OF INSERT OR UPDATE OR DELETE ON w FOR EACH ROW EXECUTE FUNCTION f();
             INSERT INTO t VALUES (1, 'a'), (2, 'b');
             MERGE INTO w USING (VALUES (1, 'x'), (2, NULL), (3, 'c')) s(id, v) ON w.id = s.id
               WHEN MATCHED AND s.v IS NULL THEN DELETE
               WHEN MATCHED THEN UPDATE SET v = s.v
               WHEN NOT MATCHED THEN INSERT VALUES (s.id, s.v);
             CREATE RULE r AS ON UPDATE TO w DO ALSO INSERT INTO log VALUES (OLD.id);
             UPDATE w SET v = 'y' WHERE id = 3;
             DO $$ BEGIN
               ASSERT (SELECT string_agg(id || v, ',' ORDER BY id) FROM t) = '1x,3y';
               ASSERT (SELECT array_agg(n) FROM log) = '{3}';
             END $$",
        )
        .unwrap();
}
