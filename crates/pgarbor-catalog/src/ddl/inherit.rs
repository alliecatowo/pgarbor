//! Table inheritance and partition-of column merging for CREATE TABLE (PG `tablecmds.c`
//! `MergeAttributes`, `MergeChildAttribute`, `MergeInheritedAttribute`, `MergeCheckConstraint`,
//! `heap.c` `AddRelationNotNullConstraints`). Amendment pgarbor-catalog-09.
//!
//! ## Positions of the binder
//! The binder binds the child's own expressions (defaults, CHECKs) against a column scope of
//! `local columns ++ inherited-only columns` (parents' columns, merged by name in parent order,
//! that the child does not redeclare). `ObjectAddress::column(SELF_REL, pos)` dependencies use
//! those 1-based positions; [`Merged::position_map`] translates them to final attnums.
//! For a partition the scope is the parent's visible columns in order (positions are final).
use super::spec::*;
use crate::errors;
use crate::env::CatalogEnv;
use crate::model::*;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::names::format_type;

/// An inherited CHECK constraint (expression already mapped to the child's attnums, `SELF_REL`).
#[derive(Clone, Debug)]
pub(crate) struct InhCheck {
    pub name: String,
    pub expr: StoredExpr,
    /// Final attnums referenced.
    pub columns: Vec<i16>,
    pub inh_count: i16,
    pub enforced: bool,
}

/// Result of [`CatalogTxn::merge_attributes`].
#[derive(Clone, Debug)]
pub(crate) struct Merged {
    /// Final column list (attnum = index + 1). Inherited not-null is NOT folded into `not_null`
    /// (see `not_nulls`); local `NOT NULL` keeps its spec value.
    pub columns: Vec<ColumnSpec>,
    pub is_local: Vec<bool>,
    pub inh_count: Vec<i16>,
    /// Binder position (index) -> final attnum.
    pub position_map: Vec<i16>,
    pub checks: Vec<InhCheck>,
    /// Inherited not-null constraints: (final attnum, parent constraint name, count of parents).
    pub not_nulls: Vec<(i16, String, i16)>,
    pub parents: Vec<Oid>,
}

/// Accumulated state while merging parent columns into a child table.
struct InhMergeState {
    inh: Vec<ColumnSpec>,
    inh_count: Vec<i16>,
    // Default per inherited column: None, Some(Some(expr)) or Some(None) for "conflicting".
    defaults: Vec<Option<Option<StoredExpr>>>,
    nn_flags: Vec<bool>,
}

/// Accumulated state while merging a child's own column definitions onto inherited columns.
struct LocalMergeState {
    n_inh: usize,
    columns: Vec<ColumnSpec>,
    is_local: Vec<bool>,
    counts: Vec<i16>,
    bogus: Vec<bool>,
    // Expressions that come from the child's own definitions (binder positions).
    local_exprs: Vec<bool>,
    local_final: Vec<i16>,
}

/// Does a stored expression of table `rel` read the table's whole row?
pub fn reads_whole_row(expr: &StoredExpr, rel: Oid) -> bool {
    expr.depends_on.iter().any(|d| d.class == ObjClass::Relation && d.oid == rel && d.sub_id == 0)
}

/// Rewrite column dependencies of `expr` on relation `from` through `map` and retarget them to `to`.
pub fn remap_expr(expr: &StoredExpr, from: Oid, to: Oid, map: &dyn Fn(i16) -> Option<i16>) -> StoredExpr {
    let mut e = expr.clone();
    for d in e.depends_on.iter_mut() {
        if d.class == ObjClass::Relation && d.oid == from {
            d.oid = to;
            if d.sub_id > 0
                && let Some(n) = map(d.sub_id as i16) {
                    d.sub_id = n as i32;
                }
        }
    }
    e.bound = None;
    e
}

fn type_conflict(env: &dyn pgarbor_types::TypeEnv, msg: String, a: pgarbor_types::TypeId, b: pgarbor_types::TypeId) -> PgError {
    let fa = format_type(env, a.oid, a.typmod).unwrap_or_else(|_| a.oid.to_string());
    let fb = format_type(env, b.oid, b.typmod).unwrap_or_else(|_| b.oid.to_string());
    PgError::new(SqlState::DATATYPE_MISMATCH, msg).with_detail(format!("{fa} versus {fb}"))
}

/// DETAIL of a collation conflict between two definitions of a column.
fn collation_versus(env: &CatalogEnv, a: Oid, b: Oid) -> String {
    let name = |oid: Oid| env.collation_info(oid).map_or_else(|| oid.to_string(), |c| c.name);
    format!("\"{}\" versus \"{}\"", name(a), name(b))
}

/// `<what> has a storage parameter conflict`.
fn storage_conflict(what: String, a: Option<u8>, b: Option<u8>) -> PgError {
    let name = |storage: Option<u8>| match storage {
        Some(b'p') => "PLAIN",
        Some(b'e') => "EXTERNAL",
        Some(b'm') => "MAIN",
        Some(b'x') => "EXTENDED",
        _ => "???",
    };
    PgError::new(SqlState::DATATYPE_MISMATCH, format!("{what} has a storage parameter conflict"))
        .with_detail(format!("{} versus {}", name(a), name(b)))
}

/// Definitions of `column` that both name a compression method must name the same one.
fn check_compression(column: &str, a: Option<u8>, b: Option<u8>) -> Result<()> {
    let name = |method: u8| if method == b'l' { "lz4" } else { "pglz" };
    match (a, b) {
        (Some(a), Some(b)) if a != b => Err(PgError::new(
            SqlState::DATATYPE_MISMATCH,
            format!("column \"{column}\" has a compression method conflict"),
        )
        .with_detail(format!("{} versus {}", name(a), name(b)))),
        _ => Ok(()),
    }
}

impl<'a> CatalogTxn<'a> {
    /// The parents of a CREATE TABLE: `INHERITS` list or the `PARTITION OF` parent.
    pub(crate) fn create_parents(spec: &CreateTableSpec) -> Vec<Oid> {
        match &spec.extra.partition_of {
            Some(p) => vec![p.parent],
            None => spec.inherits.clone(),
        }
    }

    /// PG `MergeAttributes` (module docs).
    pub(crate) fn merge_attributes(&mut self, spec: &CreateTableSpec) -> Result<Merged> {
        let env = self.env()?;
        let is_partition = spec.extra.partition_of.is_some();
        let parents = Self::create_parents(spec);
        let mut seen_parents: Vec<Oid> = Vec::new();
        let mut state = InhMergeState {
            inh: Vec::new(),
            inh_count: Vec::new(),
            defaults: Vec::new(),
            nn_flags: Vec::new(),
        };
        let mut checks: Vec<InhCheck> = Vec::new();
        let mut not_nulls: Vec<(i16, String)> = Vec::new();

        for parent in &parents {
            let rel = self
                .data()
                .relations
                .get(parent)
                .cloned()
                .ok_or_else(|| errors::cache_lookup_failed("relation", *parent))?;
            Self::validate_inherit_parent(&rel, *parent, spec, is_partition, &seen_parents)?;
            seen_parents.push(*parent);
            self.require_owner(&ObjectAddress::relation(*parent))?;
            let parent_nn: Vec<(i16, String)> = self
                .data()
                .constraints
                .values()
                .filter(|c| c.table == *parent && c.kind == ConstraintKind::NotNull && !c.no_inherit)
                .filter_map(|c| c.columns.first().map(|a| (*a, c.name.clone())))
                .collect();
            let attmap = self.merge_parent_columns(&env, &rel, *parent, &parent_nn, &mut state)?;
            let map = |a: i16| -> Option<i16> {
                attmap.get((a - 1) as usize).copied().filter(|n| *n > 0)
            };
            self.merge_parent_checks(*parent, &map, &mut checks)?;
            for (a, name) in parent_nn {
                if let Some(n) = map(a) {
                    not_nulls.push((n, name));
                }
            }
        }

        // Merge the child's own column definitions.
        let mut local_state = LocalMergeState::from_inherited(&state);
        for (pos, local) in spec.columns.iter().enumerate() {
            self.merge_local_column(&env, is_partition, pos, local, &mut local_state)?;
        }
        let _ = state.nn_flags;
        finalize_merged_attributes(spec, is_partition, &state.inh, local_state, checks, not_nulls, parents)
    }

    fn validate_inherit_parent(
        rel: &Relation,
        parent: Oid,
        spec: &CreateTableSpec,
        is_partition: bool,
        seen_parents: &[Oid],
    ) -> Result<()> {
        if !is_partition && spec.extra.partition_key.is_some() {
            return Err(PgError::new(
                SqlState::INVALID_TABLE_DEFINITION,
                "cannot create partitioned table as inheritance child",
            ));
        }
        if seen_parents.contains(&parent) {
            return Err(PgError::new(
                SqlState::DUPLICATE_TABLE,
                format!("relation \"{}\" would be inherited from more than once", rel.name),
            ));
        }
        if !is_partition {
            if rel.kind == RelKind::PartitionedTable {
                return Err(PgError::new(
                    SqlState::WRONG_OBJECT_TYPE,
                    format!("cannot inherit from partitioned table \"{}\"", rel.name),
                ));
            }
            if rel.partition_of.is_some() {
                return Err(PgError::new(
                    SqlState::WRONG_OBJECT_TYPE,
                    format!("cannot inherit from partition \"{}\"", rel.name),
                ));
            }
        }
        if !matches!(rel.kind, RelKind::Table | RelKind::PartitionedTable | RelKind::ForeignTable) {
            return Err(PgError::new(
                SqlState::WRONG_OBJECT_TYPE,
                format!("inherited relation \"{}\" is not a table or foreign table", rel.name),
            ));
        }
        if is_partition && rel.persistence != Persistence::Temp && spec.persistence == Persistence::Temp {
            return Err(PgError::new(
                SqlState::WRONG_OBJECT_TYPE,
                format!("cannot create a temporary relation as partition of permanent relation \"{}\"", rel.name),
            ));
        }
        if spec.persistence != Persistence::Temp && rel.persistence == Persistence::Temp {
            return Err(PgError::new(
                SqlState::WRONG_OBJECT_TYPE,
                if is_partition {
                    format!("cannot create a permanent relation as partition of temporary relation \"{}\"", rel.name)
                } else {
                    format!("cannot inherit from temporary relation \"{}\"", rel.name)
                },
            ));
        }
        Ok(())
    }

    fn merge_parent_columns(
        &mut self,
        env: &CatalogEnv,
        rel: &Relation,
        parent: Oid,
        parent_nn: &[(i16, String)],
        state: &mut InhMergeState,
    ) -> Result<Vec<i16>> {
        let mut attmap: Vec<i16> = vec![0; rel.columns.len()];
        let mut pending_defaults: Vec<(usize, StoredExpr)> = Vec::new();
        for col in &rel.columns {
            if col.dropped {
                continue;
            }
            let mut newdef = ColumnSpec::new(col.name.clone(), col.type_id);
            newdef.collation = Some(col.collation);
            newdef.ndims = col.ndims;
            newdef.storage = col.storage;
            newdef.compression = col.compression;
            let idx = match state.inh.iter().position(|c| c.name == col.name) {
                Some(i) => {
                    self.notice(PgError::notice(format!(
                        "merging multiple inherited definitions of column \"{}\"",
                        col.name
                    )));
                    let prev = &state.inh[i];
                    if prev.type_id != col.type_id {
                        return Err(type_conflict(
                            env,
                            format!("inherited column \"{}\" has a type conflict", col.name),
                            prev.type_id,
                            col.type_id,
                        ));
                    }
                    if prev.collation != Some(col.collation) {
                        return Err(PgError::new(
                            SqlState(*b"42P21"),
                            format!("inherited column \"{}\" has a collation conflict", col.name),
                        )
                        .with_detail(collation_versus(env, prev.collation.unwrap_or(0), col.collation)));
                    }
                    let storage = |s: Option<u8>| s.or_else(|| pgarbor_types::TypeEnv::type_info(env, col.type_id.oid).map(|t| t.storage));
                    if storage(prev.storage) != storage(col.storage) {
                        return Err(storage_conflict(
                            format!("inherited column \"{}\"", col.name),
                            storage(prev.storage),
                            storage(col.storage),
                        ));
                    }
                    check_compression(&col.name, prev.compression, col.compression)?;
                    let prev_gen = prev.generated.as_ref().map(|g| g.kind);
                    if prev_gen != col.generated {
                        return Err(PgError::new(
                            SqlState::DATATYPE_MISMATCH,
                            format!("inherited column \"{}\" has a generation conflict", col.name),
                        ));
                    }
                    if state.inh[i].compression.is_none() {
                        state.inh[i].compression = col.compression;
                    }
                    state.inh_count[i] += 1;
                    i
                }
                None => {
                    if let Some(kind) = col.generated
                        && let Some(d) = &col.default {
                            newdef.generated = Some(GeneratedSpec { kind, expr: d.expr.clone() });
                        }
                    state.inh.push(newdef);
                    state.inh_count.push(1);
                    state.defaults.push(None);
                    state.nn_flags.push(false);
                    state.inh.len() - 1
                }
            };
            attmap[(col.attnum - 1) as usize] = (idx + 1) as i16;
            if parent_nn.iter().any(|(a, _)| *a == col.attnum) {
                state.nn_flags[idx] = true;
            }
            // Parents must agree on a default and on a generation expression alike.
            if let Some(d) = &col.default {
                pending_defaults.push((idx, d.expr.clone()));
            }
        }
        let map = |a: i16| -> Option<i16> {
            attmap.get((a - 1) as usize).copied().filter(|n| *n > 0)
        };
        for (idx, expr) in pending_defaults {
            let expr = remap_expr(&expr, parent, SELF_REL, &map);
            state.defaults[idx] = match state.defaults[idx].take() {
                None => Some(Some(expr)),
                Some(Some(prev)) if prev.sql == expr.sql => Some(Some(prev)),
                Some(_) => Some(None),
            };
        }
        // Generated expressions of new inherited columns need their dependencies mapped too.
        for c in state.inh.iter_mut() {
            if let Some(g) = c.generated.as_mut()
                && g.expr.depends_on.iter().any(|d| d.class == ObjClass::Relation && d.oid == parent) {
                    g.expr = remap_expr(&g.expr, parent, SELF_REL, &map);
                }
        }
        Ok(attmap)
    }

    fn merge_parent_checks(
        &self,
        parent: Oid,
        map: &dyn Fn(i16) -> Option<i16>,
        checks: &mut Vec<InhCheck>,
    ) -> Result<()> {
        let parent_checks: Vec<Constraint> = {
            let mut v: Vec<Constraint> = self
                .data()
                .constraints
                .values()
                .filter(|c| c.table == parent && c.kind == ConstraintKind::Check && !c.no_inherit)
                .cloned()
                .collect();
            v.sort_by(|a, b| a.name.cmp(&b.name));
            v
        };
        for c in parent_checks {
            let Some(expr) = &c.check else { continue };
            if reads_whole_row(expr, parent) {
                let table = self.data().relations.get(&parent).map(|r| r.name.clone()).unwrap_or_default();
                return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "cannot convert whole-row table reference")
                    .with_detail(format!(
                        "Constraint \"{}\" contains a whole-row reference to table \"{}\".",
                        c.name, table
                    )));
            }
            let expr = remap_expr(expr, parent, SELF_REL, map);
            let columns: Vec<i16> = c.columns.iter().filter_map(|a| map(*a)).collect();
            match checks.iter_mut().find(|k| k.name == c.name) {
                Some(k) => {
                    if k.expr.sql != expr.sql {
                        return Err(PgError::new(
                            SqlState::DUPLICATE_OBJECT,
                            format!(
                                "check constraint name \"{}\" appears multiple times but with different expressions",
                                c.name
                            ),
                        ));
                    }
                    k.inh_count += 1;
                    if c.enforced {
                        k.enforced = true;
                    }
                }
                None => checks.push(InhCheck { name: c.name.clone(), expr, columns, inh_count: 1, enforced: c.enforced }),
            }
        }
        Ok(())
    }

    fn merge_local_column(
        &mut self,
        env: &CatalogEnv,
        is_partition: bool,
        pos: usize,
        local: &ColumnSpec,
        st: &mut LocalMergeState,
    ) -> Result<()> {
        match st.columns.iter().position(|c| c.name == local.name) {
            Some(i) if i < st.n_inh => {
                if !is_partition {
                    if i == pos {
                        self.notice(PgError::notice(format!(
                            "merging column \"{}\" with inherited definition",
                            local.name
                        )));
                    } else {
                        self.notice(
                            PgError::notice(format!(
                                "moving and merging column \"{}\" with inherited definition",
                                local.name
                            ))
                            .with_detail("User-specified column moved to the position of the inherited column."),
                        );
                    }
                }
                let inh_ty = st.columns[i].type_id;
                if !is_partition && inh_ty != local.type_id {
                    return Err(type_conflict(
                        env,
                        format!("column \"{}\" has a type conflict", local.name),
                        inh_ty,
                        local.type_id,
                    ));
                }
                // A partition's own column definition takes only its defaults and constraints from the
                // definition (PG MergeAttributes merges saved columns without collations): its COLLATE is not compared.
                if let (false, Some(lc), Some(ic)) = (is_partition, local.collation, st.columns[i].collation)
                    && lc != ic {
                        return Err(PgError::new(
                            SqlState(*b"42P21"),
                            format!("column \"{}\" has a collation conflict", local.name),
                        )
                        .with_detail(collation_versus(env, ic, lc)));
                    }
                if local.storage.is_some() {
                    let inherited =
                        st.columns[i].storage.or_else(|| pgarbor_types::TypeEnv::type_info(env, inh_ty.oid).map(|t| t.storage));
                    if inherited != local.storage {
                        return Err(storage_conflict(
                            format!("column \"{}\"", local.name),
                            inherited,
                            local.storage,
                        ));
                    }
                }
                check_compression(&local.name, st.columns[i].compression, local.compression)?;
                let target = &mut st.columns[i];
                if target.generated.is_some() {
                    if local.default.is_some() && local.generated.is_none() {
                        return Err(PgError::new(
                            SqlState::INVALID_COLUMN_DEFINITION,
                            format!("column \"{}\" inherits from generated column but specifies default", local.name),
                        ));
                    }
                    if local.identity.is_some() {
                        return Err(PgError::new(
                            SqlState::INVALID_COLUMN_DEFINITION,
                            format!("column \"{}\" inherits from generated column but specifies identity", local.name),
                        ));
                    }
                } else if local.generated.is_some() {
                    return Err(PgError::new(
                        SqlState::INVALID_COLUMN_DEFINITION,
                        format!("child column \"{}\" specifies generation expression", local.name),
                    )
                    .with_hint("A child table column cannot be generated unless its parent column is."));
                }
                if let (Some(ig), Some(lg)) = (&target.generated, &local.generated)
                    && ig.kind != lg.kind {
                        let word = |k: GeneratedKind| if k == GeneratedKind::Stored { "STORED" } else { "VIRTUAL" };
                        return Err(PgError::new(
                            SqlState::INVALID_COLUMN_DEFINITION,
                            format!("column \"{}\" inherits from generated column of different kind", local.name),
                        )
                        .with_detail(format!(
                            "Parent column is {}, child column is {}.",
                            word(ig.kind),
                            word(lg.kind)
                        )));
                    }
                if local.not_null.is_some() {
                    target.not_null = local.not_null.clone();
                    target.not_null_no_inherit = local.not_null_no_inherit;
                }
                target.identity = local.identity.clone();
                target.serial = local.serial;
                if let Some(g) = &local.generated {
                    target.generated = Some(g.clone());
                    st.bogus[i] = false;
                    st.local_exprs[i] = true;
                }
                if local.default.is_some() {
                    target.default = local.default.clone();
                    st.bogus[i] = false;
                    st.local_exprs[i] = true;
                }
                if local.storage.is_some() {
                    target.storage = local.storage;
                }
                if local.compression.is_some() {
                    target.compression = local.compression;
                }
                if !is_partition {
                    st.is_local[i] = true;
                }
                st.local_final.push((i + 1) as i16);
            }
            Some(_) => {
                return Err(PgError::new(
                    SqlState::DUPLICATE_COLUMN,
                    format!("column \"{}\" specified more than once", local.name),
                ))
            }
            None => {
                if is_partition {
                    return Err(errors::column_does_not_exist(&local.name));
                }
                st.columns.push(local.clone());
                st.local_exprs.push(true);
                st.is_local.push(true);
                st.counts.push(0);
                st.local_final.push(st.columns.len() as i16);
            }
        }
        Ok(())
    }
}

impl LocalMergeState {
    fn from_inherited(state: &InhMergeState) -> Self {
        let mut columns = Vec::new();
        let mut is_local = Vec::new();
        let mut counts = Vec::new();
        for (i, c) in state.inh.iter().enumerate() {
            let mut c = c.clone();
            if let Some(Some(d)) = &state.defaults[i]
                && c.generated.is_none() {
                    c.default = Some(d.clone());
                }
            columns.push(c);
            is_local.push(false);
            counts.push(state.inh_count[i]);
        }
        let bogus = state.defaults.iter().map(|d| matches!(d, Some(None))).collect();
        let local_exprs = vec![false; columns.len()];
        Self {
            n_inh: state.inh.len(),
            columns,
            is_local,
            counts,
            bogus,
            local_exprs,
            local_final: Vec::new(),
        }
    }
}

fn finalize_merged_attributes(
    spec: &CreateTableSpec,
    is_partition: bool,
    inh: &[ColumnSpec],
    mut st: LocalMergeState,
    checks: Vec<InhCheck>,
    not_nulls: Vec<(i16, String)>,
    parents: Vec<Oid>,
) -> Result<Merged> {
    if st.columns.len() > 1600 {
        return Err(PgError::new(SqlState(*b"54011"), "tables can have at most 1600 columns"));
    }
    for (i, b) in st.bogus.iter().enumerate() {
        if *b {
            let c = &st.columns[i];
            return Err(if c.generated.is_some() {
                PgError::new(
                    SqlState::INVALID_COLUMN_DEFINITION,
                    format!("column \"{}\" inherits conflicting generation expressions", c.name),
                )
                .with_hint("To resolve the conflict, specify a generation expression explicitly.")
            } else {
                PgError::new(
                    SqlState::INVALID_COLUMN_DEFINITION,
                    format!("column \"{}\" inherits conflicting default values", c.name),
                )
                .with_hint("To resolve the conflict, specify a default explicitly.")
            });
        }
    }
    // Binder positions: local columns, then inherited-only columns (partitions: parent order).
    let position_map: Vec<i16> = if is_partition {
        (1..=st.columns.len() as i16).collect()
    } else {
        let mut m = st.local_final;
        for (i, c) in inh.iter().enumerate() {
            if !spec.columns.iter().any(|l| l.name == c.name) {
                m.push((i + 1) as i16);
            }
        }
        m
    };
    let pmap = |p: i16| -> Option<i16> { position_map.get((p - 1) as usize).copied() };
    for (i, c) in st.columns.iter_mut().enumerate() {
        if !st.local_exprs[i] {
            continue;
        }
        if let Some(d) = c.default.as_mut() {
            *d = remap_expr(d, SELF_REL, SELF_REL, &pmap);
        }
        if let Some(g) = c.generated.as_mut() {
            g.expr = remap_expr(&g.expr, SELF_REL, SELF_REL, &pmap);
        }
    }
    // Group inherited not-nulls per column, keeping the first parent's constraint name.
    let mut nn: Vec<(i16, String, i16)> = Vec::new();
    for (a, name) in not_nulls {
        match nn.iter_mut().find(|(x, _, _)| *x == a) {
            Some(e) => e.2 += 1,
            None => nn.push((a, name, 1)),
        }
    }
    Ok(Merged {
        columns: st.columns,
        is_local: st.is_local,
        inh_count: st.counts,
        position_map,
        checks,
        not_nulls: nn,
        parents,
    })
}

#[path = "inherit_alter.rs"]
mod inherit_alter;
