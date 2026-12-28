//! CREATE INDEX, ALTER INDEX (rename, options), index-name selection. Lease CAT-13. PG sources:
//! `commands/indexcmds.c` (`DefineIndex`, `ComputeIndexAttrs`, `ResolveOpClass`,
//! `GetDefaultOpClass`), `catalog/index.c` (`index_create`, `index_constraint_create`),
//! `commands/tablecmds.c` (`RenameRelation`).
//!
//! [`CatalogTxn::create_index`] is the user-facing CREATE INDEX; constraint-owned indexes (PRIMARY
//! KEY / UNIQUE) are created by `ddl::constraint` through the lower-level
//! [`CatalogTxn::create_index_internal`] which this file also owns.
//!
//! ## `create_index` checks (PG order), all 42xxx unless noted
//! - target must be a table or matview (partitioned later): a view/sequence/composite type ->
//!   42809 `cannot create index on relation "v"` DETAIL `This operation is not supported for views.`
//!   (`errors::operation_not_supported_for`; plural words from `RelKind`: views, sequences, composite
//!   types, indexes, foreign tables); system catalogs -> 42501 `permission denied: "pg_class" is a system catalog`;
//!   must be table owner (`require_owner`) - PG also allows MAINTAIN privilege holders? No: owner
//!   only for CREATE INDEX.
//! - method: the capabilities and the operator classes PGArbor implements per method are in
//!   [`crate::index_am`]; an operator class without an implementation is 0A000 (the binder maps
//!   unknown method names to `errors::access_method_does_not_exist`, 42704).
//! - more than 32 key+include columns -> 54011 `errors::too_many_index_columns`.
//! - each key: column must exist (42703 `column "x" does not exist`, NOT the "named in key" wording
//!   used for constraints; dropped columns are not found; system columns resolve (`xmin` ->
//!   attnum -2 of type xid) and then fail on the opclass lookup below: oracle `create index on t(xmin)` ->
//!   42704 `data type xid has no default operator class for access method "btree"`); expression keys need `expr`/`expr_type`;
//!   `opclass` explicit or default btree opclass for the key type (family table:
//!   `builtin::OPCLASSES` rows with `opcdefault = true` and `opcintype`, binary-coercible matches:
//!   enums use `enum_ops` 3522, arrays `array_ops` 397, records `record_ops` 2994; domains use their
//!   base type's opclass) else 42704 `errors::no_default_opclass(type, "btree")`.
//!   Collation: explicit, else the column's collation; for a non-collatable type an explicit one is
//!   rejected: 42804 `collations are not supported by type integer` (oracle).
//! - INCLUDE columns: must exist (plain columns only). Overlap with key columns is ALLOWED (oracle:
//!   `create index on t(a) include (a)` creates `t_a_a1_idx`): PG derives index attribute names over
//!   key columns AND include columns together (`ChooseIndexColumnNames(allIndexParams)`), so pass
//!   all of them (`a`, `a1`) to `naming::choose_index_column_names` / `choose_index_name`.
//! - UNIQUE/`nulls_not_distinct` copied. Partial `predicate` stored as `StoredExpr`.
//! - name: explicit (must be free in the table's namespace: 42P07 `relation "i" already exists`, or
//!   `if_not_exists` NOTICE `relation "i" already exists, skipping` + `Ok(None)`), else
//!   `naming::choose_index_name` with `naming::choose_index_column_names` (e.g. `zz_p_a_idx`,
//!   `t_lower_idx`, `t_expr_expr1_idx`).
//! Stores `Index{oid, name, namespace = table's, table, owner = table owner, method, keys, n_key_columns,
//! unique, primary=false, immediate = true, valid = true, constraint = None, ...}` where each
//! `IndexKey.name` comes from `choose_index_column_names`, `type_id` from the column (typmod kept) or
//! `expr_type`, `opclass`/`collation` resolved, `nulls_first` = explicit or `descending` (PG
//! default NULLS FIRST iff DESC). Queues `FollowUp::BuildIndex{index, table}` (the table may hold
//! rows) and records `created`.
//!
//! ## `rename_index`
//! ALTER INDEX i RENAME TO j: owner of the table; new name free (42P07); the index must not be
//! constraint-owned? PG allows renaming a constraint index and ALSO renames the constraint
//! (`index_rename` -> `RenameConstraintById` when `indisunique`... the constraint is renamed too).
//! Implement: if `Index::constraint` is Some, rename the constraint to the same name.
use crate::builtin::PG_TOAST_NAMESPACE;
use crate::model::ToastTable;
use super::common::system_column_attnum;
use super::spec::*;
use crate::builtin;
use crate::env::CatalogEnv;
use crate::errors;
use crate::index_am;
use crate::model::*;
use crate::naming::{self, IndexKeySource};
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::{TypeEnv, TypeId};

/// Type OIDs of the system columns (`tid`, `xid`, `cid`, `oid`).
const TID: Oid = 27;
const XID: Oid = 28;
const CID: Oid = 29;
const OID_TYPE: Oid = 26;
/// `pg_class`, the catalog a comment on an index belongs to.
const PG_CLASS: Oid = 1259;
/// PG INDEX_MAX_KEYS.
const INDEX_MAX_KEYS: usize = 32;

/// A column of the indexed table as the index sees it.
struct ColRef {
    attnum: i16,
    name: String,
    type_id: TypeId,
    collation: Oid,
}

/// One resolved index attribute before its name is chosen.
struct PreKey {
    column: Option<i16>,
    expr: Option<StoredExpr>,
    type_id: TypeId,
    collation: Oid,
    expr_collation: Oid,
    opclass: Oid,
    opclass_options: Vec<(String, String)>,
    descending: bool,
    nulls_first: bool,
    source: IndexKeySource,
}

impl<'a> CatalogTxn<'a> {
    /// CREATE [UNIQUE] INDEX (module docs). `Ok(None)` for `IF NOT EXISTS` skip.
    // CONTRACT
    pub fn create_index(&mut self, spec: &IndexSpec) -> Result<Option<Oid>> {
        let env = self.env()?;
        let rel = relation_of(&env, spec.table)?;
        match rel.kind {
            RelKind::Table | RelKind::MatView => {}
            RelKind::PartitionedTable if spec.concurrently => {
                return Err(PgError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    format!("cannot create index on partitioned table \"{}\" concurrently", rel.name),
                ));
            }
            RelKind::PartitionedTable => {}
            RelKind::Toast => return Err(errors::system_catalog_permission(&rel.name)),
            other => {
                return Err(errors::operation_not_supported_for(
                    &format!("cannot create index on relation \"{}\"", rel.name),
                    relkind_plural(other),
                ));
            }
        }
        if rel.is_virtual() {
            return Err(errors::system_catalog_permission(&rel.name));
        }
        self.require_owner(&ObjectAddress::relation(rel.oid))?;
        if spec.keys.is_empty() {
            return Err(PgError::internal("CREATE INDEX without key columns"));
        }
        if spec.keys.len() + spec.include.len() > INDEX_MAX_KEYS {
            return Err(errors::too_many_index_columns());
        }
        let tablespace = self.place_index(&rel, spec.tablespace.as_deref())?;
        self.require_create_for_indexes(&rel)?;
        let options = match index_am::vector_am_of(&env, spec.user_am) {
            Some(am) => index_am::validate_vector_options(am, &spec.options)?,
            None => index_am::validate_options(spec.method, &spec.options)?,
        };
        let (keys, n_key) = resolve_index_keys(&env, &rel, spec)?;
        let snap = env.snapshot();
        let name = match &spec.name {
            Some(n) => {
                if snap.class_in_namespace(rel.namespace, n).is_some() {
                    if spec.if_not_exists {
                        self.notice(errors::relation_already_exists_skipping(n));
                        return Ok(None);
                    }
                    return Err(errors::relation_already_exists(n));
                }
                n.clone()
            }
            None => {
                let cols: Vec<String> = keys.iter().map(|k| k.name.clone()).collect();
                naming::choose_index_name(snap, rel.namespace, &rel.name, &cols, false, false, &[])?
            }
        };
        let oid = self.write_index(&rel, spec, name, keys, n_key, None, false, true, options, tablespace)?;
        self.record_created(ObjectAddress::relation(oid));
        if rel.kind == RelKind::PartitionedTable && spec.only {
            self.leave_index_unpropagated(oid)?;
        } else if rel.kind == RelKind::PartitionedTable {
            self.propagate_created_index(oid)?;
        } else {
            self.follow_up(FollowUp::BuildIndex { index: oid, table: rel.oid });
        }
        Ok(Some(oid))
    }

    /// The owner of `rel` also needs CREATE on its schema to give it an index (PG `DefineIndex`,
    /// `check_rights`). A partition needs it only where it gets a new index, which
    /// `clone_index_to_partition` checks: a partition that already has a matching index is adopted.
    pub(crate) fn require_create_for_indexes(&mut self, rel: &Relation) -> Result<()> {
        self.require_schema_create(rel.namespace)
    }

    /// `indisvalid` of `index`: an invalid index is catalogued but neither used nor maintained.
    // CONTRACT
    pub fn set_index_valid(&mut self, index: Oid, valid: bool) -> Result<()> {
        self.update_index(index, |i| {
            i.valid = valid;
            i.state = IndexState::Unready;
            Ok(())
        })
    }

    /// The first step of a concurrent drop (PG `INDEX_DROP_CLEAR_VALID`): queries stop using `index`, and it stays
    /// maintained, and so a unique one enforced, for as long as it was.
    pub fn clear_index_valid(&mut self, index: Oid) -> Result<()> {
        self.update_index(index, |i| {
            if i.valid {
                (i.valid, i.state) = (false, IndexState::Ready);
            }
            Ok(())
        })
    }

    /// Move an index that is not valid to another stage of its concurrent build or removal (PG
    /// `index_set_state_flags`).
    pub fn set_index_state(&mut self, index: Oid, state: IndexState) -> Result<()> {
        self.update_index(index, |i| {
            if i.valid {
                return Err(PgError::internal(format!("index \"{}\" is valid", i.name)));
            }
            i.state = state;
            Ok(())
        })
    }

    /// First step of REINDEX CONCURRENTLY (PG `index_concurrently_create_copy`): an invalid index like
    /// `index`, named after it with the suffix `_ccnew`. It backs no constraint, but defers the check for
    /// duplicates like `index`.
    pub fn copy_index(&mut self, index: Oid) -> Result<Oid> {
        let env = self.env()?;
        let source = index_of(&env, index)?;
        let name = naming::choose_relation_name(env.snapshot(), source.namespace, &source.name, None, "ccnew", &[])?;
        let oid = self.new_oid()?;
        self.put(CatalogObject::Index(Index {
            oid,
            name,
            primary: false,
            exclusion: false,
            clustered: false,
            valid: false,
            state: IndexState::Unready,
            replident: false,
            constraint: None,
            parent: 0,
            // It has storage of its own.
            filenode: 0,
            // A copy of a copy stands in for the same index as its source.
            checked_with: if source.checked_with != 0 { source.checked_with } else { index },
            ..source
        }))?;
        Ok(oid)
    }

    /// REINDEX CONCURRENTLY after the build (PG `index_concurrently_swap`): `copy` takes the name, the
    /// constraint and everything else recorded for `index` and becomes valid. `index` is left invalid
    /// under a name with the suffix `_ccold`, still kept up to date for the transactions that use it.
    pub fn swap_index(&mut self, index: Oid, copy: Oid) -> Result<()> {
        let env = self.env()?;
        let source = index_of(&env, index)?;
        let table = source.table;
        // REINDEX (TABLESPACE name) has placed the copy.
        let tablespace = self.data().indexes.get(&copy).map_or(source.tablespace, |i| i.tablespace);
        let name = naming::choose_relation_name(env.snapshot(), source.namespace, &source.name, None, "ccold", &[])?;
        self.put(CatalogObject::Index(Index {
            name,
            primary: false,
            exclusion: false,
            immediate: true,
            clustered: false,
            valid: false,
            state: IndexState::Ready,
            replident: false,
            constraint: None,
            parent: 0,
            checked_with: if source.checked_with != 0 { source.checked_with } else { copy },
            ..source.clone()
        }))?;
        // The copy brings its own storage, not that of a rewrite of the old index.
        let filenode = self.data().indexes.get(&copy).map_or(0, |i| i.filenode);
        self.put(CatalogObject::Index(Index { oid: copy, valid: true, state: IndexState::Unready, tablespace, filenode, ..source }))?;
        // Copies an earlier command has left of this index now follow the one that takes its place.
        let followers: Vec<Index> = self.data().indexes.values().filter(|i| i.checked_with == index).map(|i| Index::clone(i)).collect();
        for follower in followers {
            self.put(CatalogObject::Index(Index { checked_with: copy, ..follower }))?;
        }
        // The constraint of the index, and the foreign keys that use it.
        let users: Vec<Oid> = self.data().constraints.values().filter(|c| c.index == index).map(|c| c.oid).collect();
        for constraint in users {
            self.update_constraint(constraint, |c| {
                c.index = copy;
                if let Some(fk) = c.fk.as_mut().filter(|fk| fk.ref_index == index) {
                    fk.ref_index = copy;
                }
                Ok(())
            })?;
        }
        let comments: Vec<(DescriptionKey, String)> = self
            .data()
            .descriptions
            .iter()
            .filter(|(k, _)| k.classoid == PG_CLASS && k.objoid == index)
            .map(|(k, text)| (*k, text.clone()))
            .collect();
        for (key, text) in comments {
            self.set_description(key, None)?;
            self.set_description(DescriptionKey { objoid: copy, ..key }, Some(&text))?;
        }
        self.replace_dependent(&ObjectAddress::relation(index), &ObjectAddress::relation(copy))?;
        if self.data().stats.contains_key(&table) {
            self.update_stats(table, |s| {
                // The build measured the copy; what ANALYZE found out about the expressions still holds.
                let Some(old) = s.indexes.iter().position(|i| i.index == index).map(|at| s.indexes.remove(at)) else { return };
                match s.indexes.iter_mut().find(|i| i.index == copy) {
                    Some(built) => built.columns = old.columns,
                    None => s.indexes.push(IndexStats { index: copy, ..old }),
                }
            })?;
        }
        Ok(())
    }

    /// Remove the index [`CatalogTxn::swap_index`] left behind. Its data is the caller's.
    pub fn drop_swapped_index(&mut self, index: Oid) -> Result<()> {
        self.remove(ObjKind::Index, index)
    }

    /// REINDEX writes every entry again, so the index takes the order its collations ask for now: entries
    /// from before ICU ordering are in code point order. Returns whether the order changes.
    // CONTRACT
    pub fn refresh_entry_order(&mut self, index: Oid) -> Result<bool> {
        let env = self.env()?;
        let keys = &self.data.indexes.get(&index).ok_or_else(|| errors::cache_lookup_failed("index", index))?.keys;
        let fresh: Vec<Oid> = keys.iter().map(|k| entry_collation(&env, k.collation, k.opclass)).collect();
        let changed = keys.iter().zip(&fresh).any(|(k, c)| k.entry_collation != *c);
        let unmarked = !self.data.indexes.get(&index).is_some_and(|i| i.citext_by_ctype && i.keys_by_opclass);
        if changed || unmarked {
            self.update_index(index, |ix| {
                ix.citext_by_ctype = true;
                ix.keys_by_opclass = true;
                for (k, c) in ix.keys.iter_mut().zip(&fresh) {
                    k.entry_collation = *c;
                }
                Ok(())
            })?;
        }
        Ok(changed)
    }

    /// Lower-level index creation shared with constraints: `spec` is a fully validated
    /// `IndexSpec` whose `name` is `Some`; `constraint` links the owning constraint OID;
    /// `primary` marks `indisprimary`; `immediate` is `indimmediate`. Performs the key resolution
    /// of `create_index` (opclass, collation, key names) without the user-facing checks (owner,
    /// access method, IF NOT EXISTS) and without queueing `BuildIndex`.
    // CONTRACT
    pub fn create_index_internal(
        &mut self,
        spec: &IndexSpec,
        constraint: Option<Oid>,
        primary: bool,
        immediate: bool,
    ) -> Result<Oid> {
        let env = self.env()?;
        let rel = relation_of(&env, spec.table)?;
        let name = spec.name.clone().ok_or_else(|| PgError::internal("create_index_internal requires an index name"))?;
        let tablespace = self.place_index(&rel, spec.tablespace.as_deref())?;
        let options = match index_am::vector_am_of(&env, spec.user_am) {
            Some(am) => index_am::validate_vector_options(am, &spec.options)?,
            None => index_am::validate_options(spec.method, &spec.options)?,
        };
        let (keys, n_key) = resolve_index_keys(&env, &rel, spec)?;
        if env.snapshot().class_in_namespace(rel.namespace, &name).is_some() {
            return Err(errors::relation_already_exists(&name));
        }
        self.write_index(&rel, spec, name, keys, n_key, constraint, primary, immediate, options, tablespace)
    }

    /// ALTER INDEX `index` RENAME TO `new_name` (module docs).
    // CONTRACT
    pub fn rename_index(&mut self, index: Oid, new_name: &str) -> Result<()> {
        let env = self.env()?;
        if self.system_table_mods && env.snapshot().toast_indexes().any(|i| i.oid == index) {
            return self.rename_toast(index, new_name, true);
        }
        let idx = index_of(&env, index)?;
        self.require_owner(&ObjectAddress::relation(index))?;
        self.require_schema_create(idx.namespace)?;
        if env.snapshot().class_in_namespace(idx.namespace, new_name).is_some() {
            return Err(errors::relation_already_exists(new_name));
        }
        self.update_index(index, |i| {
            i.name = new_name.to_string();
            Ok(())
        })?;
        if let Some(con) = idx.constraint {
            self.update_constraint(con, |c| {
                c.name = new_name.to_string();
                Ok(())
            })?;
        }
        Ok(())
    }

    /// `ALTER TABLE | INDEX pg_toast.x RENAME TO` under `allow_system_table_mods`: the name is kept with the
    /// table whose TOAST relations these are.
    pub(crate) fn rename_toast(&mut self, relation: Oid, new_name: &str, index: bool) -> Result<()> {
        let env = self.env()?;
        let owned = |t: &ToastTable| if index { t.index == relation } else { t.table == relation };
        let Some(owner) = env.snapshot().user_relations().find(|r| r.toast.as_ref().is_some_and(owned)) else {
            return Err(PgError::unimplemented("CAT-35", "renaming the TOAST relations of a system catalog"));
        };
        let owner = owner.oid;
        self.require_owner(&ObjectAddress::relation(owner))?;
        if env.snapshot().class_in_namespace(PG_TOAST_NAMESPACE, new_name).is_some() {
            return Err(errors::relation_already_exists(new_name));
        }
        self.update_relation(owner, |r| {
            if let Some(toast) = &mut r.toast {
                *(if index { &mut toast.index_name } else { &mut toast.name }) = Some(new_name.to_string());
            }
            Ok(())
        })
    }

    /// ALTER INDEX `index` SET (opts) / RESET: replaces `Index::options` entries (`name=value`).
    /// Unknown option names for btree -> 22023 `unrecognized parameter "x"`; known: `fillfactor`
    /// (10..100, 22023 `value 5 out of bounds for option "fillfactor"` DETAIL `Valid values are
    /// between "10" and "100".`), `deduplicate_items` (bool), `vacuum_cleanup_index_scale_factor`
    /// (accepted). `reset` removes the named options.
    // CONTRACT
    pub fn set_index_statistics(&mut self, index: Oid, column: &IndexColumnSpec, target: i32) -> Result<()> {
        let env = self.env()?;
        let idx = index_of(&env, index)?;
        self.require_owner(&ObjectAddress::relation(index))?;
        let (stored, warning) = crate::ddl::statistics::check_statistics_target(target)?;
        if let Some(w) = warning {
            self.notice(w);
        }
        let position = match column {
            IndexColumnSpec::Number(n) => {
                usize::try_from(*n - 1).ok().filter(|p| *p < idx.keys.len()).ok_or_else(|| {
                    PgError::new(
                        SqlState::UNDEFINED_COLUMN,
                        format!("column number {n} of relation \"{}\" does not exist", idx.name),
                    )
                })?
            }
            IndexColumnSpec::Name(name) => idx.keys.iter().position(|k| &k.name == name).ok_or_else(|| {
                PgError::new(
                    SqlState::UNDEFINED_COLUMN,
                    format!("column \"{name}\" of relation \"{}\" does not exist", idx.name),
                )
            })?,
        };
        let key = &idx.keys[position];
        let refusal = if position >= usize::from(idx.n_key_columns) {
            Some("included")
        } else if key.column.is_some() {
            Some("non-expression")
        } else {
            None
        };
        if let Some(kind) = refusal {
            let e = PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!("cannot alter statistics on {kind} column \"{}\" of index \"{}\"", key.name, idx.name),
            );
            return Err(if kind == "included" { e } else { e.with_hint("Alter statistics on table column instead.") });
        }
        self.update_index(index, |i| {
            if let Some(k) = i.keys.get_mut(position) {
                k.stat_target = stored;
            }
            Ok(())
        })
    }

    pub fn alter_index_options(&mut self, index: Oid, set: &[String], reset: &[String]) -> Result<()> {
        let env = self.env()?;
        let idx = index_of(&env, index)?;
        if self.snapshot()?.class_identity(index).is_some_and(|(_, _, k)| k == RelKind::PartitionedIndex) {
            let action = if set.is_empty() { "RESET" } else { "SET" };
            return Err(errors::alter_action_not_supported(action, &idx.name, "partitioned indexes"));
        }
        self.require_owner(&ObjectAddress::relation(index))?;
        let vector_am = index_am::vector_am_of(&env, idx.user_am);
        let new_set = match vector_am {
            Some(am) => index_am::validate_vector_option_values(am, set)?,
            None => index_am::validate_options(idx.method, set)?,
        };
        let mut opts = idx.options.clone();
        // RESET names are not validated (PG `ATExecSetRelOptions` drops them as given): a name that
        // is not a parameter of this index simply matches nothing.
        for r in reset {
            let name = option_name(r);
            opts.retain(|o| option_name(o) != name);
        }
        for s in new_set {
            let name = option_name(&s).to_string();
            opts.retain(|o| option_name(o) != name);
            opts.push(s);
        }
        let validated = match vector_am {
            Some(am) => index_am::validate_vector_options(am, &opts)?,
            None => index_am::validate_options(idx.method, &opts)?,
        };
        self.update_index(index, |i| {
            i.options = validated;
            Ok(())
        })
    }

    /// The default btree operator class OID for `type_oid` (domain -> base type, enum -> `enum_ops`,
    /// arrays -> `array_ops`, composite -> `record_ops`), or None. Reads `builtin::OPCLASSES`.
    // CONTRACT
    pub fn default_btree_opclass(&mut self, type_oid: Oid) -> Result<Option<Oid>> {
        let env = self.env()?;
        Ok(index_am::default_opclass(&env, type_oid, IndexMethod::Btree))
    }

    /// `reltablespace` of a new index on `rel` that names the tablespace `written`, if any.
    pub(crate) fn place_index(&mut self, rel: &Relation, written: Option<&str>) -> Result<Oid> {
        self.place_relation(written, 0, rel.persistence, rel.kind == RelKind::PartitionedTable)
    }

    /// Writes the `Index` object (`pg_class` relkind 'i' + `pg_index`) and returns its OID.
    #[allow(clippy::too_many_arguments)]
    fn write_index(
        &mut self,
        rel: &Relation,
        spec: &IndexSpec,
        name: String,
        keys: Vec<IndexKey>,
        n_key: u16,
        constraint: Option<Oid>,
        primary: bool,
        immediate: bool,
        options: Vec<String>,
        tablespace: Oid,
    ) -> Result<Oid> {
        let env = self.env()?;
        for (k, attno) in keys.iter().take(usize::from(n_key)).zip(1..) {
            index_am::check_support_procs(&env, k.opclass, spec.method, attno, &name)?;
        }
        // A virtual generated column has no stored value to index.
        let is_virtual = |attnum: i16| rel.column(attnum).is_some_and(|c| c.generated == Some(GeneratedKind::Virtual));
        let in_expression = |e: &StoredExpr| {
            e.depends_on.iter().any(|d| d.oid == rel.oid && i16::try_from(d.sub_id).is_ok_and(is_virtual))
        };
        let expressions = || keys.iter().filter_map(|k| k.expr.as_ref()).chain(&spec.predicate);
        let on_column = keys.iter().filter_map(|k| k.column).any(is_virtual);
        if on_column || expressions().any(in_expression) {
            let what = match constraint {
                Some(_) if on_column && primary => "primary keys",
                Some(_) if on_column => "unique constraints",
                _ => "indexes",
            };
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!("{what} on virtual generated columns are not supported"),
            ));
        }
        let oid = self.new_oid()?;
        let index = Index { checked_with: 0, filenode: 0,
            oid,
            name,
            namespace: rel.namespace,
            table: rel.oid,
            owner: rel.owner,
            method: spec.method,
            user_am: spec.user_am,
            keys,
            n_key_columns: n_key,
            unique: spec.unique || primary,
            nulls_not_distinct: spec.nulls_not_distinct,
            primary,
            exclusion: false,
            immediate,
            clustered: false,
            valid: true,
            state: IndexState::Unready,
            replident: false,
            predicate: spec.predicate.clone(),
            constraint,
            options,
            persistence: rel.persistence,
            parent: 0,
            tablespace,
            citext_by_ctype: true,
            keys_by_opclass: true,
        };
        self.put(CatalogObject::Index(index))?;
        Ok(oid)
    }
}

/// The relation a DDL operation targets (virtual system relations included).
fn relation_of(env: &CatalogEnv, oid: Oid) -> Result<Relation> {
    env.snapshot().relation(oid).cloned().ok_or_else(|| errors::cache_lookup_failed("relation", oid))
}

/// The index for ALTER INDEX: a user index, or 42501 for a compiled-in system index.
fn index_of(env: &CatalogEnv, index: Oid) -> Result<Index> {
    // The index of a TOAST table is derived from its owner and stored nowhere, like a system index.
    if let Some(i) = env.snapshot().toast_indexes().find(|i| i.oid == index) {
        return Err(errors::system_catalog_permission(&i.name));
    }
    if let Some(i) = env.snapshot().index(index) {
        return Ok(i.clone());
    }
    if let Some(sr) = builtin::system_rel(index) {
        return Err(errors::system_catalog_permission(sr.name));
    }
    Err(errors::cache_lookup_failed("index", index))
}

/// PG `errdetail_relkind_not_supported` plural words.
fn relkind_plural(kind: RelKind) -> &'static str {
    match kind {
        RelKind::Table | RelKind::PartitionedTable => "tables",
        RelKind::Index => "indexes",
        RelKind::PartitionedIndex => "partitioned indexes",
        RelKind::Sequence => "sequences",
        RelKind::View => "views",
        RelKind::MatView => "materialized views",
        RelKind::CompositeType => "composite types",
        RelKind::ForeignTable => "foreign tables",
        RelKind::Toast => "TOAST tables",
    }
}

/// `format_type_be`-style name (no typmod) for error messages.
fn type_name(env: &CatalogEnv, oid: Oid) -> Result<String> {
    Ok(pgarbor_types::names::display_name(env, oid))
}

/// Type OID of a system column by name (PG `SystemAttributeDefinition`).
fn system_column_type_oid(name: &str) -> Oid {
    match name {
        "ctid" => TID,
        "xmin" | "xmax" => XID,
        "cmin" | "cmax" => CID,
        _ => OID_TYPE,
    }
}

/// A plain (non-system) visible column by name, for INCLUDE.
fn plain_column(rel: &Relation, name: &str) -> Result<ColRef> {
    match rel.column_by_name(name) {
        Some(c) => Ok(ColRef { attnum: c.attnum, name: c.name.clone(), type_id: c.type_id, collation: c.collation }),
        None => Err(errors::column_does_not_exist(name)),
    }
}

/// A key column by name: user columns first, then system columns of tables (`xmin` -> attnum -2).
fn key_column(rel: &Relation, name: &str) -> Result<ColRef> {
    if let Some(c) = rel.column_by_name(name) {
        return Ok(ColRef { attnum: c.attnum, name: c.name.clone(), type_id: c.type_id, collation: c.collation });
    }
    if rel.kind.has_system_columns() {
        if let Some(attnum) = system_column_attnum(name) {
            return Ok(ColRef {
                attnum,
                name: name.to_string(),
                type_id: TypeId::of(system_column_type_oid(name)),
                collation: 0,
            });
        }
    }
    Err(errors::column_does_not_exist(name))
}

/// PG `type_is_collatable` check for an explicit COLLATE on an index key.
fn check_collatable(env: &CatalogEnv, ty: TypeId) -> Result<()> {
    if env.type_info(ty.oid).is_some_and(|i| i.collation != 0) {
        Ok(())
    } else {
        Err(PgError::new(
            SqlState::DATATYPE_MISMATCH,
            format!("collations are not supported by type {}", type_name(env, ty.oid)?),
        ))
    }
}

/// Collation of a type's default (0 for non-collatable types).
fn type_default_collation(env: &CatalogEnv, oid: Oid) -> Oid {
    env.type_info(oid).map(|i| i.collation).unwrap_or(0)
}

/// Default operator class of `ty` for `method`, or 42704 `data type X has no default operator class for
/// access method "btree"`.
fn opclass_for(env: &CatalogEnv, ty: TypeId, am: Oid) -> Result<Oid> {
    match index_am::default_opclass_of(env, ty.oid, am) {
        Some(oc) => Ok(oc),
        None => {
            let am = env.access_method_display_name(am).ok_or_else(|| errors::cache_lookup_failed("access method", am))?;
            Err(errors::no_default_opclass(&type_name(env, ty.oid)?, &am))
        }
    }
}

/// The collation whose order the entries of a key column are in, 0 for code point order: that of the ICU
/// collations, except under the `*_pattern_ops` classes, which compare bytes.
pub(super) fn entry_collation(env: &CatalogEnv, collation: Oid, opclass: Oid) -> Oid {
    const PATTERN_OPCLASSES: [Oid; 3] = [4217, 4218, 4219];
    if env.is_icu_collation(collation) && !PATTERN_OPCLASSES.contains(&opclass) { collation } else { 0 }
}

/// The `*_pattern_ops` classes compare bytes, which a nondeterministic collation does not order (PG `index_create`).
pub(super) fn require_deterministic_pattern(env: &CatalogEnv, collation: Oid, opclass: Oid) -> Result<()> {
    let name = match opclass {
        4217 => "text_pattern_ops",
        4218 => "varchar_pattern_ops",
        4219 => "bpchar_pattern_ops",
        _ => return Ok(()),
    };
    if env.collation_info(collation).is_some_and(|c| !c.deterministic) {
        let msg = format!("nondeterministic collations are not supported for operator class \"{name}\"");
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, msg));
    }
    Ok(())
}

/// PG `ComputeIndexAttrs` for one expression or column key (collation, opclass, sort options).
fn resolve_key(env: &CatalogEnv, rel: &Relation, ks: &IndexKeySpec, am: Oid) -> Result<PreKey> {
    let descending = ks.descending;
    let nulls_first = ks.nulls_first.unwrap_or(descending);
    if let Some(col) = &ks.column {
        let c = key_column(rel, col)?;
        let collation = match ks.collation {
            Some(explicit) => {
                check_collatable(env, c.type_id)?;
                explicit
            }
            None => c.collation,
        };
        let opclass = match ks.opclass {
            Some(oc) => oc,
            None => opclass_for(env, c.type_id, am)?,
        };
        return Ok(PreKey {
            column: Some(c.attnum),
            expr: None,
            type_id: c.type_id,
            collation,
            expr_collation: 0,
            opclass,
            opclass_options: ks.opclass_options.clone(),
            descending,
            nulls_first,
            source: IndexKeySource::Column(c.name),
        });
    }
    if let Some(expr) = &ks.expr {
        let ty = TypeId::of(
            ks.expr_type
                .ok_or_else(|| PgError::internal("expression index key without a type"))?
                .oid,
        );
        let collation = match ks.collation {
            Some(explicit) => {
                check_collatable(env, ty)?;
                explicit
            }
            None => type_default_collation(env, ty.oid),
        };
        let opclass = match ks.opclass {
            Some(oc) => oc,
            None => opclass_for(env, ty, am)?,
        };
        let source = match &ks.expr_func_name {
            Some(f) => IndexKeySource::FunctionCall(f.clone()),
            None => IndexKeySource::Expression,
        };
        return Ok(PreKey {
            column: None,
            expr: Some(expr.clone()),
            type_id: ty,
            collation,
            expr_collation: ks.expr_collation,
            opclass,
            opclass_options: ks.opclass_options.clone(),
            descending,
            nulls_first,
            source,
        });
    }
    Err(PgError::internal("index key has neither a column nor an expression"))
}

/// All index attributes (keys, then INCLUDE columns) with their names (PG `ChooseIndexColumnNames`
/// over `allIndexParams`). Returns the attributes and the key-column count (`indnkeyatts`).
fn resolve_index_keys(env: &CatalogEnv, rel: &Relation, spec: &IndexSpec) -> Result<(Vec<IndexKey>, u16)> {
    if spec.keys.len() + spec.include.len() > INDEX_MAX_KEYS {
        return Err(errors::too_many_index_columns());
    }
    let mut pre: Vec<PreKey> = Vec::with_capacity(spec.keys.len() + spec.include.len());
    let am = if spec.user_am != 0 { spec.user_am } else { spec.method.am_oid() };
    for ks in &spec.keys {
        let mut key = resolve_key(env, rel, ks, am)?;
        index_am::require_key_rule(env, key.opclass, key.type_id)?;
        // The parser checks the parameters of the other methods' classes as it takes them out of the text.
        if spec.method == IndexMethod::Brin {
            key.opclass_options = index_am::validate_opclass_options(env, key.opclass, &ks.opclass_options)?;
        }
        // An access method without an order has no use for ASC/DESC or NULLS FIRST/LAST, even when they
        // name the default. PG says so only after the key and its operator class are found.
        if !spec.method.can_order() && (ks.sort_written || ks.nulls_first.is_some()) {
            let what = if ks.sort_written { "ASC/DESC options" } else { "NULLS FIRST/LAST options" };
            let name = env.access_method_display_name(am).ok_or_else(|| errors::cache_lookup_failed("access method", am))?;
            return Err(index_am::unsupported(&name, what));
        }
        if spec.method == IndexMethod::Btree {
            index_am::require_key_order(env, entry_collation(env, key.collation, key.opclass), key.type_id)?;
            require_deterministic_pattern(env, key.collation, key.opclass)?;
        }
        pre.push(key);
    }
    for name in &spec.include {
        let c = plain_column(rel, name)?;
        pre.push(PreKey {
            column: Some(c.attnum),
            expr: None,
            type_id: c.type_id,
            collation: c.collation,
            expr_collation: 0,
            opclass: 0,
            opclass_options: Vec::new(),
            descending: false,
            nulls_first: false,
            source: IndexKeySource::Column(c.name),
        });
    }
    let sources: Vec<IndexKeySource> = pre.iter().map(|p| p.source.clone()).collect();
    let names = naming::choose_index_column_names(&sources)?;
    if names.len() != pre.len() {
        return Err(PgError::internal("index attribute name count mismatch"));
    }
    for (p, name) in pre.iter().zip(&names).filter(|(p, _)| p.expr.is_some()) {
        super::common::check_not_pseudo(env, name, p.type_id.oid)?;
    }
    let n_key = spec.keys.len() as u16;
    let keys = pre
        .into_iter()
        .zip(names)
        .map(|(p, name)| IndexKey {
            column: p.column,
            expr: p.expr,
            name,
            type_id: p.type_id,
            collation: p.collation,
            expr_collation: p.expr_collation,
            opclass: p.opclass,
            descending: p.descending,
            nulls_first: p.nulls_first,
            stat_target: None,
            opclass_options: p.opclass_options,
            entry_collation: entry_collation(env, p.collation, p.opclass),
        })
        .collect();
    Ok((keys, n_key))
}

/// Name of a stored `name=value` option.
fn option_name(raw: &str) -> &str {
    index_am::split_option(raw).0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ddl::spec::{ColumnSpec, CreateTableSpec};
    use pgarbor_common::MemKv;

    use crate::testing;

    fn key(col: &str) -> IndexKeySpec {
        IndexKeySpec {
            column: Some(col.to_string()),
            expr: None,
            expr_func_name: None,
            expr_type: None,
            opclass: None,
            opclass_options: Vec::new(),
            collation: None,
            expr_collation: 0,
            descending: false,
            sort_written: false,
            nulls_first: None,
        }
    }

    fn index_spec(table: Oid, keys: Vec<IndexKeySpec>) -> IndexSpec {
        IndexSpec {
            options: Vec::new(),
            tablespace: None,
            table,
            name: None,
            unique: false,
            nulls_not_distinct: false,
            method: IndexMethod::Btree,
            user_am: 0,
            keys,
            include: Vec::new(),
            predicate: None,
            if_not_exists: false,
            concurrently: false,
            only: false,
        }
    }

    fn table_spec() -> CreateTableSpec {
        CreateTableSpec {
            options: Vec::new(),
            namespace: 2200,
            name: "t".to_string(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("a", TypeId::INT4), ColumnSpec::new("b", TypeId::TEXT)],
            constraints: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        }
    }

    /// Bootstrapped catalog with table `public.t(a int4, b text)`; returns the store, the next env and
    /// the table OID.
    fn setup() -> Result<(MemKv, CatalogEnv, Oid)> {
        let (mut kv, env) = testing::bootstrapped()?;
        let mut created: Option<Oid> = None;
        let spec = table_spec();
        let (_res, env) = testing::run(&mut kv, &env, |t| {
            created = t.create_table(&spec)?.map(|c| c.table);
            Ok(())
        })?;
        Ok((kv, env, created.expect("table oid")))
    }

    #[test]
    fn default_opclass_lookup() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        testing::run(&mut kv, &env, |t| {
            assert_eq!(t.default_btree_opclass(23)?, Some(1978));
            assert_eq!(t.default_btree_opclass(25)?, Some(3126));
            assert_eq!(t.default_btree_opclass(1043)?, Some(3126));
            assert_eq!(t.default_btree_opclass(28)?, None);
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn create_index_names_and_keys() -> Result<()> {
        let (mut kv, env, tbl) = setup()?;
        let spec = index_spec(tbl, vec![key("a")]);
        let mut out: Option<Oid> = None;
        let (res, env) = testing::run(&mut kv, &env, |t| {
            out = t.create_index(&spec)?;
            Ok(())
        })?;
        let oid = out.expect("index oid");
        let idx = res.snapshot.index(oid).expect("index in snapshot");
        assert_eq!(idx.name, "t_a_idx");
        assert_eq!(idx.keys[0].opclass, 1978);
        assert_eq!(idx.keys[0].collation, 0);
        assert!(res.outcome.follow_ups.contains(&FollowUp::BuildIndex { index: oid, table: tbl }));

        // A second identical index gets the numeric suffix.
        let (res2, env) = testing::run(&mut kv, &env, |t| t.create_index(&spec).map(|_| ()))?;
        assert_eq!(res2.snapshot.indexes_of(tbl).len(), 2);
        assert!(res2.snapshot.indexes_of(tbl).iter().any(|i| i.name == "t_a_idx1"));
        let _ = env;
        Ok(())
    }

    #[test]
    fn text_key_gets_collation_and_opclass() -> Result<()> {
        let (mut kv, env, tbl) = setup()?;
        let spec = index_spec(tbl, vec![key("b")]);
        let (res, _env) = testing::run(&mut kv, &env, |t| t.create_index(&spec).map(|_| ()))?;
        let idx = res.snapshot.indexes_of(tbl)[0];
        assert_eq!(idx.name, "t_b_idx");
        assert_eq!(idx.keys[0].opclass, 3126);
        assert_eq!(idx.keys[0].collation, 100);
        Ok(())
    }

    #[test]
    fn descending_nulls_last_indoption() -> Result<()> {
        let (mut kv, env, tbl) = setup()?;
        let mut k = key("a");
        k.descending = true;
        k.nulls_first = Some(false);
        let spec = index_spec(tbl, vec![k]);
        let (res, _env) = testing::run(&mut kv, &env, |t| t.create_index(&spec).map(|_| ()))?;
        assert_eq!(res.snapshot.indexes_of(tbl)[0].keys[0].indoption(), 1);
        Ok(())
    }

    #[test]
    fn include_column_naming() -> Result<()> {
        let (mut kv, env, tbl) = setup()?;
        let mut spec = index_spec(tbl, vec![key("a")]);
        spec.include = vec!["a".to_string()];
        let (res, _env) = testing::run(&mut kv, &env, |t| t.create_index(&spec).map(|_| ()))?;
        assert_eq!(res.snapshot.indexes_of(tbl)[0].name, "t_a_a1_idx");
        Ok(())
    }

    #[test]
    fn create_index_errors() -> Result<()> {
        let (mut kv, env, tbl) = setup()?;

        let err = testing::run(&mut kv, &env, |t| t.create_index(&index_spec(tbl, vec![key("nosuch")])).map(|_| ()))
            .err()
            .expect("unknown column must fail");
        assert_eq!(err.sqlstate.code(), "42703");

        let err = testing::run(&mut kv, &env, |t| t.create_index(&index_spec(tbl, vec![key("xmin")])).map(|_| ()))
            .err()
            .expect("xid has no btree opclass");
        assert_eq!(err.sqlstate.code(), "42704");
        assert_eq!(err.message, "data type xid has no default operator class for access method \"btree\"");

        let mut k = key("a");
        k.collation = Some(100);
        let err = testing::run(&mut kv, &env, |t| t.create_index(&index_spec(tbl, vec![k])).map(|_| ()))
            .err()
            .expect("collation on integer must fail");
        assert_eq!(err.sqlstate.code(), "42804");
        assert_eq!(err.message, "collations are not supported by type integer");

        let mut spec = index_spec(tbl, vec![key("a")]);
        spec.method = IndexMethod::Gin;
        let err = testing::run(&mut kv, &env, |t| t.create_index(&spec).map(|_| ()))
            .err()
            .expect("gin has no class for integers");
        assert_eq!(err.sqlstate.code(), "42704");
        assert_eq!(err.message, "data type integer has no default operator class for access method \"gin\"");
        // The parameters of a BRIN operator class are checked against what the class declares.
        spec.method = IndexMethod::Brin;
        spec.keys[0].opclass = index_am::builtin_opclass_rows().iter().find(|r| r.name == "int4_bloom_ops").map(|r| r.oid);
        spec.keys[0].opclass_options = vec![("false_positive_rate".to_string(), "0.26".to_string())];
        let err = testing::run(&mut kv, &env, |t| t.create_index(&spec).map(|_| ()))
            .err()
            .expect("rate out of range");
        assert_eq!(err.message, "value 0.26 out of bounds for option \"false_positive_rate\"");
        assert_eq!(err.detail.as_deref(), Some("Valid values are between \"0.000100\" and \"0.250000\"."));
        spec.keys[0].opclass = index_am::builtin_opclass_rows().iter().find(|r| r.name == "int4_minmax_ops").map(|r| r.oid);
        let err = testing::run(&mut kv, &env, |t| t.create_index(&spec).map(|_| ()))
            .err()
            .expect("minmax has no parameters");
        assert_eq!(err.sqlstate.code(), "22023");
        assert_eq!(err.message, "operator class int4_minmax_ops has no options");

        let mut spec = index_spec(tbl, vec![key("a")]);
        spec.options = vec!["fillfactor=5".to_string()];
        let err = testing::run(&mut kv, &env, |t| t.create_index(&spec).map(|_| ()))
            .err()
            .expect("fillfactor out of range");
        assert_eq!(err.sqlstate.code(), "22023");
        assert_eq!(err.message, "value 5 out of bounds for option \"fillfactor\"");
        assert_eq!(err.detail.as_deref(), Some("Valid values are between \"10\" and \"100\"."));
        Ok(())
    }

    #[test]
    fn btree_option_validation() {
        let ok = index_am::validate_options(IndexMethod::Btree, &["fillfactor=70".to_string()]).ok().expect("valid");
        assert_eq!(ok, vec!["fillfactor=70".to_string()]);
        let bare = index_am::validate_options(IndexMethod::Btree, &["deduplicate_items".to_string()]).ok().expect("bare bool");
        assert_eq!(bare, vec!["deduplicate_items=true".to_string()]);
        let off = index_am::validate_options(IndexMethod::Btree, &["deduplicate_items=off".to_string()]).ok().expect("bool word");
        assert_eq!(off, vec!["deduplicate_items=off".to_string()]);
        let e = index_am::validate_options(IndexMethod::Btree, &["deduplicate_items=maybe".to_string()]).err().expect("bad bool");
        assert_eq!(e.sqlstate.code(), "22023");
        let e = index_am::validate_options(IndexMethod::Btree, &["nope=1".to_string()]).err().expect("unknown");
        assert_eq!(e.message, "unrecognized parameter \"nope\"");
        let e = index_am::validate_options(IndexMethod::Btree, &["fillfactor=5".to_string()]).err().expect("range");
        assert_eq!(e.detail.as_deref(), Some("Valid values are between \"10\" and \"100\"."));
    }

    #[test]
    fn rename_and_alter_options() -> Result<()> {
        let (mut kv, env, tbl) = setup()?;
        let spec = index_spec(tbl, vec![key("a")]);
        let mut out: Option<Oid> = None;
        let (_res, env) = testing::run(&mut kv, &env, |t| {
            out = t.create_index(&spec)?;
            Ok(())
        })?;
        let oid = out.expect("index oid");
        let set = vec!["fillfactor=80".to_string()];
        let (res, env) = testing::run(&mut kv, &env, |t| t.alter_index_options(oid, &set, &[]))?;
        assert_eq!(res.snapshot.index(oid).expect("index").options, vec!["fillfactor=80".to_string()]);
        let (res, _env) = testing::run(&mut kv, &env, |t| t.rename_index(oid, "t_a_renamed"))?;
        assert_eq!(res.snapshot.index(oid).expect("index").name, "t_a_renamed");
        Ok(())
    }
}
