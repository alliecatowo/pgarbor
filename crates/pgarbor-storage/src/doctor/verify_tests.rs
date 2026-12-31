use super::*;
use crate::container::options::CreateOptions;
use crate::format::consts::{page_offset, PageKind};
use crate::format::page::PageRef;
use crate::io::MemVfs;
use crate::roots::NoNestedRoots;
use pgarbor_common::KvWrite;
use std::ops::Range;

/// Commit one directory write inserting `keys`; returns the new directory root.
fn put_keys(c: &Container, keys: Range<u32>) -> Result<PageId> {
    let mut w = c.begin_write()?;
    let mut dir = w.directory_root();
    {
        let mut t = w.tree(dir);
        for i in keys {
            t.put(format!("Nkey{i:05}").as_bytes(), &i.to_le_bytes())?;
        }
        dir = t.root();
    }
    w.set_directory_root(dir);
    w.commit()?;
    Ok(c.superblock().directory_root)
}

fn flip_byte(vfs: &MemVfs, path: &Path, offset: u64) {
    let mut bytes = vfs.read_bytes(path).expect("file exists");
    bytes[offset as usize] ^= 0xFF;
    vfs.write_bytes(path, bytes);
}

fn verify(vfs: &MemVfs, path: &Path) -> DoctorReport {
    verify_file(Arc::new(vfs.clone()), path, &NoNestedRoots, VerifyLevel::Full)
        .expect("doctor reports corruption instead of failing")
}

#[test]
fn healthy_container_verifies_clean() {
    let vfs = MemVfs::new();
    let path = Path::new("healthy.pga");
    {
        let c = Container::create_with(Arc::new(vfs.clone()), path, &CreateOptions::default()).unwrap();
        put_keys(&c, 0..200).unwrap();
    }
    let report = verify(&vfs, path);
    assert!(report.is_ok(), "{:?}", report.issues);
    assert!(report.reachable_pages >= 1);
    let json: serde_json::Value = serde_json::from_str(&report.to_json()).unwrap();
    assert!(json["issues"].is_array());
}

#[test]
fn corrupted_reachable_page_is_an_error_naming_it() {
    let vfs = MemVfs::new();
    let path = Path::new("corrupt.pga");
    let root = {
        let c = Container::create_with(Arc::new(vfs.clone()), path, &CreateOptions::default()).unwrap();
        put_keys(&c, 0..200).unwrap()
    };
    flip_byte(&vfs, path, page_offset(8192, root) + 40);
    let report = verify(&vfs, path);
    assert!(!report.is_ok());
    assert!(report.errors().any(|i| i.page == Some(root)), "{:?}", report.issues);
}

#[test]
fn corrupted_unreachable_page_is_only_info() {
    let vfs = MemVfs::new();
    let path = Path::new("garbage.pga");
    let old_root = {
        let c = Container::create_with(Arc::new(vfs.clone()), path, &CreateOptions::default()).unwrap();
        let r1 = put_keys(&c, 0..200).unwrap();
        put_keys(&c, 200..400).unwrap();
        r1
    };
    flip_byte(&vfs, path, page_offset(8192, old_root) + 40);
    let report = verify(&vfs, path);
    assert!(report.is_ok(), "{:?}", report.issues);
    assert!(
        report.issues.iter().any(|i| i.severity == IssueSeverity::Info && i.page == Some(old_root)),
        "{:?}",
        report.issues
    );
}

#[test]
fn unopenable_file_is_reported_not_failed() {
    let vfs = MemVfs::new();
    let path = Path::new("junk.pga");
    vfs.write_bytes(path, vec![0x41; 9000]);
    let report = verify(&vfs, path);
    assert!(!report.is_ok());
    assert!(report.page_size.is_none());
    assert_eq!(report.file_len, 9000);
}

#[test]
fn named_pages_come_from_messages() {
    let e = error::checksum_mismatch(PageId(7), 1, 2);
    assert_eq!(page_named_by(&e), Some(PageId(7)));
    let e = error::invalid_page(PageId(9), "overflow chain ends early");
    assert_eq!(page_named_by(&e), Some(PageId(9)));
}

#[test]
fn key_bounds_are_half_open() {
    assert!(in_bounds(b"b", Some(&b"a"[..]), Some(&b"c"[..])));
    assert!(!in_bounds(b"c", None, Some(&b"c"[..])));
    assert!(in_bounds(b"a", Some(&b"a"[..]), None));
}

#[test]
fn verify_file_reports_corrupt_encrypted_superblock_instead_of_aborting() {
    use crate::io::{EncryptedVfs, EncryptionKey};

    let mem = MemVfs::new();
    let path = Path::new("enc_corrupt.pga");
    let enc_vfs = Arc::new(EncryptedVfs::new(
        mem.clone(),
        EncryptionKey::from_raw([0x55u8; 32]),
    ));
    {
        let c = Container::create_with(enc_vfs.clone(), path, &CreateOptions::default()).unwrap();
        put_keys(&c, 0..10).unwrap();
    }
    // Corrupt both superblock slots so `EncryptedFile::len()` fails inside `verify_file`.
    let mut raw = mem.read_bytes(path).unwrap();
    raw[..8192].fill(0xAA);
    mem.write_bytes(path, raw);
    let report = verify_file(enc_vfs, path, &NoNestedRoots, VerifyLevel::Full)
        .expect("verify_file must return a report instead of aborting");
    assert!(!report.is_ok());
    assert!(report.errors().next().is_some());
}

#[test]
fn shared_page_validates_level_bounds_and_kind() {
    use crate::btree::node::{InternalEntry, InternalNode, LeafEntry, LeafNode, LeafValue};
    use crate::format::page::Page;
    use pgarbor_common::CommitSeq;

    struct MapSrc { ps: u32, pages: HashMap<u64, PageRef> }
    impl PageSource for MapSrc {
        fn page_size(&self) -> u32 { self.ps }
        fn read_page(&self, id: PageId) -> Result<PageRef> {
            self.pages.get(&id.0).cloned().ok_or_else(|| error::page_out_of_range(id, 10))
        }
    }
    let ps = 4096;
    let leaf = LeafNode { entries: vec![LeafEntry { key: b"m".to_vec(), value: LeafValue::Inline(b"1".to_vec()) }] }.encode(ps).unwrap();
    let right = LeafNode { entries: vec![LeafEntry { key: b"z".to_vec(), value: LeafValue::Inline(b"2".to_vec()) }] }.encode(ps).unwrap();
    let bad_lvl = InternalNode { level: 2, first_child: PageId(1), entries: vec![InternalEntry { key: b"q".to_vec(), child: PageId(2) }] }.encode(ps).unwrap();
    let bad_bnd = InternalNode { level: 1, first_child: PageId(2), entries: vec![InternalEntry { key: b"n".to_vec(), child: PageId(1) }] }.encode(ps).unwrap();
    let mut src = MapSrc { ps, pages: HashMap::new() };
    for (id, kind, payload) in [(1, PageKind::Leaf, leaf), (2, PageKind::Leaf, right), (3, PageKind::Internal, bad_lvl), (4, PageKind::Internal, bad_bnd), (5, PageKind::Overflow, vec![0; 16])] {
        src.pages.insert(id, Arc::new(Page { id: PageId(id), kind, commit_seq: CommitSeq(1), payload }));
    }
    let (mut seen, mut meta, mut issues) = (ReachSet::new(10), HashMap::new(), Vec::new());
    verify_tree_inner(&src, PageId(1), "t1", &mut seen, &mut meta, &mut issues).unwrap();
    assert!(issues.is_empty());
    verify_tree_inner(&src, PageId(3), "t2", &mut seen, &mut meta, &mut issues).unwrap();
    assert!(issues.iter().any(|i| i.message.contains("level 1 was expected")));
    issues.clear();
    verify_tree_inner(&src, PageId(4), "t3", &mut seen, &mut meta, &mut issues).unwrap();
    assert!(issues.iter().any(|i| i.message.contains("minimum key lies outside")));
    issues.clear();
    seen.insert(PageId(5));
    verify_tree_inner(&src, PageId(5), "t4", &mut seen, &mut meta, &mut issues).unwrap();
    assert!(issues.iter().any(|i| i.message.contains("expected a leaf or internal node page")));
}

#[test]
fn verify_container_reads_current_slots_after_commit() {
    let vfs = MemVfs::new();
    let path = Path::new("slots.pga");
    let c = Container::create_with(Arc::new(vfs), path, &CreateOptions::default()).unwrap();
    assert!(matches!(c.recovery_report().slots[1], SlotStatus::Empty));
    put_keys(&c, 0..5).unwrap();
    let report = verify_container(&c, &NoNestedRoots, VerifyLevel::None).unwrap();
    assert!(report.slots[1].valid().is_some(), "expected updated slot 1, got {:?}", report.slots);
}
