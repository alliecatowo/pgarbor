//! CREATE TABLE. Lease CAT-11 (sonnet: many interacting pieces). PG sources:
//! `commands/tablecmds.c` (`DefineRelation`, `MergeAttributes`, `AddRelationNewConstraints` via
//! heap.c), `catalog/heap.c` (`heap_create_with_catalog`, `AddNewAttributeTuples`,
//! `StoreAttrDefault`, `CheckAttributeNamesTypes`), `parser/parse_utilcmd.c` (`transformColumnDefinition`:
//! serial and identity expansion, `generateSerialExtraStmts`), `catalog/pg_type.c` (`TypeCreate`,
//! `makeArrayTypeName`).
//!
//! ## Algorithm of [`CatalogTxn::create_table`]
//! 1. **Pre-checks (no writes):**
//!    - `spec.kind` must be `Table`; `PartitionedTable`, non-empty `inherits`, and
//!      `Persistence::Temp` -> `Err(PgError::unimplemented("CAT-11", "<what>"))` (partitioning,
//!      inheritance and temp schemas are later work).
//!    - `check_creatable_namespace`, `require_schema_create(namespace)`,
//!      `check_new_relation_name(namespace, name, if_not_exists)` (clash with relations -> 42P07;
//!      with types -> 42710; with `if_not_exists` -> NOTICE and `Ok(None)`).
//!    - `common::validate_column_specs`.
//!    - Constraint list sanity (`ConstraintSpec`): at most ONE primary key, else 42P16
//!      `multiple primary keys for table "t" are not allowed`; two constraints with the same
//!      explicit name -> 42710 `check constraint "c" already exists` for CHECKs
//!      (`errors::check_constraint_already_exists`), `constraint "c" for relation "t" already exists`
//!      otherwise; key columns must exist (42703 `column "x" named in key does not exist`,
//!      `errors::key_column_does_not_exist`); duplicate key columns -> 42701 `column "a" appears twice
//!      in unique constraint` / `primary key constraint` (`errors::column_appears_twice`).
//! 2. **OIDs and names:** table OID, rowtype OID, array type OID (all `new_oid`). The array type name
//!    is `naming::choose_array_type_name(snapshot, ns, name, &[])` (stored in
//!    `Relation::array_type_name` only when not canonical).
//! 3. **Columns** (attnum = position + 1; column count <= 1600): collation = explicit or the type's
//!    `TypeInfo::collation` (via `env.type_info`); `ndims` copied.
//!    - `serial`: the column type is `serial.type_oid()`, NOT NULL (+ constraint), default
//!      `nextval('<seq>'::regclass)` where `<seq>` = `naming::choose_relation_name(snapshot, ns,
//!      table, Some(col), "seq", &chosen)` (`t_id_seq`); the sequence is created with
//!      `Sequence{type_oid = column type, owned_by = (table, attnum), identity = false}` (AUTO
//!      dependency on the column) and `SequenceOptions::default()`. The default's `StoredExpr` is
//!      `nextval('t_id_seq'::regclass)` with `depends_on = [ObjectAddress::relation(seq)]`
//!      (regclass literal printed schema-qualified only if the sequence's schema is not visible in
//!      the creating session's search_path - PG prints the literal at deparse time; PGArbor fixes the
//!      text at creation: documented divergence, see contracts/crates/pgarbor-catalog.md).
//!    - `identity`: `Column::identity = Some(Identity{kind, sequence})`, NOT NULL (+ constraint
//!      `t_d_not_null`), no default; sequence `t_d_seq` with `identity = true` and the user's
//!      `SequenceOptions` (`ddl::sequence` validates; identity sequences take their type from the
//!      column unless `AS` given).
//!    - `generated`: `Column::generated = Some(kind)` and the expression stored in `Column::default`
//!      (`ColumnDefault{oid: new_oid, expr}`), as PG stores it in pg_attrdef.
//!    - plain `default`: `ColumnDefault{oid: new_oid, expr: bind_self_deps(expr, table_oid)}`.
//!    - `not_null`: `Column::not_null = true` and a `NotNull` constraint named
//!      `<table>_<col>_not_null` (or the given `CONSTRAINT name NOT NULL`).
//!
//!    The rowtype of the table is implicit: `Relation::{rowtype, array_type}` hold the OIDs and
//!    `CatalogSnapshot::build` derives the pg_type rows.
//! 4. Build and `put` the `Relation` (kind Table, owner, persistence, options, `view = None`,
//!    `replica_identity = Default`).
//! 5. **Sequences** for serial/identity columns are created AFTER the table row exists (their
//!    `owned_by` must reference it) with `create_sequence` (in column order); then
//!    `update_relation` sets `Column::identity.sequence`. Each sequence queues
//!    `FollowUp::CreateSequenceState`.
//! 6. **Constraints** in PG's creation order: all CHECKs (in spec order), then NOT NULL constraints
//!    (columns in attnum order: explicit/implicit/identity/serial, then PRIMARY KEY columns that
//!    lack one - oracle: `create table t(id int primary key)` creates `t_id_not_null` too), then
//!    PRIMARY KEY / UNIQUE (each creates its backing index), then FOREIGN KEYs. Implemented by
//!    `CatalogTxn::add_constraints_to_new_table` (ddl::constraint, lease CAT-12) which this function
//!    calls once.
//! 7. Records `created` for the table, sequences, indexes, constraints (via the callee) and returns
//!    [`CreatedTable`]. No `BuildIndex`/validation follow-ups: the table is empty.
//!
//! ## Oracle-verified details (PG 18.6)
//! - Objects created for `create table t(id serial primary key, a int not null, b text unique,
//!   c int check (c>0), d int generated always as identity, e int generated always as (a*2) stored,
//!   f int references t(id) on delete cascade)`:
//!   relations `t_id_seq` (S), `t_d_seq` (S), `t` (r), `t_pkey` (i), `t_b_key` (i); constraints
//!   `t_c_check` (c, conkey {4}), `t_id_not_null`, `t_a_not_null`, `t_d_not_null` (n), `t_pkey` (p),
//!   `t_b_key` (u), `t_f_fkey` (f); `attnotnull`: id, a, d true; e false (generated column not
//!   NOT NULL); `attidentity` d = 'a'; `attgenerated` e = 's'.
//! - Errors: duplicate column `column "a" specified more than once` (42701); `xmin` as a column
//!   name -> 42701 `column name "xmin" conflicts with a system column name`; unknown referenced
//!   table is the binder's 42P01.
use super::spec::*;
use crate::errors;
use crate::model::*;
use crate::naming::{self, IndexKeySource};
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::physical::{needs_toast_table, StoredColumn};
use std::collections::{HashMap, HashSet};

#[path = "table_create.rs"]
mod table_create;
#[cfg(test)]
use pgarbor_types::TypeId;
#[cfg(test)]
use table_create::regclass_literal;

/// Pure statement-level sanity checks of the constraint list (module docs, step 1).
fn validate_constraint_list(table: &str, columns: &[ColumnSpec], constraints: &[ConstraintSpec]) -> Result<()> {
    let col_exists = |n: &str| columns.iter().any(|c| c.name == n);
    let mut pk_seen = false;
    // Each name with the column it is the not-null constraint of: one column's not-null clauses merge.
    let mut names: HashMap<&str, Option<&str>> = HashMap::new();
    for c in columns {
        if let Some(Some(n)) = &c.not_null {
            names.insert(n.as_str(), Some(c.name.as_str()));
        }
    }
    for c in constraints {
        match &c.kind {
            ConstraintSpecKind::UsingIndex { .. } => {
                return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "cannot use an existing index in CREATE TABLE"));
            }
            ConstraintSpecKind::PrimaryKey { columns: cols, include } => {
                if pk_seen {
                    return Err(errors::multiple_primary_keys(table));
                }
                pk_seen = true;
                check_key_columns(&col_exists, cols, include, "primary key constraint")?;
            }
            ConstraintSpecKind::Unique { columns: cols, include, .. } => {
                check_key_columns(&col_exists, cols, include, "unique constraint")?;
            }
            ConstraintSpecKind::ForeignKey { columns: cols, delete_set_columns, .. } => {
                for n in cols.iter().chain(delete_set_columns.iter()) {
                    if super::common::is_system_column_name(n) {
                        return Err(errors::fk_system_column());
                    }
                    if !col_exists(n) {
                        return Err(PgError::new(
                            SqlState::UNDEFINED_COLUMN,
                            format!("column \"{n}\" referenced in foreign key constraint does not exist"),
                        ));
                    }
                }
            }
            ConstraintSpecKind::NotNull { column, .. } => {
                if !col_exists(column) {
                    return Err(errors::key_column_does_not_exist(column));
                }
            }
            ConstraintSpecKind::Check { .. } => {}
            ConstraintSpecKind::Exclusion { .. } => {}
        }
        if let Some(n) = &c.name {
            let not_null_of = match &c.kind {
                ConstraintSpecKind::NotNull { column, .. } => Some(column.as_str()),
                _ => None,
            };
            let taken = names.insert(n.as_str(), not_null_of);
            if taken.is_some_and(|other| other.is_none() || other != not_null_of) {
                return Err(if matches!(c.kind, ConstraintSpecKind::Check { .. }) {
                    errors::check_constraint_already_exists(n)
                } else {
                    errors::constraint_already_exists(n, table)
                });
            }
        }
    }
    Ok(())
}

fn check_key_columns(
    col_exists: &dyn Fn(&str) -> bool,
    cols: &[String],
    include: &[String],
    what: &str,
) -> Result<()> {
    let mut seen: HashSet<&str> = HashSet::new();
    for n in cols.iter().chain(include.iter()) {
        if !col_exists(n) {
            return Err(errors::key_column_does_not_exist(n));
        }
    }
    for n in cols {
        if !seen.insert(n.as_str()) {
            return Err(errors::column_appears_twice(n, what));
        }
    }
    Ok(())
}

impl<'a> CatalogTxn<'a> {
    /// CREATE TABLE (module docs). `Ok(None)` only for `IF NOT EXISTS` on an existing relation.
    // CONTRACT
    pub fn create_table(&mut self, spec: &CreateTableSpec) -> Result<Option<CreatedTable>> {
        // 1. pre-checks
        match spec.kind {
            RelKind::Table | RelKind::PartitionedTable | RelKind::ForeignTable => {}
            _ => return Err(PgError::internal("CREATE TABLE with a non-table relation kind")),
        }
        if spec.kind == RelKind::PartitionedTable && spec.extra.partition_key.is_none() {
            return Err(PgError::internal("partitioned table without a partition key"));
        }
        // PG `DefineRelation`: a foreign table cannot join a parent that has a unique or primary index.
        if let Some(p) = spec.extra.partition_of.as_ref().filter(|_| spec.kind == RelKind::ForeignTable) {
            let parent_oid = p.parent;
            if self.data.indexes.values().any(|i| i.table == parent_oid && (i.unique || i.primary)) {
                let name = self.data.relations.get(&parent_oid).map_or_else(String::new, |r| r.name.clone());
                return Err(PgError::new(
                    SqlState::WRONG_OBJECT_TYPE,
                    format!("cannot create foreign partition of partitioned table \"{name}\""),
                )
                .with_detail(format!("Table \"{name}\" contains indexes that are unique.")));
            }
        }
        self.ensure_temp_namespace(spec.namespace)?;
        if spec.persistence == Persistence::Temp && !self.temp_namespace_allowed(spec.namespace) {
            return Err(PgError::unimplemented("CAT-11", "temporary tables"));
        }
        self.check_creatable_namespace(spec.namespace, &spec.name)?;
        self.require_schema_create(spec.namespace)?;
        if !self.check_new_relation_name(spec.namespace, &spec.name, spec.if_not_exists)? {
            return Ok(None);
        }
        // A statement that starts again because of a concurrent change must not have written anything.
        let settings = &self.tablespaces;
        if !settings.default.is_empty()
            || !settings.temporary.is_empty()
            || spec.constraints.iter().any(|c| c.index_tablespace.is_some())
        {
            self.store.lock_shared()?;
        }
        let parent = spec.extra.partition_of.as_ref().and_then(|p| self.data.relations.get(&p.parent));
        let inherited = parent.map_or(0, |p| p.tablespace);
        let partitioned = spec.kind == RelKind::PartitionedTable;
        let tablespace =
            self.place_relation(spec.extra.tablespace.as_deref(), inherited, spec.persistence, partitioned)?;
        // Foreign tables have no storage here.
        let tablespace = if spec.kind == RelKind::ForeignTable { 0 } else { tablespace };
        // Inheritance / PARTITION OF: merge the parents' columns (inherit.rs).
        let merged = if Self::create_parents(spec).is_empty() { None } else { Some(self.merge_attributes(spec)?) };
        let merged_spec;
        let spec: &CreateTableSpec = match &merged {
            Some(m) => {
                let pmap = |p: i16| -> Option<i16> { m.position_map.get((p - 1) as usize).copied() };
                let mut s = spec.clone();
                s.columns = m.columns.clone();
                for c in s.constraints.iter_mut() {
                    if let ConstraintSpecKind::Check { expr, .. } = &mut c.kind {
                        *expr = super::inherit::remap_expr(expr, SELF_REL, SELF_REL, &pmap);
                    }
                }
                for e in s.extra.like_objects.iter_mut().flat_map(LikeObject::exprs_mut) {
                    *e = super::inherit::remap_expr(e, SELF_REL, SELF_REL, &pmap);
                }
                merged_spec = s;
                &merged_spec
            }
            None => spec,
        };
        self.check_partition_key_spec(spec)?;
        if let Some(composite) = spec.extra.of_type {
            self.require_type_usage(composite)?;
        }
        let env = self.env()?;
        super::common::validate_column_specs(&env, &spec.name, &spec.columns)?;
        for c in &spec.columns {
            self.require_type_usage(c.type_id.oid)?;
        }
        validate_constraint_list(&spec.name, &spec.columns, &spec.constraints)?;
        for c in &spec.columns {
            if c.identity.is_some() {
                let t = c.serial.map(|s| s.type_oid()).unwrap_or(c.type_id.oid);
                if !matches!(t, 21 | 23 | 20) {
                    return Err(PgError::new(
                        SqlState::INVALID_PARAMETER_VALUE,
                        "identity column type must be smallint, integer, or bigint",
                    ));
                }
            }
        }

        // 2. OIDs and names
        let ns = spec.namespace;
        // PG creates the sequences of serial and identity columns before the table (transformCreateStmt
        // queues their CREATE SEQUENCE ahead of CREATE TABLE), so their OIDs come first.
        let seq_count = spec.columns.iter().filter(|c| c.serial.is_some() || c.identity.is_some()).count();
        let seq_oids: Vec<Oid> = std::iter::repeat_with(|| self.new_oid()).take(seq_count).collect::<Result<_>>()?;
        let table_oid = self.new_oid()?;
        let rowtype = self.new_oid()?;
        let array_type = self.new_oid()?;
        let snap = self.snapshot()?;
        let arr_name = naming::choose_array_type_name(&snap, ns, &spec.name, &[])?;
        let array_type_name = if arr_name == naming::array_type_name(&spec.name) { None } else { Some(arr_name) };

        // 3. columns
        let table_create::BuiltColumns { columns, plans, notnull_cols } =
            self.build_table_columns(&env, &snap, spec, table_oid, rowtype)?;

        let access_method = self.new_table_access_method(
            spec.extra.access_method.as_deref(),
            spec.extra.partition_of.as_ref().map(|p| p.parent),
            spec.kind == RelKind::PartitionedTable,
        )?;

        // 4. the relation row. NOT NULL flags are set by the constraint creator (and re-asserted below).
        self.put(CatalogObject::Relation(Relation { filenode: 0,
    detach_pending: false, had_subclass: false, had_index: false, had_trigger: false, system_acls: Vec::new(),
            oid: table_oid,
            name: spec.name.clone(),
            namespace: ns,
            kind: spec.kind,
            owner: spec.owner,
            persistence: spec.persistence,
            columns,
            rowtype,
            array_type,
            array_type_name,
            options: spec.options.clone(),
            acl: None,
            replica_identity: ReplicaIdentity::Default,
            on_commit: spec.extra.on_commit,
            row_security: false,
            force_row_security: false,
            toast: None,
            policies: Vec::new(),
            rules: Vec::new(),
            foreign: None,
            view: None,
            partition_key: None,
            partition_of: None,
            of_type: spec.extra.of_type,
            access_method,
            inherits: Vec::new(),
            tablespace,
        }))?;
        self.record_created(ObjectAddress::relation(table_oid));
        if let Some(foreign) = &spec.extra.foreign {
            self.attach_foreign_table(table_oid, foreign)?;
        }
        self.ensure_toast(table_oid)?;

        // 5. sequences
        let sequences = self.create_column_sequences(table_oid, spec, &seq_oids, &plans)?;

        // 6. constraints in PG order: CHECKs, NOT NULLs, PRIMARY KEY / UNIQUE, FOREIGN KEYs
        let constraints = self.apply_new_table_constraints(table_oid, spec, &notnull_cols, merged.as_ref())?;

        // 7. result
        let indexes: Vec<Oid> =
            self.data().indexes.values().filter(|ix| ix.table == table_oid).map(|ix| ix.oid).collect();
        Ok(Some(CreatedTable { table: table_oid, sequences, indexes, constraints }))
    }

    /// Give a table or materialized view whose rows may be too long for a page a TOAST table (PG
    /// `NewRelationCreateToastTable`, `AlterTableCreateToastTables`). It keeps it when the columns change.
    pub fn ensure_toast(&mut self, relation: Oid) -> Result<()> {
        let Some(rel) = self.data().relations.get(&relation) else { return Ok(()) };
        let stores = matches!(rel.kind, RelKind::Table | RelKind::MatView);
        if !stores || rel.toast.is_some() {
            return Ok(());
        }
        let columns: Vec<StoredColumn> = rel
            .columns
            .iter()
            .filter(|c| !c.dropped && c.generated != Some(GeneratedKind::Virtual))
            .map(|c| StoredColumn { storage: c.storage, ..StoredColumn::from(c.type_id) })
            .collect();
        if !needs_toast_table(&self.env()?, &columns)? {
            return Ok(());
        }
        let toast = crate::model::relation::ToastTable { table: self.new_oid()?, index: self.new_oid()?, table_filenode: 0, index_filenode: 0, name: None, index_name: None, acl: None, column_acls: Vec::new() };
        self.update_relation(relation, |r| {
            r.toast = Some(toast);
            Ok(())
        })
    }

    /// After a table rewrite (PG `make_new_heap` / `NewRelationCreateToastTable`), remove the TOAST
    /// table if no live non-virtual column requires one anymore.
    pub fn drop_unneeded_toast(&mut self, relation: Oid) -> Result<()> {
        let Some(rel) = self.data().relations.get(&relation) else { return Ok(()) };
        let Some(toast) = rel.toast.clone() else { return Ok(()) };
        let stores = matches!(rel.kind, RelKind::Table | RelKind::MatView);
        if !stores {
            return Ok(());
        }
        let columns: Vec<StoredColumn> = rel
            .columns
            .iter()
            .filter(|c| !c.dropped && c.generated != Some(GeneratedKind::Virtual))
            .map(|c| StoredColumn { storage: c.storage, ..StoredColumn::from(c.type_id) })
            .collect();
        if needs_toast_table(&self.env()?, &columns)? {
            return Ok(());
        }
        self.clear_descriptions(ObjClass::Relation.classid(), toast.table)?;
        self.clear_descriptions(ObjClass::Relation.classid(), toast.index)?;
        self.update_relation(relation, |r| {
            r.toast = None;
            Ok(())
        })
    }

    /// The constraints and indexes copied by LIKE clauses, with their comments (PG `expandTableLikeClause`).
    /// Returns the created constraint OIDs.
    fn create_like_objects(&mut self, table: Oid, objects: &[LikeObject]) -> Result<Vec<Oid>> {
        let mut constraints = Vec::new();
        for o in objects {
            let mut o = o.clone();
            for e in o.exprs_mut() {
                *e = CatalogTxn::bind_self_deps(e, table);
            }
            let commented = match &mut o.source {
                LikeObjectSource::Constraint(c) => {
                    let rel = self.data().relations.get(&table).map(|r| r.name.clone()).unwrap_or_default();
                    if let Some(name) = &c.name
                        && self.data().constraints.values().any(|x| x.table == table && &x.name == name) {
                            return Err(errors::constraint_already_exists(name, &rel));
                        }
                    let created = self.add_constraints_to_new_table(table, std::slice::from_ref(c))?;
                    constraints.extend(created.iter().copied());
                    // A primary key also creates NOT NULL constraints, before itself.
                    created.last().map(|oid| match self.data().constraints.get(oid) {
                        Some(k) if k.index != 0 => ObjectAddress::relation(k.index),
                        _ => ObjectAddress::constraint(*oid),
                    })
                }
                LikeObjectSource::Statistics { kinds, columns, exprs, expr_types } => {
                    Some(self.create_like_statistics(table, kinds, columns, exprs, expr_types)?)
                }
                LikeObjectSource::Index(ix) => {
                    ix.table = table;
                    let sources: Vec<IndexKeySource> = ix
                        .keys
                        .iter()
                        .map(|k| match (&k.column, &k.expr_func_name) {
                            (Some(c), _) => IndexKeySource::Column(c.clone()),
                            (None, Some(f)) => IndexKeySource::FunctionCall(f.clone()),
                            (None, None) => IndexKeySource::Expression,
                        })
                        .chain(ix.include.iter().map(|c| IndexKeySource::Column(c.clone())))
                        .collect();
                    let names = naming::choose_index_column_names(&sources)?;
                    let snap = self.snapshot()?;
                    let rel = snap.relation(table).ok_or_else(|| errors::cache_lookup_failed("relation", table))?;
                    ix.name =
                        Some(naming::choose_index_name(&snap, rel.namespace, &rel.name, &names, false, false, &[])?);
                    let index = self.create_index_internal(ix, None, false, true)?;
                    self.con_record_index_created(index);
                    Some(ObjectAddress::relation(index))
                }
            };
            if let (Some(addr), Some(text)) = (commented, &o.comment) {
                self.comment_on(&addr, Some(text))?;
            }
        }
        Ok(constraints)
    }

    fn apply_like_comments(&mut self, table: Oid, comments: &[LikeComment]) -> Result<()> {
        for c in comments {
            let snap = self.snapshot()?;
            let (addr, text) = match c {
                LikeComment::Column { name, text } => {
                    let col = snap.relation(table).and_then(|r| r.column_by_name(name)).map(|c| c.attnum);
                    let attnum = col.ok_or_else(|| errors::column_does_not_exist(name))?;
                    (ObjectAddress::column(table, attnum), text)
                }
                LikeComment::Constraint { name, text } => {
                    let con = snap.constraints_of(table).into_iter().find(|c| &c.name == name).map(|c| c.oid);
                    let oid = con.ok_or_else(|| {
                        let rel = snap.relation(table).map(|r| r.name.as_str()).unwrap_or_default();
                        errors::constraint_does_not_exist(name, rel)
                    })?;
                    (ObjectAddress::constraint(oid), text)
                }
            };
            self.comment_on(&addr, Some(text))?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "table_tests.rs"]
mod tests;
