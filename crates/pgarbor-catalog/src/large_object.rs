//! Large objects (`pg_largeobject_metadata` + `pg_largeobject`), stored in their own key space so
//! that `lo_*` writes need neither the DDL lock nor a new catalog snapshot.
//!
//! Layout under `SpaceId::LARGE_OBJECTS`:
//! - `[space][oid u32 BE][0]` → owner `u32 BE`, size `u64 BE`
//! - `[space][oid u32 BE][1][page u64 BE]` → up to [`PAGE_SIZE`] bytes
//! - `[space][oid u32 BE][2]` → the ACL, 16 bytes an item; absent for the default privileges
//!
//! Pages are sparse: a missing page, or the tail of a short one, reads as zeros. `size` is the end of
//! the last page, as PostgreSQL derives it.

use crate::acl::{self, AclObject};
use crate::model::common::AclItem;
use crate::model::Acl;
use pgarbor_types::Datum;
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
        // Files written before `lo_unlink` removed the ACL can hold one without its object.
        if key == meta_key(oid) {
            out.push((oid, decode_meta(&value)?));
        }
        next = oid.checked_add(1);
    }
    Ok(out)
}

/// Key of the ACL entry of `oid`; absent while the object has the default privileges.
fn acl_key(oid: Oid) -> Vec<u8> {
    let mut key = space_key(&oid.to_be_bytes());
    key.push(2);
    key
}

pub fn get_acl(kv: &dyn KvRead, oid: Oid) -> Result<Option<Acl>> {
    let Some(value) = kv.get(&acl_key(oid))? else { return Ok(None) };
    if value.len() % 16 != 0 {
        return Err(corrupt());
    }
    let word = |b: &[u8]| b.try_into().map(u32::from_be_bytes).map_err(|_| corrupt());
    value
        .chunks_exact(16)
        .map(|c| {
            Ok(AclItem {
                grantee: word(&c[0..4])?,
                grantor: word(&c[4..8])?,
                privileges: word(&c[8..12])?,
                grant_options: word(&c[12..16])?,
            })
        })
        .collect::<Result<Vec<_>>>()
        .map(Some)
}

pub fn put_acl(kv: &mut dyn KvWrite, oid: Oid, acl: Option<&Acl>) -> Result<()> {
    let Some(acl) = acl else {
        kv.delete(&acl_key(oid))?;
        return Ok(());
    };
    let mut value = Vec::with_capacity(acl.len() * 16);
    for item in acl {
        for word in [item.grantee, item.grantor, item.privileges, item.grant_options] {
            value.extend_from_slice(&word.to_be_bytes());
        }
    }
    kv.put(&acl_key(oid), &value)
}

/// Remove every entry of `oid`: its pages, its ACL and its metadata.
pub fn delete(kv: &mut dyn KvWrite, oid: Oid) -> Result<()> {
    for key in page_keys(kv, oid, 0)? {
        kv.delete(&key)?;
    }
    if kv.get(&acl_key(oid))?.is_some() {
        kv.delete(&acl_key(oid))?;
    }
    kv.delete(&meta_key(oid))?;
    Ok(())
}

/// `pg_largeobject_metadata.lomacl`.
pub fn acl_datum(acl: Option<&Acl>) -> Datum {
    crate::vrel::rowbuild::d::acl_array(acl)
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
        if let Some(acl) = get_acl(&*self.store, oid)? {
            let acl = acl::aclnewowner(&acl, meta.owner, owner)?;
            put_acl(&mut *self.store, oid, Some(&acl))?;
        }
        put(&mut *self.store, oid, Meta { owner, ..meta })
    }

    /// Every large object whose ACL names one of `roles` as grantee or grantor, owned by someone else.
    pub(crate) fn large_objects_granting(&self, roles: &[Oid]) -> Result<Vec<Oid>> {
        let mut found = Vec::new();
        for (oid, meta) in list(&*self.store)? {
            if roles.contains(&meta.owner) {
                continue;
            }
            let acl = get_acl(&*self.store, oid)?.unwrap_or_default();
            if acl.iter().any(|a| roles.contains(&a.grantee) || roles.contains(&a.grantor)) {
                found.push(oid);
            }
        }
        Ok(found)
    }

    /// `DROP OWNED BY`: the grants to `roles` on other roles' large objects go away, and with them
    /// the grants made through a grant option they held (PG `RemoveRoleFromObjectACL` cascades).
    pub(crate) fn revoke_large_object_grants(&mut self, roles: &[Oid]) -> Result<()> {
        for oid in self.large_objects_granting(roles)? {
            let owner = self.require_large_object(oid)?.owner;
            let name = format!("large object {oid}");
            let snapshot = self.snapshot()?;
            let mut acl = get_acl(&*self.store, oid)?;
            let items: Vec<AclItem> = acl.iter().flatten().filter(|i| roles.contains(&i.grantee)).copied().collect();
            for item in items {
                // The cascade from an earlier entry may have taken this one (two dropped roles).
                if !acl.iter().flatten().any(|a| a.grantee == item.grantee && a.grantor == item.grantor) {
                    continue;
                }
                acl = acl::revoke_privileges(&acl::AclRequest {
                    snapshot: &snapshot,
                    kind: AclObject::LargeObject,
                    object_name: &name,
                    owner,
                    current: acl.as_ref(),
                    caller: item.grantor,
                    grantor: item.grantor,
                    privileges: item.privileges,
                    all: true,
                    grantees: std::slice::from_ref(&item.grantee),
                    grant_option: false,
                    cascade: true,
                })?
                .acl;
            }
            put_acl(&mut *self.store, oid, acl.as_ref())?;
        }
        Ok(())
    }

    /// Delete a large object, its data and its comment. The caller has checked the privilege.
    pub fn unlink_large_object(&mut self, oid: Oid) -> Result<()> {
        delete(&mut *self.store, oid)?;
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
