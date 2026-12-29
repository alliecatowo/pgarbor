//! Relation/index lookup and index key/attribute resolution helpers for `ddl::index`.
use super::INDEX_MAX_KEYS;
use crate::builtin;
use crate::ddl::common::{check_not_pseudo, system_column_attnum};
use crate::ddl::spec::{IndexKeySpec, IndexSpec};
use crate::env::CatalogEnv;
use crate::errors;
use crate::index_am;
use crate::model::{Index, IndexKey, IndexMethod, RelKind, Relation, StoredExpr};
use crate::naming::{self, IndexKeySource};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::{TypeEnv, TypeId};

/// Type OIDs of the system columns (`tid`, `xid`, `cid`, `oid`).
const TID: Oid = 27;
const XID: Oid = 28;
const CID: Oid = 29;
const OID_TYPE: Oid = 26;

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

/// The relation a DDL operation targets (virtual system relations included).
pub(super) fn relation_of(env: &CatalogEnv, oid: Oid) -> Result<Relation> {
    env.snapshot().relation(oid).cloned().ok_or_else(|| errors::cache_lookup_failed("relation", oid))
}

/// The index for ALTER INDEX: a user index, or 42501 for a compiled-in system index.
pub(super) fn index_of(env: &CatalogEnv, index: Oid) -> Result<Index> {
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
pub(super) fn relkind_plural(kind: RelKind) -> &'static str {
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
    if rel.kind.has_system_columns()
        && let Some(attnum) = system_column_attnum(name) {
            return Ok(ColRef {
                attnum,
                name: name.to_string(),
                type_id: TypeId::of(system_column_type_oid(name)),
                collation: 0,
            });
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
pub(in crate::ddl) fn entry_collation(env: &CatalogEnv, collation: Oid, opclass: Oid) -> Oid {
    const PATTERN_OPCLASSES: [Oid; 3] = [4217, 4218, 4219];
    if env.is_icu_collation(collation) && !PATTERN_OPCLASSES.contains(&opclass) { collation } else { 0 }
}

/// The `*_pattern_ops` classes compare bytes, which a nondeterministic collation does not order (PG `index_create`).
pub(in crate::ddl) fn require_deterministic_pattern(env: &CatalogEnv, collation: Oid, opclass: Oid) -> Result<()> {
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
pub(super) fn resolve_index_keys(env: &CatalogEnv, rel: &Relation, spec: &IndexSpec) -> Result<(Vec<IndexKey>, u16)> {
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
        check_not_pseudo(env, name, p.type_id.oid)?;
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
pub(super) fn option_name(raw: &str) -> &str {
    index_am::split_option(raw).0
}
