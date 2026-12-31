//! CREATE / ALTER / DROP TRIGGER, ENABLE / DISABLE TRIGGER, the clones a partitioned table's row
//! triggers have on its partitions, and event triggers (amendment triggers-01). PG references:
//! `commands/trigger.c`, `commands/tablecmds.c` (`CloneRowTriggersToPartition`,
//! `DropClonedTriggersFromPartition`, `ATExecEnableDisableTrigger`), `commands/event_trigger.c`.
//!
//! The binder resolved the relation and the function and checked everything that depends only on the
//! statement; this file checks what depends on the triggers that already exist and writes the rows.
use super::spec::{ExprRewriter, NameChange};
use crate::env::CatalogEnv;
use crate::errors;
use crate::model::*;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};

/// Input of [`CatalogTxn::create_trigger`].
#[derive(Clone, Debug, PartialEq)]
pub struct TriggerSpec {
    /// The new row. `oid`, `constraint`, `parent` and `columns` are filled in by the catalog;
    /// `constraint_trigger` below says whether a pg_constraint row is needed.
    pub trigger: Trigger,
    /// `UPDATE OF` column names, unchecked.
    pub columns: Vec<String>,
    pub constraint_trigger: bool,
    pub or_replace: bool,
}

/// Which triggers `ALTER TABLE .. ENABLE | DISABLE TRIGGER` names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TriggerSelector {
    Name(String),
    All,
    User,
}

fn duplicate(name: &str, relation: &str) -> PgError {
    PgError::new(SqlState::DUPLICATE_OBJECT, format!("trigger \"{name}\" for relation \"{relation}\" already exists"))
}

/// 42704 `trigger "x" for table "t" does not exist`.
pub fn trigger_missing(name: &str, table: &str) -> PgError {
    PgError::new(SqlState::UNDEFINED_OBJECT, format!("trigger \"{name}\" for table \"{table}\" does not exist"))
}

fn address(oid: Oid) -> ObjectAddress {
    ObjectAddress::new(ObjClass::Trigger, oid)
}

impl<'a> CatalogTxn<'a> {
    fn trigger_relation(&mut self, oid: Oid) -> Result<Relation> {
        self.snapshot()?.relation(oid).cloned().ok_or_else(|| errors::cache_lookup_failed("relation", oid))
    }

    /// CREATE [OR REPLACE] [CONSTRAINT] TRIGGER. Returns the trigger's OID.
    pub fn create_trigger(&mut self, spec: &TriggerSpec) -> Result<Oid> {
        self.create_trigger_on(spec.trigger.relation, spec, 0)
    }

    /// PG `CreateTriggerFiringOn`: the trigger on `relation`, then its clones on every partition.
    /// `parent` is the trigger of the partitioned table when `relation` is a partition.
    fn create_trigger_on(&mut self, relation: Oid, spec: &TriggerSpec, parent: Oid) -> Result<Oid> {
        let rel = self.trigger_relation(relation)?;
        let snap = self.snapshot()?;
        let name = &spec.trigger.name;
        let replaced = snap.trigger_by_name(relation, name).cloned();
        if let Some(old) = &replaced {
            if !spec.or_replace {
                return Err(duplicate(name, &rel.name));
            }
            let refused = if old.parent != 0 && parent == 0 {
                Some("an internal or a child trigger")
            } else if old.constraint != 0 {
                Some("a constraint trigger")
            } else {
                None
            };
            if let Some(what) = refused {
                return Err(PgError::new(
                    SqlState::DUPLICATE_OBJECT,
                    format!("trigger \"{name}\" for relation \"{}\" is {what}", rel.name),
                ));
            }
        }
        let mut columns: Vec<i16> = Vec::with_capacity(spec.columns.len());
        for c in &spec.columns {
            let attnum = rel
                .column_by_name(c)
                .map(|c| c.attnum)
                .ok_or_else(|| errors::column_of_relation_does_not_exist(c, &rel.name))?;
            if columns.contains(&attnum) {
                return Err(PgError::new(SqlState::DUPLICATE_COLUMN, format!("column \"{c}\" specified more than once")));
            }
            columns.push(attnum);
        }
        let when = match &spec.trigger.when {
            Some(w) if relation != spec.trigger.relation => {
                let root = self.trigger_relation(spec.trigger.relation)?;
                let by_name = |attnum: i16| {
                    let source = root.column(attnum)?;
                    rel.column_by_name(&source.name).map(|c| c.attnum)
                };
                Some(super::inherit::remap_expr(w, root.oid, relation, &by_name))
            }
            other => other.clone(),
        };
        let oid = match &replaced {
            Some(old) => old.oid,
            None => self.new_oid()?,
        };
        let constraint = if spec.constraint_trigger { self.create_trigger_constraint(&rel, &spec.trigger)? } else { 0 };
        self.put(CatalogObject::Trigger(Trigger { oid, relation, columns, when, constraint, parent, ..spec.trigger.clone() }))?;
        self.record_created(address(oid));
        if spec.trigger.row && rel.kind == RelKind::PartitionedTable {
            for child in snap.ordered_children(relation) {
                self.create_trigger_on(child, spec, oid)?;
            }
        }
        Ok(oid)
    }

    /// The pg_constraint row (`contype` 't') of a constraint trigger, which shares its name.
    fn create_trigger_constraint(&mut self, rel: &Relation, t: &Trigger) -> Result<Oid> {
        let rel_oid = rel.oid;
        let taken = self.data().constraints.values().any(|c| c.table == rel_oid && c.name == t.name);
        if taken {
            // PG has no friendlier check: the unique index on pg_constraint reports the clash.
            return Err(PgError::new(
                SqlState::UNIQUE_VIOLATION,
                "duplicate key value violates unique constraint \"pg_constraint_conrelid_contypid_conname_index\"",
            )
            .with_detail(format!("Key (conrelid, contypid, conname)=({}, 0, {}) already exists.", rel.oid, t.name)));
        }
        let oid = self.new_oid()?;
        self.put(CatalogObject::Constraint(Constraint {
            oid,
            name: t.name.clone(),
            namespace: rel.namespace,
            kind: ConstraintKind::Trigger,
            table: rel.oid,
            domain: 0,
            columns: Vec::new(),
            index: 0,
            deferrable: t.deferrable,
            initially_deferred: t.initially_deferred,
            validated: true,
            enforced: true,
            is_local: true,
            inh_count: 0,
            no_inherit: true,
            period: false,
            fk: None,
            check: None,
            exclusion_ops: Vec::new(),
            detached: false,
            referenced_side: false,
            parent: 0,
            triggers: Vec::new(),
        }))?;
        self.record_created(ObjectAddress::constraint(oid));
        Ok(oid)
    }

    /// Give a new or newly attached partition the row triggers of its parent.
    pub fn clone_row_triggers_to_partition(&mut self, parent: Oid, partition: Oid) -> Result<()> {
        let source = self.trigger_relation(parent)?;
        let triggers: Vec<Trigger> = self.snapshot()?.triggers_of(parent).filter(|t| t.row).cloned().collect();
        for t in triggers {
            let columns = t.columns.iter().filter_map(|a| source.column(*a)).map(|c| c.name.clone()).collect();
            let oid = t.oid;
            let constraint_trigger = t.constraint != 0;
            let spec = TriggerSpec { trigger: t, columns, constraint_trigger, or_replace: false };
            self.create_trigger_on(partition, &spec, oid)?;
        }
        Ok(())
    }

    /// Remove what [`Self::clone_row_triggers_to_partition`] added (DETACH PARTITION).
    pub fn drop_cloned_triggers(&mut self, partition: Oid) -> Result<()> {
        let clones: Vec<Trigger> = self.snapshot()?.triggers_of(partition).filter(|t| t.parent != 0).cloned().collect();
        let mut targets = Vec::with_capacity(clones.len());
        for mut t in clones {
            targets.push(address(t.oid));
            t.parent = 0;
            self.put(CatalogObject::Trigger(t))?;
        }
        self.drop_objects(&targets, DropBehavior::Restrict)
    }

    /// ALTER TRIGGER .. RENAME TO (PG `renametrig`), on the table and on the clones of its partitions.
    pub fn rename_trigger(&mut self, relation: Oid, name: &str, new_name: &str) -> Result<Oid> {
        let rel = self.trigger_relation(relation)?;
        self.require_owner(&ObjectAddress::relation(relation))?;
        let snap = self.snapshot()?;
        let Some(t) = snap.trigger_by_name(relation, name) else { return Err(trigger_missing(name, &rel.name)) };
        if t.parent != 0 {
            let root = rel.partition_of.as_ref().and_then(|(p, _)| snap.relation(*p)).map(|p| p.name.clone());
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!("cannot rename trigger \"{name}\" on table \"{}\"", rel.name),
            )
            .with_hint(format!(
                "Rename the trigger on the partitioned table \"{}\" instead.",
                root.unwrap_or_default()
            )));
        }
        let oid = t.oid;
        self.rename_trigger_tree(oid, name, new_name)?;
        Ok(oid)
    }

    /// `expected` is the name the statement gave: a clone that has drifted from it is renamed with a NOTICE.
    fn rename_trigger_tree(&mut self, oid: Oid, expected: &str, new_name: &str) -> Result<()> {
        let snap = self.snapshot()?;
        let Some(mut t) = snap.trigger(oid).cloned() else { return Err(errors::cache_lookup_failed("trigger", oid)) };
        if t.name != new_name {
            let rel = self.trigger_relation(t.relation)?;
            if snap.trigger_by_name(t.relation, new_name).is_some() {
                return Err(duplicate(new_name, &rel.name));
            }
            if t.name != expected {
                self.notice(PgError::notice(format!("renamed trigger \"{}\" on relation \"{}\"", t.name, rel.name)));
            }
            t.name = new_name.to_string();
            self.put(CatalogObject::Trigger(t))?;
        }
        for clone in self.trigger_clones(oid) {
            self.rename_trigger_tree(clone, expected, new_name)?;
        }
        Ok(())
    }

    fn trigger_clones(&self, parent: Oid) -> Vec<Oid> {
        self.data().triggers.values().filter(|t| t.parent == parent).map(|t| t.oid).collect()
    }

    /// ALTER TABLE .. ENABLE | DISABLE TRIGGER (PG `EnableDisableTrigger`). `ALL` also switches the
    /// referential-integrity triggers of the table's foreign keys, which only a superuser may do.
    pub fn set_trigger_enabled(
        &mut self,
        relation: Oid,
        which: &TriggerSelector,
        mode: TriggerEnabled,
        recurse: bool,
    ) -> Result<()> {
        let rel = self.trigger_relation(relation)?;
        self.require_owner(&ObjectAddress::relation(relation))?;
        let snap = self.snapshot()?;
        if *which == TriggerSelector::All {
            // Each partition has its own referential-integrity triggers (PG `EnableDisableTrigger`).
            let partitions = match rel.kind {
                RelKind::PartitionedTable if recurse => snap.inheritance_tree(relation),
                _ => vec![relation],
            };
            for partition in partitions {
                self.set_foreign_key_triggers(partition, mode)?;
            }
        }
        let chosen: Vec<Trigger> = snap
            .triggers_of(relation)
            .filter(|t| !matches!(which, TriggerSelector::Name(n) if *n != t.name))
            .cloned()
            .collect();
        if let (TriggerSelector::Name(n), true) = (which, chosen.is_empty()) {
            return Err(trigger_missing(n, &rel.name));
        }
        for t in chosen {
            self.set_enabled_tree(t.oid, mode, recurse)?;
        }
        Ok(())
    }

    fn set_enabled_tree(&mut self, oid: Oid, mode: TriggerEnabled, recurse: bool) -> Result<()> {
        let Some(mut t) = self.data().triggers.get(&oid).cloned() else {
            return Err(errors::cache_lookup_failed("trigger", oid));
        };
        if t.enabled != mode {
            t.enabled = mode;
            self.put(CatalogObject::Trigger(t))?;
        }
        if recurse {
            for clone in self.trigger_clones(oid) {
                self.set_enabled_tree(clone, mode, recurse)?;
            }
        }
        Ok(())
    }

    /// Switch the referential-integrity triggers on `relation` itself, those of keys declared on or
    /// referencing a partitioned table above it included.
    fn set_foreign_key_triggers(&mut self, relation: Oid, mode: TriggerEnabled) -> Result<()> {
        let snap = self.snapshot()?;
        let mut tables = vec![relation];
        tables.extend(snap.partition_ancestors(relation));
        let checks = tables.iter().flat_map(|t| snap.constraints_of(*t)).filter(|c| c.kind == ConstraintKind::ForeignKey && !c.referenced_side);
        let actions = tables.iter().flat_map(|t| snap.foreign_keys_referencing(*t));
        let mut touched: Vec<Oid> = checks.chain(actions).map(|c| c.oid).collect();
        touched.dedup();
        let user = self.current_user();
        // PG goes through the triggers of the table by name.
        let internal = touched
            .iter()
            .filter_map(|oid| snap.constraint(*oid))
            .filter(|c| c.trigger_count() > 0)
            .flat_map(|c| {
                let has = |nth| c.kind != ConstraintKind::ForeignKey || c.ri_triggers().contains(&nth);
                let checks = (tables.contains(&c.table) && has(2)).then_some(2);
                let actions = c.fk.as_ref().filter(|fk| tables.contains(&fk.ref_table) && has(0)).map(|_| 0);
                checks.into_iter().chain(actions).map(|nth| c.trigger_name(nth)).collect::<Vec<_>>()
            })
            .chain(snap.constraints_of(relation).into_iter().filter(|c| c.trigger_count() == 1).map(|c| c.trigger_name(0)))
            .min();
        if let (Some(first), false) = (internal, self.is_superuser(user)?) {
            return Err(PgError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                format!("permission denied: \"{first}\" is a system trigger"),
            ));
        }
        for oid in touched {
            self.update_constraint(oid, |c| {
                let table = c.table;
                if let Some(fk) = c.fk.as_mut() {
                    if table == relation {
                        fk.check_triggers = mode;
                    } else if tables.contains(&table) {
                        fk.partition_check_triggers.insert(relation, mode);
                    }
                    if fk.ref_table == relation {
                        fk.action_triggers = mode;
                    } else if tables.contains(&fk.ref_table) {
                        fk.partition_action_triggers.insert(relation, mode);
                    }
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    /// DROP TRIGGER. The caller found the relation; a missing trigger is its problem when it said IF
    /// EXISTS.
    pub fn drop_trigger(&mut self, relation: Oid, name: &str, missing_ok: bool, behavior: DropBehavior) -> Result<()> {
        let rel = self.trigger_relation(relation)?;
        let snap = self.snapshot()?;
        let Some(t) = snap.trigger_by_name(relation, name) else {
            if missing_ok {
                self.notice(PgError::notice(format!(
                    "trigger \"{name}\" for relation \"{}\" does not exist, skipping",
                    rel.name
                )));
                return Ok(());
            }
            return Err(trigger_missing(name, &rel.name));
        };
        let target = address(t.oid);
        self.require_owner(&target)?;
        self.drop_objects(&[target], behavior)
    }

    /// Re-deparse the WHEN conditions a rename touches.
    pub(crate) fn rewrite_trigger_conditions(
        &mut self,
        hit: &dyn Fn(&StoredExpr) -> bool,
        change: &NameChange,
        rewriter: &dyn ExprRewriter,
        env: &CatalogEnv,
    ) -> Result<()> {
        let mut changed = Vec::new();
        for t in self.data().triggers.values() {
            if let Some(w) = t.when.as_ref().filter(|w| hit(w)) {
                let when = Some(rewriter.rewrite_trigger_condition(w, change, env)?);
                changed.push(Trigger { when, ..t.clone() });
            }
        }
        for t in changed {
            self.put(CatalogObject::Trigger(t))?;
        }
        Ok(())
    }

    /// 0A000 when a policy of any table uses a column whose type would change.
    pub(crate) fn check_column_free_of_policies(&mut self, table: Oid, attnum: i16, column: &str) -> Result<()> {
        let snap = self.snapshot()?;
        let addr = ObjectAddress::column(table, attnum);
        let uses = |p: &&crate::model::Policy| {
            [&p.using, &p.with_check].into_iter().flatten().any(|e| e.depends_on.contains(&addr))
        };
        let Some(p) = snap.user_relations().into_iter().find_map(|r| r.policies.iter().find(uses)) else { return Ok(()) };
        let env = self.env()?;
        let what = crate::describe::describe_existing(&env, &ObjectAddress::new(ObjClass::Policy, p.oid))?;
        Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "cannot alter type of a column used in a policy definition")
            .with_detail(format!("{what} depends on column \"{column}\"")))
    }

    /// 0A000 when a trigger's UPDATE OF list or WHEN condition uses a column whose type would change.
    pub(crate) fn check_column_free_of_triggers(&mut self, table: Oid, attnum: i16, column: &str) -> Result<()> {
        let snap = self.snapshot()?;
        let addr = ObjectAddress::column(table, attnum);
        let uses = |t: &&Trigger| t.columns.contains(&attnum) || t.when.as_ref().is_some_and(|w| w.depends_on.contains(&addr));
        let Some(t) = snap.triggers_of(table).find(uses) else { return Ok(()) };
        let env = self.env()?;
        let what = crate::describe::describe_existing(&env, &address(t.oid))?;
        Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "cannot alter type of a column used in a trigger definition")
            .with_detail(format!("{what} depends on column \"{column}\"")))
    }
}
