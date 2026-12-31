//! ACL algebra, GRANT/REVOKE execution, default ACL merging, RLS applicability, and owner transfer.
use super::*;
use pgarbor_common::Severity;

/// SQLSTATE 0LP01 `invalid_grant_operation`.
pub(super) const INVALID_GRANT_OPERATION: SqlState = SqlState(*b"0LP01");
/// SQLSTATE 01007 `privilege_not_granted`.
const WARNING_PRIVILEGE_NOT_GRANTED: SqlState = SqlState(*b"01007");
/// SQLSTATE 01006 `privilege_not_revoked`.
const WARNING_PRIVILEGE_NOT_REVOKED: SqlState = SqlState(*b"01006");

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ModeChg {
    Add,
    Del,
}

/// PG `aclupdate`: apply `m` (rights = `privileges`, grant options = `grant_options`) to a copy of
/// `acl`. A new item is appended at the end; items left with no rights are removed.
pub(super) fn aclupdate(graph: &RoleGraph, acl: &Acl, m: &AclItem, chg: ModeChg, owner: Oid, cascade: bool) -> Result<Acl> {
    if chg != ModeChg::Del && m.grant_options != 0 {
        check_circularity(graph, acl, m, owner)?;
    }
    let mut new_acl: Acl = acl.clone();
    let idx = match new_acl.iter().position(|a| a.grantee == m.grantee && a.grantor == m.grantor) {
        Some(i) => i,
        None => {
            new_acl.push(AclItem { grantee: m.grantee, grantor: m.grantor, privileges: 0, grant_options: 0 });
            new_acl.len() - 1
        }
    };
    let old_go = new_acl[idx].grant_options;
    {
        let it = &mut new_acl[idx];
        match chg {
            ModeChg::Add => {
                it.privileges |= m.privileges;
                it.grant_options |= m.grant_options;
            }
            ModeChg::Del => {
                it.privileges &= !m.privileges;
                it.grant_options &= !m.grant_options;
            }
        }
    }
    let new_go = new_acl[idx].grant_options;
    if new_acl[idx].privileges == 0 && new_go == 0 {
        new_acl.remove(idx);
    }
    // Remove abandoned privileges (cascading revoke).
    if old_go & !new_go != 0 {
        return recursive_revoke(graph, new_acl, m.grantee, old_go & !new_go, owner, cascade);
    }
    Ok(new_acl)
}

/// PG `recursive_revoke`: remove what `grantee` granted onward using the lost grant options.
fn recursive_revoke(
    graph: &RoleGraph,
    mut acl: Acl,
    grantee: Oid,
    mut revoke_privs: u32,
    owner: Oid,
    cascade: bool,
) -> Result<Acl> {
    // The owner can never truly lose grant options.
    if grantee == owner {
        return Ok(acl);
    }
    // The grantee might still have some grant options via another grantor.
    let still_has = privilege_mask(graph, grantee, owner, &acl, revoke_privs, true)?;
    revoke_privs &= !still_has;
    if revoke_privs == 0 {
        return Ok(acl);
    }
    loop {
        let found = acl.iter().find(|a| a.grantor == grantee && a.privileges & revoke_privs != 0).copied();
        let Some(item) = found else { return Ok(acl) };
        if !cascade {
            return Err(PgError::new(SqlState::DEPENDENT_OBJECTS_STILL_EXIST, "dependent privileges exist")
                .with_hint("Use CASCADE to revoke them too."));
        }
        let m = AclItem { grantee: item.grantee, grantor: grantee, privileges: revoke_privs, grant_options: revoke_privs };
        acl = aclupdate(graph, &acl, &m, ModeChg::Del, owner, cascade)?;
    }
}

/// PG `check_circularity`: refuse grant options granted back to the grantor's own source.
fn check_circularity(graph: &RoleGraph, acl: &Acl, m: &AclItem, owner: Oid) -> Result<()> {
    // The owner always has grant options.
    if m.grantor == owner {
        return Ok(());
    }
    let mut work: Acl = acl.clone();
    // Zap all grant options of the target grantee, plus what depends on them.
    loop {
        let found = work.iter().find(|a| a.grantee == m.grantee && a.grant_options != 0).copied();
        let Some(item) = found else { break };
        work = aclupdate(graph, &work, &item, ModeChg::Del, owner, true)?;
    }
    let own = privilege_mask(graph, m.grantor, owner, &work, m.grant_options, true)?;
    if m.grant_options & !own != 0 {
        return Err(PgError::new(
            INVALID_GRANT_OPERATION,
            "grant options cannot be granted back to your own grantor",
        ));
    }
    Ok(())
}

/// Grant options `role` holds directly (no membership), as PG `aclmask_direct` for grant options.
fn goptions_direct(acl: &Acl, role: Oid, owner: Oid, mask: u32) -> u32 {
    if role == owner {
        return mask;
    }
    let mut r = 0u32;
    for it in acl {
        if it.grantee == role || it.grantee == 0 {
            r |= it.grant_options & mask;
        }
    }
    r
}

/// PG `select_best_grantor`: returns (grantor, grant options available for `privileges`).
pub(super) fn select_best_grantor(graph: &RoleGraph, role: Oid, privileges: u32, acl: &Acl, owner: Oid) -> (Oid, u32) {
    if role == owner || graph.is_superuser(role) {
        return (owner, privileges);
    }
    let mut grantor = role;
    let mut options = 0u32;
    let mut nrights = 0u32;
    for other in graph.closure(role, Recurse::Privs) {
        let p = goptions_direct(acl, other, owner, privileges);
        if p == privileges {
            return (other, p);
        }
        if p != 0 {
            let n = p.count_ones();
            if n > nrights {
                grantor = other;
                options = p;
                nrights = n;
            }
        }
    }
    (grantor, options)
}

/// PG `aclequal`: same items regardless of order.
pub(super) fn acl_equal(a: &Acl, b: &Acl) -> bool {
    a.len() == b.len() && a.iter().all(|x| b.contains(x)) && b.iter().all(|x| a.contains(x))
}

fn warning(state: SqlState, msg: String) -> PgError {
    PgError::new(state, msg).with_severity(Severity::Warning)
}

/// Shared ExecGrant core (`select_best_grantor` + `restrict_and_check_grant` +
/// `merge_acl_with_grant`) for one object.
/// GRANT or REVOKE on one column of `relation`, whose table-level ACL is `table_acl`: table-level
/// grant options count for the column too (PG `ExecGrant_Attribute` merges the two ACLs), and the
/// messages name the column of the relation.
pub(crate) fn column_privileges(
    req: &AclRequest,
    is_grant: bool,
    relation: &str,
    table_acl: &Acl,
) -> Result<AclChange> {
    exec_grant(req, is_grant, Some((relation, table_acl)))
}

fn exec_grant(req: &AclRequest, is_grant: bool, column_of: Option<(&str, &Acl)>) -> Result<AclChange> {
    if req.grantor != req.caller {
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "grantor must be current user"));
    }
    let graph = RoleGraph::build(req.snapshot, DEFAULT_DATABASE_OID)?;
    let old_acl = effective_acl(req.kind, req.owner, req.current)?;

    let mut held = old_acl.clone();
    if let Some((_, table_acl)) = column_of {
        held.extend(table_acl.iter().copied());
    }
    let (grantor, avail_goptions) = select_best_grantor(&graph, req.caller, req.privileges, &held, req.owner);

    // With no grant options, having any privilege at all on the object gets you by.
    if avail_goptions == 0 {
        let whole = req.kind.all_privileges();
        let any = privilege_mask_of(req.kind, &graph, grantor, req.owner, &held, whole, false)?
            | privilege_mask_of(req.kind, &graph, grantor, req.owner, &held, whole, true)?;
        if any == 0 {
            return Err(match column_of {
                Some((relation, _)) => PgError::new(
                    SqlState::INSUFFICIENT_PRIVILEGE,
                    format!("permission denied for column \"{}\" of relation \"{relation}\"", req.object_name),
                ),
                None => crate::errors::permission_denied_for(req.kind.word(), req.object_name),
            });
        }
    }

    let this_privileges = req.privileges & avail_goptions;
    let all_privs = match column_of {
        Some(_) => req.privileges == req.kind.all_privileges(),
        None => req.all,
    };
    let mut warnings = Vec::new();
    let name = match column_of {
        Some((relation, _)) => format!("column \"{}\" of relation \"{relation}\"", req.object_name),
        None => format!("\"{}\"", req.object_name),
    };
    if is_grant {
        if this_privileges == 0 {
            warnings.push(warning(WARNING_PRIVILEGE_NOT_GRANTED, format!("no privileges were granted for {name}")));
        } else if !all_privs && this_privileges != req.privileges {
            warnings
                .push(warning(WARNING_PRIVILEGE_NOT_GRANTED, format!("not all privileges were granted for {name}")));
        }
    } else if this_privileges == 0 {
        warnings.push(warning(
            WARNING_PRIVILEGE_NOT_REVOKED,
            format!("no privileges could be revoked for {name}"),
        ));
    } else if !all_privs && this_privileges != req.privileges {
        warnings.push(warning(
            WARNING_PRIVILEGE_NOT_REVOKED,
            format!("not all privileges could be revoked for {name}"),
        ));
    }

    // merge_acl_with_grant
    let chg = if is_grant { ModeChg::Add } else { ModeChg::Del };
    let mut acl = old_acl;
    for &grantee in req.grantees {
        if is_grant && req.grant_option && grantee == 0 {
            return Err(PgError::new(INVALID_GRANT_OPERATION, "grant options can only be granted to roles"));
        }
        // GRANT: privilege (+ option with WITH GRANT OPTION). REVOKE: both, or only the option.
        let m = AclItem {
            grantee,
            grantor,
            privileges: if is_grant || !req.grant_option { this_privileges } else { 0 },
            grant_options: if !is_grant || req.grant_option { this_privileges } else { 0 },
        };
        acl = aclupdate(&graph, &acl, &m, chg, req.owner, req.cascade)?;
    }

    let stored = match req.kind {
        AclObject::Column => !acl.is_empty(),
        AclObject::Parameter => !acl_equal(&acl, &acldefault(req.kind, req.owner)?),
        _ => true,
    };
    Ok(AclChange { acl: stored.then_some(acl), warnings })
}

/// Inputs for [`merge_default_acl`] (PG `merge_acl_with_grant` with `role` as grantor and owner).
pub struct DefaultAclChange<'a> {
    pub role: Oid,
    pub privileges: u32,
    pub grantees: &'a [Oid],
    pub is_grant: bool,
    pub grant_option: bool,
    pub cascade: bool,
}

/// The ACL that `ALTER DEFAULT PRIVILEGES` leaves in the entry of `change.role` after one GRANT or
/// REVOKE on `old` (PG `merge_acl_with_grant` with `role` as grantor and owner).
pub fn merge_default_acl(graph: &RoleGraph, old: Acl, change: &DefaultAclChange<'_>) -> Result<Acl> {
    let chg = if change.is_grant { ModeChg::Add } else { ModeChg::Del };
    let mut acl = old;
    for &grantee in change.grantees {
        let m = AclItem {
            grantee,
            grantor: change.role,
            privileges: if change.is_grant || !change.grant_option { change.privileges } else { 0 },
            grant_options: if !change.is_grant || change.grant_option { change.privileges } else { 0 },
        };
        acl = aclupdate(graph, &acl, &m, chg, change.role, change.cascade)?;
    }
    sort_items(&mut acl);
    Ok(acl)
}

/// PG `aclitemsort`: by grantee (PUBLIC first), then grantor, then privileges. PostgreSQL sorts the ACLs it
/// makes from default privileges, and leaves them in that order.
fn sort_items(acl: &mut Acl) {
    acl.sort_by_key(|i| (i.grantee, i.grantor, u64::from(i.privileges) | (u64::from(i.grant_options) << 32)));
}

/// The explicit ACL a new object starts with (PG `get_user_default_acl`): the global entry (or the
/// hardwired default) plus the per-schema entry. `None` when that equals the hardwired default.
pub fn user_default_acl(
    graph: &RoleGraph,
    kind: AclObject,
    owner: Oid,
    global: Option<&Acl>,
    schema: Option<&Acl>,
) -> Result<Option<Acl>> {
    if global.is_none() && schema.is_none() {
        return Ok(None);
    }
    let default = acldefault(kind, owner)?;
    let mut acl = global.cloned().unwrap_or_else(|| default.clone());
    for item in schema.into_iter().flatten() {
        acl = aclupdate(graph, &acl, item, ModeChg::Add, owner, false)?;
    }
    sort_items(&mut acl);
    Ok(if acl_equal(&acl, &default) { None } else { Some(acl) })
}

/// Whether the row-level security of `rel` applies to `user` (PG `check_enable_rls`), whatever the
/// `row_security` setting says: not to superusers and BYPASSRLS roles, and to the owner only when forced.
pub fn row_security_applies(
    snapshot: &CatalogSnapshot,
    graph: &RoleGraph,
    rel: &crate::model::Relation,
    user: Oid,
) -> Result<bool> {
    let secured = rel.oid >= pgarbor_common::FIRST_NORMAL_OID
        && rel.row_security
        && matches!(rel.kind, RelKind::Table | RelKind::PartitionedTable);
    if !secured || snapshot.role(user).is_some_and(|r| r.superuser || r.bypass_rls) {
        return Ok(false);
    }
    Ok(rel.force_row_security || !graph.has_privs_of_role(user, rel.owner)?)
}

/// Whether two ACLs hold the same items, in any order.
pub(crate) fn same_items(a: &Acl, b: &Acl) -> bool {
    acl_equal(a, b)
}

/// GRANT on one object (module docs).
// CONTRACT
pub fn grant_privileges(req: &AclRequest) -> Result<AclChange> {
    exec_grant(req, true, None)
}

/// REVOKE on one object (module docs).
// CONTRACT
pub fn revoke_privileges(req: &AclRequest) -> Result<AclChange> {
    exec_grant(req, false, None)
}

/// PG `aclnewowner`: rewrite grantee/grantor references from `old_owner` to `new_owner`, merging
/// items that become identical.
// CONTRACT
pub fn aclnewowner(acl: &Acl, old_owner: Oid, new_owner: Oid) -> Result<Acl> {
    let mut items: Acl = acl.clone();
    let mut newpresent = false;
    for it in items.iter_mut() {
        if it.grantor == old_owner {
            it.grantor = new_owner;
        } else if it.grantor == new_owner {
            newpresent = true;
        }
        if it.grantee == old_owner {
            it.grantee = new_owner;
        } else if it.grantee == new_owner {
            newpresent = true;
        }
    }
    if !newpresent {
        return Ok(items);
    }
    // Merge duplicates (and drop rights-free items, as PG does).
    let n = items.len();
    let mut out: Acl = Vec::with_capacity(n);
    for targ in 0..n {
        if items[targ].privileges == 0 && items[targ].grant_options == 0 {
            continue;
        }
        for src in (targ + 1)..n {
            if items[src].privileges == 0 && items[src].grant_options == 0 {
                continue;
            }
            if items[targ].grantee == items[src].grantee && items[targ].grantor == items[src].grantor {
                items[targ].privileges |= items[src].privileges;
                items[targ].grant_options |= items[src].grant_options;
                items[src].privileges = 0;
                items[src].grant_options = 0;
            }
        }
        out.push(items[targ]);
    }
    Ok(out)
}
