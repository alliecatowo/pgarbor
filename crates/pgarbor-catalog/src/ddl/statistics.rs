//! CREATE / ALTER / DROP STATISTICS and the storage of collected planner statistics (amendment
//! `pgarbor-catalog-statistics`). PG sources: `commands/statscmds.c`, `commands/alter.c`,
//! `catalog/heap.c` (`RemoveStatistics`), `commands/vacuum.c` (`vac_update_relstats`).
//!
//! The binder resolves the table, folds names and binds expressions; everything else happens here, in
//! PG's order: relation kind, ownership, schema, existing name, number of columns, columns and
//! expressions, statistics kinds, minimum width, duplicates.
use crate::printer::{PrintStyle, TextOwner};
use crate::data::CatalogData;
use crate::ddl::ext_spec::{AlterExt, ExtObjRef, QName, StatisticsKey, StatisticsSpec};
use crate::env::CatalogEnv;
use crate::errors;
use crate::model::stats::{STATS_EXT_DEPENDENCIES, STATS_EXT_EXPRESSIONS, STATS_EXT_MCV, STATS_EXT_NDISTINCT};
use crate::model::*;
use crate::naming;
use crate::persist::{self, stats::index_size_rows, stats::stats_key};
use crate::ownership::Written;
use crate::snapshot::CatalogSnapshot;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState, FIRST_NORMAL_OID};
use pgarbor_types::names::format_type;
use pgarbor_types::text::format::quote_identifier;
use pgarbor_types::{TypeEnv, TypeId};
use std::sync::Arc;

/// `STATS_MAX_DIMENSIONS`.
const MAX_DIMENSIONS: usize = 8;
/// `MAX_STATISTICS_TARGET`.
pub const MAX_STATISTICS_TARGET: i32 = 10_000;

impl CatalogData {
    /// Every statistics object, by OID.
    pub fn statistics_objects(&self) -> impl Iterator<Item = &StatisticExt> {
        self.ext.values().filter_map(|o| match o {
            ExtObject::Statistic(s) => Some(s),
            _ => None,
        })
    }
}

impl CatalogSnapshot {
    /// Statistics object by OID.
    pub fn statistic_ext(&self, oid: Oid) -> Option<&StatisticExt> {
        match self.data().ext.get(&oid) {
            Some(ExtObject::Statistic(s)) => Some(s),
            _ => None,
        }
    }

    pub fn statistic_in_namespace(&self, ns: Oid, name: &str) -> Option<&StatisticExt> {
        self.data().statistics_objects().find(|s| s.namespace == ns && s.name == name)
    }

    /// Statistics objects of one table, by OID.
    pub fn statistics_of(&self, relation: Oid) -> impl Iterator<Item = &StatisticExt> {
        self.data().statistics_objects().filter(move |s| s.relation == relation)
    }

    /// What ANALYZE / VACUUM last recorded for a relation.
    pub fn relation_stats(&self, relation: Oid) -> Option<&Arc<RelationStats>> {
        self.data().stats.get(&relation)
    }
}

impl CatalogEnv {
    /// PG `get_statistics_object_oid`: an explicit schema must exist (3F000); otherwise the first match on
    /// the search path.
    pub fn lookup_statistic(&self, name: &QName) -> Result<Option<Oid>> {
        let snap = self.snapshot();
        if let Some(schema) = &name.schema {
            let ns = self.namespace_for_use(schema)?;
            return Ok(snap.statistic_in_namespace(ns, &name.name).map(|s| s.oid));
        }
        let temp = self.path().temp_namespace;
        Ok(self
            .path()
            .effective
            .iter()
            .filter(|ns| Some(**ns) != temp)
            .find_map(|ns| snap.statistic_in_namespace(*ns, &name.name))
            .map(|s| s.oid))
    }

    /// PG `StatisticsObjIsVisible`; `None` for an unknown OID.
    pub fn statistic_is_visible(&self, oid: Oid) -> Result<Option<bool>> {
        let Some(s) = self.snapshot().statistic_ext(oid) else { return Ok(None) };
        Ok(Some(self.lookup_statistic(&QName::new(None, s.name.clone()))? == Some(oid)))
    }

    /// The object's name, schema-qualified when the search path does not find it.
    pub fn format_statistic(&self, oid: Oid) -> Result<Option<String>> {
        let Some(s) = self.snapshot().statistic_ext(oid) else { return Ok(None) };
        let name = quote_identifier(&s.name)?;
        if self.statistic_is_visible(oid)? == Some(true) {
            return Ok(Some(name));
        }
        let schema = self.snapshot().namespace(s.namespace).map(|n| n.name.as_str()).unwrap_or_default();
        Ok(Some(format!("{}.{name}", quote_identifier(schema)?)))
    }
}

/// PG `defGetStatsTarget`-style range check of `SET STATISTICS n`: below -1 is an error, -1 is the
/// default, above the maximum is clamped with a WARNING.
pub fn check_statistics_target(target: i32) -> Result<(Option<i16>, Option<PgError>)> {
    if target < -1 {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("statistics target {target} is too low")));
    }
    if target == -1 {
        return Ok((None, None));
    }
    if target > MAX_STATISTICS_TARGET {
        let warning = PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("lowering statistics target to {MAX_STATISTICS_TARGET}"),
        )
        .with_severity(Severity::Warning);
        return Ok((Some(MAX_STATISTICS_TARGET as i16), Some(warning)));
    }
    Ok((Some(target as i16), None))
}

fn missing(name: &QName) -> PgError {
    PgError::new(SqlState::UNDEFINED_OBJECT, format!("statistics object \"{}\" does not exist", name.display()))
}

fn unsupported(message: impl Into<String>) -> PgError {
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, message)
}

fn address(oid: Oid) -> ObjectAddress {
    ObjectAddress::new(ObjClass::Statistic, oid)
}

/// PG `errdetail_relkind_not_supported`.
pub fn relkind_not_supported_detail(kind: RelKind) -> &'static str {
    match kind {
        RelKind::Table => "This operation is not supported for tables.",
        RelKind::Index => "This operation is not supported for indexes.",
        RelKind::Sequence => "This operation is not supported for sequences.",
        RelKind::Toast => "This operation is not supported for TOAST tables.",
        RelKind::View => "This operation is not supported for views.",
        RelKind::MatView => "This operation is not supported for materialized views.",
        RelKind::CompositeType => "This operation is not supported for composite types.",
        RelKind::ForeignTable => "This operation is not supported for foreign tables.",
        RelKind::PartitionedTable => "This operation is not supported for partitioned tables.",
        RelKind::PartitionedIndex => "This operation is not supported for partitioned indexes.",
    }
}

/// Error for a relation kind CREATE STATISTICS refuses.
pub fn wrong_relation_kind(name: &str, kind: RelKind) -> PgError {
    PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("cannot define statistics for relation \"{name}\""))
        .with_detail(relkind_not_supported_detail(kind))
}

impl CatalogTxn<'_> {
    /// CREATE STATISTICS (PG `CreateStatistics`).
    pub fn create_statistics(&mut self, spec: &StatisticsSpec) -> Result<()> {
        let env = self.env()?;
        let snap = env.snapshot().clone();
        let rel = snap
            .relation(spec.relation)
            .ok_or_else(|| errors::cache_lookup_failed("relation", spec.relation))?;
        if !matches!(rel.kind, RelKind::Table | RelKind::MatView | RelKind::ForeignTable | RelKind::PartitionedTable) {
            return Err(wrong_relation_kind(&rel.name, rel.kind));
        }
        self.require_owner(&ObjectAddress::relation(rel.oid))?;
        if rel.oid < FIRST_NORMAL_OID {
            return Err(PgError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                format!("permission denied: \"{}\" is a system catalog", rel.name),
            ));
        }

        let namespace = match &spec.name {
            Some(n) => env.creation_namespace_for(n.schema.as_deref(), &n.name)?,
            None => rel.namespace,
        };
        self.require_schema_create(namespace)?;
        // `pg_temp.name` may be the first object of the session's temporary schema.
        self.ensure_temp_namespace(namespace)?;
        let name = match &spec.name {
            Some(n) => n.name.clone(),
            None => {
                let parts: Vec<String> = spec
                    .keys
                    .iter()
                    .map(|k| match k {
                        StatisticsKey::Name(n) => n.clone(),
                        StatisticsKey::Column(_) | StatisticsKey::Expr { .. } => "expr".to_string(),
                    })
                    .collect();
                naming::choose_statistics_name(&snap, namespace, &rel.name, &parts)
            }
        };
        if snap.statistic_in_namespace(namespace, &name).is_some() {
            let message = format!("statistics object \"{name}\" already exists");
            if spec.if_not_exists {
                let mut notice = PgError::notice(format!("{message}, skipping"));
                notice.sqlstate = SqlState::DUPLICATE_OBJECT;
                self.notice(notice);
                return Ok(());
            }
            return Err(PgError::new(SqlState::DUPLICATE_OBJECT, message));
        }

        if spec.keys.len() > MAX_DIMENSIONS {
            return Err(PgError::new(
                SqlState(*b"54011"),
                format!("cannot have more than {MAX_DIMENSIONS} columns in statistics"),
            ));
        }
        let mut keys: Vec<i16> = Vec::new();
        let mut exprs: Vec<StoredExpr> = Vec::new();
        let mut expr_types: Vec<TypeId> = Vec::new();
        for key in &spec.keys {
            match key {
                StatisticsKey::Name(n) => {
                    if crate::ddl::common::is_system_column_name(n) {
                        return Err(system_columns());
                    }
                    let col = rel.columns.iter().find(|c| !c.dropped && c.name == *n).ok_or_else(|| {
                        PgError::new(SqlState::UNDEFINED_COLUMN, format!("column \"{n}\" does not exist"))
                    })?;
                    keys.push(checked_column(&env, col)?);
                }
                StatisticsKey::Column(attnum) => {
                    let col = rel.column(*attnum).filter(|c| !c.dropped).ok_or_else(system_columns)?;
                    keys.push(checked_column(&env, col)?);
                }
                StatisticsKey::Expr { expr, ty, columns } => {
                    for attnum in columns {
                        let col = rel.column(*attnum).ok_or_else(system_columns)?;
                        if col.generated == Some(GeneratedKind::Virtual) {
                            return Err(virtual_columns());
                        }
                    }
                    // An anonymous record means nothing outside the session that analyzed it (18.7
                    // `CheckAttributeType`, CVE-2026-120148).
                    let mut inner = ty.oid;
                    loop {
                        let info = pgarbor_types::registry::type_info(&env, inner)?;
                        if info.is_pseudo() {
                            let name = format_type(&env, inner, -1)?;
                            let message = format!("expression has pseudo-type {name}");
                            return Err(PgError::new(SqlState::INVALID_TABLE_DEFINITION, message));
                        }
                        if !info.is_array() || info.elem == 0 || info.elem == inner {
                            break;
                        }
                        inner = info.elem;
                    }
                    check_pseudo_within(&env, inner)?;
                    // A lone expression may have any type: only its own statistics are collected.
                    if spec.keys.len() > 1 {
                        check_expression_type(&env, *ty)?;
                    }
                    exprs.push(expr.clone());
                    expr_types.push(*ty);
                }
            }
        }

        let single_expr = spec.keys.len() == 1 && exprs.len() == 1;
        if single_expr && !spec.kinds.is_empty() {
            return Err(unsupported(
                "when building statistics on a single expression, statistics kinds may not be specified",
            ));
        }
        let mut wanted = [false; 3];
        for kind in &spec.kinds {
            let slot = match kind.as_str() {
                "ndistinct" => 0,
                "dependencies" => 1,
                "mcv" => 2,
                _ => {
                    return Err(PgError::new(SqlState::SYNTAX_ERROR, format!("unrecognized statistics kind \"{kind}\"")))
                }
            };
            wanted[slot] = true;
        }
        if spec.kinds.is_empty() {
            wanted = [spec.keys.len() >= 2; 3];
        }
        if spec.keys.len() < 2 && !single_expr {
            return Err(errors_invalid_definition("extended statistics require at least 2 columns"));
        }
        keys.sort_unstable();
        if keys.windows(2).any(|w| w[0] == w[1]) {
            return Err(PgError::new(SqlState::DUPLICATE_COLUMN, "duplicate column name in statistics definition"));
        }
        if exprs.iter().enumerate().any(|(i, e)| exprs[..i].iter().any(|o| o.sql == e.sql)) {
            return Err(PgError::new(SqlState::DUPLICATE_COLUMN, "duplicate expression in statistics definition"));
        }
        let mut kinds: Vec<u8> = [STATS_EXT_NDISTINCT, STATS_EXT_DEPENDENCIES, STATS_EXT_MCV]
            .into_iter()
            .zip(wanted)
            .filter_map(|(k, on)| on.then_some(k))
            .collect();
        if !exprs.is_empty() {
            kinds.push(STATS_EXT_EXPRESSIONS);
        }

        let oid = self.new_oid()?;
        let owner = self.current_user();
        self.put_ext(ExtObject::Statistic(StatisticExt {
            oid,
            name,
            namespace,
            owner,
            relation: rel.oid,
            keys,
            kinds,
            exprs,
            expr_types,
            target: None,
        }))?;
        self.record_created(address(oid));
        Ok(())
    }

    /// The copy of a statistics object made by `LIKE ... INCLUDING STATISTICS`, under a generated name
    /// (PG `generateClonedExtStatsStmt`).
    pub(crate) fn create_like_statistics(
        &mut self,
        table: Oid,
        kinds: &[u8],
        columns: &[String],
        exprs: &[StoredExpr],
        expr_types: &[TypeId],
    ) -> Result<ObjectAddress> {
        let snap = self.snapshot()?;
        let rel = snap.relation(table).ok_or_else(|| errors::cache_lookup_failed("relation", table))?;
        let mut keys = Vec::with_capacity(columns.len());
        for name in columns {
            let col = rel.column_by_name(name).ok_or_else(|| errors::column_does_not_exist(name))?;
            keys.push(col.attnum);
        }
        keys.sort_unstable();
        let parts: Vec<String> =
            columns.iter().cloned().chain(exprs.iter().map(|_| "expr".to_string())).collect();
        let name = naming::choose_statistics_name(&snap, rel.namespace, &rel.name, &parts);
        self.require_schema_create(rel.namespace)?;
        let oid = self.new_oid()?;
        let owner = self.current_user();
        self.put_ext(ExtObject::Statistic(StatisticExt {
            oid,
            name,
            namespace: rel.namespace,
            owner,
            relation: table,
            keys,
            kinds: kinds.to_vec(),
            exprs: exprs.to_vec(),
            expr_types: expr_types.to_vec(),
            target: None,
        }))?;
        self.record_created(address(oid));
        Ok(address(oid))
    }

    /// ALTER STATISTICS ... RENAME TO / OWNER TO / SET SCHEMA.
    pub fn alter_statistics(&mut self, name: &QName, action: &AlterExt) -> Result<()> {
        let oid = self.env()?.lookup_statistic(name)?.ok_or_else(|| missing(name))?;
        self.alter_ext_generic(&address(oid), action)
    }

    /// ALTER STATISTICS [IF EXISTS] name SET STATISTICS n (PG `AlterStatistics`); `None` = DEFAULT.
    pub fn set_statistics_target(&mut self, name: &QName, if_exists: bool, target: Option<i32>) -> Result<()> {
        let (target, warning) = check_statistics_target(target.unwrap_or(-1))?;
        if let Some(w) = warning {
            self.notice(w);
        }
        let env = self.env()?;
        let found = match env.lookup_statistic(name) {
            Err(e) if if_exists && e.sqlstate == SqlState::INVALID_SCHEMA_NAME => None,
            other => other?,
        };
        let Some(oid) = found else {
            if !if_exists {
                return Err(missing(name));
            }
            self.notice(PgError::notice(format!("statistics object \"{}\" does not exist, skipping", name.display())));
            return Ok(());
        };
        self.require_owner_of(&address(oid), Written::as_named(&name.display()))?;
        let Some(ExtObject::Statistic(mut s)) = self.ext_object(oid) else {
            return Err(errors::cache_lookup_failed("statistics object", oid));
        };
        s.target = target;
        self.put_ext(ExtObject::Statistic(s))
    }

    /// DROP STATISTICS [IF EXISTS] name, ... Owning the object or its schema is enough (PG `RemoveObjects`).
    pub fn drop_statistics(&mut self, names: &[QName], if_exists: bool, cascade: bool) -> Result<()> {
        let env = self.env()?;
        let mut targets = Vec::new();
        for name in names {
            let found = match env.lookup_statistic(name) {
                Err(e) if if_exists && e.sqlstate == SqlState::INVALID_SCHEMA_NAME => {
                    self.notice(PgError::notice(format!("{}, skipping", e.message)));
                    continue;
                }
                other => other?,
            };
            match found {
                Some(oid) => {
                    self.require_drop(&address(oid), Written::as_named(&name.display()))?;
                    targets.push(address(oid));
                }
                None if if_exists => {
                    let text = format!("statistics object \"{}\" does not exist, skipping", name.display());
                    self.notice(PgError::notice(text));
                }
                None => return Err(missing(name)),
            }
        }
        if targets.is_empty() {
            return Ok(());
        }
        self.drop_objects(&targets, if cascade { DropBehavior::Cascade } else { DropBehavior::Restrict })
    }

    // -------------------------------------------------------------------------- collected data

    /// Change the stored statistics of `relation`, creating the row when there is none.
    pub fn update_stats(&mut self, relation: Oid, f: impl FnOnce(&mut RelationStats)) -> Result<()> {
        // The row as it is now: ANALYZE writes it without the lock that keeps the schema still.
        let old = self.latest_stats(relation)?;
        let mut new = old.as_deref().cloned().unwrap_or_else(|| RelationStats::new(relation));
        f(&mut new);
        if old.as_deref() == Some(&new) {
            return Ok(());
        }
        for (index, row) in index_size_rows(old.as_deref(), &new, |i| self.data.indexes.contains_key(&i)) {
            match row {
                Some(row) => persist::put_object_version(&mut *self.store, &CatalogObject::Stats(Arc::new(row)), None)?,
                None => {
                    self.store.delete(&stats_key(index))?;
                }
            }
        }
        self.put(CatalogObject::Stats(Arc::new(new)))
    }

    fn latest_stats(&self, relation: Oid) -> Result<Option<Arc<RelationStats>>> {
        self.stored_stats(relation)
    }

    /// Like [`Self::update_stats`], but does nothing for a relation without statistics.
    fn edit_stats(&mut self, relation: Oid, f: impl FnOnce(&mut RelationStats)) -> Result<()> {
        if self.latest_stats(relation)?.is_some() {
            self.update_stats(relation, f)?;
        }
        Ok(())
    }

    /// The relation is gone.
    pub(crate) fn forget_relation_stats(&mut self, relation: Oid) -> Result<()> {
        if self.latest_stats(relation)?.is_some() {
            self.remove(ObjKind::Stats, relation)?;
        }
        Ok(())
    }

    /// The index `index` of `table` is gone.
    pub(crate) fn forget_index_stats(&mut self, table: Oid, index: Oid) -> Result<()> {
        if self.stored_stats(index)?.is_some() {
            self.remove(ObjKind::Stats, index)?;
        }
        self.edit_stats(table, |s| s.indexes.retain(|i| i.index != index))
    }

    /// The column was dropped or changed its type (PG `RemoveStatistics(relid, attnum)`).
    pub(crate) fn forget_column_stats(&mut self, table: Oid, attnum: i16) -> Result<()> {
        self.edit_stats(table, |s| s.columns.retain(|c| c.attnum != attnum))
    }

    /// ALTER COLUMN TYPE: the column's statistics and the data of the statistics objects that read it no
    /// longer apply. A rewritten table also starts over with unknown size estimates.
    pub(crate) fn stats_after_type_change(&mut self, table: Oid, attnum: i16, rewritten: bool) -> Result<()> {
        let column = ObjectAddress::column(table, attnum);
        let affected: Vec<Oid> = self
            .data()
            .statistics_objects()
            .filter(|s| s.relation == table)
            .filter(|s| s.keys.contains(&attnum) || s.exprs.iter().any(|e| e.depends_on.contains(&column)))
            .map(|s| s.oid)
            .collect();
        self.edit_stats(table, |s| {
            s.columns.retain(|c| c.attnum != attnum);
            s.extended.retain(|e| !affected.contains(&e.statistic));
            if rewritten {
                s.pages = 0;
                s.tuples = -1.0;
                s.all_visible = 0;
                s.visible_below = 0;
                s.counted_at = None;
            }
        })
    }

    /// A column under the object changed its type: check the definition as CREATE STATISTICS does
    /// and store the expressions as they bind now, given with their types in definition order.
    pub fn redefine_statistic(&mut self, statistic: Oid, exprs: Vec<(StoredExpr, TypeId)>) -> Result<()> {
        let env = self.env()?;
        let mut updated = self
            .data()
            .statistics_objects()
            .find(|s| s.oid == statistic)
            .cloned()
            .ok_or_else(|| PgError::internal(format!("cache lookup failed for statistics object {statistic}")))?;
        let rel = self
            .data()
            .relations
            .get(&updated.relation)
            .ok_or_else(|| PgError::internal(format!("cache lookup failed for relation {}", updated.relation)))?;
        for attnum in &updated.keys {
            checked_column(&env, rel.column(*attnum).ok_or_else(system_columns)?)?;
        }
        if updated.keys.len() + exprs.len() > 1 {
            for (_, ty) in &exprs {
                check_expression_type(&env, *ty)?;
            }
        }
        updated.expr_types = exprs.iter().map(|(_, ty)| *ty).collect();
        updated.exprs = exprs.into_iter().map(|(e, _)| e).collect();
        // The object is made again from its definition, which carries no statistics target.
        updated.target = None;
        self.put_ext(ExtObject::Statistic(updated))
    }

    /// The statistics object was dropped, or a column it covers changed its type.
    pub(crate) fn forget_statistic_data(&mut self, statistic: Oid) -> Result<()> {
        let table = self.data().statistics_objects().find(|s| s.oid == statistic).map(|s| s.relation);
        match table {
            Some(t) => self.edit_stats(t, |s| s.extended.retain(|e| e.statistic != statistic)),
            None => Ok(()),
        }
    }
}

fn system_columns() -> PgError {
    unsupported("statistics creation on system columns is not supported")
}

fn virtual_columns() -> PgError {
    unsupported("statistics creation on virtual generated columns is not supported")
}

fn errors_invalid_definition(message: &str) -> PgError {
    PgError::new(SqlState::INVALID_OBJECT_DEFINITION, message)
}

/// PG `CheckAttributeType` (flags 0) below a statistics expression's type: a composite's attributes, a
/// domain's base type, an array's element. Any pseudo-type found is named by the attribute holding it.
fn check_pseudo_within(env: &CatalogEnv, ty: Oid) -> Result<()> {
    let info = pgarbor_types::registry::type_info(env, ty)?;
    if info.typtype == b'd' {
        return check_pseudo_within(env, info.basetype);
    }
    if info.typtype == b'c' {
        if let Some(rel) = env.snapshot().relation(info.relid) {
            for col in rel.visible_columns() {
                let cinfo = pgarbor_types::registry::type_info(env, col.type_id.oid)?;
                if cinfo.is_pseudo() {
                    let name = format_type(env, col.type_id.oid, -1)?;
                    let message = format!("column \"{}\" has pseudo-type {name}", col.name);
                    return Err(PgError::new(SqlState::INVALID_TABLE_DEFINITION, message));
                }
                check_pseudo_within(env, col.type_id.oid)?;
            }
        }
    }
    if info.is_array() && info.elem != 0 && info.elem != ty {
        return check_pseudo_within(env, info.elem);
    }
    Ok(())
}

/// An expression of a multivariate object needs a type with a default btree operator class.
fn check_expression_type(env: &CatalogEnv, ty: TypeId) -> Result<()> {
    if pgarbor_types::compare::is_orderable(env, ty)? {
        return Ok(());
    }
    Err(unsupported(format!(
        "expression cannot be used in multivariate statistics because its type {} has no default btree operator \
         class",
        pgarbor_types::names::display_name(env, ty.oid)
    )))
}

/// A plain column key: not virtual, and of a type with a default btree operator class.
fn checked_column(env: &CatalogEnv, col: &Column) -> Result<i16> {
    if col.generated == Some(GeneratedKind::Virtual) {
        return Err(virtual_columns());
    }
    if !pgarbor_types::compare::is_orderable(env, col.type_id)? {
        return Err(unsupported(format!(
            "column \"{}\" cannot be used in statistics because its type {} has no default btree operator class",
            col.name,
            pgarbor_types::names::display_name(env, col.type_id.oid)
        )));
    }
    Ok(col.attnum)
}

/// `COMMENT ON STATISTICS` target.
pub(crate) fn resolve(env: &CatalogEnv, name: &QName, missing_ok: bool) -> Result<Option<ObjectAddress>> {
    match env.lookup_statistic(name)? {
        Some(oid) => Ok(Some(address(oid))),
        None if missing_ok => Ok(None),
        None => Err(missing(name)),
    }
}

/// `ExtObjRef` for a statistics object name.
pub fn object_ref(name: QName) -> ExtObjRef {
    ExtObjRef::Statistic(name)
}

// ------------------------------------------------------------------------------------------------
// ruleutils: pg_get_statisticsobjdef*

/// Text of one expression as ruleutils prints it in a list: a bare function call stays as it is,
/// anything else is parenthesized (the stored text already carries its parentheses).
fn expression_item(sql: &str) -> String {
    if looks_like_function(sql) || is_enclosed(sql) {
        sql.to_string()
    } else {
        format!("({sql})")
    }
}

/// `name(...)` spanning the whole text (PG `looks_like_function`).
fn looks_like_function(sql: &str) -> bool {
    let Some(open) = sql.find('(') else { return false };
    let name = &sql[..open];
    !name.is_empty()
        && name.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | '"' | '$'))
        && is_enclosed(&sql[open..])
}

/// The first parenthesis closes at the very end.
fn is_enclosed(sql: &str) -> bool {
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    for (i, c) in sql.char_indices() {
        match (quote, c) {
            (Some(q), _) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i + 1 == sql.len();
                }
            }
            (None, _) if depth == 0 => return false,
            _ => {}
        }
    }
    false
}

/// The `=` and `<` operators of a type (PG `get_sort_group_operators`): from its default btree operator
/// class, else `=` alone from the default hash class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SortOperators {
    pub eq: Oid,
    pub lt: Option<Oid>,
}

/// `None` = the type has no equality operator.
pub fn default_operators(env: &CatalogEnv, ty: Oid) -> Option<SortOperators> {
    const BTREE: IndexMethod = IndexMethod::Btree;
    const HASH: IndexMethod = IndexMethod::Hash;
    let member = |method: IndexMethod, strategy: i16| {
        let class = crate::index_am::default_opclass(env, ty, method)?;
        let row = crate::builtin::OPCLASSES.rows.iter().find(|r| oid_cell(r, 0) == Some(class))?;
        let (family, input) = (oid_cell(row, 5)?, oid_cell(row, 6)?);
        crate::builtin::ext_rows::AMOPS
            .iter()
            .find(|a| (a.1, a.2, a.3, a.4, a.5) == (family, input, input, strategy, b's'))
            .map(|a| a.6)
    };
    // The container classes (arrays, composites) only work when the types inside do.
    if pgarbor_types::compare::is_orderable(env, TypeId::of(ty)).unwrap_or(false) {
        if let (Some(eq), lt @ Some(_)) = (member(BTREE, 3), member(BTREE, 1)) {
            return Some(SortOperators { eq, lt });
        }
    }
    let container = env.type_info(ty).is_some_and(|i| matches!(i.category, b'A' | b'C'));
    (!container).then(|| member(HASH, 1)).flatten().map(|eq| SortOperators { eq, lt: None })
}

fn oid_cell(row: &[Option<&str>], col: usize) -> Option<Oid> {
    row.get(col).copied().flatten()?.parse().ok()
}

/// `pg_get_statisticsobjdef(oid)`; `columns_only` = `pg_get_statisticsobjdef_columns`.
pub fn statistics_definition(env: &CatalogEnv, oid: Oid, columns_only: bool) -> Result<Option<String>> {
    let snap = env.snapshot();
    let Some(s) = snap.statistic_ext(oid) else { return Ok(None) };
    let rel = snap.relation(s.relation).ok_or_else(|| errors::cache_lookup_failed("relation", s.relation))?;
    let mut items = Vec::new();
    for key in &s.keys {
        let name = rel.column(*key).map(|c| c.name.as_str()).unwrap_or_default();
        items.push(quote_identifier(name)?);
    }
    for e in &s.exprs {
        // PG prints a statistics definition without redundant parentheses.
        items.push(expression_item(&env.print_stored(TextOwner::Relation(s.relation), e, PrintStyle::new(true))?));
    }
    let items = items.join(", ");
    if columns_only {
        return Ok(Some(items));
    }
    let schema = snap.namespace(s.namespace).map(|n| n.name.as_str()).unwrap_or_default();
    let all = [(STATS_EXT_NDISTINCT, "ndistinct"), (STATS_EXT_DEPENDENCIES, "dependencies"), (STATS_EXT_MCV, "mcv")];
    let on: Vec<&str> = all.iter().filter(|(k, _)| s.has_kind(*k)).map(|(_, w)| *w).collect();
    // PG leaves the kinds out when all are enabled, and for a single expression, which has none.
    let kinds = if on.is_empty() || on.len() == all.len() { String::new() } else { format!(" ({})", on.join(", ")) };
    Ok(Some(format!(
        "CREATE STATISTICS {}.{}{kinds} ON {items} FROM {}",
        quote_identifier(schema)?,
        quote_identifier(&s.name)?,
        env.reg_name_impl(pgarbor_types::context::RegKind::Class, s.relation)?.unwrap_or_default()
    )))
}

/// `pg_get_statisticsobjdef_expressions(oid)`: NULL without expressions.
pub fn statistics_expressions(env: &CatalogEnv, oid: Oid) -> Result<Option<Vec<String>>> {
    let Some(s) = env.snapshot().statistic_ext(oid).filter(|s| !s.exprs.is_empty()) else { return Ok(None) };
    let print = |e| env.print_stored(TextOwner::Relation(s.relation), e, PrintStyle::default());
    s.exprs.iter().map(|e| Ok(print(e)?.into_owned())).collect::<Result<_>>().map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expression_items_follow_ruleutils() {
        assert_eq!(expression_item("lower(c)"), "lower(c)");
        assert_eq!(expression_item("date_trunc('day'::text, d)"), "date_trunc('day'::text, d)");
        assert_eq!(expression_item("(a + 1)"), "(a + 1)");
        assert_eq!(expression_item("(a)::text"), "((a)::text)");
        assert_eq!(expression_item("lower(')') || x"), "(lower(')') || x)");
    }

    #[test]
    fn default_operators_follow_the_operator_classes() {
        let (_, env) = crate::testing::bootstrapped().unwrap();
        let ops = |ty| default_operators(&env, ty).map(|o| (o.eq, o.lt));
        assert_eq!(ops(23), Some((96, Some(97))));
        assert_eq!(ops(1043), Some((98, Some(664))), "varchar uses the text operators");
        assert_eq!(ops(1007), Some((1070, Some(1072))));
        assert_eq!(ops(28), Some((352, None)), "xid has equality only");
        assert_eq!(ops(114), None, "json has neither");
        assert_eq!(ops(199), None, "json[] neither");
    }

    #[test]
    fn targets_are_range_checked() {
        assert_eq!(check_statistics_target(-2).unwrap_err().message, "statistics target -2 is too low");
        assert_eq!(check_statistics_target(-1).unwrap().0, None);
        assert_eq!(check_statistics_target(0).unwrap().0, Some(0));
        let (n, w) = check_statistics_target(20_000).unwrap();
        assert_eq!((n, w.map(|w| w.into_inner().message)), (Some(10_000), Some("lowering statistics target to 10000".into())));
    }
}
