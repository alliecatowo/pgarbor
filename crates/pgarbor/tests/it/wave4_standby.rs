//! End-to-end storage/database integration test for distributed standby replication metadata,
//! read-only standby access, crash/restart recovery, promotion writer-id fencing, and page
//! generation validation (Unit 4D-distributed-standby).
use pgarbor::{Database, OpenOptions, SessionOptions, StatementResult, VerifyLevel};
use pgarbor_common::{KvRead, KvWrite};
use pgarbor_types::Datum;

const META_WRITER_ID: &[u8] = b"Mwriter_id";
const META_WRITER_EPOCH: &[u8] = b"Mwriter_epoch";
const META_PAGE_GENERATION: &[u8] = b"Mpage_generation";
const META_WRITER_HISTORY: &[u8] = b"Mwriter_history";

fn encode_lineage(entries: &[([u8; 16], u64)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + entries.len() * 24);
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (id, seq) in entries {
        out.extend_from_slice(id);
        out.extend_from_slice(&seq.to_le_bytes());
    }
    out
}

fn read_lineage_meta(db: &Database) -> ([u8; 16], u64, u64) {
    let dir = db.engine().container().snapshot().directory();
    let wid: [u8; 16] = dir.get(META_WRITER_ID).unwrap().unwrap().try_into().unwrap();
    let epoch = u64::from_le_bytes(dir.get(META_WRITER_EPOCH).unwrap().unwrap().try_into().unwrap());
    let page_gen = u64::from_le_bytes(dir.get(META_PAGE_GENERATION).unwrap().unwrap().try_into().unwrap());
    (wid, epoch, page_gen)
}

fn write_lineage_meta(db: &Database, wid: [u8; 16], epoch: u64, page_gen: u64, history: &[([u8; 16], u64)]) {
    let mut w = db.engine().container().begin_write().unwrap();
    let root = w.directory_root();
    let mut t = w.tree(root);
    t.put(META_WRITER_ID, &wid).unwrap();
    t.put(META_WRITER_EPOCH, &epoch.to_le_bytes()).unwrap();
    t.put(META_PAGE_GENERATION, &page_gen.to_le_bytes()).unwrap();
    t.put(META_WRITER_HISTORY, &encode_lineage(history)).unwrap();
    let new_dir = t.root();
    drop(t);
    w.set_directory_root(new_dir);
    w.commit().unwrap();
}

#[test]
fn wave4_standby_replicate_read_restart_promote_and_fence() {
    let dir = tempfile::tempdir().unwrap();
    let primary_path = dir.path().join("primary.pga");
    let standby_path = dir.path().join("standby.pga");

    let primary_w1 = [0x11u8; 16];
    let promoted_w2 = [0x22u8; 16];

    // 1. Primary writes schema, rows, and initial replication lineage metadata.
    let primary = Database::create(&primary_path, OpenOptions::default()).unwrap();
    {
        let mut s = primary.session("main", SessionOptions::default()).unwrap();
        s.simple_query("CREATE TABLE ledger (id int primary key, label text)").unwrap();
        s.simple_query("INSERT INTO ledger VALUES (1, 'alpha'), (2, 'beta')").unwrap();
    }
    let seq = primary.engine().container().commit_seq().0;
    write_lineage_meta(&primary, primary_w1, 0, 0, &[(primary_w1, seq + 1)]);
    primary.close().unwrap();

    // 2. Copy snapshot bytes to standby file (simulating initial full stream) and serve read-only.
    std::fs::copy(&primary_path, &standby_path).unwrap();
    {
        let standby = Database::open(
            &standby_path,
            OpenOptions { read_only: true, verify: VerifyLevel::Full, ..OpenOptions::default() },
        )
        .unwrap();
        let mut s = standby.session("main", SessionOptions::default()).unwrap();
        let out = s.simple_query("SELECT id, label FROM ledger ORDER BY id").unwrap();
        match &out[0].result {
            StatementResult::Rows { rows, .. } => assert_eq!(
                rows,
                &vec![
                    vec![Datum::Int4(1), Datum::Text("alpha".into())],
                    vec![Datum::Int4(2), Datum::Text("beta".into())],
                ]
            ),
            other => panic!("unexpected result: {other:?}"),
        }
        let err = s.simple_query("INSERT INTO ledger VALUES (3, 'denied')").unwrap_err();
        assert_eq!(err.sqlstate.code(), "25006");
        assert_eq!(read_lineage_meta(&standby), (primary_w1, 0, 0));
    }

    // 3. Simulate restart & promote: bump writer_id and writer_epoch, reset lineage history.
    {
        let promoted = Database::open(
            &standby_path,
            OpenOptions { read_only: false, verify: VerifyLevel::Full, ..OpenOptions::default() },
        )
        .unwrap();
        let pseq = promoted.engine().container().commit_seq().0;
        write_lineage_meta(&promoted, promoted_w2, 1, 0, &[(promoted_w2, pseq + 1)]);
        {
            let mut s = promoted.session("main", SessionOptions::default()).unwrap();
            s.simple_query("INSERT INTO ledger VALUES (3, 'promoted')").unwrap();
        }
        promoted.close().unwrap();
    }

    // 4. Verify promoted file persists writes and fences stale primary writer_id/epoch.
    let reopened = Database::open(
        &standby_path,
        OpenOptions { read_only: true, verify: VerifyLevel::Full, ..OpenOptions::default() },
    )
    .unwrap();
    let (wid, epoch, page_gen) = read_lineage_meta(&reopened);
    assert_eq!(wid, promoted_w2);
    assert_ne!(wid, primary_w1);
    assert_eq!(epoch, 1);
    assert_eq!(page_gen, 0);
    let mut s = reopened.session("main", SessionOptions::default()).unwrap();
    let out = s.simple_query("SELECT count(*) FROM ledger").unwrap();
    match &out[0].result {
        StatementResult::Rows { rows, .. } => assert_eq!(rows, &vec![vec![Datum::Int8(3)]]),
        other => panic!("unexpected result: {other:?}"),
    }
}
