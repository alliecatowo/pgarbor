//! Partitioned tables: partition key validation and storage, partition bound checks
//! (`tablecmds.c` `ComputePartitionAttrs`, `partbounds.c` `check_new_partition_bound`,
//! `check_default_partition_contents`). Amendment pgarbor-catalog-09.
use super::alter_column::kind_plural;
use super::spec::*;
use crate::errors;
use crate::model::*;
use crate::partition::{self, PartitionBound, ResolvedBound};
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::names::format_type;
use pgarbor_types::TypeEnv;

/// Default operator class of `ty` for access method `am` (403 btree, 405 hash), following domains
/// and the string / enum / array pseudo families.
pub(crate) fn has_default_opclass(env: &dyn TypeEnv, ty: Oid, am: Oid) -> bool {
    let am_s = am.to_string();
    let lookup = |t: Oid| {
        let key = t.to_string();
        crate::builtin::OPCLASSES.rows.iter().any(|r| {
            r.get(1).copied().flatten() == Some(am_s.as_str())
                && r.get(6).copied().flatten() == Some(key.as_str())
                && r.get(7).copied().flatten() == Some("t")
        })
    };
    if lookup(ty) {
        return true;
    }
    let Some(info) = env.type_info(ty) else { return false };
    if info.basetype != 0 && info.basetype != ty {
        return has_default_opclass(env, info.basetype, am);
    }
    match info.category {
        b'S' => lookup(25),
        b'E' => lookup(3500),
        b'A' => lookup(2277),
        b'R' => lookup(3831),
        b'C' => lookup(2249),
        _ => false,
    }
}

impl<'a> CatalogTxn<'a> {
    /// Temporary relations may be created in the session's temp schema only.
    pub(crate) fn temp_namespace_allowed(&self, ns: Oid) -> bool {
        self.data().namespaces.get(&ns).is_some_and(|n| n.name.starts_with("pg_temp_"))
    }

    /// `PARTITION BY` checks over the final column list (PG `ComputePartitionAttrs`).
    pub(crate) fn check_partition_key_spec(&mut self, spec: &CreateTableSpec) -> Result<()> {
        let Some(key) = &spec.extra.partition_key else { return Ok(()) };
        let env = self.env()?;
        if key.strategy == b'l' && key.items.len() != 1 {
            return Err(PgError::new(
                SqlState::INVALID_OBJECT_DEFINITION,
                "cannot use \"list\" partition strategy with more than one column",
            ));
        }
        for item in &key.items {
            let ty = match &item.column {
                Some(name) => {
                    if super::common::SYSTEM_COLUMNS.iter().any(|(n, _)| n == name) {
                        return Err(PgError::new(
                            SqlState::INVALID_OBJECT_DEFINITION,
                            format!("cannot use system column \"{name}\" in partition key"),
                        ));
                    }
                    let Some(col) = spec.columns.iter().find(|c| &c.name == name) else {
                        return Err(PgError::new(
                            SqlState::UNDEFINED_COLUMN,
                            format!("column \"{name}\" named in partition key does not exist"),
                        ));
                    };
                    if col.generated.is_some() {
                        return Err(PgError::new(SqlState::INVALID_OBJECT_DEFINITION, "cannot use generated column in partition key")
                            .with_detail(format!("Column \"{name}\" is a generated column.")));
                    }
                    col.serial.map(|s| pgarbor_types::TypeId::of(s.type_oid())).unwrap_or(col.type_id)
                }
                None => {
                    if let Some(e) = &item.expr {
                        for d in &e.depends_on {
                            if d.class == ObjClass::Relation && d.oid == SELF_REL && d.sub_id > 0 {
                                if let Some(c) = spec.columns.get((d.sub_id - 1) as usize) {
                                    if c.generated.is_some() {
                                        return Err(PgError::new(
                                            SqlState::INVALID_OBJECT_DEFINITION,
                                            "cannot use generated column in partition key",
                                        )
                                        .with_detail(format!("Column \"{}\" is a generated column.", c.name)));
                                    }
                                }
                            }
                        }
                    }
                    item.expr_type.unwrap_or(pgarbor_types::TypeId::TEXT)
                }
            };
            let (am, am_name) = if key.strategy == b'h' { (405, "hash") } else { (403, "btree") };
            if !has_default_opclass(&env, ty.oid, am) {
                let t = format_type(&env, ty.oid, -1)?;
                return Err(PgError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!("data type {t} has no default operator class for access method \"{am_name}\""),
                )
                .with_hint(format!(
                    "You must specify a {am_name} operator class or define a default {am_name} operator class for the data type."
                )));
            }
        }
        Ok(())
    }

    /// Store the partition key and validate a new partition's bound against its siblings.
    pub(crate) fn finish_partitioning(&mut self, table: Oid, spec: &CreateTableSpec) -> Result<()> {
        if let Some(key) = &spec.extra.partition_key {
            let rel = self.data().relations.get(&table).cloned().ok_or_else(|| errors::cache_lookup_failed("relation", table))?;
            let mut columns = Vec::with_capacity(key.items.len());
            let mut exprs = Vec::new();
            let mut expr_types = Vec::new();
            let mut collations = Vec::with_capacity(key.items.len());
            let env = self.env()?;
            for item in &key.items {
                match (&item.column, &item.expr) {
                    (Some(name), _) => {
                        let col = rel.column_by_name(name).ok_or_else(|| errors::column_does_not_exist(name))?;
                        columns.push(col.attnum);
                        collations.push(item.collation.unwrap_or(col.collation));
                    }
                    (None, Some(e)) => {
                        columns.push(0);
                        exprs.push(Self::bind_self_deps(e, table));
                        let ty = item.expr_type.unwrap_or(pgarbor_types::TypeId::TEXT);
                        expr_types.push(ty);
                        collations.push(item.collation.unwrap_or_else(|| env.type_info(ty.oid).map_or(0, |t| t.collation)));
                    }
                    (None, None) => return Err(PgError::internal("empty partition key item")),
                }
            }
            let pk = PartitionKey { strategy: key.strategy, columns, exprs, expr_types, collations };
            self.update_relation(table, |r| {
                r.partition_key = Some(pk);
                Ok(())
            })?;
        }
        if let Some(p) = &spec.extra.partition_of {
            self.check_partition_bound(table, &spec.name, p.parent, &p.bound, &p.positions)?;
        }
        // Constraints written by this CREATE TABLE precede the partition key: check them now.
        self.check_partitioned_indexes(table)?;
        if let Some(p) = &spec.extra.partition_of {
            self.clone_parent_indexes(p.parent, table, true)?;
        }
        Ok(())
    }

    /// `check_partitioned_unique` for every index of `table`.
    pub(crate) fn check_partitioned_indexes(&mut self, table: Oid) -> Result<()> {
        let snap = self.snapshot()?;
        if let Some(rel) = snap.relation(table) {
            for index in snap.indexes_of(table) {
                self.check_partitioned_unique(rel, index)?;
            }
        }
        Ok(())
    }

    /// Validate `bound` of new partition `name` (OID `table`) under `parent`: the parent must be
    /// partitioned, the bound must not overlap a sibling, and an existing DEFAULT partition is
    /// re-validated (follow-up).
    pub(crate) fn check_partition_bound(
        &mut self,
        table: Oid,
        name: &str,
        parent: Oid,
        bound: &PartitionBound,
        positions: &partition::BoundPositions,
    ) -> Result<()> {
        let env = self.env()?;
        let prel = self.data().relations.get(&parent).cloned().ok_or_else(|| errors::cache_lookup_failed("relation", parent))?;
        if prel.kind != RelKind::PartitionedTable || prel.partition_key.is_none() {
            return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{}\" is not partitioned", prel.name)));
        }
        let types = partition::key_types(&prel);
        let new_bound = bound.resolve(&env, &types)?;
        let snap = self.snapshot()?;
        let mut existing: Vec<(String, ResolvedBound)> = Vec::new();
        let mut default_part: Option<Oid> = None;
        for (oid, b) in partition::partitions_of(&snap, parent)? {
            if oid == table {
                continue;
            }
            let n = snap.relation(oid).map(|r| r.name.clone()).unwrap_or_default();
            if b.is_default() {
                default_part = Some(oid);
            }
            existing.push((n, b.resolve(&env, &types)?));
        }
        partition::check_new_partition_bound(&env, &types, name, &new_bound, &existing, positions)?;
        if let (Some(def), false) = (default_part, bound.is_default()) {
            self.follow_up(FollowUp::ValidatePartitionRows { table: def, default_update: true });
        }
        Ok(())
    }

    /// ALTER TABLE `parent` ATTACH PARTITION `child` (PG `ATExecAttachPartition`).
    pub fn attach_partition(&mut self, parent: Oid, child: Oid, of: &PartitionOfSpec) -> Result<()> {
        let snap = self.snapshot()?;
        let prel = self.partition_cmd_relation(parent, "ATTACH PARTITION", &[RelKind::PartitionedTable])?;
        let crel = snap.relation(child).cloned().ok_or_else(|| errors::cache_lookup_failed("relation", child))?;
        if !matches!(crel.kind, RelKind::Table | RelKind::PartitionedTable) {
            return Err(errors::alter_action_not_supported("ATTACH PARTITION", &crel.name, kind_plural(crel.kind)));
        }
        self.require_owner(&ObjectAddress::relation(child))?;
        let wrong = |message: String| PgError::new(SqlState::WRONG_OBJECT_TYPE, message);
        if crel.partition_of.is_some() {
            return Err(wrong(format!("\"{}\" is already a partition", crel.name)));
        }
        if crel.of_type.is_some() {
            return Err(wrong("cannot attach a typed table as partition".into()));
        }
        if !crel.inherits.is_empty() {
            return Err(wrong("cannot attach inheritance child as partition".into()));
        }
        if child == parent || snap.inheritance_tree(child).contains(&parent) {
            return Err(PgError::new(SqlState::DUPLICATE_TABLE, "circular inheritance not allowed")
                .with_detail(format!("\"{}\" is already a child of \"{}\".", prel.name, crel.name)));
        }
        if crel.kind == RelKind::Table && !snap.inheritance_children(child).is_empty() {
            return Err(wrong("cannot attach inheritance parent as partition".into()));
        }
        match (prel.persistence == Persistence::Temp, crel.persistence == Persistence::Temp) {
            (false, true) => {
                return Err(wrong(format!(
                    "cannot attach a temporary relation as partition of permanent relation \"{}\"",
                    prel.name
                )))
            }
            (true, false) => {
                return Err(wrong(format!(
                    "cannot attach a permanent relation as partition of temporary relation \"{}\"",
                    prel.name
                )))
            }
            _ => {}
        }
        let mismatch = |message: String| PgError::new(SqlState::DATATYPE_MISMATCH, message);
        for c in crel.columns.iter().filter(|c| !c.dropped) {
            if c.identity.is_some() {
                return Err(PgError::new(
                    SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    format!("table \"{}\" being attached contains an identity column \"{}\"", crel.name, c.name),
                )
                .with_detail("The new partition may not contain an identity column."));
            }
            if prel.column_by_name(&c.name).is_none() {
                return Err(mismatch(format!(
                    "table \"{}\" contains column \"{}\" not found in parent \"{}\"",
                    crel.name, c.name, prel.name
                ))
                .with_detail("The new partition may contain only the columns present in parent."));
            }
        }
        for p in prel.columns.iter().filter(|c| !c.dropped) {
            let Some(c) = crel.column_by_name(&p.name) else {
                return Err(mismatch(format!("child table is missing column \"{}\"", p.name)));
            };
            if c.type_id != p.type_id {
                return Err(mismatch(format!("child table \"{}\" has different type for column \"{}\"", crel.name, p.name)));
            }
            if c.collation != p.collation {
                return Err(PgError::new(
                    SqlState::COLLATION_MISMATCH,
                    format!("child table \"{}\" has different collation for column \"{}\"", crel.name, p.name),
                ));
            }
            if p.not_null && !c.not_null {
                return Err(mismatch(format!(
                    "column \"{}\" in child table \"{}\" must be marked NOT NULL",
                    p.name, crel.name
                )));
            }
            match (p.generated.is_some(), c.generated.is_some()) {
                (true, false) => {
                    return Err(mismatch(format!("column \"{}\" in child table must be a generated column", p.name)))
                }
                (false, true) => {
                    return Err(mismatch(format!("column \"{}\" in child table must not be a generated column", p.name)))
                }
                _ if p.generated != c.generated => {
                    let word = |g| if g == Some(crate::model::GeneratedKind::Stored) { "STORED" } else { "VIRTUAL" };
                    return Err(mismatch(format!("column \"{}\" inherits from generated column of different kind", p.name))
                        .with_detail(format!("Parent column is {}, child column is {}.", word(p.generated), word(c.generated))))
                }
                _ => {}
            }
        }
        // Foreign keys of (or referencing) a partitioned table would have to be cloned or validated.
        if self.data().constraints.values().any(|c| {
            c.kind == ConstraintKind::ForeignKey
                && (c.table == parent || c.fk.as_ref().is_some_and(|f| f.ref_table == parent))
        }) {
            return Err(PgError::unimplemented("SQL-14", "ATTACH PARTITION to a table with foreign keys"));
        }
        if let Some(t) = snap.triggers_of(child).find(|t| t.row && (t.old_table.is_some() || t.new_table.is_some())) {
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!("trigger \"{}\" prevents table \"{}\" from becoming a partition", t.name, crel.name),
            )
            .with_detail("ROW triggers with transition tables are not supported on partitions."));
        }
        self.check_partition_bound(child, &crel.name, parent, &of.bound, &of.positions)?;
        let text = of.bound.to_sql(&partition::key_types(&prel));
        // PG `CreateInheritance`: the child's columns and constraints must match the parent's.
        self.merge_into_existing(&crel, &prel, true)?;
        self.update_relation(child, |r| {
            for c in r.columns.iter_mut().filter(|c| !c.dropped) {
                if let Some(p) = prel.column_by_name(&c.name) {
                    c.identity = p.identity;
                }
            }
            r.partition_of = Some((parent, text.clone()));
            Ok(())
        })?;
        self.clone_parent_indexes(parent, child, false)?;
        self.clone_row_triggers_to_partition(parent, child)?;
        self.follow_up(FollowUp::ValidatePartitionRows { table: child, default_update: false });
        Ok(())
    }

    /// An owned table that may take part in ATTACH / DETACH PARTITION.
    fn partition_cmd_relation(&mut self, oid: Oid, action: &str, allowed: &[RelKind]) -> Result<Relation> {
        let snap = self.snapshot()?;
        let (name, kind) = match snap.class_identity(oid) {
            Some((_, n, k)) => (n.to_string(), k),
            None => return Err(errors::cache_lookup_failed("relation", oid)),
        };
        self.require_owner(&ObjectAddress::relation(oid))?;
        match snap.relation(oid) {
            Some(r) if allowed.contains(&kind) => Ok(r.clone()),
            _ => Err(errors::alter_action_not_supported(action, &name, kind_plural(kind))),
        }
    }

    /// Queue the reference check for every foreign key pointing at `parent` or above it.
    fn check_partition_removal(&mut self, parent: Oid, child: Oid, child_name: &str) -> Result<()> {
        let snap = self.snapshot()?;
        let mut tables = vec![parent];
        tables.extend(snap.partition_ancestors(parent));
        for table in tables {
            let mut below: Vec<Oid> = partition::partitions_of(&snap, table)?.into_iter().map(|(c, _)| c).collect();
            let mut next = 0;
            while let Some(&p) = below.get(next) {
                next += 1;
                below.extend(partition::partitions_of(&snap, p)?.into_iter().map(|(c, _)| c));
            }
            below.sort_unstable();
            let n = below.iter().position(|t| *t == child).map_or(1, |i| i + 1);
            let mut keys: Vec<(Oid, Oid, String)> = Vec::new();
            for key in snap.foreign_keys_referencing(table) {
                if key.kind != ConstraintKind::ForeignKey || !key.enforced || key.parent != 0 {
                    continue;
                }
                let name = format!("{}_{n}", key.name);
                // The departing partition takes its derived copy of an ancestor's key with it, so
                // its rows have to be checked apart from the rows that stay.
                let derived = snap.constraints_of(child).into_iter().find(|c| c.parent == key.oid);
                if let Some(derived) = derived {
                    keys.push((child, derived.oid, name.clone()));
                }
                keys.push((key.table, key.oid, name));
            }
            for (table, constraint, name) in keys {
                let partition = child_name.to_string();
                self.follow_up(FollowUp::CheckPartitionRemoval { table, constraint, departed: child, partition, name });
            }
        }
        Ok(())
    }

    /// Take the parent's identity off `column` throughout a departing subtree. PG
    /// `ATExecDropIdentity` recurses depth first and fails on a table that does not have it, as one
    /// does that already existed below `top` when `top` was attached.
    fn drop_partition_identity(&mut self, top: Oid, column: &str) -> Result<()> {
        let snap = self.snapshot()?;
        let mut pending = vec![top];
        while let Some(oid) = pending.pop() {
            let rel = snap.relation(oid).ok_or_else(|| errors::cache_lookup_failed("relation", oid))?;
            if rel.column_by_name(column).is_none_or(|c| c.identity.is_none()) {
                return Err(PgError::new(
                    SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    format!("column \"{column}\" of relation \"{}\" is not an identity column", rel.name),
                ));
            }
            self.update_relation(oid, |r| {
                for c in r.columns.iter_mut().filter(|c| !c.dropped && c.name == column) {
                    c.identity = None;
                }
                Ok(())
            })?;
            pending.extend(partition::partitions_of(&snap, oid)?.into_iter().rev().map(|(c, _)| c));
        }
        Ok(())
    }

    /// `ALTER TABLE parent DETACH PARTITION child` (PG `ATExecDetachPartition`).
    pub fn detach_partition(&mut self, parent: Oid, child: Oid) -> Result<()> {
        let par = self.partition_cmd_relation(parent, "DETACH PARTITION", &[RelKind::PartitionedTable])?;
        let rel = self
            .snapshot()?
            .relation(child)
            .cloned()
            .ok_or_else(|| errors::cache_lookup_failed("relation", child))?;
        if rel.partition_of.as_ref().map(|(p, _)| *p) != Some(parent) {
            return Err(PgError::new(
                SqlState::UNDEFINED_TABLE,
                format!("relation \"{}\" is not a partition of relation \"{}\"", rel.name, par.name),
            ));
        }
        self.check_partition_removal(parent, child, &rel.name)?;
        let constraints: Vec<Oid> =
            self.snapshot()?.constraints_of(child).into_iter().filter(|k| k.inh_count > 0).map(|k| k.oid).collect();
        for oid in constraints {
            self.update_constraint(oid, |k| {
                k.inh_count = 0;
                k.is_local = true;
                k.parent = 0;
                Ok(())
            })?;
        }
        let indexes: Vec<Oid> =
            self.data().indexes.values().filter(|i| i.table == child && i.parent != 0).map(|i| i.oid).collect();
        for oid in indexes {
            self.update_index(oid, |i| {
                i.parent = 0;
                Ok(())
            })?;
        }
        self.drop_cloned_triggers(child)?;
        let shared: Vec<String> =
            par.columns.iter().filter(|c| !c.dropped && c.identity.is_some()).map(|c| c.name.clone()).collect();
        for column in &shared {
            self.drop_partition_identity(child, column)?;
        }
        self.update_relation(child, |r| {
            for c in r.columns.iter_mut().filter(|c| !c.dropped) {
                c.inh_count = 0;
                c.is_local = true;
            }
            r.inherits.retain(|p| *p != parent);
            r.partition_of = None;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::ddl::spec::*;
    use crate::env::CatalogEnv;
    use crate::model::*;
    use crate::testing;
    use pgarbor_common::{MemKv, Oid, PgError};
    use pgarbor_types::TypeId;

    fn table(name: &str, kind: RelKind) -> CreateTableSpec {
        let key = PartitionKeyItemSpec {
            column: Some("a".into()),
            expr: None,
            expr_type: None,
            collation: None,
        };
        CreateTableSpec {
            namespace: 2200,
            name: name.into(),
            owner: 10,
            kind,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("a", TypeId::INT4)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: CreateTableExtra {
                partition_key: (kind == RelKind::PartitionedTable)
                    .then(|| PartitionKeySpec { strategy: b'l', items: vec![key] }),
                ..Default::default()
            },
        }
    }

    /// A partitioned table `par`, a table `plain` and a view `v`, all of the bootstrap superuser.
    fn setup() -> (MemKv, CatalogEnv, [Oid; 3]) {
        let (mut kv, env) = testing::bootstrapped().unwrap();
        let view = ViewSpec {
            namespace: 2200,
            name: "v".into(),
            owner: 10,
            columns: vec![ColumnSpec::new("a", TypeId::INT4)],
            query: StoredExpr { sql: "SELECT 1 AS a".into(), ..Default::default() },
            or_replace: false,
            materialized: false,
            populated: true,
            check_option: None,
            if_not_exists: false,
            options: Vec::new(),
        };
        let (_, env) = testing::run(&mut kv, &env, |t| {
            t.create_table(&table("par", RelKind::PartitionedTable))?;
            t.create_table(&table("plain", RelKind::Table))?;
            t.create_view(&view).map(|_| ())
        })
        .unwrap();
        let oid = |n: &str| env.snapshot().user_relations().find(|r| r.name == n).unwrap().oid;
        let oids = [oid("par"), oid("plain"), oid("v")];
        (kv, env, oids)
    }

    fn attach_error(kv: &mut MemKv, env: &CatalogEnv, parent: Oid, child: Oid) -> PgError {
        let bound = crate::partition::PartitionBound::List(vec![Some("1".into())]);
        let of = PartitionOfSpec { parent, bound, positions: Default::default() };
        testing::run(kv, env, |t| t.attach_partition(parent, child, &of)).map(|_| ()).unwrap_err()
    }

    #[test]
    fn attach_partition_takes_only_tables() {
        let (mut kv, env, [par, plain, view]) = setup();
        for (parent, child, name) in [(par, view, "v"), (plain, par, "plain")] {
            let err = attach_error(&mut kv, &env, parent, child);
            assert_eq!(err.sqlstate.code(), "42809");
            assert_eq!(err.message, format!("ALTER action ATTACH PARTITION cannot be performed on relation \"{name}\""));
        }
    }

    #[test]
    fn attach_partition_needs_ownership_of_the_parent() {
        let (mut kv, env, [par, plain, _]) = setup();
        let role = CreateRoleSpec {
            name: "u".into(),
            superuser: false,
            inherit: true,
            create_role: false,
            create_db: false,
            can_login: false,
            replication: false,
            bypass_rls: false,
            conn_limit: -1,
            password: None,
            valid_until: None,
            in_roles: Vec::new(),
            members: Vec::new(),
            admins: Vec::new(),
        };
        let (_, env) = testing::run(&mut kv, &env, |t| {
            let user = t.create_role(&role)?;
            let mut child = table("child", RelKind::Table);
            child.owner = user;
            t.create_table(&child).map(|_| ())
        })
        .unwrap();
        let child = env.snapshot().user_relations().find(|r| r.name == "child").unwrap();
        let (child, user) = (child.oid, child.owner);
        let env = env.with_current_user(user, &Default::default()).unwrap();
        for (parent, name) in [(par, "par"), (plain, "plain")] {
            let err = attach_error(&mut kv, &env, parent, child);
            assert_eq!(err.sqlstate.code(), "42501");
            assert_eq!(err.message, format!("must be owner of table {name}"));
        }
    }
}
