//! citext indexes of an older PGArbor, which folded every letter also where LC_CTYPE is C (amendment
//! `catalog-citext-key-fold`). Expected rows were taken from PostgreSQL 18.6.
use crate::support::{execute, rows, session};
use pgarbor::{Database, OpenOptions, Session, SessionOptions};
use pgarbor_common::{KvRead, KvWrite};
use pgarbor_core::{SessionRequest, TxnOptions};
use pgarbor_types::Datum;
use std::ops::Bound;

fn connect(db: &Database) -> Session {
    let opts = SessionOptions { database: "d_c".to_string(), ..SessionOptions::default() };
    db.connect(Some("main"), opts).expect("connect")
}

fn texts(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, sql)
        .into_iter()
        .map(|row| match row.as_slice() {
            [Datum::Text(t)] => t.clone(),
            other => panic!("{sql}: {other:?}"),
        })
        .collect()
}

fn replaced(value: &[u8], from: &[u8], to: &[u8]) -> Option<Vec<u8>> {
    let at = value.windows(from.len()).position(|w| w == from)?;
    Some([&value[..at], to, &value[at + from.len()..]].concat())
}

#[test]
fn an_index_folded_the_old_way_is_refused_until_it_is_rebuilt() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.pga");
    let database: u32 = {
        let db = Database::create(&path, OpenOptions::default()).unwrap();
        let mut main = session(&db, "main");
        execute(&mut main, "CREATE DATABASE d_c TEMPLATE template0 LOCALE 'C'");
        let mut s = connect(&db);
        execute(&mut s, "CREATE EXTENSION citext; CREATE TABLE t (a citext PRIMARY KEY)");
        execute(&mut s, "INSERT INTO t VALUES ('\u{e9}')");
        let oid = texts(&mut s, "SELECT oid::text FROM pg_database WHERE datname = 'd_c'")[0].parse().unwrap();
        // What the old build left for the value '\u{c9}': that row, under the key of '\u{e9}', and no mark.
        let engine = db.engine();
        let request = SessionRequest {
            database_oid: oid,
            database_name: "d_c".to_string(),
            ..SessionRequest::embedded("main")
        };
        let raw = engine.attach_session(&request).unwrap();
        let mut txn = engine.begin(&raw, &TxnOptions::default()).unwrap();
        txn.begin_statement().unwrap();
        let mut kv = txn.kv("UPDATE");
        let all: Vec<_> = kv.scan(Bound::Unbounded, Bound::Unbounded).unwrap().map(|e| e.unwrap()).collect();
        let (mut marks, mut heap) = (0, 0);
        for (key, value) in all {
            use pgarbor_catalog::model::{CatalogObject, ObjKind};
            use pgarbor_catalog::persist::codec::{decode_object, put_object};
            use pgarbor_catalog::persist::keys::{decode_key, CatalogKey};
            if let Ok(CatalogKey::Object(ObjKind::Index, _)) = decode_key(&key) {
                if let Ok(CatalogObject::Index(mut idx)) = decode_object(ObjKind::Index, &key, &value) {
                    if idx.citext_by_ctype {
                        idx.citext_by_ctype = false;
                        put_object(&mut kv, &CatalogObject::Index(idx)).unwrap();
                        marks += 1;
                    }
                }
            } else if key.len() == 12 && value.ends_with("\u{e9}".as_bytes()) {
                kv.put(&key, &replaced(&value, "\u{e9}".as_bytes(), "\u{c9}".as_bytes()).unwrap()).unwrap();
                heap += 1;
            }
        }
        assert_eq!((marks, heap), (1, 1));
        txn.commit().unwrap();
        oid
    };
    assert_ne!(database, 0);

    let db = Database::open(&path, OpenOptions::default()).unwrap();
    let mut s = connect(&db);
    execute(&mut s, "SET enable_seqscan = off");
    // Reads go past the index and find what PostgreSQL finds.
    assert_eq!(texts(&mut s, "SELECT a::text FROM t WHERE a = '\u{c9}'"), ["\u{c9}"]);
    let message = "index \"t_pkey\" holds citext keys of an older PGArbor and has to be rebuilt";
    for sql in ["INSERT INTO t VALUES ('\u{c9}')", "DELETE FROM t", "INSERT INTO t VALUES ('x') ON CONFLICT DO NOTHING"] {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!((error.sqlstate.code(), error.message.as_str()), ("55000", message), "{sql}");
        assert_eq!(error.hint.as_deref(), Some("Run REINDEX INDEX t_pkey."), "{sql}");
    }

    execute(&mut s, "REINDEX INDEX t_pkey");
    assert_eq!(texts(&mut s, "SELECT a::text FROM t WHERE a = '\u{c9}'"), ["\u{c9}"]);
    let error = s.simple_query("INSERT INTO t VALUES ('\u{c9}')").expect_err("duplicate");
    assert_eq!(error.sqlstate.code(), "23505");
    // Under LC_CTYPE C the two are different values.
    execute(&mut s, "INSERT INTO t VALUES ('\u{e9}')");
}
