use super::*;
use pgarbor_common::{KvWrite, MemKv};

fn put(kv: &mut MemKv, relid: RelId, rowid: u64) {
    kv.put(&row_key(relid, rowid), b"v").unwrap();
}

#[test]
fn max_rowid_empty() {
    let kv = MemKv::default();
    assert_eq!(max_rowid(&kv, 16384).unwrap(), None);
}

#[test]
fn max_rowid_neighbors_not_confused() {
    let mut kv = MemKv::default();
    for i in 1..=5 {
        put(&mut kv, 16384, i);
    }
    for i in 1..=100 {
        put(&mut kv, 16385, i);
    }
    assert_eq!(max_rowid(&kv, 16384).unwrap(), Some(5));
    assert_eq!(max_rowid(&kv, 16385).unwrap(), Some(100));
    assert_eq!(max_rowid(&kv, 16383).unwrap(), None);
    assert_eq!(max_rowid(&kv, 16386).unwrap(), None);
}

#[test]
fn a_new_relation_takes_no_oid_with_data() {
    let mut kv = MemKv::default();
    kv.put(b"\0\0\0\x01cat:x", b"v").unwrap();
    assert_eq!(first_free_relid(&kv).unwrap(), FIRST_NORMAL_OID);
    put(&mut kv, 16384, 1);
    assert_eq!(first_free_relid(&kv).unwrap(), 16385);
    // An index entry, whose key would read as a huge row id.
    let mut entry = 20007u32.to_be_bytes().to_vec();
    entry.extend_from_slice(&[0xfe; 40]);
    kv.put(&entry, b"v").unwrap();
    assert_eq!(first_free_relid(&kv).unwrap(), 20008);
    put(&mut kv, u32::MAX, 1);
    assert_eq!(first_free_relid(&kv).unwrap(), u32::MAX);
}

#[test]
fn max_rowid_extremes() {
    let mut kv = MemKv::default();
    assert_eq!(max_rowid(&kv, u32::MAX).unwrap(), None);
    put(&mut kv, u32::MAX, 42);
    assert_eq!(max_rowid(&kv, u32::MAX).unwrap(), Some(42));
    put(&mut kv, u32::MAX, 0);
    assert_eq!(max_rowid(&kv, u32::MAX).unwrap(), Some(42));
    put(&mut kv, u32::MAX, u64::MAX);
    assert_eq!(max_rowid(&kv, u32::MAX).unwrap(), Some(u64::MAX));
    put(&mut kv, 20000, 1000);
    assert_eq!(max_rowid(&kv, 20000).unwrap(), Some(1000));
}

#[test]
fn max_rowid_ignores_short_neighbor_keys() {
    let next = 16385u32.to_be_bytes();
    let mut kv = MemKv::default();
    // (a) 4-byte key [16385 BE]
    kv.put(&next, b"a").unwrap();
    assert_eq!(max_rowid(&kv, 16384).unwrap(), None);
    // (b) 5-byte BRIN metadata key [16385 BE, 0x00]
    let mut brin = next.to_vec();
    brin.push(0x00);
    kv.put(&brin, b"b").unwrap();
    assert_eq!(max_rowid(&kv, 16384).unwrap(), None);
    // (c) 7-byte unique NULL key [16385 BE, 0x00, 0x00, 0x00]
    let mut uniq_null = next.to_vec();
    uniq_null.extend_from_slice(&[0x00, 0x00, 0x00]);
    kv.put(&uniq_null, b"c").unwrap();
    assert_eq!(max_rowid(&kv, 16384).unwrap(), None);

    // Non-empty relid = 16384 with rowids 0, 5 plus the same short neighbor keys on 16385.
    put(&mut kv, 16384, 0);
    put(&mut kv, 16384, 5);
    assert_eq!(max_rowid(&kv, 16384).unwrap(), Some(5));
}

#[test]
fn row_key_layout() {
    let k = row_key(0x01020304, 0x0a0b0c0d0e0f1011);
    assert_eq!(&k[..4], &[1, 2, 3, 4]);
    assert_eq!(&k[4..], &[0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f, 0x10, 0x11]);
}

#[test]
fn forget_branch_clears_only_that_branch() {
    let a = IdAllocator::new();
    let b1 = BranchId([1; 16]);
    let b2 = BranchId([2; 16]);
    let counters = |rowid| RowCounters { rowid, slot: rowid, saved: None, space: PageSpace::default(), target: Target::default(), gaps: Vec::new(), taken: HashMap::new(), fill: PageFill::default(), failed_take: None };
    let k1 = (b1, 1, 16384);
    let k2 = (b2, 1, 16384);
    a.shard(&k1).0.write().unwrap().insert(k1, Arc::new(TableEntry::new(counters(7))));
    a.shard(&k2).0.write().unwrap().insert(k2, Arc::new(TableEntry::new(counters(9))));
    a.install_storage(&k1, 10, 7);
    assert_eq!(a.storage_of(&k1), 10);
    a.oids.lock().unwrap().insert((b1, 1), 20000);
    a.forget_branch(&b1);
    let total: usize = a.shards.iter().map(|s| s.0.read().unwrap().len()).sum();
    assert_eq!(total, 1);
    assert_eq!(a.storage_of(&k1), 0);
    assert!(!a.has_installed.load(Ordering::Acquire));
    assert!(a.oids.lock().unwrap().is_empty());
}

#[test]
fn lock_free_slot_and_gap_mirrors_stay_in_sync() {
    let a = IdAllocator::new();
    let key = (BranchId([3; 16]), 5, 16384);
    assert_eq!(a.storage_of(&key), 0);
    assert_eq!(a.unsaved_slots(&key), None);
    assert!(a.take_gaps(&key).is_empty());

    let c = RowCounters {
        rowid: 5,
        slot: 10,
        saved: None,
        space: PageSpace::default(),
        target: Target::default(),
        gaps: std::iter::once(2..4).collect(),
        taken: HashMap::new(),
        fill: PageFill::default(),
        failed_take: None,
    };
    a.shard(&key).0.write().unwrap().insert(key, Arc::new(TableEntry::new(c)));
    assert_eq!(a.unsaved_slots(&key), Some(10));
    assert_eq!(a.take_gaps(&key), vec![std::ops::Range { start: 2, end: 4 }]);
    assert!(a.take_gaps(&key).is_empty());

    a.slots_saved(&key, 100);
    assert_eq!(a.unsaved_slots(&key), None);
    a.install_storage(&key, 42, 12);
    assert_eq!(a.storage_of(&key), 42);
    assert_eq!(a.unsaved_slots(&key), Some(12));
}

#[test]
fn sharded_pending_ended_drains_per_block_and_on_vacuum() {
    let a = IdAllocator::new();
    let key = (BranchId([4; 16]), 5, 16384);
    let c = RowCounters {
        rowid: 5,
        slot: 10,
        saved: None,
        space: PageSpace::default(),
        target: Target::default(),
        gaps: Vec::new(),
        taken: HashMap::new(),
        fill: PageFill::default(),
        failed_take: None,
    };
    let entry = Arc::new(TableEntry::new(c));
    a.shard(&key).0.write().unwrap().insert(key, Arc::clone(&entry));

    let slot_b0 = page::slot_at(0, 1);
    let slot_b16 = page::slot_at(ENDED_SHARDS as u64, 2);
    let slot_b3 = page::slot_at(3, 1);
    a.versions_ended(&key, [(slot_b0, 10, true), (slot_b16, 11, false), (slot_b3, 12, true)].into_iter());

    {
        let mut c = entry.lock();
        entry.drain_pending_shard(0, &mut c.space);
        // Whole shard 0 drains (blocks 0 and 16); shard 3 remains queued until vacuum_begins.
        assert!(c.space.due(0, 8192));
        assert!(c.space.due(ENDED_SHARDS as u64, 8192));
        assert!(!c.space.due(3, 8192));
    }
    // vacuum_begins drains remaining shard (block 3).
    let (_, space, _) = a.vacuum_begins(&key, 10, HashSet::new);
    assert!(space.due(ENDED_SHARDS as u64, 8192));
    assert!(space.due(3, 8192));
    // install_storage clears any subsequently queued entries.
    a.versions_ended(&key, [(slot_b0, 13, true)].into_iter());
    a.install_storage(&key, 9, 1);
    let (_, space_after, _) = a.vacuum_begins(&key, 1, HashSet::new);
    assert!(!space_after.due(0, 8192));
}
