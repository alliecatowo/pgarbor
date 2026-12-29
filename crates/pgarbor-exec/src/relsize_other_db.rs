//! Read-only view of another database's committed tree and catalog snapshot for `pg_database_size`
//! and `pg_tablespace_size`.
use std::ops::{Bound, Range};

use pgarbor_catalog::data::CatalogData;
use pgarbor_catalog::model::ExtObject;
use pgarbor_catalog::persist;
use pgarbor_catalog::search_path::SearchPath;
use pgarbor_catalog::{builtin, CatalogEnv, CatalogSnapshot, CatalogVersion};
use pgarbor_common::{KvIter, KvRead, KvWrite, MemKv, Oid, PgError, RelId, Result};
use pgarbor_core::locks::{AdvisoryKey, AdvisoryMode, AdvisoryScope, LockMode, UnlockResult};
use pgarbor_core::sequence::{SequenceParams, SequenceState};
use pgarbor_core::txn::DatabaseSource;
use pgarbor_core::{IsolationLevel, WaitPolicy};

use crate::context::{ExecContext, SessionEnv};
use crate::runtime::{Executor, Runtime};
use crate::txn::{ExecTxn, LatestRead};

type OtherDbSnapshot = (Box<dyn KvRead>, CatalogVersion, CatalogData);

/// Load another database's committed tree and catalog data when `include_if_empty` or `keep(&data)` holds.
/// For a compiled-in template with no committed tree yet, bootstraps a pristine in-memory catalog only when
/// `include_if_empty` is true.
pub(crate) fn load_other_database(
    ex: &Executor,
    oid: Oid,
    include_if_empty: bool,
    keep: impl FnOnce(&CatalogData) -> bool,
) -> Result<Option<OtherDbSnapshot>> {
    let Some(tree) = ex.cx.txn.committed_database(oid)? else {
        if !include_if_empty {
            return Ok(None);
        }
        let mut kv = MemKv::default();
        persist::bootstrap(&mut kv)?;
        let version = persist::read_version(&kv)?;
        let data = persist::load_data(&kv)?;
        return Ok(Some((Box::new(kv), version, data)));
    };
    let data = persist::load_data(&*tree)?;
    if !include_if_empty && !keep(&data) {
        return Ok(None);
    }
    let version = persist::read_version(&*tree)?;
    Ok(Some((tree, version, data)))
}

/// Replace cluster-wide catalog rows in `local` with the branch's current shared rows.
fn merge_shared_catalog(local: &mut CatalogData, shared: &CatalogData) {
    local.roles = shared.roles.clone();
    local.memberships = shared.memberships.clone();
    local.databases = shared.databases.clone();
    local.tablespaces = shared.tablespaces.clone();
    local.parameter_acls = shared.parameter_acls.clone();
    local.replication_origins = shared.replication_origins.clone();
    local.ext.retain(|_, obj| !matches!(obj, ExtObject::Subscription(_)));
    for (oid, obj) in &shared.ext {
        if matches!(obj, ExtObject::Subscription(_)) {
            local.ext.insert(*oid, obj.clone());
        }
    }
    let is_shared_class = |classoid: Oid| pgarbor_common::shared_keys::SHARED_CLASSES.contains(&classoid);
    local.descriptions.retain(|k, _| !is_shared_class(k.classoid));
    for (k, v) in &shared.descriptions {
        if is_shared_class(k.classoid) {
            local.descriptions.insert(*k, v.clone());
        }
    }
    local.seclabels.retain(|k, _| !is_shared_class(k.target.classoid));
    for (k, v) in &shared.seclabels {
        if is_shared_class(k.target.classoid) {
            local.seclabels.insert(k.clone(), v.clone());
        }
    }
}

/// Run `f` against a read-only `Executor` backed by another database's committed tree and catalog snapshot.
pub(crate) fn with_loaded_database<T>(
    ex: &Executor,
    tree: Box<dyn KvRead>,
    version: CatalogVersion,
    mut data: CatalogData,
    f: impl FnOnce(&mut Executor, &CatalogSnapshot) -> Result<T>,
) -> Result<T> {
    merge_shared_catalog(&mut data, ex.cx.se.env.snapshot().data());
    let snap = CatalogSnapshot::build(version, data)?;
    let env = CatalogEnv::new(snap.clone(), &SearchPath::default(), builtin::BOOTSTRAP_SUPERUSER)?;
    let mut se = SessionEnv::new(
        env,
        ex.cx.se.io.clone(),
        ex.cx.se.guc,
        ex.cx.se.services,
        ex.cx.se.rng,
        ex.cx.se.statement_ts,
        ex.cx.se.txn_ts,
    );
    se.options = ex.cx.se.options.clone();
    let mut db_txn = DbReadTxn { kv: tree, parent: &*ex.cx.txn };
    let mut other_cx = ExecContext::new(&mut db_txn, se);
    let mut rt = Runtime::default();
    f(&mut Executor::new(&mut rt, &mut other_cx), &snap)
}

/// Read-only `ExecTxn` over another database's committed tree snapshot for size measurement.
struct DbReadTxn<'a> {
    kv: Box<dyn KvRead>,
    parent: &'a dyn ExecTxn,
}

impl KvRead for DbReadTxn<'_> {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.kv.get(key)
    }
    fn scan<'a>(&'a self, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<KvIter<'a>> {
        self.kv.scan(lower, upper)
    }
    fn scan_rev<'a>(&'a self, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<KvIter<'a>> {
        self.kv.scan_rev(lower, upper)
    }
}

impl KvWrite for DbReadTxn<'_> {
    fn put(&mut self, _key: &[u8], _value: &[u8]) -> Result<()> {
        Err(pgarbor_core::error::read_only_transaction("write"))
    }
    fn delete(&mut self, _key: &[u8]) -> Result<bool> {
        Err(pgarbor_core::error::read_only_transaction("write"))
    }
}

impl ExecTxn for DbReadTxn<'_> {
    fn txn_id(&self) -> u64 {
        self.parent.txn_id()
    }
    fn oldest_xid(&self) -> u64 {
        self.parent.oldest_xid()
    }
    fn control_data(&self) -> Result<Option<pgarbor_catalog::session::ControlData>> {
        self.parent.control_data()
    }
    fn isolation(&self) -> IsolationLevel {
        IsolationLevel::ReadCommitted
    }
    fn is_read_only(&self) -> bool {
        true
    }
    fn check_interrupts(&self) -> Result<()> {
        self.parent.check_interrupts()
    }
    fn check_writable(&self, command: &str) -> Result<()> {
        Err(pgarbor_core::error::read_only_transaction(command))
    }
    fn alloc_rowids(&mut self, _relid: RelId, _n: u64) -> Result<Range<u64>> {
        Err(pgarbor_core::error::read_only_transaction("allocate rowids"))
    }
    fn alloc_slots(&mut self, _relid: RelId, _n: u64) -> Result<Range<u64>> {
        Err(pgarbor_core::error::read_only_transaction("allocate slots"))
    }
    fn put_fresh(&mut self, _key: &[u8], _value: &[u8]) -> Result<()> {
        Err(pgarbor_core::error::read_only_transaction("write"))
    }
    fn lock_current(&mut self, _key: &[u8], _mode: LockMode, _policy: WaitPolicy) -> Result<LatestRead> {
        Err(pgarbor_core::error::read_only_transaction("lock row"))
    }
    fn pending_list(&mut self, _index: Oid, _change: &mut dyn FnMut(&mut pgarbor_core::PendingList)) {}
    fn lock_relation(&mut self, _relid: RelId, _mode: LockMode, _policy: WaitPolicy) -> Result<bool> {
        Ok(true)
    }
    fn unlock_relation(&mut self, _relid: RelId, _mode: LockMode) -> Result<()> {
        Ok(())
    }
    fn lock_relation_session(&mut self, _relid: RelId, _mode: LockMode) -> Result<()> {
        Ok(())
    }
    fn unlock_relation_session(&mut self, _relid: RelId, _mode: LockMode) -> Result<()> {
        Ok(())
    }
    fn lock_ddl(&mut self) -> Result<()> {
        Err(pgarbor_core::error::read_only_transaction("lock DDL"))
    }
    fn try_lock_ddl(&mut self, _shared_catalogs: bool) -> Result<bool> {
        Ok(false)
    }
    fn lock_shared_ddl(&mut self) -> Result<()> {
        Err(pgarbor_core::error::read_only_transaction("lock shared DDL"))
    }
    fn create_database(&mut self, _oid: Oid, _source: DatabaseSource) -> Result<()> {
        Err(pgarbor_core::error::read_only_transaction("CREATE DATABASE"))
    }
    fn drop_database(&mut self, _oid: Oid, _name: &str, _force: bool) -> Result<()> {
        Err(pgarbor_core::error::read_only_transaction("DROP DATABASE"))
    }
    fn other_database_session_roles(&self, _oid: Oid) -> Vec<Oid> {
        Vec::new()
    }
    fn ensure_rewrite_snapshot(&mut self, _tables: &[RelId]) -> Result<()> {
        Ok(())
    }
    fn require_unused_database(&self, _oid: Oid, _name: &str) -> Result<()> {
        Err(PgError::internal("require_unused_database on read-only size view"))
    }
    fn committed_database(&self, _oid: Oid) -> Result<Option<Box<dyn KvRead>>> {
        Ok(None)
    }
    fn advisory_lock(&mut self, _key: AdvisoryKey, _mode: AdvisoryMode, _scope: AdvisoryScope, _wait: bool) -> Result<bool> {
        Err(pgarbor_core::error::read_only_transaction("advisory lock"))
    }
    fn advisory_unlock(&mut self, _key: AdvisoryKey, _mode: AdvisoryMode) -> Result<UnlockResult> {
        Err(pgarbor_core::error::read_only_transaction("advisory unlock"))
    }
    fn advisory_unlock_all(&mut self) -> Result<()> {
        Err(pgarbor_core::error::read_only_transaction("advisory unlock"))
    }
    fn alloc_oid(&mut self, _seed: &dyn Fn(&dyn KvRead) -> Result<Oid>) -> Result<Oid> {
        Err(pgarbor_core::error::read_only_transaction("allocate OID"))
    }
    fn next_attribute_version(&mut self, _above: u64) -> Result<u64> {
        Err(pgarbor_core::error::read_only_transaction("attribute version"))
    }
    fn seq_nextval(&mut self, _relid: RelId, _params: &SequenceParams) -> Result<i64> {
        Err(pgarbor_core::error::read_only_transaction("nextval()"))
    }
    fn seq_setval(&mut self, _relid: RelId, _params: &SequenceParams, _value: i64, _is_called: bool) -> Result<i64> {
        Err(pgarbor_core::error::read_only_transaction("setval()"))
    }
    fn seq_currval(&self, _relid: RelId, _name: &str) -> Result<i64> {
        Err(pgarbor_core::error::read_only_transaction("currval()"))
    }
    fn seq_lastval(&self) -> Result<(RelId, i64)> {
        Err(pgarbor_core::error::read_only_transaction("lastval()"))
    }
    fn seq_state(&self, relid: RelId) -> Result<SequenceState> {
        Err(PgError::internal(format!("sequence state for relation {relid} is missing")))
    }
    fn seq_create(&mut self, _relid: RelId, _params: &SequenceParams) -> Result<()> {
        Err(pgarbor_core::error::read_only_transaction("CREATE SEQUENCE"))
    }
    fn seq_restart(&mut self, _relid: RelId, _value: i64) -> Result<()> {
        Err(pgarbor_core::error::read_only_transaction("ALTER SEQUENCE"))
    }
    fn seq_drop(&mut self, _relid: RelId) -> Result<()> {
        Err(pgarbor_core::error::read_only_transaction("DROP SEQUENCE"))
    }
}
