//! CREATE [OR REPLACE] VIEW, CREATE MATERIALIZED VIEW, REFRESH MATERIALIZED VIEW (catalog side).
//! Lease CAT-17. PG sources: `commands/view.c` (`DefineView`, `DefineVirtualRelation`,
//! `checkViewColumns`), `commands/createas.c` (`create_ctas_internal`), `commands/matview.c`
//! (`ExecRefreshMatView`, `SetMatViewPopulatedState`), `catalog/heap.c`.
//!
//! The view's QUERY is analysed by the binder: `ViewSpec::columns` are the output columns (names
//! after the optional column alias list, `type_id` incl. typmod, collation), `ViewSpec::query` is
//! the `pg_get_viewdef` text with `depends_on` listing every relation, column, function and type the
//! query references (so DROP ... RESTRICT/CASCADE and `ALTER COLUMN TYPE` checks work; see
//! `depend.rs`: a view depends NORMALly on each listed object).
//!
//! ## `create_view`
//! Kinds: `ViewSpec::materialized == false` -> `RelKind::View`, true -> `RelKind::MatView`.
//! 1. checks: `check_creatable_namespace`, `require_schema_create`, name check
//!    (`check_new_relation_name`; matviews with `if_not_exists`: NOTICE `relation "mv" already exists,
//!    skipping` + `Ok(None)`); > 1600 columns; zero columns -> 42P16 `view must have at least one
//!    column`; duplicate output names -> 42701 `column "a" specified more than once`; pseudo-type
//!    columns: 42P16 `column "a" has pseudo-type record` (unknown-typed literals are coerced to text
//!    by the binder, as PG: `create view v as select 'x' as a` yields text).
//! 2. new relation: OIDs for relation, rowtype, array type; `Column`s (attnum = position + 1, no
//!    defaults/constraints), `view = Some(ViewDef{query, check_option, populated})`, `options`
//!    (`security_barrier=true`, `security_invoker=...`, `check_option` mirrored), views have NO
//!    system columns and `replica_identity = Nothing`; matviews `Default` and storage.
//! 3. materialized views queue `FollowUp::PopulateMatView{relation}` when `populated`.
//! 4. `or_replace` on an EXISTING relation of the same name (`ViewSpec::or_replace`): the existing
//!    relation must be a plain view (42809 `"t" is not a view`; matview: 42809 `"mv" is not a view`
//!    HINT `Use DROP MATERIALIZED VIEW to remove a materialized view.`) and, per
//!    `checkViewColumns`: the new column list must START WITH the old columns, same names
//!    (42P16 `errors::cannot_change_view_column_name(old, new)`), same types/typmods/collations
//!    (42P16 `errors::cannot_change_view_column_type(col, from, to)` - type names via
//!    `pgarbor_types::names::format_type`), and not be shorter (42P16 `errors::cannot_drop_view_columns`);
//!    extra columns are appended (attnum continues). The owner, ACL, options not given, and OID are
//!    kept; `query`/`check_option` replaced. Dependencies follow automatically. The caller must own
//!    the view. Oracle-verified: `create or replace view zz_v as select 1 as b` (old column `a`)
//!    -> `cannot change name of view column "a" to "b"` HINT `Use ALTER VIEW ... RENAME COLUMN ...
//!    to change name of view column instead.`; adding `, 2 as c` works.
//! 5. Records `created` (for replace: nothing created).
//!
//! ## `refresh_matview`
//! `with_data = true`: sets `ViewDef::populated = true`, queues `PopulateMatView`; `false`
//! (`WITH NO DATA`): `populated = false`, queues `DropRelationData` for the matview and each of its
//! indexes. A non-matview -> 42809 `"v" is not a materialized view`. `REFRESH ... CONCURRENTLY`
//! requires a unique index (55000 `cannot refresh materialized view "public.mv" concurrently` HINT
//! `Create a unique index with no WHERE clause on one or more columns of the materialized view.`)
//! and a populated matview (55000 `CONCURRENTLY cannot be used when the materialized view is not
//! populated`) - checked by `check_refresh_concurrently`. The MAINTAIN right is the caller's to check.
//!
//! Column defaults on views (`ALTER VIEW v ALTER COLUMN c SET DEFAULT`, used by auto-updatable
//! views) go through `alter_column::set_column_default`, which accepts views.
use super::common::MAX_COLUMNS;
use super::spec::*;
use crate::env::CatalogEnv;
use crate::errors;
use crate::model::*;
use crate::naming;
use crate::ownership;
use crate::snapshot::ClassRef;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::context::TypeEnv;
use pgarbor_types::names;
use std::collections::HashSet;

#[path = "view_options.rs"]
mod options;
use options::*;

/// Output columns of a view as stored: attnum = position + 1, collation = the explicit one or the
/// type's default. A view may have no columns (of a table with none). Checks the 1600 limit, duplicate names (42701) and pseudo-type
/// columns (42P16). System column names are allowed for views (PG `CheckAttributeNamesTypes`
/// skips them for `RELKIND_VIEW`).
fn view_columns(env: &CatalogEnv, columns: &[ColumnSpec]) -> Result<Vec<Column>> {
    if columns.len() > MAX_COLUMNS {
        return Err(errors::too_many_columns());
    }
    let mut out = Vec::with_capacity(columns.len());
    for (i, c) in columns.iter().enumerate() {
        let info = env.type_info(c.type_id.oid);
        if let Some(t) = &info
            && t.typtype == b'p' {
                let type_name = names::display_name(env, c.type_id.oid);
                return Err(errors::column_has_pseudo_type(&c.name, &type_name));
            }
        let collation = match c.collation {
            Some(coll) => coll,
            None => info.as_ref().map(|t| t.collation).unwrap_or(0),
        };
        let mut col = Column::new((i + 1) as i16, c.name.clone(), c.type_id, collation);
        col.ndims = c.ndims;
        out.push(col);
    }
    Ok(out)
}

/// Collation name for messages.
fn collation_label(env: &CatalogEnv, oid: Oid) -> String {
    match env.collation_info(oid) {
        Some(c) => c.name,
        None => oid.to_string(),
    }
}

/// PG `checkViewColumns`: `new` must start with `old` (same names, types, typmods, collations).
fn check_replace_columns(old: &[Column], new: &[Column], env: &CatalogEnv) -> Result<()> {
    if new.len() < old.len() {
        return Err(errors::cannot_drop_view_columns());
    }
    for (o, n) in old.iter().zip(new.iter()) {
        if o.name != n.name {
            return Err(errors::cannot_change_view_column_name(&o.name, &n.name));
        }
        if o.type_id != n.type_id {
            let from = names::format_type(env, o.type_id.oid, o.type_id.typmod)?;
            let to = names::format_type(env, n.type_id.oid, n.type_id.typmod)?;
            return Err(errors::cannot_change_view_column_type(&o.name, &from, &to));
        }
        if o.collation != n.collation {
            return Err(PgError::new(
                SqlState::INVALID_TABLE_DEFINITION,
                format!(
                    "cannot change collation of view column \"{}\" from \"{}\" to \"{}\"",
                    o.name,
                    collation_label(env, o.collation),
                    collation_label(env, n.collation)
                ),
            ));
        }
    }
    Ok(())
}

/// Kind check for materialized view operations. PG 18.6 (`RangeVarCallbackMaintainsTable` and
/// `ExecRefreshMatView`): a view or other non-table kind -> 42809 `is not a table or materialized
/// view`; a table -> 0A000 `is not a materialized view`.
fn matview_kind_check(rel: &Relation) -> Result<()> {
    match rel.kind {
        RelKind::MatView => Ok(()),
        RelKind::Table | RelKind::PartitionedTable => Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("\"{}\" is not a materialized view", rel.name),
        )),
        _ => Err(PgError::new(
            SqlState::WRONG_OBJECT_TYPE,
            format!("\"{}\" is not a table or materialized view", rel.name),
        )),
    }
}

/// PG `is_usable_unique_index`: unique, immediate, valid, no predicate, every key a plain column.
pub fn is_usable_unique_index(ix: &Index) -> bool {
    ix.unique
        && ix.immediate
        && ix.valid
        && ix.predicate.is_none()
        && !ix.keys.is_empty()
        && ix.keys.iter().all(|k| matches!(k.column, Some(a) if a > 0))
}

/// Identifier quoting for messages: plain lowercase identifiers stay bare, others are quoted.
fn quote_ident(name: &str) -> String {
    let plain = !name.is_empty()
        && name.chars().next().is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if plain {
        name.to_string()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

/// Set `ViewDef::populated` of a materialized view.
fn set_populated(r: &mut Relation, populated: bool) -> Result<()> {
    match r.view.as_mut() {
        Some(v) => {
            v.populated = populated;
            Ok(())
        }
        None => Err(PgError::corruption(format!("materialized view \"{}\" has no definition", r.name))),
    }
}

impl<'a> CatalogTxn<'a> {
    /// USAGE on the types of a new view's columns.
    fn require_view_column_types(&mut self, spec: &ViewSpec) -> Result<()> {
        for c in &spec.columns {
            self.require_type_usage(c.type_id.oid)?;
        }
        Ok(())
    }

    /// CREATE [OR REPLACE] [MATERIALIZED] VIEW (module docs). `Ok(None)` only for matview
    /// `IF NOT EXISTS` skip.
    // CONTRACT
    pub fn create_view(&mut self, spec: &ViewSpec) -> Result<Option<Oid>> {
        self.check_creatable_namespace(spec.namespace, &spec.name)?;
        self.require_schema_create(spec.namespace)?;
        let env = self.env()?;

        // OR REPLACE applies to plain views only (the grammar has no CREATE OR REPLACE MATERIALIZED).
        if !spec.materialized {
            self.require_view_column_types(spec)?;
        }
        if spec.or_replace && !spec.materialized {
            match env.snapshot().class_in_namespace(spec.namespace, &spec.name) {
                Some(ClassRef::Relation(existing)) => {
                    self.replace_view(spec, existing, &env)?;
                    return Ok(None);
                }
                Some(_) => return Err(errors::not_a(&spec.name, "view")),
                None => {}
            }
        }

        // PG: a matview's IF NOT EXISTS skip happens before its columns are analysed; a view's name
        // clash is raised after the column checks (`DefineVirtualRelation`).
        if spec.materialized && !self.check_new_relation_name(spec.namespace, &spec.name, spec.if_not_exists)? {
            return Ok(None);
        }
        if spec.materialized {
            self.require_view_column_types(spec)?;
        }
        // PG `DefineRelation` looks at the settings for a view too, though it keeps no tablespace.
        let persistence = match env.path().temp_namespace {
            Some(temp) if temp == spec.namespace => Persistence::Temp,
            _ => Persistence::Permanent,
        };
        let tablespace = self.place_relation(spec.tablespace.as_deref(), 0, persistence, false)?;
        let mut seen: HashSet<&str> = HashSet::with_capacity(spec.columns.len());
        if let Some(c) = spec.columns.iter().find(|c| !seen.insert(c.name.as_str())) {
            return Err(errors::column_specified_more_than_once(&c.name));
        }
        let columns = view_columns(&env, &spec.columns)?;
        let (options, check_option) = view_options(spec)?;
        if !spec.materialized && !self.check_new_relation_name(spec.namespace, &spec.name, spec.if_not_exists)? {
            return Ok(None);
        }

        // Type-name clash (moves a clashing auto array type), then the array name must be chosen
        // against the post-clash catalog.
        self.resolve_type_name_clash(spec.namespace, &spec.name)?;
        let oid = self.new_oid()?;
        let rowtype = self.new_oid()?;
        let array_oid = self.new_oid()?;
        let snap = self.snapshot()?;
        let array_name = naming::choose_array_type_name(&snap, spec.namespace, &spec.name, &[])?;
        let array_type_name = if array_name == naming::array_type_name(&spec.name) { None } else { Some(array_name) };

        let kind = if spec.materialized { RelKind::MatView } else { RelKind::View };
        let relation = Relation { filenode: 0,
    detach_pending: false, had_subclass: false, had_index: false, had_trigger: false, system_acls: Vec::new(),
            oid,
            name: spec.name.clone(),
            namespace: spec.namespace,
            kind,
            owner: spec.owner,
            persistence,
            on_commit: Default::default(),
            columns,
            rowtype,
            array_type: array_oid,
            array_type_name,
            options,
            acl: None,
            replica_identity: if spec.materialized { ReplicaIdentity::Default } else { ReplicaIdentity::Nothing },
            row_security: false,
            force_row_security: false,
            toast: None,
            policies: Vec::new(),
            rules: Vec::new(),
            foreign: None,
            view: Some(ViewDef {
                query: Self::bind_self_deps(&spec.query, oid),
                check_option,
                populated: !spec.materialized || spec.populated,
            }),
            partition_key: None,
            partition_of: None,
            of_type: None,
            access_method: match &spec.access_method {
                Some(name) => self.table_access_method(name)?,
                None => 0,
            },
            inherits: Vec::new(),
            tablespace: if spec.materialized { tablespace } else { 0 },
        };
        self.put(CatalogObject::Relation(relation))?;
        self.ensure_toast(oid)?;
        if spec.materialized && spec.populated {
            self.follow_up(FollowUp::PopulateMatView { relation: oid });
        }
        self.record_created(ObjectAddress::relation(oid));
        Ok(Some(oid))
    }

    /// CREATE OR REPLACE VIEW over the existing view `oid` (module docs, step 4).
    fn replace_view(&mut self, spec: &ViewSpec, oid: Oid, env: &CatalogEnv) -> Result<()> {
        // PG deletes and records the rule's dependencies anew.
        self.forget_dependency_edits(oid, false)?;
        let snap = self.snapshot()?;
        let old = snap.relation(oid).ok_or_else(|| errors::cache_lookup_failed("relation", oid))?.clone();
        if old.kind != RelKind::View {
            return Err(if old.kind == RelKind::MatView {
                PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{}\" is not a view", old.name))
                    .with_hint("Use DROP MATERIALIZED VIEW to remove a materialized view.")
            } else {
                errors::not_a(&old.name, "view")
            });
        }
        self.require_owner(&ObjectAddress::relation(oid))?;

        let columns = view_columns(env, &spec.columns)?;
        check_replace_columns(&old.columns, &columns, env)?;
        // The columns past the old ones are added one by one (PG `ATExecAddColumn`).
        let mut names: HashSet<&str> = old.columns.iter().map(|c| c.name.as_str()).collect();
        for c in columns.iter().skip(old.columns.len()) {
            if !names.insert(c.name.as_str()) {
                return Err(errors::column_already_exists(&c.name, &old.name));
            }
        }

        // The new definition replaces the options as a whole (PG `DefineVirtualRelation`, `AT_ReplaceRelOptions`).
        let (options, check_option) = view_options(spec)?;
        let populated = old.view.as_ref().map(|v| v.populated).unwrap_or(true);
        let query = Self::bind_self_deps(&spec.query, oid);
        let added: Vec<Column> = columns[old.columns.len()..].to_vec();

        self.update_relation(oid, move |r| {
            r.columns.extend(added);
            r.options = options;
            r.view = Some(ViewDef { query, check_option, populated });
            Ok(())
        })
    }

    /// REFRESH MATERIALIZED VIEW [WITH [NO] DATA] (catalog side, module docs).
    // CONTRACT
    pub fn refresh_matview(&mut self, matview: Oid, with_data: bool) -> Result<()> {
        let snap = self.snapshot()?;
        let rel = snap.relation(matview).ok_or_else(|| errors::cache_lookup_failed("relation", matview))?;
        matview_kind_check(rel)?;
        let index_oids: Vec<Oid> = snap.indexes_of(matview).iter().map(|ix| ix.oid).collect();
        ownership::require_maintain(&self.env()?, matview)?;

        self.update_relation(matview, move |r| set_populated(r, with_data))?;
        if with_data {
            self.follow_up(FollowUp::PopulateMatView { relation: matview });
        } else {
            self.follow_up(FollowUp::DropRelationData { relation: matview });
            for ix in index_oids {
                self.follow_up(FollowUp::DropRelationData { relation: ix });
            }
        }
        Ok(())
    }

    /// Precondition checks for `REFRESH MATERIALIZED VIEW CONCURRENTLY` (module docs).
    // CONTRACT
    pub fn check_refresh_concurrently(&mut self, matview: Oid) -> Result<()> {
        self.check_refresh_concurrently_with(matview, is_usable_unique_index)
    }

    /// Like [`Self::check_refresh_concurrently`], using a caller-supplied usability check (e.g.
    /// after folding constant-TRUE partial-index predicates per PG 18.7 `eval_const_expressions`).
    pub fn check_refresh_concurrently_with(
        &mut self,
        matview: Oid,
        mut usable: impl FnMut(&Index) -> bool,
    ) -> Result<()> {
        let snap = self.snapshot()?;
        let rel = snap.relation(matview).ok_or_else(|| errors::cache_lookup_failed("relation", matview))?;
        matview_kind_check(rel)?;
        let populated = rel.view.as_ref().map(|v| v.populated).unwrap_or(false);
        if !populated {
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                "CONCURRENTLY cannot be used when the materialized view is not populated",
            ));
        }
        let has_unique = snap.indexes_of(matview).iter().any(|ix| usable(ix));
        if has_unique {
            return Ok(());
        }
        let ns = snap.namespace(rel.namespace).ok_or_else(|| errors::cache_lookup_failed("schema", rel.namespace))?;
        let qualified = format!("{}.{}", quote_ident(&ns.name), quote_ident(&rel.name));
        Err(PgError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            format!("cannot refresh materialized view \"{qualified}\" concurrently"),
        )
        .with_hint("Create a unique index with no WHERE clause on one or more columns of the materialized view."))
    }

    /// ALTER VIEW v SET (opts) / RESET: `security_barrier`, `security_invoker`, `check_option`
    /// (`local|cascaded`; also mirrors `ViewDef::check_option`); 22023 `unrecognized parameter "x"`.
    // CONTRACT
    pub fn set_view_options(&mut self, view: Oid, set: &[String], reset: &[String]) -> Result<()> {
        let snap = self.snapshot()?;
        let rel = snap.relation(view).ok_or_else(|| errors::cache_lookup_failed("relation", view))?;
        if rel.kind != RelKind::View {
            return Err(errors::not_a(&rel.name, "view"));
        }
        self.require_owner(&ObjectAddress::relation(view))?;

        let mut entries = existing_entries(&rel.options);
        for name in reset {
            // PostgreSQL does not check the names it takes out.
            entries.retain(|(n, _)| n.as_str() != name.as_str());
        }
        for (n, v) in parse_view_options(set)? {
            upsert(&mut entries, n, v);
        }
        if set.is_empty() && reset.is_empty() {
            return Ok(());
        }
        let check_option = check_option_of(&entries);
        let options = render_options(&entries);
        self.update_relation(view, move |r| {
            r.options = options;
            match r.view.as_mut() {
                Some(v) => {
                    v.check_option = check_option;
                    Ok(())
                }
                None => Err(PgError::corruption(format!("view \"{}\" has no definition", r.name))),
            }
        })
    }
}

#[cfg(test)]
#[path = "view_tests.rs"]
mod tests;
