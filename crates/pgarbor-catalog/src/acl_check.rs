//! Role membership graph, privilege masks, and schema rights extracted from `acl`.
use super::*;
use std::cell::OnceCell;
use std::collections::{BTreeSet, HashMap};

/// Which membership edges a closure walk follows.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Recurse {
    /// `inherit_option` edges (privileges).
    Privs,
    /// Any edge (membership).
    Members,
    /// `set_option` edges (SET ROLE).
    SetRole,
}

/// Role membership closure over one snapshot (PG `roles_is_member_of` with the PG 16+ inherit/set
/// options). Built once per check batch.
// CONTRACT
#[derive(Clone, Debug, Default)]
pub struct RoleGraph {
    /// member -> [(role, inherit_option, set_option)]
    pub edges: HashMap<Oid, Vec<(Oid, bool, bool)>>,
    pub superusers: BTreeSet<Oid>,
    /// Owner of the current database (holds the `pg_database_owner` pseudo-role, OID 6171).
    pub database_owner: Oid,
}

impl RoleGraph {
    /// Build from the snapshot's roles and memberships (`current_database` owner via
    /// `snapshot.database(db)`).
    // CONTRACT
    pub fn build(snapshot: &CatalogSnapshot, database: Oid) -> Result<RoleGraph> {
        Ok(RoleGraph::of(snapshot, database))
    }

    fn of(snapshot: &CatalogSnapshot, database: Oid) -> RoleGraph {
        let mut edges: HashMap<Oid, Vec<(Oid, bool, bool)>> = HashMap::new();
        for m in crate::ddl::role::memberships(snapshot.data()) {
            edges.entry(m.member).or_default().push((m.role, m.inherit_option, m.set_option));
        }
        let superusers: BTreeSet<Oid> =
            snapshot.indexes().roles.values().filter(|r| r.superuser).map(|r| r.oid).collect();
        let database_owner = snapshot.database(database).map(|d| d.owner).unwrap_or(0);
        RoleGraph { edges, superusers, database_owner }
    }

    /// Roles reachable from `start` (including `start` first) in discovery order.
    pub(super) fn closure(&self, start: Oid, how: Recurse) -> Vec<Oid> {
        let mut list: Vec<Oid> = vec![start];
        let mut i = 0;
        while i < list.len() {
            let member = list[i];
            i += 1;
            if let Some(es) = self.edges.get(&member) {
                for &(role, inherit, set) in es {
                    let follow = match how {
                        Recurse::Privs => inherit,
                        Recurse::Members => true,
                        Recurse::SetRole => set,
                    };
                    if follow && !list.contains(&role) {
                        list.push(role);
                    }
                }
            }
            if self.database_owner != 0 && member == self.database_owner && !list.contains(&PG_DATABASE_OWNER_OID) {
                list.push(PG_DATABASE_OWNER_OID);
            }
        }
        list
    }

    /// `has_privs_of_role` (module docs).
    // CONTRACT
    pub fn has_privs_of_role(&self, member: Oid, role: Oid) -> Result<bool> {
        if member == role || self.is_superuser(member) {
            return Ok(true);
        }
        Ok(self.closure(member, Recurse::Privs).contains(&role))
    }
    /// `is_member_of_role` (module docs).
    // CONTRACT
    pub fn is_member_of_role(&self, member: Oid, role: Oid) -> Result<bool> {
        if member == role || self.is_superuser(member) {
            return Ok(true);
        }
        Ok(self.closure(member, Recurse::Members).contains(&role))
    }
    /// `member_can_set_role`: reachability through `set_option` edges.
    // CONTRACT
    pub fn can_set_role(&self, member: Oid, role: Oid) -> Result<bool> {
        if member == role || self.is_superuser(member) {
            return Ok(true);
        }
        Ok(self.closure(member, Recurse::SetRole).contains(&role))
    }
    /// `pg_read_all_data` and `pg_write_all_data` have USAGE on every schema (PG `pg_namespace_aclmask_ext`).
    pub fn uses_every_schema(&self, role: Oid) -> bool {
        let roles = self.closure(role, Recurse::Privs);
        roles.contains(&PG_READ_ALL_DATA) || roles.contains(&PG_WRITE_ALL_DATA)
    }
    /// True if `role` is a superuser.
    pub fn is_superuser(&self, role: Oid) -> bool {
        self.superusers.contains(&role)
    }

    /// Table and sequence privileges `role` holds through the predefined roles `pg_read_all_data`
    /// (SELECT) and `pg_write_all_data` (INSERT, UPDATE, DELETE). Holding either also gives USAGE
    /// on every schema.
    pub fn predefined_data_privileges(&self, role: Oid) -> u32 {
        const PG_READ_ALL_DATA: Oid = 6181;
        const PG_WRITE_ALL_DATA: Oid = 6182;
        let roles = self.closure(role, Recurse::Privs);
        let mut privs = 0;
        if roles.contains(&PG_READ_ALL_DATA) {
            privs |= crate::model::acl_mode::SELECT;
        }
        if roles.contains(&PG_WRITE_ALL_DATA) {
            privs |= crate::model::acl_mode::INSERT | crate::model::acl_mode::UPDATE | crate::model::acl_mode::DELETE;
        }
        privs
    }
}

const PG_READ_ALL_DATA: Oid = 6181;
const PG_WRITE_ALL_DATA: Oid = 6182;
const PG_MAINTAIN: Oid = 6337;

/// PG `aclmask`: privileges (subset of `mask`) `role` holds on an object with the given effective
/// ACL and owner (module docs: PUBLIC + role + inherited roles + ownership + superuser). With
/// `with_grant_option` only bits held WITH GRANT OPTION count (owner/superuser: all).
///
/// Like PG, ownership implies only the grant options; ordinary privileges of the owner come from
/// the ACL itself (the effective ACL contains the owner's default items), so an owner who revoked
/// their own privileges really lost them. Superusers hold everything.
// CONTRACT
pub fn privilege_mask(
    graph: &RoleGraph,
    role: Oid,
    owner: Oid,
    acl: &Acl,
    mask: u32,
    with_grant_option: bool,
) -> Result<u32> {
    Ok(held_privileges(graph, role, owner, acl, mask, with_grant_option, true))
}

/// PG `pg_attribute_aclmask`: [`privilege_mask`] for the ACL of one column, on which the data roles hold
/// nothing. What they hold of the column they hold through its relation.
pub fn column_privilege_mask(
    graph: &RoleGraph,
    role: Oid,
    owner: Oid,
    acl: &Acl,
    mask: u32,
    with_grant_option: bool,
) -> Result<u32> {
    Ok(held_privileges(graph, role, owner, acl, mask, with_grant_option, false))
}

/// [`privilege_mask`] for an object of `kind`. The predefined data roles hold bits only on relations
/// and their columns (PG `pg_class_aclmask_ext`), so a large object does not get `SELECT` from
/// `pg_read_all_data`.
pub fn privilege_mask_of(
    kind: AclObject,
    graph: &RoleGraph,
    role: Oid,
    owner: Oid,
    acl: &Acl,
    mask: u32,
    with_grant_option: bool,
) -> Result<u32> {
    Ok(held_privileges(graph, role, owner, acl, mask, with_grant_option, kind.has_data_roles()))
}

/// `data_roles`: the predefined data roles count (relations and their columns only).
fn held_privileges(
    graph: &RoleGraph,
    role: Oid,
    owner: Oid,
    acl: &[AclItem],
    mask: u32,
    with_grant_option: bool,
    data_roles: bool,
) -> u32 {
    if mask == 0 {
        return 0;
    }
    if graph.is_superuser(role) {
        return mask;
    }
    let roles = graph.closure(role, Recurse::Privs);
    if with_grant_option && roles.contains(&owner) {
        return mask;
    }
    let bits = |it: &AclItem| if with_grant_option { it.grant_options } else { it.privileges };
    // PG `pg_class_aclmask_ext`: the data roles hold these on every relation and sequence; no other
    // object is asked about these bits.
    let mut result = 0u32;
    if data_roles && !with_grant_option {
        for (data_role, held) in [
            (PG_READ_ALL_DATA, acl_mode::SELECT),
            (PG_WRITE_ALL_DATA, acl_mode::INSERT | acl_mode::UPDATE | acl_mode::DELETE),
            (PG_MAINTAIN, acl_mode::MAINTAIN),
        ] {
            if mask & held != 0 && roles.contains(&data_role) {
                result |= mask & held;
            }
        }
    }
    for it in acl {
        if it.grantee == 0 || it.grantee == role {
            result |= bits(it) & mask;
        }
    }
    if result == mask {
        return result;
    }
    for it in acl {
        if it.grantee == 0 || it.grantee == role {
            continue;
        }
        if bits(it) & mask & !result != 0 && roles.contains(&it.grantee) {
            result |= bits(it) & mask;
            if result == mask {
                break;
            }
        }
    }
    result
}

/// Does `role` hold ALL bits of `mode` (ANY semantic is `privilege_mask(..) != 0`)?
pub fn has_privilege(graph: &RoleGraph, role: Oid, owner: Oid, acl: &Acl, mode: u32) -> Result<bool> {
    Ok(privilege_mask(graph, role, owner, acl, mode, false)? == mode)
}

/// Schema privileges of one role in one database (PG `pg_namespace_aclmask_ext`).
pub struct SchemaRights<'a> {
    snapshot: &'a CatalogSnapshot,
    database: Oid,
    role: Oid,
    superuser: bool,
    /// Built when a schema needs it: most grant USAGE to PUBLIC or to the role itself.
    graph: OnceCell<RoleGraph>,
}

impl<'a> SchemaRights<'a> {
    pub fn new(snapshot: &'a CatalogSnapshot, database: Oid, role: Oid) -> SchemaRights<'a> {
        let superuser = snapshot.role(role).is_some_and(|r| r.superuser);
        SchemaRights { snapshot, database, role, superuser, graph: OnceCell::new() }
    }

    /// Does the role hold ALL bits of `mode` on `schema`? The session's own temporary namespace is
    /// the caller's business: PG lets everybody use it.
    pub fn allow(&self, schema: &Namespace, mode: u32) -> bool {
        if self.superuser {
            return true;
        }
        let default;
        let acl: &[AclItem] = match &schema.acl {
            Some(acl) => acl,
            None => {
                default = default_acl(AclObject::Schema, schema.owner);
                &default
            }
        };
        let direct = acl
            .iter()
            .filter(|item| item.grantee == 0 || item.grantee == self.role)
            .fold(0, |held, item| held | item.privileges);
        if direct & mode == mode {
            return true;
        }
        let graph = self.graph.get_or_init(|| RoleGraph::of(self.snapshot, self.database));
        let mut held = held_privileges(graph, self.role, schema.owner, acl, mode, false, true);
        if graph.uses_every_schema(self.role) {
            held |= mode & acl_mode::USAGE;
        }
        held == mode
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use acl_mode::*;

    const OWNER: Oid = 10;
    const ALICE: Oid = 16384;
    const BOB: Oid = 16385;
    const CAROL: Oid = 16386;

    fn graph() -> RoleGraph {
        let mut g = RoleGraph::default();
        g.superusers.insert(OWNER);
        g.database_owner = OWNER;
        g
    }

    fn item(grantee: Oid, grantor: Oid, p: u32, go: u32) -> AclItem {
        AclItem { grantee, grantor, privileges: p, grant_options: go }
    }

    #[test]
    fn defaults() {
        let name = |o: Oid| if o == 10 { "postgres".to_string() } else { format!("r{o}") };
        let txt = |a: &Acl| format!("{{{}}}", a.iter().map(|i| i.to_text(&name)).collect::<Vec<_>>().join(","));
        assert_eq!(txt(&acldefault(AclObject::Table, 10).unwrap()), "{postgres=arwdDxtm/postgres}");
        assert_eq!(txt(&acldefault(AclObject::Sequence, 10).unwrap()), "{postgres=rwU/postgres}");
        assert_eq!(txt(&acldefault(AclObject::Database, 10).unwrap()), "{=Tc/postgres,postgres=CTc/postgres}");
        assert_eq!(txt(&acldefault(AclObject::Function, 10).unwrap()), "{=X/postgres,postgres=X/postgres}");
        assert_eq!(txt(&acldefault(AclObject::Schema, 10).unwrap()), "{postgres=UC/postgres}");
        assert_eq!(txt(&acldefault(AclObject::Type, 10).unwrap()), "{=U/postgres,postgres=U/postgres}");
        assert!(acldefault(AclObject::Column, 10).unwrap().is_empty());
    }

    #[test]
    fn aclupdate_grant_and_revoke_roundtrip() {
        let g = graph();
        let def = acldefault(AclObject::Table, OWNER).unwrap();
        let add = item(ALICE, OWNER, SELECT, 0);
        let a = aclupdate(&g, &def, &add, ModeChg::Add, OWNER, false).unwrap();
        assert_eq!(a.len(), 2);
        assert_eq!(a[1], add);
        let b = aclupdate(&g, &a, &item(ALICE, OWNER, SELECT, SELECT), ModeChg::Del, OWNER, false).unwrap();
        assert!(acl_equal(&b, &def));
    }

    #[test]
    fn restrict_with_dependent_grants_fails_and_cascade_works() {
        let g = graph();
        let mut acl = acldefault(AclObject::Table, OWNER).unwrap();
        acl = aclupdate(&g, &acl, &item(ALICE, OWNER, SELECT, SELECT), ModeChg::Add, OWNER, false).unwrap();
        acl = aclupdate(&g, &acl, &item(BOB, ALICE, SELECT, 0), ModeChg::Add, OWNER, false).unwrap();
        let m = item(ALICE, OWNER, SELECT, SELECT);
        let e = aclupdate(&g, &acl, &m, ModeChg::Del, OWNER, false).unwrap_err();
        assert_eq!(e.sqlstate, SqlState::DEPENDENT_OBJECTS_STILL_EXIST);
        assert_eq!(e.message, "dependent privileges exist");
        assert_eq!(e.hint.as_deref(), Some("Use CASCADE to revoke them too."));
        let ok = aclupdate(&g, &acl, &m, ModeChg::Del, OWNER, true).unwrap();
        assert_eq!(ok, acldefault(AclObject::Table, OWNER).unwrap());
    }

    #[test]
    fn grant_option_back_to_grantor_rejected() {
        let g = graph();
        let mut acl = acldefault(AclObject::Table, OWNER).unwrap();
        acl = aclupdate(&g, &acl, &item(ALICE, OWNER, SELECT, SELECT), ModeChg::Add, OWNER, false).unwrap();
        // alice grants SELECT WITH GRANT OPTION to bob, bob tries to grant it back to alice.
        acl = aclupdate(&g, &acl, &item(BOB, ALICE, SELECT, SELECT), ModeChg::Add, OWNER, false).unwrap();
        let e = aclupdate(&g, &acl, &item(ALICE, BOB, SELECT, SELECT), ModeChg::Add, OWNER, false).unwrap_err();
        assert_eq!(e.sqlstate, INVALID_GRANT_OPERATION);
    }

    #[test]
    fn newowner_rewrites_and_merges() {
        let acl = vec![
            item(0, 10, CONNECT, 0),
            item(10, 10, ALL_DATABASE, 0),
            item(ALICE, 10, CREATE, 0),
            item(ALICE, ALICE, CONNECT, 0),
        ];
        let out = aclnewowner(&acl, 10, ALICE).unwrap();
        assert_eq!(out[0], item(0, ALICE, CONNECT, 0));
        assert_eq!(out[1], item(ALICE, ALICE, ALL_DATABASE | CONNECT, 0));
        // the explicit alice/10 item became alice/alice and merged.
        assert_eq!(out.len(), 2);
        let none = aclnewowner(&acl[..2].to_vec(), 10, BOB).unwrap();
        assert_eq!(none[1], item(BOB, BOB, ALL_DATABASE, 0));
    }

    #[test]
    fn role_graph_edges() {
        let mut g = RoleGraph::default();
        // alice -> bob (inherit, set), bob -> carol (no inherit, set)
        g.edges.insert(ALICE, vec![(BOB, true, true)]);
        g.edges.insert(BOB, vec![(CAROL, false, true)]);
        assert!(g.has_privs_of_role(ALICE, BOB).unwrap());
        assert!(!g.has_privs_of_role(ALICE, CAROL).unwrap());
        assert!(g.is_member_of_role(ALICE, CAROL).unwrap());
        assert!(g.can_set_role(ALICE, CAROL).unwrap());
        assert!(!g.is_member_of_role(CAROL, ALICE).unwrap());
        g.superusers.insert(CAROL);
        assert!(g.has_privs_of_role(CAROL, ALICE).unwrap());
    }

    #[test]
    fn mask_public_and_inherited() {
        let mut g = RoleGraph::default();
        g.edges.insert(ALICE, vec![(BOB, true, true)]);
        let acl = vec![item(OWNER, OWNER, ALL_RELATION, 0), item(0, OWNER, SELECT, 0), item(BOB, OWNER, INSERT, 0)];
        assert_eq!(privilege_mask(&g, CAROL, OWNER, &acl, SELECT | INSERT, false).unwrap(), SELECT);
        assert_eq!(privilege_mask(&g, ALICE, OWNER, &acl, SELECT | INSERT, false).unwrap(), SELECT | INSERT);
        assert!(has_privilege(&g, ALICE, OWNER, &acl, SELECT | INSERT).unwrap());
        assert!(!has_privilege(&g, CAROL, OWNER, &acl, SELECT | INSERT).unwrap());
        assert_eq!(privilege_mask(&g, OWNER, OWNER, &acl, SELECT, true).unwrap(), SELECT);
        assert_eq!(privilege_mask(&g, CAROL, OWNER, &acl, SELECT, true).unwrap(), 0);
        g.superusers.insert(CAROL);
        assert_eq!(privilege_mask(&g, CAROL, OWNER, &acl, DELETE, false).unwrap(), DELETE);
    }

    #[test]
    fn best_grantor_prefers_full_options() {
        let mut g = RoleGraph::default();
        g.edges.insert(BOB, vec![(ALICE, true, true)]);
        let acl = vec![item(OWNER, OWNER, ALL_RELATION, 0), item(ALICE, OWNER, SELECT | INSERT, SELECT)];
        let (gr, opts) = select_best_grantor(&g, BOB, SELECT, &acl, OWNER);
        assert_eq!((gr, opts), (ALICE, SELECT));
        let (gr, opts) = select_best_grantor(&g, BOB, SELECT | INSERT, &acl, OWNER);
        assert_eq!((gr, opts), (ALICE, SELECT));
        let (gr, opts) = select_best_grantor(&g, CAROL, SELECT, &acl, OWNER);
        assert_eq!((gr, opts), (CAROL, 0));
    }
}
