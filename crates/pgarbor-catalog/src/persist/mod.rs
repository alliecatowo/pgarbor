//! Catalog persistence over the KV traits (ARCHITECTURE §4, §9): key layout ([`keys`]), row
//! codec and whole-catalog load ([`codec`]), compact binary codec ([`pb1`]), and space-3 metadata:
//! OID allocator, catalog version, bootstrap ([`meta`]).
pub mod codec;
pub mod keys;
pub mod meta;
pub mod pb1;
pub mod stats;

pub use codec::{
    delete_description, delete_object, delete_seclabel, load_data, put_description, put_description_version, put_object,
    put_object_version, put_seclabel_version,
};
pub use meta::{
    allocate_oid, bootstrap, bump_shared_version, bump_version, is_bootstrapped, oid_seed, read_version, CatalogVersion, MemoryOids,
    OidSource, RangeOids, CatalogStore, WithOids,
};
