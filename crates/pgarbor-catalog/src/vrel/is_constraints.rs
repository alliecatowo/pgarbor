//! information_schema, part 3 (constraints): `table_constraints`, `key_column_usage`,
//! `referential_constraints`, `constraint_column_usage`, `constraint_table_usage`,
//! `check_constraints`. Lease CAT-42. Authoritative semantics: the CREATE VIEW of each name in PG
//! 18.6 `information_schema.sql` (e.g. `check_constraints` at line ~431); visibility / conventions:
//! `is_core.rs`. Oracle facts (PG 18.6) for tables `p(id pk, b unique, x check)` and
//! `c(a not null references p(id) on delete cascade, n, constraint cc check (n<5), unique(a,n))`:
//! - **table_constraints** (`constraint_catalog/schema/name, table_catalog/schema/name,
//!   constraint_type, is_deferrable, initially_deferred, enforced, nulls_distinct`): PRIMARY KEY, UNIQUE,
//!   FOREIGN KEY, CHECK, and NOT NULL constraints reported as `CHECK` (`ConstraintKind::info_schema_type`):
//!   rows `c_a_fkey FOREIGN KEY`, `c_a_n_key UNIQUE`, `c_a_not_null CHECK`, `cc CHECK`, `p_b_key UNIQUE`,
//!   `p_id_not_null CHECK`, `p_pkey PRIMARY KEY`, `p_x_check CHECK`; `enforced` `YES`/`NO`;
//!   `nulls_distinct` `YES`/`NO` for UNIQUE (NULL otherwise).
//! - **key_column_usage**: PK/UNIQUE/FK constraints only, one row per key column in key order:
//!   `constraint_*, table_*, column_name, ordinal_position` (1-based), `position_in_unique_constraint`
//!   (FK only: position of the referenced column in the referenced key, 1-based; NULL otherwise).
//!   Oracle: `c_a_fkey | c | a | 1 | 1`, `c_a_n_key | c | a | 1 | NULL`, `c_a_n_key | c | n | 2 | NULL`.
//! - **referential_constraints**: FK constraints: `constraint_*`, `unique_constraint_catalog/schema/
//!   name` = the referenced PK/UNIQUE constraint (the constraint owning `fk.ref_index`; NULL if that
//!   index has no constraint), `match_option` (`NONE`/`FULL`/`PARTIAL`: `FkMatch::info_schema`),
//!   `update_rule`, `delete_rule` (`FkAction::sql`). Oracle: `c_a_fkey | p_pkey | NONE | NO ACTION | CASCADE`.
//! - **constraint_column_usage**: columns used by constraints, from the viewpoint of the table that
//!   OWNS the column: for CHECK/NOT NULL/PK/UNIQUE the constrained columns; for FOREIGN KEY the
//!   REFERENCED columns (oracle: `p | id | c_a_fkey`). Columns: `table_catalog/schema/name,
//!   column_name, constraint_catalog/schema/name`. Domain constraints are not listed.
//! - **constraint_table_usage**: tables that carry a constraint, from the table's viewpoint, for
//!   PK/UNIQUE/FK only (FK -> the REFERENCED table; oracle: `p | c_a_fkey`, no CHECK rows): `table_*,
//!   constraint_*`.
//! - **check_constraints**: CHECK constraints and NOT NULL constraints and DOMAIN checks:
//!   `constraint_catalog/schema/name, check_clause` = `check.sql` text (`(n < 5)`, `(VALUE > 0)`) or
//!   `<column> IS NOT NULL` / `VALUE IS NOT NULL` for NOT NULL constraints (oracle: `c_a_not_null |
//!   a IS NOT NULL`). All visible by `pg_has_role(owner of table/domain, 'USAGE')`.
use super::rowbuild::{d, RowBuilder};
use super::{define_vrel, Row, VirtualRelation};
use crate::acl::{self, AclObject, RoleGraph};
use crate::builtin::{self, relid, SystemRel};
use crate::env::CatalogEnv;
use crate::model::{acl_mode, Column, Constraint, ConstraintKind, ForeignKey, RelKind, Relation, StoredExpr};
use crate::snapshot::CatalogSnapshot;
use pgarbor_common::{Oid, PgError, Result};
use std::borrow::Cow;

/// `has_table_privilege(.., 'INSERT, UPDATE, DELETE, TRUNCATE, REFERENCES, TRIGGER')` (ANY bit).
const TABLE_DML: u32 = acl_mode::INSERT
    | acl_mode::UPDATE
    | acl_mode::DELETE
    | acl_mode::TRUNCATE
    | acl_mode::REFERENCES
    | acl_mode::TRIGGER;
/// `has_any_column_privilege(.., 'INSERT, UPDATE, REFERENCES')`.
const COLUMN_WRITE: u32 = acl_mode::INSERT | acl_mode::UPDATE | acl_mode::REFERENCES;
/// `has_column_privilege(.., 'SELECT, INSERT, UPDATE, REFERENCES')`.
const COLUMN_READ: u32 = acl_mode::SELECT | acl_mode::INSERT | acl_mode::UPDATE | acl_mode::REFERENCES;

define_vrel!(
    /// Producer for `information_schema.table_constraints`.
    pub IsTableConstraints => relid::IS_TABLE_CONSTRAINTS; scan(self, ctx, _req) {
        table_constraints_rows(ctx.env)
});

define_vrel!(
    /// Producer for `information_schema.key_column_usage`.
    pub IsKeyColumnUsage => relid::IS_KEY_COLUMN_USAGE; scan(self, ctx, _req) {
        key_column_usage_rows(ctx.env)
});

define_vrel!(
    /// Producer for `information_schema.referential_constraints`.
    pub IsReferentialConstraints => relid::IS_REFERENTIAL_CONSTRAINTS; scan(self, ctx, _req) {
        referential_constraints_rows(ctx.env)
});

define_vrel!(
    /// Producer for `information_schema.constraint_column_usage`.
    pub IsConstraintColumnUsage => relid::IS_CONSTRAINT_COLUMN_USAGE; scan(self, ctx, _req) {
        constraint_column_usage_rows(ctx.env)
});

define_vrel!(
    /// Producer for `information_schema.constraint_table_usage`.
    pub IsConstraintTableUsage => relid::IS_CONSTRAINT_TABLE_USAGE; scan(self, ctx, _req) {
        constraint_table_usage_rows(ctx.env)
});

define_vrel!(
    /// Producer for `information_schema.check_constraints`.
    pub IsCheckConstraints => relid::IS_CHECK_CONSTRAINTS; scan(self, ctx, _req) {
        check_constraints_rows(ctx.env)
});

// ----------------------------------------------------------------------------- helpers

/// The current user's view of one snapshot: role graph for `pg_has_role` / privilege checks and
/// the name of the current database (`current_database()`).
struct Vis<'a> {
    env: &'a CatalogEnv,
    snap: &'a CatalogSnapshot,
    graph: RoleGraph,
    user: Oid,
    database: &'a str,
}

impl<'a> Vis<'a> {
    fn new(env: &'a CatalogEnv) -> Result<Vis<'a>> {
        let snap = env.snapshot();
        let db_oid = env.database();
        let database = snap
            .database(db_oid)
            .map(|db| db.name.as_str())
            .ok_or_else(|| PgError::internal(format!("current database {db_oid} is not in the catalog")))?;
        Ok(Vis { env, snap, graph: RoleGraph::build(snap, db_oid)?, user: env.current_user(), database })
    }

    /// Schema name of a namespace OID (a missing namespace is catalog corruption).
    fn namespace(&self, oid: Oid) -> Result<&'a str> {
        self.snap
            .namespace(oid)
            .map(|n| n.name.as_str())
            .ok_or_else(|| PgError::corruption(format!("namespace {oid} does not exist")))
    }

    /// Any pg_class relation (table, view, ...).
    fn rel(&self, oid: Oid) -> Option<&'a Relation> {
        self.snap.relation(oid)
    }

    /// A relation with constraints in the SQL sense: relkind 'r' or 'p'.
    fn table(&self, oid: Oid) -> Option<&'a Relation> {
        self.snap.relation(oid).filter(|r| is_table_kind(r.kind))
    }

    /// `pg_has_role(owner, 'USAGE')`.
    fn owner_usage(&self, owner: Oid) -> Result<bool> {
        self.graph.has_privs_of_role(self.user, owner)
    }

    /// `has_table_privilege(rel, mask)`: any bit of `mask` held on the table.
    fn table_any(&self, rel: &Relation, mask: u32) -> Result<bool> {
        let eff = acl::effective_acl(AclObject::Table, rel.owner, rel.acl.as_ref())?;
        Ok(acl::privilege_mask(&self.graph, self.user, rel.owner, &eff, mask, false)? != 0)
    }

    /// Column-level grants only (no table-level inheritance).
    fn column_grant(&self, rel: &Relation, col: &Column, mask: u32) -> Result<bool> {
        let eff = acl::effective_acl(AclObject::Column, rel.owner, col.acl.as_ref())?;
        Ok(acl::privilege_mask(&self.graph, self.user, rel.owner, &eff, mask, false)? != 0)
    }

    /// `has_column_privilege(rel, col, mask)`: table-level or column-level grant (ANY bit).
    fn column_any(&self, rel: &Relation, col: &Column, mask: u32) -> Result<bool> {
        if self.table_any(rel, mask)? {
            return Ok(true);
        }
        self.column_grant(rel, col, mask)
    }

    /// `has_any_column_privilege(rel, mask)`: table-level or any live column grant.
    fn any_column(&self, rel: &Relation, mask: u32) -> Result<bool> {
        if self.table_any(rel, mask)? {
            return Ok(true);
        }
        for col in rel.columns.iter().filter(|c| !c.dropped) {
            if self.column_grant(rel, col, mask)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Visibility of table_constraints / referential_constraints rows of a table:
    /// owner USAGE, or DML/REFERENCES/TRIGGER on the table, or INSERT/UPDATE/REFERENCES on a column.
    fn table_visible(&self, rel: &Relation) -> Result<bool> {
        Ok(self.owner_usage(rel.owner)? || self.table_any(rel, TABLE_DML)? || self.any_column(rel, COLUMN_WRITE)?)
    }
}

fn is_table_kind(kind: RelKind) -> bool {
    matches!(kind, RelKind::Table | RelKind::PartitionedTable)
}

fn schema(oid: Oid) -> Result<&'static SystemRel> {
    builtin::system_rel(oid).ok_or_else(|| PgError::internal(format!("no system relation with OID {oid}")))
}

fn yes_no(b: bool) -> &'static str {
    if b {
        "YES"
    } else {
        "NO"
    }
}

/// The foreign key details of an FK constraint (missing details are catalog corruption).
fn fk_of(c: &Constraint) -> Result<&ForeignKey> {
    c.fk
        .as_ref()
        .ok_or_else(|| PgError::corruption(format!("foreign key constraint \"{}\" has no reference details", c.name)))
}

/// The CHECK expression of a CHECK constraint (missing expression is catalog corruption).
fn check_of(c: &Constraint) -> Result<&StoredExpr> {
    c.check
        .as_ref()
        .ok_or_else(|| PgError::corruption(format!("check constraint \"{}\" has no expression", c.name)))
}

/// A column by attnum that is not dropped (`NOT a.attisdropped`).
fn live_column(rel: &Relation, attnum: i16) -> Option<&Column> {
    rel.columns.iter().find(|c| c.attnum == attnum && !c.dropped)
}

/// `_pg_index_position(index, attnum)`: 1-based position of `attnum` in the index's `indkey`.
fn index_position(snap: &CatalogSnapshot, index: Oid, attnum: i16) -> Option<i32> {
    let ix = snap.index(index)?;
    let keys = ix.indkey();
    keys.iter().position(|&k| k == attnum).map(|p| p as i32 + 1)
}

/// The table or domain owner used by check_constraints (`coalesce(c.relowner, t.typowner)`).
fn constraint_owner(v: &Vis, c: &Constraint) -> Option<Oid> {
    if c.table != 0 {
        v.snap.relation(c.table).map(|r| r.owner)
    } else if c.domain != 0 {
        v.snap.type_obj(c.domain).map(|t| t.owner)
    } else {
        None
    }
}

/// constraint_column_usage rows for one constraint and the given attnums of `rel`. Duplicate
/// columns collapse (the PG view uses DISTINCT); the owner filter is `pg_has_role(tblowner)`.
fn push_usage(
    v: &Vis,
    s: &'static SystemRel,
    rel: &Relation,
    attnums: &[i16],
    c: &Constraint,
    out: &mut Vec<Row>,
) -> Result<()> {
    if !v.owner_usage(rel.owner)? {
        return Ok(());
    }
    let mut seen: Vec<i16> = Vec::with_capacity(attnums.len());
    for &attnum in attnums {
        if seen.contains(&attnum) {
            continue;
        }
        seen.push(attnum);
        let Some(col) = live_column(rel, attnum) else { continue };
        let mut b = RowBuilder::new(s);
        b.set("table_catalog", d::text(v.database))
            .set("table_schema", d::text(v.namespace(rel.namespace)?))
            .set("table_name", d::text(&rel.name))
            .set("column_name", d::text(&col.name))
            .set("constraint_catalog", d::text(v.database))
            .set("constraint_schema", d::text(v.namespace(c.namespace)?))
            .set("constraint_name", d::text(&c.name));
        out.push(b.finish()?);
    }
    Ok(())
}

// ----------------------------------------------------------------------------- row producers

fn table_constraints_rows(env: &CatalogEnv) -> Result<Vec<Row>> {
    let v = Vis::new(env)?;
    let s = schema(relid::IS_TABLE_CONSTRAINTS)?;
    let mut out = Vec::new();
    for c in v.snap.data().constraints.values() {
        // NOT NULL is reported as CHECK; trigger and exclusion constraints are not shown.
        let Some(kind_text) = c.kind.info_schema_type() else { continue };
        if c.is_domain_constraint() {
            continue;
        }
        let Some(rel) = v.table(c.table) else { continue };
        if !v.table_visible(rel)? {
            continue;
        }
        // nulls_distinct: YES when the unique index treats NULLs as distinct, NO otherwise
        // (CASE WHEN NOT indnullsnotdistinct THEN 'YES' ELSE 'NO' END, so a missing index gives NO).
        let nulls_distinct = match c.kind {
            ConstraintKind::Unique => {
                Some(yes_no(v.snap.index(c.index).is_some_and(|ix| !ix.nulls_not_distinct)))
            }
            _ => None,
        };
        let mut b = RowBuilder::new(s);
        b.set("constraint_catalog", d::text(v.database))
            .set("constraint_schema", d::text(v.namespace(c.namespace)?))
            .set("constraint_name", d::text(&c.name))
            .set("table_catalog", d::text(v.database))
            .set("table_schema", d::text(v.namespace(rel.namespace)?))
            .set("table_name", d::text(&rel.name))
            .set("constraint_type", d::text(kind_text))
            .set("is_deferrable", d::text(yes_no(c.deferrable)))
            .set("initially_deferred", d::text(yes_no(c.initially_deferred)))
            .set("enforced", d::text(yes_no(c.enforced)))
            .set("nulls_distinct", d::opt_text(nulls_distinct));
        out.push(b.finish()?);
    }
    Ok(out)
}

fn key_column_usage_rows(env: &CatalogEnv) -> Result<Vec<Row>> {
    let v = Vis::new(env)?;
    let s = schema(relid::IS_KEY_COLUMN_USAGE)?;
    let mut out = Vec::new();
    for c in v.snap.data().constraints.values() {
        if !matches!(c.kind, ConstraintKind::PrimaryKey | ConstraintKind::Unique | ConstraintKind::ForeignKey) {
            continue;
        }
        let Some(rel) = v.table(c.table) else { continue };
        let fk: Option<&ForeignKey> = if c.kind == ConstraintKind::ForeignKey { Some(fk_of(c)?) } else { None };
        for (i, &attnum) in c.columns.iter().enumerate() {
            let Some(col) = live_column(rel, attnum) else { continue };
            if !(v.owner_usage(rel.owner)? || v.column_any(rel, col, COLUMN_READ)?) {
                continue;
            }
            // FK only: position of the referenced column in the referenced unique/PK index.
            let position = fk.and_then(|f| {
                f.ref_columns.get(i).and_then(|&rc| index_position(v.snap, f.ref_index, rc))
            });
            let mut b = RowBuilder::new(s);
            b.set("constraint_catalog", d::text(v.database))
                .set("constraint_schema", d::text(v.namespace(c.namespace)?))
                .set("constraint_name", d::text(&c.name))
                .set("table_catalog", d::text(v.database))
                .set("table_schema", d::text(v.namespace(rel.namespace)?))
                .set("table_name", d::text(&rel.name))
                .set("column_name", d::text(&col.name))
                .set("ordinal_position", d::int4((i + 1) as i32))
                .set("position_in_unique_constraint", d::opt_int4(position));
            out.push(b.finish()?);
        }
    }
    Ok(out)
}

fn referential_constraints_rows(env: &CatalogEnv) -> Result<Vec<Row>> {
    let v = Vis::new(env)?;
    let s = schema(relid::IS_REFERENTIAL_CONSTRAINTS)?;
    let mut out = Vec::new();
    for c in v.snap.data().constraints.values() {
        if c.kind != ConstraintKind::ForeignKey {
            continue;
        }
        let Some(rel) = v.rel(c.table) else { continue };
        if !v.table_visible(rel)? {
            continue;
        }
        let fk = fk_of(c)?;
        // The PRIMARY KEY / UNIQUE constraint that owns the referenced index.
        let unique = v
            .snap
            .constraints_of(fk.ref_table)
            .into_iter()
            .find(|p| matches!(p.kind, ConstraintKind::PrimaryKey | ConstraintKind::Unique) && p.index == fk.ref_index);
        let (uc_catalog, uc_schema, uc_name) = match unique {
            Some(p) => (Some(v.database), Some(v.namespace(p.namespace)?), Some(p.name.as_str())),
            None => (None, None, None),
        };
        let mut b = RowBuilder::new(s);
        b.set("constraint_catalog", d::text(v.database))
            .set("constraint_schema", d::text(v.namespace(c.namespace)?))
            .set("constraint_name", d::text(&c.name))
            .set("unique_constraint_catalog", d::opt_text(uc_catalog))
            .set("unique_constraint_schema", d::opt_text(uc_schema))
            .set("unique_constraint_name", d::opt_text(uc_name))
            .set("match_option", d::text(fk.match_type.info_schema()))
            .set("update_rule", d::text(fk.on_update.sql()))
            .set("delete_rule", d::text(fk.on_delete.sql()));
        out.push(b.finish()?);
    }
    Ok(out)
}

fn constraint_column_usage_rows(env: &CatalogEnv) -> Result<Vec<Row>> {
    let v = Vis::new(env)?;
    let s = schema(relid::IS_CONSTRAINT_COLUMN_USAGE)?;
    let mut out = Vec::new();
    // Same order as the PG view's UNION ALL: CHECK, then NOT NULL, then PRIMARY KEY / UNIQUE /
    // FOREIGN KEY (for a FK, the REFERENCED table's columns).
    for c in v.snap.data().constraints.values() {
        if c.kind != ConstraintKind::Check || c.table == 0 {
            continue;
        }
        if let Some(rel) = v.table(c.table) {
            push_usage(&v, s, rel, &c.columns, c, &mut out)?;
        }
    }
    for c in v.snap.data().constraints.values() {
        if c.kind != ConstraintKind::NotNull || c.table == 0 {
            continue;
        }
        if let Some(rel) = v.table(c.table) {
            let attnums = &c.columns[..c.columns.len().min(1)];
            push_usage(&v, s, rel, attnums, c, &mut out)?;
        }
    }
    for c in v.snap.data().constraints.values() {
        match c.kind {
            ConstraintKind::PrimaryKey | ConstraintKind::Unique => {
                if let Some(rel) = v.table(c.table) {
                    push_usage(&v, s, rel, &c.columns, c, &mut out)?;
                }
            }
            ConstraintKind::ForeignKey => {
                let fk = fk_of(c)?;
                if let Some(rel) = v.table(fk.ref_table) {
                    push_usage(&v, s, rel, &fk.ref_columns, c, &mut out)?;
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

fn constraint_table_usage_rows(env: &CatalogEnv) -> Result<Vec<Row>> {
    let v = Vis::new(env)?;
    let s = schema(relid::IS_CONSTRAINT_TABLE_USAGE)?;
    let mut out = Vec::new();
    for c in v.snap.data().constraints.values() {
        // PRIMARY KEY / UNIQUE: the constrained table; FOREIGN KEY: the REFERENCED table.
        let table_oid = match c.kind {
            ConstraintKind::PrimaryKey | ConstraintKind::Unique => c.table,
            ConstraintKind::ForeignKey => fk_of(c)?.ref_table,
            _ => continue,
        };
        let Some(rel) = v.table(table_oid) else { continue };
        if !v.owner_usage(rel.owner)? {
            continue;
        }
        let mut b = RowBuilder::new(s);
        b.set("table_catalog", d::text(v.database))
            .set("table_schema", d::text(v.namespace(rel.namespace)?))
            .set("table_name", d::text(&rel.name))
            .set("constraint_catalog", d::text(v.database))
            .set("constraint_schema", d::text(v.namespace(c.namespace)?))
            .set("constraint_name", d::text(&c.name));
        out.push(b.finish()?);
    }
    Ok(out)
}

fn check_constraints_rows(env: &CatalogEnv) -> Result<Vec<Row>> {
    let v = Vis::new(env)?;
    let s = schema(relid::IS_CHECK_CONSTRAINTS)?;
    let mut out = Vec::new();
    // PG: the CHECK branch of the UNION ALL first, then the NOT NULL branch.
    for pass in [ConstraintKind::Check, ConstraintKind::NotNull] {
        for c in v.snap.data().constraints.values() {
            if c.kind != pass {
                continue;
            }
            let Some(owner) = constraint_owner(&v, c) else { continue };
            if !v.owner_usage(owner)? {
                continue;
            }
            let clause: Cow<str> = match c.kind {
                ConstraintKind::Check => v.env.list_stored(c.text_owner(), check_of(c)?),
                _ => {
                    // `<column> IS NOT NULL`, or `VALUE IS NOT NULL` for domains (no column).
                    let attname = if c.table != 0 {
                        c.columns
                            .first()
                            .and_then(|&a| v.snap.relation(c.table).and_then(|r| r.columns.iter().find(|col| col.attnum == a)))
                            .map(|col| col.name.as_str())
                            .unwrap_or("VALUE")
                    } else {
                        "VALUE"
                    };
                    Cow::Owned(format!("{attname} IS NOT NULL"))
                }
            };
            let mut b = RowBuilder::new(s);
            b.set("constraint_catalog", d::text(v.database))
                .set("constraint_schema", d::text(v.namespace(c.namespace)?))
                .set("constraint_name", d::text(&c.name))
                .set("check_clause", d::text(&clause));
            out.push(b.finish()?);
        }
    }
    Ok(out)
}

/// Registry slice.
pub static RELATIONS: &[&dyn VirtualRelation] = &[
    &IsTableConstraints,
    &IsKeyColumnUsage,
    &IsReferentialConstraints,
    &IsConstraintColumnUsage,
    &IsConstraintTableUsage,
    &IsCheckConstraints,
];

#[cfg(test)]
#[cfg(test)]
#[path = "is_constraints_tests.rs"]
mod tests;
