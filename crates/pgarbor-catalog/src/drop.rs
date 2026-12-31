//! DROP planning and execution: RESTRICT/CASCADE dependency closure, PG-exact errors and NOTICEs,
//! and the catalog/data effects of deleting each object kind. Lease CAT-24 (opus-grade subtlety:
//! reporting order and the Auto/Internal/Normal flag algebra; assign sonnet minimum).
//! PG sources: `catalog/dependency.c` (`performDeletion`, `performMultipleDeletions`,
//! `findDependentObjects`, `reportDependentObjects`, `deleteOneObject`, `doDeletion`,
//! `object_address_present_add_flags`, flags `DEPFLAG_*`), `catalog/heap.c` (`heap_drop_with_catalog`,
//! `RemoveAttributeById`), `catalog/index.c` (`index_drop`), `commands/tablecmds.c`
//! (`ATExecDropColumn`), `catalog/objectaddress.c` (`getObjectDescription`).
//!
//! ## [`plan_drop`] (pure)
//! Input: the targets (addresses; a relation target means the whole relation; a column address
//! means DROP COLUMN), the behavior, and an env (snapshot + search path for descriptions).
//! 1. Build `DepGraph` (`depend.rs`). For each target compute the closure exactly like PG's
//!    `findDependentObjects`:
//!    - dependents of the object AND (for relations) of its columns; for `Auto`/`Internal` edges the
//!      dependent joins the deletion set with flag AUTO / INTERNAL, for `Normal` with flag NORMAL;
//!      flags of one object are OR-ed over all edges that reach it.
//!    - transitive: every newly added object's own dependents are added the same way (flags of the
//!      second hop are those of the NEW edge; an object reached through an AUTO/INTERNAL hop only is
//!      "silent").
//!    - **INTERNAL owner rule:** if a target (or an object reached through a NORMAL edge) itself has an
//!      INTERNAL dependency on an object that is NOT in the deletion set, it cannot be dropped alone:
//!      2BP01 `errors::required_by(<describe(target)>, <describe(owner)>)`, e.g. `cannot drop index
//!      t_a_key because constraint t_a_key on table t requires it` HINT `You can drop constraint
//!      t_a_key on table t instead.`; `cannot drop type t because table t requires it`; `cannot drop type
//!      t[] because type t requires it` (array types print as `t[]`); identity sequences:
//!      `cannot drop sequence t_d_seq because default value...`? no: because column d of table t
//!      requires it. Exception: dropping the owner's COLUMN (e.g. DROP COLUMN) or the owner itself
//!      puts the internal dependent in the set.
//!    - pinned objects (`ObjectAddress::is_pinned`) in the set -> 2BP01 `errors::required_by_system`.
//! 2. **RESTRICT:** any object in the set (other than the targets) whose accumulated flags contain no
//!    AUTO/INTERNAL bit -> 2BP01 `errors::dependent_objects_still_exist(desc(target), lines)`; lines =
//!    `<describe(dependent)> depends on <describe(the object it was reached from)>`, in PG's
//!    reporting order (`reportDependentObjects` walks the deletion order BACKWARDS, so objects
//!    closest to the target come first), capped by `errors` at 100 lines. Oracle (PG 18.6):
//!    `drop table t` with FK from t2 and views v -> v2:
//!    `constraint t2_x_fkey on table t2 depends on table t`, `view v depends on table t`,
//!    `view v2 depends on view v`; DROP COLUMN: title `cannot drop column a of table t because
//!    other objects depend on it`, line `view v depends on column a of table t`; DROP SCHEMA:
//!    `table t2 depends on schema zz_cat`; DROP TYPE: `column m of table w depends on type mood`;
//!    DROP SEQUENCE of a serial: `default value for column id of table t depends on sequence
//!    t_id_seq`; DROP CONSTRAINT t_pkey with an FK: title `cannot drop constraint t_pkey on table t
//!    because other objects depend on it`, line `constraint t2_x_fkey on table t2 depends on index
//!    t_pkey`. With several targets the title uses the FIRST target's description.
//! 3. **CASCADE:** the same set; NOTICE via `errors::drop_cascades_notice` listing every object with
//!    no AUTO/INTERNAL flag, excluding the targets, in PG's order (oracle: `drop cascades to
//!    constraint t2_x_fkey on table t2`, `view v`, `view v2`; `drop cascades to column m of table w`
//!    when dropping the type `mood`; schema drop lists `table zz_cat2.t` qualified when the schema is
//!    not on the search path). Descriptions come from `describe::describe` BEFORE anything is
//!    deleted.
//! 4. Deletion order for execution = dependents before referenced (reverse topological; ties by
//!    OID). `DropPlan::items` is that order.
//!
//! Dropping an object listed twice, or reachable from two targets, appears once. Targets that do
//! not exist are the caller's problem (XX000 `cache lookup failed`).
//!
//! ## [`CatalogTxn::drop_objects`] (applies a plan)
//! Calls `plan_drop`, queues the notices, then for each item in order:
//! - Relation (table/view/matview/composite): remove the `Relation` row (its rowtype/array
//!   types vanish with it, they are derived); queue `FollowUp::DropRelationData{relation}` for
//!   `Table`/`MatView`; clear descriptions of the relation (`classoid 1259`, all subids).
//! - Index: remove the row, `DropRelationData{index}`, clear descriptions.
//! - Sequence: remove the row, `FollowUp::DropSequenceState{sequence}`, clear descriptions.
//! - Column address `col(R,n)` (DROP COLUMN, or reached via a dropped type): rewrite the `Column`
//!   as dropped (`Column::dropped_name`, `type_id = TypeId::new(0, -1)`, `not_null = false`,
//!   `default = None`, `identity = None`, `generated = None`, `missing_value = None`, options
//!   cleared), clear its column comment. If the whole relation is also in the set the relation row
//!   simply goes away.
//! - Constraint: remove the row (descriptions too). `NotNull` constraint -> clear
//!   `Column::not_null` of its column unless that column/relation is being dropped. A PK/UNIQUE
//!   constraint's backing index is an INTERNAL dependent so it appears in the set separately.
//! - AttrDefault: set `Column::default = None` (and `generated = None`? generation expression
//!   removal is DROP EXPRESSION in `alter_column`, not a drop item) unless the column is going away.
//! - TypeObj (enum/domain): remove the row; its constraints (domain) are separate items.
//! - Function: remove the row. Namespace: remove the row (its contents are separate items).
//! - Role/Database: not droppable through this path (`role.rs`, `schema.rs`).
//!
//! Every removed object is appended with `record_dropped` and, for relations/indexes/sequences,
//! `follow_up`s are queued in deletion order. A relation that is the `ref_table` of FK constraints
//! is only reachable through Normal edges, so by construction no dangling FK remains.
//! After applying, `refresh()` must succeed (`CatalogSnapshot::build` validates references).
//!
//! ## Implementation notes
//! The closure is a port of PG's recursion: objects are appended to the target list in post-order
//! (dependents before the object), the flags of an object are those of the edge that first reached it
//! OR-ed with later edges, the "dependee" printed in RESTRICT lines is the object we recursed from, and
//! dependents are visited in PG's comparator order (OID descending, then catalog, then sub-id).
//! Divergence from the prose above, taken from `performMultipleDeletions` (`origObject` is NULL unless
//! there is exactly one target): with SEVERAL targets the RESTRICT title is `cannot drop desired
//! object(s) because other objects depend on them`.
use pgarbor_types::TypeEnv;
use crate::depend::{DepEntry, DepGraph};
use crate::describe::{describe, describe_existing};
use crate::env::CatalogEnv;
use crate::errors;
use crate::model::*;
use crate::snapshot::CatalogSnapshot;
use crate::txn::{CatalogTxn, FollowUp};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::TypeId;
use std::collections::{BTreeMap, HashMap, HashSet};

/// One object to delete, in execution order.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DropItem {
    pub address: ObjectAddress,
    /// True for the statement's explicit targets.
    pub explicit: bool,
    /// True when a normal (or reverse) dependency reached the object (PG `DEPFLAG_NORMAL`).
    pub normal: bool,
}

/// The ordered deletion set plus the NOTICEs CASCADE produces.
// CONTRACT
#[derive(Clone, Debug, Default)]
pub struct DropPlan {
    /// Dependents first.
    pub items: Vec<DropItem>,
    /// At most one `drop cascades to ...` NOTICE (CASCADE with non-silent dependents).
    pub notices: Vec<PgError>,
}

#[path = "drop_plan.rs"]
mod plan;
use plan::plan_with_graph;

/// Compute the deletion set (module docs). RESTRICT violations are returned as `Err`.
// CONTRACT
pub fn plan_drop(env: &CatalogEnv, targets: &[ObjectAddress], behavior: DropBehavior) -> Result<DropPlan> {
    if targets.is_empty() {
        return Ok(DropPlan::default());
    }
    let graph = DepGraph::build(env.snapshot())?;
    plan_with_graph(env, &graph, targets, behavior)
}

fn col_mut(r: &mut Relation, attnum: i16) -> Option<&mut Column> {
    if attnum < 1 {
        return None;
    }
    r.columns.get_mut(attnum as usize - 1)
}

impl<'a> CatalogTxn<'a> {
    /// [`Self::drop_internally`] with CASCADE and without the cascade NOTICEs: the implicit drops of
    /// `ON COMMIT DROP` and temporary-object cleanup (PG `PERFORM_DELETION_QUIETLY`).
    pub fn drop_quietly(&mut self, targets: &[ObjectAddress]) -> Result<()> {
        let kept = self.outcome.notices.len();
        self.drop_internally(targets, DropBehavior::Cascade)?;
        self.outcome.notices.truncate(kept);
        Ok(())
    }

    /// [`Self::drop_quietly`] for everything in a schema, which stays (PG `PERFORM_DELETION_SKIP_ORIGINAL`).
    pub fn drop_schema_contents_quietly(&mut self, schema: Oid) -> Result<()> {
        let target = ObjectAddress::new(ObjClass::Namespace, schema);
        let env = self.env()?;
        let mut plan = plan_drop(&env, &[target], DropBehavior::Cascade)?;
        plan.items.retain(|item| item.address != target);
        plan.notices.clear();
        let told = [&self.outcome.dropped, &self.outcome.dropped_original, &self.outcome.dropped_normal].map(Vec::len);
        self.apply_plan(&plan)?;
        self.outcome.dropped.truncate(told[0]);
        self.outcome.dropped_original.truncate(told[1]);
        self.outcome.dropped_normal.truncate(told[2]);
        Ok(())
    }

    /// [`Self::drop_objects`] for what goes as a side effect of a command that is no DROP: event triggers
    /// do not hear of it (PG `PERFORM_DELETION_INTERNAL`).
    pub(crate) fn drop_internally(&mut self, targets: &[ObjectAddress], behavior: DropBehavior) -> Result<()> {
        let told = [&self.outcome.dropped, &self.outcome.dropped_original, &self.outcome.dropped_normal].map(Vec::len);
        self.drop_objects(targets, behavior)?;
        self.outcome.dropped.truncate(told[0]);
        self.outcome.dropped_original.truncate(told[1]);
        self.outcome.dropped_normal.truncate(told[2]);
        Ok(())
    }

    /// Plan and apply a drop (module docs). Requires nothing about ownership: callers
    /// (`drop_stmt`, `alter_*`) check permissions first.
    // CONTRACT
    pub fn drop_objects(&mut self, targets: &[ObjectAddress], behavior: DropBehavior) -> Result<()> {
        let env = self.env()?;
        let plan = plan_drop(&env, targets, behavior)?;
        self.apply_plan(&plan)
    }

    /// Queue the plan's notices and delete its items in order.
    fn apply_plan(&mut self, plan: &DropPlan) -> Result<()> {
        for n in &plan.notices {
            self.notice(n.clone());
        }
        // Facts about the pre-drop catalog needed while items disappear one by one.
        let mut rel_set: HashSet<Oid> = HashSet::new();
        let mut type_set: HashSet<Oid> = HashSet::new();
        let mut dropped_cols: HashSet<(Oid, i16)> = HashSet::new();
        for it in &plan.items {
            let a = it.address;
            match (a.class, a.sub_id) {
                (ObjClass::Relation, 0) => {
                    rel_set.insert(a.oid);
                }
                (ObjClass::Relation, n) => {
                    if let Ok(n) = i16::try_from(n) {
                        dropped_cols.insert((a.oid, n));
                    }
                }
                (ObjClass::Type, _) => {
                    type_set.insert(a.oid);
                }
                _ => {}
            }
        }
        let mut derived_types: HashSet<Oid> = HashSet::new();
        let mut attrdef_owner: HashMap<Oid, (Oid, i16)> = HashMap::new();
        for r in self.data.relations.values() {
            if r.rowtype != 0 {
                derived_types.insert(r.rowtype);
            }
            if r.array_type != 0 {
                derived_types.insert(r.array_type);
            }
            for c in &r.columns {
                if let Some(d) = &c.default {
                    attrdef_owner.insert(d.oid, (r.oid, c.attnum));
                }
            }
        }
        for t in self.data.types.values() {
            if t.array_type != 0 {
                derived_types.insert(t.array_type);
            }
        }

        // Composite types that survive but lose an attribute: their stored values are rewritten.
        let mut reshaped: BTreeMap<Oid, Relation> = BTreeMap::new();
        for it in &plan.items {
            let a = it.address;
            if a.class == ObjClass::Relation && a.sub_id != 0 && !rel_set.contains(&a.oid)
                && let Some(r) = self.data.relations.get(&a.oid).filter(|r| r.kind.has_rowtype()) {
                    reshaped.entry(a.oid).or_insert_with(|| Relation::clone(r));
                }
        }

        for it in &plan.items {
            let a = it.address;
            let recorded = match a.class {
                ObjClass::Relation if a.sub_id == 0 => {
                    self.drop_pg_class(a.oid)?;
                    true
                }
                ObjClass::Relation => {
                    let attnum = i16::try_from(a.sub_id)
                        .map_err(|_| PgError::internal(format!("invalid column number {}", a.sub_id)))?;
                    self.remove_dropped_column(a.oid, attnum, &rel_set)?
                }
                ObjClass::Type => {
                    if derived_types.contains(&a.oid) {
                        // Rowtype / array type of a relation or user type: derived, goes with its owner.
                        self.clear_descriptions(class_oid::PG_TYPE, a.oid)?;
                    } else {
                        let array = self.data.types.get(&a.oid).map(|t| t.array_type);
                        self.remove(ObjKind::Type, a.oid)?;
                        self.clear_descriptions(class_oid::PG_TYPE, a.oid)?;
                        if let Some(arr) = array
                            && arr != 0 {
                                self.clear_descriptions(class_oid::PG_TYPE, arr)?;
                            }
                    }
                    true
                }
                ObjClass::Constraint => {
                    self.remove_dropped_constraint(a.oid, &rel_set, &type_set, &dropped_cols)?;
                    true
                }
                ObjClass::AttrDefault => {
                    let (rel, att) = attrdef_owner
                        .get(&a.oid)
                        .copied()
                        .ok_or_else(|| errors::cache_lookup_failed("attrdef", a.oid))?;
                    if !rel_set.contains(&rel)
                        && !dropped_cols.contains(&(rel, att))
                        && self.data.relations.contains_key(&rel)
                    {
                        let ad = a.oid;
                        self.update_relation(rel, |r| {
                            if let Some(c) = col_mut(r, att)
                                && c.default.as_ref().map(|d| d.oid) == Some(ad) {
                                    c.default = None;
                                }
                            Ok(())
                        })?;
                    }
                    true
                }
                ObjClass::Proc if a.oid < pgarbor_common::FIRST_NORMAL_OID => self.drop_builtin_object(a)?,
                ObjClass::Proc => {
                    self.remove(ObjKind::Function, a.oid)?;
                    // An aggregate's pg_aggregate row goes with its pg_proc row (amendment catalog-09).
                    if self.data.ext.contains_key(&a.oid) {
                        self.remove(ObjKind::Ext, a.oid)?;
                    }
                    self.clear_descriptions(class_oid::PG_PROC, a.oid)?;
                    self.follow_up(FollowUp::DropStats { function: true, oid: a.oid });
                    true
                }
                ObjClass::Namespace => {
                    self.remove(ObjKind::Namespace, a.oid)?;
                    self.clear_descriptions(class_oid::PG_NAMESPACE, a.oid)?;
                    true
                }
                // A view's `_RETURN` rule (OID = view OID) is part of the view row; a user rule lives in
                // its relation's row.
                ObjClass::Rewrite => {
                    let owner = self.data.relations.values().find(|r| r.rules.iter().any(|x| x.oid == a.oid));
                    if let Some(rel) = owner.map(|r| r.oid) {
                        if !rel_set.contains(&rel) {
                            self.update_relation(rel, |r| {
                                r.rules.retain(|x| x.oid != a.oid);
                                Ok(())
                            })?;
                        }
                        self.clear_descriptions(class_oid::PG_REWRITE, a.oid)?;
                    }
                    true
                }
                ObjClass::Policy => {
                    let owner = self.data.relations.values().find(|r| r.policies.iter().any(|x| x.oid == a.oid));
                    if let Some(rel) = owner.map(|r| r.oid) {
                        if !rel_set.contains(&rel) {
                            self.update_relation(rel, |r| {
                                r.policies.retain(|x| x.oid != a.oid);
                                Ok(())
                            })?;
                        }
                        self.clear_descriptions(class_oid::PG_POLICY, a.oid)?;
                    }
                    true
                }
                ObjClass::Role | ObjClass::Database => {
                    return Err(PgError::internal(format!(
                        "{:?} {} cannot be dropped through drop_objects",
                        a.class, a.oid
                    )));
                }
                ObjClass::Collation
                | ObjClass::Operator
                | ObjClass::Cast
                | ObjClass::Extension
                | ObjClass::TsConfig
                | ObjClass::EventTrigger
                | ObjClass::Statistic
                | ObjClass::TsDictionary
                | ObjClass::TsParser
                | ObjClass::TsTemplate
                | ObjClass::OpClass
                | ObjClass::OpFamily
                | ObjClass::AmOp
                | ObjClass::AmProc
                | ObjClass::Language
                | ObjClass::Transform
                | ObjClass::Conversion
                | ObjClass::Publication
                | ObjClass::PublicationRel
                | ObjClass::PublicationNamespace
                | ObjClass::Subscription => self.drop_ext_object(a)?,
                ObjClass::Trigger => {
                    self.remove(ObjKind::Trigger, a.oid)?;
                    self.clear_descriptions(class_oid::PG_TRIGGER, a.oid)?;
                    self.forget_extension_member(a)?;
                    let holders: Vec<Extension> =
                        self.snapshot()?.user_extensions().filter(|e| e.auto_dependents.contains(&a)).cloned().collect();
                    for mut e in holders {
                        e.auto_dependents.retain(|m| *m != a);
                        self.put_ext(ExtObject::Extension(e))?;
                    }
                    true
                }
                ObjClass::AccessMethod
                | ObjClass::ForeignDataWrapper
                | ObjClass::ForeignServer
                | ObjClass::UserMapping => self.drop_ext_object(a)?,
                ObjClass::Tablespace | ObjClass::ParameterAcl | ObjClass::DefaultAcl | ObjClass::LargeObject => {
                    return Err(PgError::unimplemented("CAT-24", format!("DROP of {:?} objects", a.class)));
                }
            };
            if recorded {
                self.record_dropped_as(a, it.explicit, it.normal);
            }
        }
        self.refresh()?;
        for before in reshaped.values() {
            self.queue_composite_conform(before)?;
        }
        Ok(())
    }
}

#[path = "drop_helpers.rs"]
mod helpers;

#[cfg(test)]
#[path = "drop_tests.rs"]
mod tests;
