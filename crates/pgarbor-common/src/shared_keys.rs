//! Which keys belong to the cluster-wide ("shared") catalogs: roles, memberships, databases, tablespaces,
//! configuration parameter privileges, their comments and `cat:shared_version`. They live in one tree per branch, not one per database.

use crate::{Oid, SpaceId};

/// Space-3 key holding the version of the shared catalogs.
pub const SHARED_VERSION_NAME: &[u8] = b"cat:shared_version";

/// Catalogs PostgreSQL marks `relisshared` (their comments are shared too): pg_tablespace,
/// pg_authid, pg_auth_members, pg_database, pg_replication_origin, pg_subscription,
/// pg_parameter_acl. Sorted.
pub const SHARED_CLASSES: [Oid; 7] = [1213, 1260, 1261, 1262, 6000, 6100, 6243];

/// Kind bytes (space 1) of the shared object rows: tablespace, role, database, membership,
/// parameter privileges, subscription. Sorted.
pub const SHARED_KINDS: [u8; 7] = [b'o', b'T', b'a', b'd', b'm', b'p', b'u'];
pub const DESCRIPTION_KIND: u8 = b'D';
pub const SECLABEL_KIND: u8 = b'L';

pub fn shared_version_key() -> Vec<u8> {
    let mut k = SpaceId::BRANCH_META.prefix().to_vec();
    k.extend_from_slice(SHARED_VERSION_NAME);
    k
}

/// True when `key` belongs to the shared tree.
pub fn is_shared_key(key: &[u8]) -> bool {
    if let Some(rest) = key.strip_prefix(&SpaceId::CATALOG.prefix()) {
        return match rest.split_first() {
            Some((&DESCRIPTION_KIND | &SECLABEL_KIND, d)) => d
                .get(..4)
                .and_then(|b| b.try_into().ok())
                .is_some_and(|b| SHARED_CLASSES.contains(&u32::from_be_bytes(b))),
            Some((kind, _)) => SHARED_KINDS.contains(kind),
            None => false,
        };
    }
    key.strip_prefix(&SpaceId::BRANCH_META.prefix()) == Some(SHARED_VERSION_NAME)
}
