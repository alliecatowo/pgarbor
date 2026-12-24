//! `pg_init_privs`: the privileges initdb left on built-in objects. pg_dump compares them with the
//! current ACLs to decide what to dump, so they never follow later GRANT or REVOKE.
//!
//! PostgreSQL records `pg_catalog` relations (with their column ACLs), the routines whose ACL is not
//! the default, and the `pg_catalog` and `public` schemas. `information_schema` is granted after the
//! snapshot is taken and has no rows. Oracle: `select * from pg_init_privs` (18.6).

use super::rowbuild::{d, RowBuilder};
use super::{Row, ScanContext, ScanRequest, VirtualRelation};
use crate::builtin::{self, proc_acl, rel_acl, relid, BOOTSTRAP_SUPERUSER, PG_CATALOG_NAMESPACE};
use crate::model::{acl_mode, Acl, AclItem};
use pgarbor_common::{Oid, Result};
use pgarbor_types::Datum;

const PG_CLASS: Oid = 1259;
const PG_PROC: Oid = 1255;
const PG_NAMESPACE: Oid = 2615;
const PUBLIC_NAMESPACE: Oid = 2200;
const PG_DATABASE_OWNER: Oid = 6171;

/// `pg_catalog.pg_init_privs`.
pub struct PgInitPrivs;

fn schema_acl(owner: Oid) -> Acl {
    let item = |grantee, privileges| AclItem { grantee, grantor: owner, privileges, grant_options: 0 };
    vec![item(owner, acl_mode::USAGE | acl_mode::CREATE), item(0, acl_mode::USAGE)]
}

/// `(classoid, objoid, objsubid, initprivs)` of every built-in object with initial privileges.
fn initial_privileges() -> Vec<(Oid, Oid, i32, Acl)> {
    let mut out = Vec::new();
    for rel in builtin::builtin_relations().iter().filter(|r| r.namespace == PG_CATALOG_NAMESPACE) {
        if let Some(acl) = rel_acl::initial_relation_acl(rel.namespace, &rel.name) {
            out.push((PG_CLASS, rel.oid, 0, acl));
        }
        for col in &rel.columns {
            if let Some(acl) = &col.acl {
                out.push((PG_CLASS, rel.oid, i32::from(col.attnum), acl.clone()));
            }
        }
    }
    for oid in proc_acl::builtin_proc_acl_oids() {
        if let Some(acl) = proc_acl::builtin_proc_acl(oid) {
            out.push((PG_PROC, oid, 0, acl));
        }
    }
    out.push((PG_NAMESPACE, PG_CATALOG_NAMESPACE, 0, schema_acl(BOOTSTRAP_SUPERUSER)));
    out.push((PG_NAMESPACE, PUBLIC_NAMESPACE, 0, schema_acl(PG_DATABASE_OWNER)));
    out
}

impl VirtualRelation for PgInitPrivs {
    fn oid(&self) -> Oid {
        relid::PG_INIT_PRIVS
    }
    fn scan(&self, _ctx: &ScanContext, _req: &ScanRequest) -> Result<Vec<Row>> {
        let schema = self.schema()?;
        initial_privileges()
            .into_iter()
            .map(|(classoid, objoid, objsubid, acl)| {
                let mut b = RowBuilder::new(schema);
                b.set("objoid", d::oid(objoid));
                b.set("classoid", d::oid(classoid));
                b.set("objsubid", Datum::Int4(objsubid));
                b.set("privtype", Datum::Char(b'i'));
                b.set("initprivs", d::acl_array(Some(&acl)));
                b.finish()
            })
            .collect()
    }
}

pub static RELATIONS: &[&dyn VirtualRelation] = &[&PgInitPrivs];
