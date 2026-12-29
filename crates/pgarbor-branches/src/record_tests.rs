use super::*;
use pgarbor_common::SqlState;

fn bid(b: u8) -> BranchId {
    BranchId([b; 16])
}

fn minimal_record() -> BranchRecord {
    BranchRecord::new_active(BranchId([1; 16]), "main", None, PageId(7), CommitSeq(2), 1000)
}

fn full_record() -> BranchRecord {
    let mut r = BranchRecord::new_active(bid(1), "feature/x-1", Some(bid(9)), PageId(42), CommitSeq(5), 1000);
    r.head_seq = CommitSeq(12);
    r.updated_unix_ms = 1500;
    r.generation = 4;
    r.snapshots = vec![
        NamedSnapshot {
            label: "before".into(),
            root: PageId(10),
            created_seq: CommitSeq(6),
            created_unix_ms: 1100,
            kind: SnapshotKind::User,
            fork: None,
        },
        NamedSnapshot {
            label: "reset.1".into(),
            root: PageId(11),
            created_seq: CommitSeq(7),
            created_unix_ms: 1200,
            kind: SnapshotKind::ResetRecovery,
            fork: None,
        },
        NamedSnapshot {
            label: "inherit/é".into(),
            root: PageId(12),
            created_seq: CommitSeq(8),
            created_unix_ms: 1300,
            kind: SnapshotKind::Inherited,
            fork: None,
        },
    ];
    r.extra_databases = vec![
        DatabaseRoot { db_oid: 16384, root: PageId(20) },
        DatabaseRoot { db_oid: 16385, root: PageId(0) },
    ];
    r
}

fn deleted_retained_record() -> BranchRecord {
    let mut r = full_record();
    r.state = BranchState::Deleted;
    r.deleted_at_seq = CommitSeq(13);
    r.deleted_unix_ms = 1600;
    r.roots_retained = true;
    r
}

fn deleted_dropped_record() -> BranchRecord {
    let mut r = deleted_retained_record();
    r.roots_retained = false;
    r.data_root = PageId::NONE;
    r.snapshots.clear();
    r.extra_databases.clear();
    r
}

fn roundtrip(r: &BranchRecord) {
    let bytes = r.encode().expect("encode");
    let back = BranchRecord::decode(&bytes).expect("decode");
    assert_eq!(&back, r);
}

#[test]
fn roundtrip_minimal() {
    roundtrip(&minimal_record());
}

#[test]
fn roundtrip_with_parent_snapshots_and_databases() {
    roundtrip(&full_record());
}

#[test]
fn roundtrip_deleted_retained() {
    roundtrip(&deleted_retained_record());
}

#[test]
fn roundtrip_deleted_dropped() {
    roundtrip(&deleted_dropped_record());
}

#[test]
fn minimal_byte_layout() {
    let b = minimal_record().encode().expect("encode");
    assert_eq!(b.len(), 99 + 2 + 4 + 4 + 4);
    assert_eq!(b[0], 1);
    assert_eq!(&b[1..17], &[1u8; 16]);
    assert_eq!(b[17], 0);
    assert_eq!(b[18], 0);
    assert_eq!(&b[19..35], &[0u8; 16]);
    assert_eq!(&b[35..43], &7u64.to_le_bytes());
    assert_eq!(&b[43..51], &2u64.to_le_bytes());
    assert_eq!(&b[51..59], &2u64.to_le_bytes());
    assert_eq!(&b[75..83], &1u64.to_le_bytes());
    assert_eq!(&b[83..99], &[0u8; 16]);
    assert_eq!(&b[99..101], &4u16.to_le_bytes());
    assert_eq!(&b[101..105], b"main");
    assert_eq!(&b[105..109], &0u32.to_le_bytes());
    assert_eq!(&b[109..113], &0u32.to_le_bytes());
}

#[test]
fn every_strict_prefix_is_xx001() {
    for r in [minimal_record(), full_record(), deleted_retained_record()] {
        let bytes = r.encode().expect("encode");
        for len in 0..bytes.len() {
            let err = BranchRecord::decode(&bytes[..len]).expect_err("prefix must not decode");
            assert_eq!(err.sqlstate, SqlState::DATA_CORRUPTED, "prefix length {len}");
        }
    }
}

#[test]
fn wrong_version_message() {
    let mut b = minimal_record().encode().expect("encode");
    b[0] = 3;
    let err = BranchRecord::decode(&b).expect_err("version 3");
    assert_eq!(err.sqlstate, SqlState::DATA_CORRUPTED);
    assert_eq!(err.message, "unsupported branch record format version 3");
    assert_eq!(err.hint.as_deref(), Some("This file was written by a newer PGArbor."));
}

fn retained(root: u64) -> ForkPoint {
    ForkPoint {
        source: bid(9),
        seq: CommitSeq(5),
        unix_ms: 1000,
        base: ForkBase::Retained {
            root: PageId(root),
            databases: vec![DatabaseRoot { db_oid: 16384, root: PageId(root + 1) }],
        },
    }
}

fn released() -> ForkPoint {
    ForkPoint { base: ForkBase::Released { released_unix_ms: 1700 }, ..retained(0) }
}

/// `full_record` with a fork point on the branch and a different one on two of its snapshots.
fn forked_record() -> BranchRecord {
    let mut r = full_record();
    r.fork = Some(retained(30));
    r.snapshots[0].fork = Some(retained(40));
    r.snapshots[2].fork = Some(released());
    r
}

#[test]
fn records_without_a_fork_point_keep_the_version_1_bytes() {
    // `full_record` laid out by hand from the version 1 table in the module docs.
    const V1: &str = concat!(
        "01010101010101010101010101010101010001090909090909090909090909090909092a0000000000000005000000000000",
        "000c00000000000000e803000000000000dc050000000000000400000000000000000000000000000000000000000000000b",
        "00666561747572652f782d310300000006006265666f72650a0000000000000006000000000000004c040000000000000007",
        "0072657365742e310b000000000000000700000000000000b004000000000000010a00696e68657269742fc3a90c00000000",
        "000000080000000000000014050000000000000202000000004000001400000000000000014000000000000000000000",
    );
    let b = full_record().encode().expect("encode");
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    assert_eq!(hex, V1);
    assert_eq!(BranchRecord::decode(&b).expect("decode"), full_record());
}

#[test]
fn roundtrip_fork_points() {
    let r = forked_record();
    let b = r.encode().expect("encode");
    assert_eq!(b[0], 2);
    roundtrip(&r);
    // The part before the fork section is the version 1 record, apart from the version byte.
    let v1 = full_record().encode().expect("encode v1");
    assert_eq!(&b[1..v1.len()], &v1[1..]);

    let mut r = full_record();
    r.fork = Some(released());
    roundtrip(&r);
    for len in 0..b.len() {
        let err = BranchRecord::decode(&b[..len]).expect_err("prefix must not decode");
        assert_eq!(err.sqlstate, SqlState::DATA_CORRUPTED, "prefix length {len}");
    }
    let mut long = b.clone();
    long.push(0);
    assert_eq!(BranchRecord::decode(&long).expect_err("trailing").sqlstate, SqlState::DATA_CORRUPTED);
    let mut bad_tag = b;
    bad_tag[v1.len()] = 3;
    let err = BranchRecord::decode(&bad_tag).expect_err("tag");
    assert_eq!(err.message, "branch directory is corrupt: invalid branch record: unknown fork point tag 3");
}

#[test]
fn misplaced_fork_points_are_invalid() {
    let mut r = minimal_record();
    r.fork = Some(retained(30));
    assert_eq!(r.validate().as_deref(), Some("fork point without a parent"));
    let mut r = deleted_dropped_record();
    r.fork = Some(retained(30));
    assert_eq!(r.validate().as_deref(), Some("retained fork point on a dropped branch"));
    let mut r = full_record();
    let mut f = retained(30);
    f.base = ForkBase::Retained {
        root: PageId(1),
        databases: vec![DatabaseRoot { db_oid: POSTGRES_DATABASE_OID, root: PageId(2) }],
    };
    r.fork = Some(f);
    assert_eq!(r.validate().as_deref(), Some("bad extra database oid 5"));
}

#[test]
fn fork_status_of_older_records() {
    assert_eq!(minimal_record().fork_status(), ForkStatus::NoParent);
    // Written to since it was created: the fork point is gone.
    assert_eq!(full_record().fork_status(), ForkStatus::NotRecorded);
    // Untouched since it was created: the branch still is its fork point.
    let r = BranchRecord::new_active(bid(1), "f", Some(bid(9)), PageId(42), CommitSeq(5), 1000);
    match r.fork_status() {
        ForkStatus::Recorded(f) => {
            assert_eq!((f.source, f.seq, f.unix_ms), (bid(9), CommitSeq(5), 1000));
            assert_eq!(f.database_root(POSTGRES_DATABASE_OID), Some(PageId(42)));
        }
        other => panic!("{other:?}"),
    }
    let mut dropped = r;
    dropped.state = BranchState::Deleted;
    dropped.data_root = PageId::NONE;
    assert_eq!(dropped.fork_status(), ForkStatus::NotRecorded);
}

#[test]
fn retained_fork_points_are_live_roots() {
    let roots = forked_record().live_roots();
    let tail: Vec<(&str, u64)> = roots[5..].iter().map(|(l, r)| (l.as_str(), r.0)).collect();
    assert_eq!(
        tail,
        vec![
            ("branch feature/x-1 fork point", 30),
            ("branch feature/x-1 fork point database 16384", 31),
            ("branch feature/x-1 snapshot before fork point", 40),
            ("branch feature/x-1 snapshot before fork point database 16384", 41),
        ]
    );
}

#[test]
fn empty_input_rejected() {
    let err = BranchRecord::decode(&[]).expect_err("empty");
    assert_eq!(err.sqlstate, SqlState::DATA_CORRUPTED);
    assert_eq!(err.message, "branch directory is corrupt: empty branch record");
}

#[test]
fn trailing_byte_rejected() {
    let mut b = full_record().encode().expect("encode");
    b.push(0);
    let err = BranchRecord::decode(&b).expect_err("trailing");
    assert_eq!(err.sqlstate, SqlState::DATA_CORRUPTED);
}

#[test]
fn bad_state_flags_and_parent_rejected() {
    let good = minimal_record().encode().expect("encode");

    let mut b = good.clone();
    b[17] = 2;
    assert_eq!(BranchRecord::decode(&b).expect_err("state").sqlstate, SqlState::DATA_CORRUPTED);

    let mut b = good.clone();
    b[18] = 0x04;
    assert_eq!(BranchRecord::decode(&b).expect_err("unknown flag").sqlstate, SqlState::DATA_CORRUPTED);

    // roots_retained on an active record
    let mut b = good.clone();
    b[18] = FLAG_ROOTS_RETAINED;
    assert_eq!(BranchRecord::decode(&b).expect_err("active retained").sqlstate, SqlState::DATA_CORRUPTED);

    // parent bytes without has_parent
    let mut b = good.clone();
    b[19] = 1;
    assert_eq!(BranchRecord::decode(&b).expect_err("stray parent").sqlstate, SqlState::DATA_CORRUPTED);

    // active record carrying deleted_at_seq
    let mut b = good.clone();
    b[83] = 1;
    assert_eq!(BranchRecord::decode(&b).expect_err("active deleted_at").sqlstate, SqlState::DATA_CORRUPTED);
}

#[test]
fn bad_snapshot_kind_rejected() {
    let mut r = minimal_record();
    r.snapshots.push(NamedSnapshot {
        label: "s".into(),
        root: PageId(3),
        created_seq: CommitSeq(3),
        created_unix_ms: 1,
        kind: SnapshotKind::User,
        fork: None,
    });
    let mut b = r.encode().expect("encode");
    // kind byte is the 5th byte from the end (no extra databases follow the count of 0 at the end).
    let kind_index = b.len() - 5;
    assert_eq!(b[kind_index], 0);
    b[kind_index] = 3;
    assert_eq!(BranchRecord::decode(&b).expect_err("kind").sqlstate, SqlState::DATA_CORRUPTED);
}

#[test]
fn non_utf8_name_rejected() {
    let mut b = minimal_record().encode().expect("encode");
    b[101] = 0xff;
    assert_eq!(BranchRecord::decode(&b).expect_err("utf8").sqlstate, SqlState::DATA_CORRUPTED);
}

#[test]
fn duplicate_and_postgres_database_oids_rejected() {
    let head = minimal_record().encode().expect("encode");
    let head = &head[..109];

    let mut dup = head.to_vec();
    dup.extend_from_slice(&2u32.to_le_bytes());
    for _ in 0..2 {
        dup.extend_from_slice(&16384u32.to_le_bytes());
        dup.extend_from_slice(&1u64.to_le_bytes());
    }
    assert_eq!(BranchRecord::decode(&dup).expect_err("dup").sqlstate, SqlState::DATA_CORRUPTED);

    let mut pg = head.to_vec();
    pg.extend_from_slice(&1u32.to_le_bytes());
    pg.extend_from_slice(&POSTGRES_DATABASE_OID.to_le_bytes());
    pg.extend_from_slice(&1u64.to_le_bytes());
    assert_eq!(BranchRecord::decode(&pg).expect_err("oid 5").sqlstate, SqlState::DATA_CORRUPTED);
}

#[test]
fn encode_rejects_invalid_records() {
    let mut r = minimal_record();
    r.roots_retained = true;
    let err = r.encode().expect_err("active retained");
    assert_eq!(err.sqlstate, SqlState::INTERNAL_ERROR);
    assert!(err.message.starts_with("invalid branch record: "));
}
