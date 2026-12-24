//! Branch-local catalog metadata in space 3 (keys in `persist::keys`): the per-branch OID
//! allocator, the catalog version token, and catalog bootstrap. Lease CAT-01.
//!
//! ## OID allocation (amendment `pgarbor-catalog-02-oid-allocation`, consistent with core amendment 01)
//! A DDL statement needs ONE object that can both write the catalog and hand out OIDs: a
//! [`CatalogStore`] (`KvWrite + OidSource`). Why one object: `pgarbor_core::alloc::next_oid` needs
//! `&Txn` while `TxnKv` holds `&mut Txn`, so a separate `OidSource` borrowed next to the `TxnKv` could
//! never call it. In production the `pgarbor` crate wraps the transaction's `TxnKv` in a small struct
//! that forwards `KvRead`/`KvWrite` to it and implements `OidSource::next_oid` through
//! `alloc::next_oid(self.kv.txn(), &oid_seed)` (non-transactional, lock-free; the catalog never key-locks
//! an OID counter). Ready-made stores here:
//! - `impl OidSource for MemKv` (below): the KV counter `cat:next_oid` (tests, standalone tools). It
//!   key-locks nothing in a `MemKv`; on a real `TxnKv` it WOULD serialize writers, so never use it there;
//! - [`WithOids`]: adapter combining any `&mut dyn KvWrite` with any [`OidSource`] ([`MemoryOids`] in-memory
//!   counter seeded with [`oid_seed`], or [`RangeOids`], a pre-reserved range);
//! - the free function `allocate_oid`, the implementation behind `impl OidSource for MemKv`.
//! `allocate_oid` semantics (PG `GetNewOidWithIndex`, simplified):
//! - Counter key `cat:next_oid` (u32 BE). Absent -> `oid_seed(kv)` (>= 16384, above every OID in use).
//! - Returns the counter value and stores value+1. On reaching `u32::MAX` wraps to 16384. OID 0 is
//!   never returned.
//! - Skips OIDs for which `in_use` returns true (like PG's retry loop); after 2^32 - 16384
//!   consecutive hits -> 54000 `out of OIDs` (never loops forever).
//! - OIDs are per branch; two branches forked from one state allocate the same numbers independently.
//!   OIDs are NOT expected to equal PG's; tests must not compare user OIDs to the oracle.
//!
//! `oid_seed(kv)` = `max(FIRST_NORMAL_OID - 1, load_data(kv)?.max_oid(), cat:next_oid - 1 if present) + 1`:
//! the smallest OID above every OID used anywhere in the catalog (object keys AND OIDs embedded in
//! values: rowtype, array types, attrdef and enum-label OIDs; see `CatalogData::max_oid`).
//!
//! ## Catalog version
//! `cat:version` = `counter u64 BE ‖ stamp u64 BE`. Every catalog-writing STATEMENT bumps it once
//! (`CatalogTxn::finish_statement`): `counter + 1` and a caller-provided `stamp` that must be unique
//! within the process lifetime AND across processes with high probability (pgarbor-core passes
//! `random_u64() ^ txn_id`; see `crate::cache`). The pair (not the counter alone) identifies catalog
//! contents: two branches forked at counter 5 can each produce a different counter 6, and a branch
//! reset can revisit counter 6 with different contents.
//!
//! ## Bootstrap
//! `bootstrap(kv)` initializes an empty branch catalog (called by pgarbor once when creating a
//! container's `main` branch; branches created later inherit it via copy-on-write):
//! 1. if `cat:bootstrap` exists → return `Ok(false)` (idempotent);
//! 2. write `Namespace{2200, "public", owner 6171 (pg_database_owner), acl
//!    [{grantee 6171, grantor 6171, USAGE|CREATE}, {grantee 0 (PUBLIC), grantor 6171, USAGE}]}`
//!    (prints `{pg_database_owner=UC/pg_database_owner,=U/pg_database_owner}`);
//! 3. write `Role{10, "postgres", all attributes true, conn_limit -1, password None}`;
//! 4. write `Database{5, "postgres", owner 10, encoding 6, locale_provider b'b', is_template false,
//!    allow_conn true, conn_limit -1, collate/ctype "C.UTF-8", locale Some("C.UTF-8"), acl None}`
//!    (values from `builtin::DATABASES`);
//! 5. write the description row `COMMENT ON SCHEMA public IS 'standard public schema'`
//!    (PG ships it; classoid 2615) and for database postgres
//!    `'default administrative connection database'` (classoid 1262; pg_shdescription in PG);
//! 6. write `cat:next_oid` = 16384, `cat:version` = (1, 0), `cat:bootstrap` = 1 (u32 BE);
//! 7. return `Ok(true)`.
use super::codec;
use super::keys;
use crate::model::*;
use pgarbor_common::{KvRead, KvWrite, Oid, PgError, Result, FIRST_NORMAL_OID};

/// Catalog version token (see module docs). Ordered by `counter` first; equality needs both.
// CONTRACT
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CatalogVersion {
    pub counter: u64,
    pub stamp: u64,
    /// The same pair for the shared catalogs (`cat:shared_version`), which every database sees.
    pub shared_counter: u64,
    pub shared_stamp: u64,
    /// With uncommitted catalog changes, the committed `stamp` they lie over, else 0. Two transactions'
    /// changes and the two together are then never the same version, so a cache holds no mix.
    pub over: u64,
    /// The same for `shared_stamp`.
    pub shared_over: u64,
}

impl CatalogVersion {
    pub const ZERO: CatalogVersion =
        CatalogVersion { counter: 0, stamp: 0, shared_counter: 0, shared_stamp: 0, over: 0, shared_over: 0 };

    /// 16-byte stored form.
    pub fn encode(&self) -> [u8; 16] {
        let mut b = [0u8; 16];
        b[..8].copy_from_slice(&self.counter.to_be_bytes());
        b[8..].copy_from_slice(&self.stamp.to_be_bytes());
        b
    }

    /// Parse the stored form; wrong length → XX001 `invalid catalog version value`.
    pub fn decode(b: &[u8]) -> Result<CatalogVersion> {
        if b.len() != 16 {
            return Err(PgError::corruption("invalid catalog version value"));
        }
        let mut c = [0u8; 8];
        let mut s = [0u8; 8];
        c.copy_from_slice(&b[..8]);
        s.copy_from_slice(&b[8..]);
        Ok(CatalogVersion { counter: u64::from_be_bytes(c), stamp: u64::from_be_bytes(s), ..CatalogVersion::ZERO })
    }
}

/// Read the catalog version (absent → `CatalogVersion::ZERO`). Cheap: one point read. The engine
/// calls this at every statement start to decide whether its cached snapshot is stale.
pub fn read_version(kv: &dyn KvRead) -> Result<CatalogVersion> {
    let (local, over) = read_version_at(kv, &keys::version_key())?;
    let (shared, shared_over) = read_version_at(kv, &keys::shared_version_key())?;
    Ok(CatalogVersion { shared_counter: shared.counter, shared_stamp: shared.stamp, over, shared_over, ..local })
}

/// The version under `key`, and the committed stamp below it if it is not committed itself.
fn read_version_at(kv: &dyn KvRead, key: &[u8]) -> Result<(CatalogVersion, u64)> {
    let decode = |b: Option<Vec<u8>>| b.map_or(Ok(CatalogVersion::ZERO), |b| CatalogVersion::decode(&b));
    let seen = decode(kv.get(key)?)?;
    // Every statement reads this: a second descent of the tree only where the two can differ.
    let committed = if kv.has_uncommitted(key) { decode(kv.committed_get(key)?)? } else { seen };
    Ok((seen, if committed == seen { 0 } else { committed.stamp }))
}

/// Write `counter + 1` with the given stamp and return the new version.
pub fn bump_version(kv: &mut dyn KvWrite, stamp: u64) -> Result<CatalogVersion> {
    let cur = read_version(kv)?;
    let next = CatalogVersion { counter: cur.counter.wrapping_add(1), stamp, ..cur };
    kv.put(&keys::version_key(), &next.encode())?;
    read_version(kv)
}

/// Record that a shared catalog row changed; sessions of every database reload.
pub fn bump_shared_version(kv: &mut dyn KvWrite, stamp: u64) -> Result<()> {
    let (cur, _) = read_version_at(kv, &keys::shared_version_key())?;
    let next = CatalogVersion { counter: cur.counter.wrapping_add(1), stamp, ..CatalogVersion::ZERO };
    kv.put(&keys::shared_version_key(), &next.encode())?;
    Ok(())
}

/// True once `bootstrap` has run on this branch state.
pub fn is_bootstrapped(kv: &dyn KvRead) -> Result<bool> {
    Ok(kv.get(&keys::bootstrap_key())?.is_some())
}

/// A source of fresh OIDs for DDL (see module docs). Must never return an OID twice for the
/// same branch and must return OIDs >= `FIRST_NORMAL_OID`.
// CONTRACT
pub trait OidSource {
    /// Keep the shared objects (tablespaces) as they are until the statement's transaction ends, before a local
    /// object refers to one. A store that only one writer uses has nothing to do.
    fn lock_shared(&mut self) -> Result<()> {
        Ok(())
    }
    fn next_oid(&mut self) -> Result<Oid>;
    /// A new attribute version above `above` (PG `GetNextAttributeVersion`). A store kept in memory has no
    /// values from before.
    fn next_attribute_version(&mut self, above: u64) -> Result<u64> {
        Ok(above + 1)
    }
}

/// What `CatalogTxn::begin` needs: catalog writes plus OID allocation in one object (module docs).
// CONTRACT
pub trait CatalogStore: KvWrite + OidSource {}

impl<T: KvWrite + OidSource + ?Sized> CatalogStore for T {}

/// `MemKv` is a complete `CatalogStore` through the `cat:next_oid` counter (module docs).
impl OidSource for pgarbor_common::MemKv {
    fn next_oid(&mut self) -> Result<Oid> {
        allocate_oid(self, &|_| false)
    }
}

/// Combine a key/value writer with an OID source into a [`CatalogStore`].
// CONTRACT
pub struct WithOids<'a> {
    pub kv: &'a mut dyn KvWrite,
    pub oids: &'a mut dyn OidSource,
}

impl pgarbor_common::KvRead for WithOids<'_> {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.kv.get(key)
    }
    fn scan<'b>(
        &'b self,
        lower: std::ops::Bound<&[u8]>,
        upper: std::ops::Bound<&[u8]>,
    ) -> Result<pgarbor_common::KvIter<'b>> {
        self.kv.scan(lower, upper)
    }
}

impl KvWrite for WithOids<'_> {
    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.kv.put(key, value)
    }
    fn delete(&mut self, key: &[u8]) -> Result<bool> {
        self.kv.delete(key)
    }
}

impl OidSource for WithOids<'_> {
    fn lock_shared(&mut self) -> Result<()> {
        self.oids.lock_shared()
    }
    fn next_oid(&mut self) -> Result<Oid> {
        self.oids.next_oid()
    }
    fn next_attribute_version(&mut self, above: u64) -> Result<u64> {
        self.oids.next_attribute_version(above)
    }
}

/// In-memory counter source.
#[derive(Clone, Debug)]
pub struct MemoryOids {
    next: Oid,
}

impl MemoryOids {
    /// Start at an explicit OID (clamped up to `FIRST_NORMAL_OID`).
    pub fn starting_at(next: Oid) -> MemoryOids {
        MemoryOids { next: next.max(FIRST_NORMAL_OID) }
    }
    /// Seed from the catalog visible through `kv` (see [`oid_seed`]).
    pub fn seeded(kv: &dyn KvRead) -> Result<MemoryOids> {
        Ok(MemoryOids::starting_at(oid_seed(kv)?))
    }
    /// The next OID that will be handed out.
    pub fn peek(&self) -> Oid {
        self.next
    }
}

impl OidSource for MemoryOids {
    fn next_oid(&mut self) -> Result<Oid> {
        if self.next == Oid::MAX {
            return Err(PgError::new(pgarbor_common::SqlState::PROGRAM_LIMIT_EXCEEDED, "out of OIDs"));
        }
        let o = self.next;
        self.next += 1;
        Ok(o)
    }
}

/// A pre-reserved half-open range `[next, end)`.
#[derive(Clone, Debug)]
pub struct RangeOids {
    pub next: Oid,
    pub end: Oid,
}

impl OidSource for RangeOids {
    fn next_oid(&mut self) -> Result<Oid> {
        if self.next >= self.end {
            return Err(PgError::internal("reserved OID range exhausted"));
        }
        let o = self.next;
        self.next += 1;
        Ok(o)
    }
}

/// The smallest OID above every OID used in the catalog visible through `kv` (module docs).
pub fn oid_seed(kv: &dyn KvRead) -> Result<Oid> {
    let data = codec::load_data(kv)?;
    let mut hi = data.max_oid().max(FIRST_NORMAL_OID - 1);
    if let Some(b) = kv.get(&keys::next_oid_key())? {
        if b.len() == 4 {
            hi = hi.max(u32::from_be_bytes([b[0], b[1], b[2], b[3]]).saturating_sub(1));
        }
    }
    Ok(hi.saturating_add(1))
}

/// KV-counter allocation (module docs; the body behind `impl OidSource for MemKv`). `in_use` reports OIDs already taken in the working catalog.
// CONTRACT
pub fn allocate_oid(kv: &mut dyn KvWrite, in_use: &dyn Fn(Oid) -> bool) -> Result<Oid> {
    let key = keys::next_oid_key();
    let start = match kv.get(&key)? {
        Some(b) if b.len() == 4 => u32::from_be_bytes([b[0], b[1], b[2], b[3]]),
        Some(_) => return Err(PgError::corruption("invalid next OID counter value")),
        None => oid_seed(&*kv)?,
    };
    // OID 0 and the reserved range below FIRST_NORMAL_OID are never handed out.
    let mut cur = start.max(FIRST_NORMAL_OID);
    // Every OID in [FIRST_NORMAL_OID, u32::MAX] is tried at most once per call.
    let candidates: u64 = u64::from(Oid::MAX - FIRST_NORMAL_OID) + 1;
    let mut tried: u64 = 0;
    loop {
        let cand = cur;
        cur = if cand == Oid::MAX { FIRST_NORMAL_OID } else { cand + 1 };
        if !in_use(cand) {
            kv.put(&key, &cur.to_be_bytes())?;
            return Ok(cand);
        }
        tried += 1;
        if tried >= candidates {
            return Err(PgError::new(pgarbor_common::SqlState::PROGRAM_LIMIT_EXCEEDED, "out of OIDs"));
        }
    }
}

/// Initialize an empty branch catalog (see module docs). Returns false if already bootstrapped.
// CONTRACT
pub fn bootstrap(kv: &mut dyn KvWrite) -> Result<bool> {
    use crate::model::common::acl_mode::{CREATE, USAGE};
    use crate::model::common::AclItem;

    if kv.get(&keys::bootstrap_key())?.is_some() {
        return Ok(false);
    }

    // public schema: owner pg_database_owner (6171); acl {pg_database_owner=UC/pg_database_owner,=U/pg_database_owner}.
    codec::put_object(
        kv,
        &CatalogObject::Namespace(Namespace {
            oid: 2200,
            name: "public".to_string(),
            owner: 6171,
            acl: Some(vec![
                AclItem { grantee: 6171, grantor: 6171, privileges: USAGE | CREATE, grant_options: 0 },
                AclItem { grantee: 0, grantor: 6171, privileges: USAGE, grant_options: 0 },
            ]),
        }),
    )?;

    // Bootstrap superuser: every attribute set, unlimited connections, no password.
    codec::put_object(
        kv,
        &CatalogObject::Role(Role {
            oid: 10,
            name: "postgres".to_string(),
            superuser: true,
            inherit: true,
            create_role: true,
            create_db: true,
            can_login: true,
            replication: true,
            bypass_rls: true,
            conn_limit: -1,
            password: None,
            valid_until: None,
            config: Vec::new(),
            superuser_config: Vec::new(),
        }),
    )?;

    // Database postgres (OID 5), taken from the generated builtin row.
    let db = crate::builtin::DATABASES
        .iter()
        .find(|d| d.oid == 5)
        .ok_or_else(|| PgError::internal("builtin database postgres (oid 5) is missing"))?;
    codec::put_object(
        kv,
        &CatalogObject::Database(Database {
            oid: db.oid,
            name: db.name.to_string(),
            owner: db.owner,
            encoding: db.encoding,
            locale_provider: db.locale_provider,
            is_template: db.is_template,
            allow_conn: db.allow_conn,
            conn_limit: db.conn_limit,
            collate: db.collate.to_string(),
            ctype: db.ctype.to_string(),
            locale: db.locale.map(str::to_string),
            acl: None,
            config: Vec::new(),
            superuser_config: Vec::new(),
            icu_rules: db.icu_rules.map(str::to_string),
            coll_version: db.coll_version.map(str::to_string),
            frozen_xid: 0,
            catalog_frozen_xid: 0,
            tablespace: db.tablespace,
        }),
    )?;

    // Descriptions PG ships: pg_description for the schema, pg_shdescription for the database.
    codec::put_description(
        kv,
        &DescriptionKey { objoid: 2200, classoid: 2615, objsubid: 0 },
        "standard public schema",
    )?;
    codec::put_description(
        kv,
        &DescriptionKey { objoid: 5, classoid: 1262, objsubid: 0 },
        "default administrative connection database",
    )?;

    kv.put(&keys::next_oid_key(), &FIRST_NORMAL_OID.to_be_bytes())?;
    kv.put(&keys::version_key(), &CatalogVersion { counter: 1, ..CatalogVersion::ZERO }.encode())?;
    kv.put(&keys::bootstrap_key(), &1u32.to_be_bytes())?;
    Ok(true)
}

#[cfg(test)]
mod oid_tests {
    use super::*;
    use pgarbor_common::MemKv;

    #[test]
    fn memory_and_range_sources() {
        let mut m = MemoryOids::starting_at(5);
        assert_eq!(m.next_oid().unwrap(), FIRST_NORMAL_OID);
        assert_eq!(m.next_oid().unwrap(), FIRST_NORMAL_OID + 1);
        let mut r = RangeOids { next: 20000, end: 20002 };
        assert_eq!(r.next_oid().unwrap(), 20000);
        assert_eq!(r.next_oid().unwrap(), 20001);
        assert!(r.next_oid().is_err());
    }

    #[test]
    fn seed_of_empty_catalog() {
        let kv = MemKv::default();
        assert_eq!(oid_seed(&kv).unwrap(), FIRST_NORMAL_OID);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::common::acl_mode::{CREATE, USAGE};
    use crate::model::common::AclItem;
    use crate::snapshot::CatalogSnapshot;
    use pgarbor_common::MemKv;

    #[test]
    fn shared_change_moves_the_version_every_database_reads() {
        let mut kv = pgarbor_common::MemKv::default();
        let before = read_version(&kv).unwrap();
        bump_shared_version(&mut kv, 7).unwrap();
        let after = read_version(&kv).unwrap();
        assert_ne!(before, after);
        assert_eq!((after.counter, after.shared_counter, after.shared_stamp), (before.counter, 1, 7));
    }

    #[test]
    fn bootstrap_writes_once() {
        let mut kv = MemKv::default();
        assert!(!is_bootstrapped(&kv).unwrap());
        assert!(bootstrap(&mut kv).unwrap());
        assert!(is_bootstrapped(&kv).unwrap());
        let before = kv.map.clone();
        assert!(!bootstrap(&mut kv).unwrap());
        assert_eq!(kv.map, before);
    }

    #[test]
    fn bootstrap_snapshot_contents() {
        let mut kv = MemKv::default();
        bootstrap(&mut kv).unwrap();
        let snap = CatalogSnapshot::load(&kv).unwrap();

        let ns = snap.namespace(2200).expect("public schema");
        assert_eq!(ns.name, "public");
        assert_eq!(ns.owner, 6171);
        let acl = ns.acl.as_ref().expect("public acl");
        assert_eq!(
            acl,
            &vec![
                AclItem { grantee: 6171, grantor: 6171, privileges: USAGE | CREATE, grant_options: 0 },
                AclItem { grantee: 0, grantor: 6171, privileges: USAGE, grant_options: 0 },
            ]
        );

        let role = snap.role(10).expect("postgres role");
        assert_eq!(role.name, "postgres");
        assert!(role.superuser && role.inherit && role.create_role && role.create_db);
        assert!(role.can_login && role.replication && role.bypass_rls);
        assert_eq!(role.conn_limit, -1);
        assert!(role.password.is_none());

        let db = snap.database(5).expect("postgres database");
        assert_eq!(db.name, "postgres");
        assert_eq!(db.owner, 10);
        assert_eq!(db.encoding, 6);
        assert_eq!(db.locale_provider, b'b');
        assert!(!db.is_template && db.allow_conn);
        assert_eq!(db.conn_limit, -1);
        assert_eq!(db.collate, "C.UTF-8");
        assert_eq!(db.ctype, "C.UTF-8");
        assert_eq!(db.locale.as_deref(), Some("C.UTF-8"));
        assert!(db.acl.is_none());

        assert_eq!(
            snap.description(&DescriptionKey { objoid: 2200, classoid: 2615, objsubid: 0 }),
            Some("standard public schema")
        );
        assert_eq!(
            snap.description(&DescriptionKey { objoid: 5, classoid: 1262, objsubid: 0 }),
            Some("default administrative connection database")
        );
        assert_eq!(snap.version(), CatalogVersion { counter: 1, ..CatalogVersion::ZERO });
        assert_eq!(read_version(&kv).unwrap(), CatalogVersion { counter: 1, ..CatalogVersion::ZERO });
    }

    #[test]
    fn allocate_on_empty_and_skip_in_use() {
        let mut kv = MemKv::default();
        assert_eq!(allocate_oid(&mut kv, &|_| false).unwrap(), 16384);
        assert_eq!(allocate_oid(&mut kv, &|_| false).unwrap(), 16385);
        assert_eq!(allocate_oid(&mut kv, &|o| o == 16386 || o == 16387).unwrap(), 16388);
        assert_eq!(kv.next_oid().unwrap(), 16389);
    }

    #[test]
    fn allocate_wraps_at_max() {
        let mut kv = MemKv::default();
        kv.put(&keys::next_oid_key(), &u32::MAX.to_be_bytes()).unwrap();
        assert_eq!(allocate_oid(&mut kv, &|_| false).unwrap(), u32::MAX);
        assert_eq!(allocate_oid(&mut kv, &|_| false).unwrap(), 16384);
    }

    #[test]
    fn allocate_never_returns_reserved_oids() {
        let mut kv = MemKv::default();
        kv.put(&keys::next_oid_key(), &0u32.to_be_bytes()).unwrap();
        assert_eq!(allocate_oid(&mut kv, &|_| false).unwrap(), FIRST_NORMAL_OID);
    }

    #[test]
    fn version_roundtrip() {
        let v = CatalogVersion { counter: 7, stamp: 0xdead_beef, ..CatalogVersion::ZERO };
        assert_eq!(CatalogVersion::decode(&v.encode()).unwrap(), v);
        assert!(CatalogVersion::decode(&[0u8; 15]).is_err());
    }
}
