//! Large objects (`pg_largeobject_metadata` + `pg_largeobject`), stored in their own key space so
//! that `lo_*` writes need neither the DDL lock nor a new catalog snapshot.
//!
//! Layout under `SpaceId::LARGE_OBJECTS`:
//! - `[space][oid u32 BE][0]` → owner `u32 BE`, size `u64 BE`
//! - `[space][oid u32 BE][1][page u64 BE]` → up to [`PAGE_SIZE`] bytes
//!
//! Pages are sparse: a missing page, or the tail of a short one, reads as zeros. `size` is the end of
//! the last page, as PostgreSQL derives it.

use std::ops::Bound;

use pgarbor_common::{KvRead, KvWrite, Oid, PgError, Result, SpaceId, SqlState};

use crate::ddl::schema::check_can_set_role;
use crate::acl::RoleGraph;
use crate::model::common::DescriptionKey;
use crate::txn::CatalogTxn;

/// `pg_largeobject`: the class OID comments on large objects are filed under.
pub const CLASS_ID: Oid = 2613;
/// `LOBLKSIZE`.
pub const PAGE_SIZE: u64 = 2048;
/// `MAX_LARGE_OBJECT_SIZE`.
pub const MAX_SIZE: u64 = i32::MAX as u64 * PAGE_SIZE;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Meta {
    pub owner: Oid,
    pub size: u64,
}

fn space_key(tail: &[u8]) -> Vec<u8> {
    let mut key = SpaceId::LARGE_OBJECTS.prefix().to_vec();
    key.extend_from_slice(tail);
    key
}

/// Key of the metadata entry of `oid`.
pub fn meta_key(oid: Oid) -> Vec<u8> {
    let mut key = space_key(&oid.to_be_bytes());
    key.push(0);
    key
}

pub fn page_key(oid: Oid, page: u64) -> Vec<u8> {
    let mut key = space_key(&oid.to_be_bytes());
    key.push(1);
    key.extend_from_slice(&page.to_be_bytes());
    key
}

fn corrupt() -> PgError {
    PgError::corruption("malformed large object entry")
}

pub fn decode_meta(value: &[u8]) -> Result<Meta> {
    let owner = value.get(..4).and_then(|b| b.try_into().ok()).ok_or_else(corrupt)?;
    let size = value.get(4..).and_then(|b| b.try_into().ok()).ok_or_else(corrupt)?;
    Ok(Meta { owner: u32::from_be_bytes(owner), size: u64::from_be_bytes(size) })
}

pub fn get(kv: &dyn KvRead, oid: Oid) -> Result<Option<Meta>> {
    kv.get(&meta_key(oid))?.map(|v| decode_meta(&v)).transpose()
}

pub fn put(kv: &mut dyn KvWrite, oid: Oid, meta: Meta) -> Result<()> {
    let mut value = meta.owner.to_be_bytes().to_vec();
    value.extend_from_slice(&meta.size.to_be_bytes());
    kv.put(&meta_key(oid), &value)
}

/// Keys of the pages of `oid` from page number `first` on.
pub fn page_keys(kv: &dyn KvRead, oid: Oid, first: u64) -> Result<Vec<Vec<u8>>> {
    let (lower, upper) = (page_key(oid, first), page_key(oid, u64::MAX));
    kv.scan(Bound::Included(&lower), Bound::Excluded(&upper))?.map(|e| e.map(|(k, _)| k)).collect()
}

/// The stored pages of `oid` numbered `first..=last`, in order.
pub fn pages(kv: &dyn KvRead, oid: Oid, first: u64, last: u64) -> Result<Vec<(u64, Vec<u8>)>> {
    let (lower, upper) = (page_key(oid, first), page_key(oid, last));
    kv.scan(Bound::Included(&lower), Bound::Included(&upper))?
        .map(|entry| {
            let (key, value) = entry?;
            let page = key.get(key.len().saturating_sub(8)..).and_then(|b| b.try_into().ok()).ok_or_else(corrupt)?;
            Ok((u64::from_be_bytes(page), value))
        })
        .collect()
}

/// Every large object, in OID order.
pub fn list(kv: &dyn KvRead) -> Result<Vec<(Oid, Meta)>> {
    let mut out = Vec::new();
    let mut next: Option<Oid> = Some(0);
    // Skip from one object's metadata to the next so that data pages are never read.
    while let Some(from) = next {
        let lower = meta_key(from);
        let upper = SpaceId(SpaceId::LARGE_OBJECTS.0 + 1).prefix();
        let Some(entry) = kv.scan(Bound::Included(&lower), Bound::Excluded(&upper))?.next() else { break };
        let (key, value) = entry?;
        let oid = key.get(4..8).and_then(|b| b.try_into().ok()).map(u32::from_be_bytes).ok_or_else(corrupt)?;
        if key.len() == 9 {
            out.push((oid, decode_meta(&value)?));
        }
        next = oid.checked_add(1);
    }
    Ok(out)
}

/// 42704 `large object N does not exist`.
pub fn does_not_exist(oid: Oid) -> PgError {
    PgError::new(SqlState::UNDEFINED_OBJECT, format!("large object {oid} does not exist"))
}

impl CatalogTxn<'_> {
    fn require_large_object(&self, oid: Oid) -> Result<Meta> {
        get(&*self.store, oid)?.ok_or_else(|| does_not_exist(oid))
    }

    fn require_large_object_owner(&mut self, oid: Oid, owner: Oid) -> Result<()> {
        let database = self.session_database()?;
        let graph = RoleGraph::build(&self.snapshot()?, database)?;
        let user = self.current_user();
        if graph.is_superuser(user) || graph.has_privs_of_role(user, owner)? {
            return Ok(());
        }
        Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("must be owner of large object {oid}")))
    }

    pub(crate) fn large_objects_owned_by(&self, roles: &[Oid]) -> Result<Vec<Oid>> {
        Ok(list(&*self.store)?.into_iter().filter(|(_, m)| roles.contains(&m.owner)).map(|(oid, _)| oid).collect())
    }

    pub(crate) fn set_large_object_owner(&mut self, oid: Oid, owner: Oid) -> Result<()> {
        let meta = self.require_large_object(oid)?;
        put(&mut *self.store, oid, Meta { owner, ..meta })
    }

    /// Delete a large object, its data and its comment. The caller has checked the privilege.
    pub fn unlink_large_object(&mut self, oid: Oid) -> Result<()> {
        for key in page_keys(&*self.store, oid, 0)? {
            self.store.delete(&key)?;
        }
        self.store.delete(&meta_key(oid))?;
        self.set_description(DescriptionKey { objoid: oid, classoid: CLASS_ID, objsubid: 0 }, None)
    }

    /// `ALTER LARGE OBJECT oid OWNER TO new_owner`.
    pub fn alter_large_object_owner(&mut self, oid: Oid, new_owner: Oid) -> Result<()> {
        let meta = self.require_large_object(oid)?;
        if meta.owner == new_owner {
            return Ok(());
        }
        self.require_large_object_owner(oid, meta.owner)?;
        let database = self.session_database()?;
        let snap = self.snapshot()?;
        let graph = RoleGraph::build(&snap, database)?;
        check_can_set_role(&snap, &graph, self.current_user(), new_owner)?;
        self.set_large_object_owner(oid, new_owner)
    }

    /// `COMMENT ON LARGE OBJECT oid`.
    pub fn comment_on_large_object(&mut self, oid: Oid, text: Option<&str>) -> Result<()> {
        let meta = self.require_large_object(oid)?;
        self.require_large_object_owner(oid, meta.owner)?;
        self.set_description(DescriptionKey { objoid: oid, classoid: CLASS_ID, objsubid: 0 }, text)
    }
}
