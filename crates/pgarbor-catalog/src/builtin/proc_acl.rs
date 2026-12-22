//! ACLs (`pg_proc.proacl`) of the builtin routines that PostgreSQL 18 does not leave at the default
//! (EXECUTE for PUBLIC). The initdb-time REVOKEs and GRANTs of the predefined roles make these
//! grantees the only ones with EXECUTE: the bootstrap superuser, plus `pg_monitor` or
//! `pg_read_all_stats` where PG grants it. Every other builtin routine has a NULL ACL.
//! Oracle: `select oid, proacl from pg_proc where proacl is not null` (PostgreSQL 18.6).

use pgarbor_common::Oid;

use super::BOOTSTRAP_SUPERUSER;
use crate::model::{acl_mode, Acl, AclItem};

const PG_MONITOR: Oid = 3373;
const PG_READ_ALL_STATS: Oid = 3375;

const SUPERUSER_ONLY: &[Oid] = &[BOOTSTRAP_SUPERUSER];
const WITH_MONITOR: &[Oid] = &[BOOTSTRAP_SUPERUSER, PG_MONITOR];
const WITH_READ_ALL_STATS: &[Oid] = &[BOOTSTRAP_SUPERUSER, PG_READ_ALL_STATS];

/// Builtin routine OID and the roles the bootstrap superuser granted EXECUTE to.
const BUILTIN_PROC_ACL: &[(Oid, &[Oid])] = &[
    (764, SUPERUSER_ONLY),
    (765, SUPERUSER_ONLY),
    (767, SUPERUSER_ONLY),
    (2172, SUPERUSER_ONLY),
    (2274, SUPERUSER_ONLY),
    (2282, WITH_READ_ALL_STATS),
    (2307, SUPERUSER_ONLY),
    (2621, SUPERUSER_ONLY),
    (2622, SUPERUSER_ONLY),
    (2623, SUPERUSER_ONLY),
    (2624, SUPERUSER_ONLY),
    (2625, SUPERUSER_ONLY),
    (2739, SUPERUSER_ONLY),
    (2848, SUPERUSER_ONLY),
    (3071, SUPERUSER_ONLY),
    (3072, SUPERUSER_ONLY),
    (3098, SUPERUSER_ONLY),
    (3293, SUPERUSER_ONLY),
    (3295, SUPERUSER_ONLY),
    (3297, SUPERUSER_ONLY),
    (3307, SUPERUSER_ONLY),
    (3329, SUPERUSER_ONLY),
    (3353, WITH_MONITOR),
    (3354, WITH_MONITOR),
    (3400, SUPERUSER_ONLY),
    (3401, SUPERUSER_ONLY),
    (3436, SUPERUSER_ONLY),
    (3775, SUPERUSER_ONLY),
    (3776, SUPERUSER_ONLY),
    (3777, SUPERUSER_ONLY),
    (3800, WITH_MONITOR),
    (3801, WITH_MONITOR),
    (3826, SUPERUSER_ONLY),
    (3827, SUPERUSER_ONLY),
    (3828, SUPERUSER_ONLY),
    (4100, WITH_READ_ALL_STATS),
    (4543, SUPERUSER_ONLY),
    (5029, WITH_MONITOR),
    (5030, WITH_MONITOR),
    (5031, WITH_MONITOR),
    (5052, WITH_READ_ALL_STATS),
    (6003, SUPERUSER_ONLY),
    (6004, SUPERUSER_ONLY),
    (6005, SUPERUSER_ONLY),
    (6006, SUPERUSER_ONLY),
    (6007, SUPERUSER_ONLY),
    (6008, SUPERUSER_ONLY),
    (6009, SUPERUSER_ONLY),
    (6010, SUPERUSER_ONLY),
    (6011, SUPERUSER_ONLY),
    (6012, SUPERUSER_ONLY),
    (6013, SUPERUSER_ONLY),
    (6014, SUPERUSER_ONLY),
    (6170, SUPERUSER_ONLY),
    (6208, SUPERUSER_ONLY),
    (6209, SUPERUSER_ONLY),
    (6230, SUPERUSER_ONLY),
    (6232, SUPERUSER_ONLY),
    (6250, SUPERUSER_ONLY),
    (6270, WITH_MONITOR),
    (6271, WITH_MONITOR),
    (6272, WITH_MONITOR),
    (6305, SUPERUSER_ONLY),
    (6387, SUPERUSER_ONLY),
    (6399, WITH_READ_ALL_STATS),
    (6400, WITH_MONITOR),
];

/// The builtin routines whose `proacl` is not NULL.
pub fn builtin_proc_acl_oids() -> impl Iterator<Item = Oid> {
    BUILTIN_PROC_ACL.iter().map(|(oid, _)| *oid)
}

/// The non-default ACL of a builtin routine; `None` means NULL `proacl`.
pub fn builtin_proc_acl(oid: Oid) -> Option<Acl> {
    let (_, grantees) = BUILTIN_PROC_ACL.iter().find(|(o, _)| *o == oid)?;
    let item = |grantee: &Oid| AclItem {
        grantee: *grantee,
        grantor: BOOTSTRAP_SUPERUSER,
        privileges: acl_mode::EXECUTE,
        grant_options: 0,
    };
    Some(grantees.iter().map(item).collect())
}
