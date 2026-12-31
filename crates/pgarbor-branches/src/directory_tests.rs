use super::*;
use pgarbor_common::{CommitSeq, DatabaseUuid, MemKv, PageId};

fn active(id: u8, name: &str) -> BranchRecord {
    BranchRecord::new_active(BranchId([id; 16]), name, None, PageId(0), CommitSeq(1), 1000)
}

fn deleted(id: u8, name: &str) -> BranchRecord {
    let mut r = active(id, name);
    r.state = crate::record::BranchState::Deleted;
    r.deleted_at_seq = CommitSeq(2);
    r.deleted_unix_ms = 2000;
    r
}

fn err_of<T: std::fmt::Debug>(r: Result<T>) -> PgError {
    match r {
        Ok(v) => panic!("expected an error, got {v:?}"),
        Err(e) => e,
    }
}

fn put_record(kv: &mut MemKv, rec: &BranchRecord) {
    store_record(kv, rec).unwrap();
}

#[test]
fn empty_directory_is_empty() {
    let kv = MemKv::default();
    assert_eq!(check_format(&kv).unwrap(), DirectoryStatus::Empty);
}

#[test]
fn format_marker_is_ready() {
    let mut kv = MemKv::default();
    store_format(&mut kv).unwrap();
    assert_eq!(check_format(&kv).unwrap(), DirectoryStatus::Ready);
}

#[test]
fn unsupported_format_version_is_xx001() {
    let mut kv = MemKv::default();
    kv.put(&keys::meta_key(meta::META_FORMAT), &2u32.to_le_bytes()).unwrap();
    let e = err_of(check_format(&kv));
    assert_eq!(e.sqlstate.code(), "XX001");
    assert_eq!(e.message, "unsupported branch directory format version 2");
}

#[test]
fn missing_marker_with_keys_is_xx001() {
    let mut kv = MemKv::default();
    put_record(&mut kv, &active(1, "main"));
    let e = err_of(check_format(&kv));
    assert_eq!(e.sqlstate.code(), "XX001");
    assert_eq!(e.message, "branch directory is corrupt: missing format marker");
}

#[test]
fn list_sorts_by_name_then_id_and_filters_deleted() {
    let mut kv = MemKv::default();
    store_format(&mut kv).unwrap();
    put_record(&mut kv, &active(0x01, "beta"));
    put_record(&mut kv, &active(0x10, "alpha"));
    put_record(&mut kv, &deleted(0x05, "alpha"));

    let all = list(&kv, true).unwrap();
    let ids: Vec<u8> = all.iter().map(|r| r.id.0[0]).collect();
    assert_eq!(ids, vec![0x05, 0x10, 0x01]);

    let live = list(&kv, false).unwrap();
    let ids: Vec<u8> = live.iter().map(|r| r.id.0[0]).collect();
    assert_eq!(ids, vec![0x10, 0x01]);
}

#[test]
fn resolve_by_name_and_id() {
    let mut kv = MemKv::default();
    store_format(&mut kv).unwrap();
    put_record(&mut kv, &active(0x10, "alpha"));
    store_name(&mut kv, "alpha", &BranchId([0x10; 16])).unwrap();

    let by_name = resolve(&kv, &BranchRef::name("alpha")).unwrap();
    assert_eq!(by_name.id, BranchId([0x10; 16]));
    let by_id = resolve(&kv, &BranchRef::Id(BranchId([0x10; 16]))).unwrap();
    assert_eq!(by_id.name, "alpha");

    let e = err_of(resolve(&kv, &BranchRef::name("nope")));
    assert_eq!(e.sqlstate.code(), "42704");
    assert_eq!(e.message, "branch \"nope\" does not exist");
}

#[test]
fn resolve_deleted_id_is_deleted_but_any_state_returns_it() {
    let mut kv = MemKv::default();
    put_record(&mut kv, &deleted(0x05, "alpha"));
    let id = BranchRef::Id(BranchId([0x05; 16]));

    let e = err_of(resolve(&kv, &id));
    assert_eq!(e.sqlstate.code(), "42704");
    assert_eq!(e.message, "branch \"alpha\" has been deleted");
    assert!(e.detail.as_deref().unwrap_or("").starts_with("Branch id: "));

    let rec = resolve_any_state(&kv, &id).unwrap();
    assert_eq!(rec.state, crate::record::BranchState::Deleted);

    // Names never see deleted branches, even through resolve_any_state.
    store_name(&mut kv, "alpha", &BranchId([0x05; 16])).unwrap();
    let e = err_of(resolve_any_state(&kv, &BranchRef::name("alpha")));
    assert_eq!(e.sqlstate.code(), "XX001");
    assert!(e.message.contains("name \"alpha\" points to deleted branch"), "{}", e.message);
}

#[test]
fn dangling_name_entry_is_xx001() {
    let mut kv = MemKv::default();
    store_name(&mut kv, "ghost", &BranchId([0x77; 16])).unwrap();
    let e = err_of(resolve(&kv, &BranchRef::name("ghost")));
    assert_eq!(e.sqlstate.code(), "XX001");
    assert!(e.message.starts_with("branch directory is corrupt: name \"ghost\" points to missing branch "));
}

#[test]
fn name_entry_pointing_at_deleted_record_is_xx001() {
    let mut kv = MemKv::default();
    put_record(&mut kv, &deleted(0x05, "alpha"));
    store_name(&mut kv, "alpha", &BranchId([0x05; 16])).unwrap();
    let e = err_of(resolve(&kv, &BranchRef::name("alpha")));
    assert_eq!(e.sqlstate.code(), "XX001");
    assert!(e.message.contains("points to deleted branch"), "{}", e.message);
}

#[test]
fn name_entry_pointing_at_other_name_is_xx001() {
    let mut kv = MemKv::default();
    put_record(&mut kv, &active(0x10, "alpha"));
    store_name(&mut kv, "beta", &BranchId([0x10; 16])).unwrap();
    let e = err_of(resolve(&kv, &BranchRef::name("beta")));
    assert_eq!(e.sqlstate.code(), "XX001");
    assert!(e.message.ends_with("named \"alpha\""), "{}", e.message);
}

#[test]
fn malformed_name_value_is_xx001() {
    let mut kv = MemKv::default();
    kv.put(&keys::name_key("bad"), b"short").unwrap();
    let e = err_of(lookup_name(&kv, "bad"));
    assert_eq!(e.sqlstate.code(), "XX001");
    assert_eq!(e.message, "branch directory is corrupt: name entry \"bad\" has a malformed id");
}

#[test]
fn record_key_id_mismatch_is_xx001() {
    let mut kv = MemKv::default();
    let rec = active(0x02, "alpha");
    kv.put(&keys::branch_key(&BranchId([0x01; 16])), &rec.encode().unwrap()).unwrap();
    let e = err_of(load_record(&kv, &BranchId([0x01; 16])));
    assert_eq!(e.sqlstate.code(), "XX001");
    assert!(e.message.starts_with("branch directory is corrupt: branch record "), "{}", e.message);
    assert!(e.message.contains(" has id "), "{}", e.message);
}

#[test]
fn default_branch_and_origin_roundtrip() {
    let mut kv = MemKv::default();
    assert_eq!(default_branch(&kv).unwrap(), None);
    assert_eq!(origin(&kv).unwrap(), None);

    let id = BranchId([0x33; 16]);
    store_default_branch(&mut kv, Some(&id)).unwrap();
    assert_eq!(default_branch(&kv).unwrap(), Some(id));
    store_default_branch(&mut kv, None).unwrap();
    assert_eq!(default_branch(&kv).unwrap(), None);

    let o = ExportOrigin {
        source_db_uuid: DatabaseUuid([1; 16]).to_hyphenated(),
        source_branch_id: BranchId([2; 16]).to_hyphenated(),
        source_branch_name: "feature".into(),
        source_commit_seq: 9,
        exported_unix_ms: 5,
        strategy: "copy".into(),
    };
    store_origin(&mut kv, &o).unwrap();
    assert_eq!(origin(&kv).unwrap(), Some(o));
}

#[test]
fn remove_name_reports_presence() {
    let mut kv = MemKv::default();
    store_name(&mut kv, "x", &BranchId([9; 16])).unwrap();
    assert!(remove_name(&mut kv, "x").unwrap());
    assert!(!remove_name(&mut kv, "x").unwrap());
}
