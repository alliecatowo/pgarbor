//! FOREIGN KEY constraint creation and validation helpers split from `constraint.rs`.

use super::*;

struct FkEqOpsInput<'a> {
    name: &'a str,
    rel: &'a Relation,
    pkrel: &'a Relation,
    fk_attnums: &'a [i16],
    pk_attnums: &'a [i16],
    ref_index: Oid,
    period: bool,
    p: &'a FkParams<'a>,
}

impl<'a> CatalogTxn<'a> {

    /// Resolve FK column names against `rel`.
    fn con_fk_attnums(rel: &Relation, names: &[String]) -> Result<Vec<i16>> {
        let mut out: Vec<i16> = Vec::with_capacity(names.len());
        for (i, n) in names.iter().enumerate() {
            // PG looks the name up with system columns included, then refuses one of them.
            if crate::ddl::common::is_system_column_name(n) {
                return Err(errors::fk_system_column());
            }
            let col = rel.column_by_name(n).ok_or_else(|| fk_column_missing(n))?;
            if i >= INDEX_MAX_KEYS {
                return Err(too_many_fk_keys());
            }
            out.push(col.attnum);
        }
        Ok(out)
    }

    /// REFERENCES privilege (table-level, or on every referenced column) for the current user.
    /// Role membership is not followed (documented v1 simplification).
    fn con_may_reference(&mut self, pkrel: &Relation, pk_attnums: &[i16]) -> Result<bool> {
        let user = self.current_user();
        if pkrel.owner == user || self.is_superuser(user)? {
            return Ok(true);
        }
        if acl_grants(&pkrel.acl, user, acl_mode::REFERENCES) {
            return Ok(true);
        }
        Ok(!pk_attnums.is_empty()
            && pk_attnums.iter().all(|a| pkrel.column(*a).is_some_and(|c| acl_grants(&c.acl, user, acl_mode::REFERENCES))))
    }

    /// Resolve referenced columns and backing unique/primary index for a foreign key.
    fn check_fk_referenced_key(
        &self,
        pkrel: &Relation,
        ref_oid: Oid,
        ref_columns: &[String],
        period: bool,
    ) -> Result<(Vec<i16>, Oid)> {
        // Referenced columns and the unique index that backs them.
        let (pk_attnums, ref_index): (Vec<i16>, Oid) = if ref_columns.is_empty() {
            let pk = self
                .data
                .constraints
                .values()
                .find(|c| c.table == ref_oid && c.kind == ConstraintKind::PrimaryKey)
                .filter(|c| self.data.indexes.get(&c.index).is_none_or(|i| i.valid))
                .ok_or_else(|| errors::no_primary_key_for_referenced_table(&pkrel.name))?;
            let (cols, idx, pk_period) = (pk.columns.clone(), pk.index, pk.period);
            if self.data.indexes.get(&idx).is_some_and(|i| !i.immediate) {
                return Err(PgError::new(
                    SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    format!("cannot use a deferrable primary key for referenced table \"{}\"", pkrel.name),
                ));
            }
            if pk_period && !period {
                return Err(PgError::new(
                    SqlState::INVALID_FOREIGN_KEY,
                    "foreign key uses PERIOD on the referenced table but not the referencing table",
                ));
            }
            (cols, idx)
        } else {
            let attnums = Self::con_fk_attnums(pkrel, ref_columns)?;
            for (i, a) in attnums.iter().enumerate() {
                if attnums[..i].contains(a) {
                    return Err(errors::fk_duplicate_referenced_columns());
                }
            }
            let Some(idx) = find_unique_index(&self.data, ref_oid, &attnums, true, period) else {
                if find_unique_index(&self.data, ref_oid, &attnums, false, period).is_some() {
                    return Err(PgError::new(
                        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                        format!("cannot use a deferrable unique constraint for referenced table \"{}\"", pkrel.name),
                    ));
                }
                return Err(errors::no_unique_constraint_matching(&pkrel.name));
            };
            (attnums, idx)
        };
        if !period && self.data.indexes.get(&ref_index).is_some_and(|i| i.exclusion) {
            return Err(PgError::new(
                SqlState::INVALID_FOREIGN_KEY,
                "foreign key must use PERIOD when referencing a primary key using WITHOUT OVERLAPS",
            ));
        }
        Ok((pk_attnums, ref_index))
    }

    /// Check FK column collation/type compatibility and resolve equality/overlap operator OIDs.
    fn resolve_fk_eq_operators(&mut self, input: &FkEqOpsInput<'_>) -> Result<(Vec<Oid>, Vec<Oid>, Vec<Oid>)> {
        let FkEqOpsInput { name, rel, pkrel, fk_attnums, pk_attnums, ref_index, period, p } = input;
        let (ref_index, period) = (*ref_index, *period);
        // Type compatibility and equality operators, pair by pair.
        let env = self.env()?;
        let cands = ops::builtin_operator_candidates("=").unwrap_or_default();
        let ref_idx = self.data.indexes.get(&ref_index).cloned();
        let mut pf_ops: Vec<Oid> = Vec::with_capacity(fk_attnums.len());
        let mut pp_ops: Vec<Oid> = Vec::with_capacity(fk_attnums.len());
        let mut ff_ops: Vec<Oid> = Vec::with_capacity(fk_attnums.len());
        let mut ops_complete = true;
        for (i, (fa, pa)) in fk_attnums.iter().zip(pk_attnums.iter()).enumerate() {
            let (Some(fkc), Some(pkc)) = (rel.column(*fa), pkrel.column(*pa)) else {
                return Err(PgError::internal("foreign key column vanished during constraint creation"));
            };
            let fk_base = registry::base_type(&env, fkc.type_id.oid);
            let pk_base = registry::base_type(&env, pkc.type_id.oid);
            let incompatible = || -> Result<PgError> {
                let fk_type = names::format_type(&env, fkc.type_id.oid, -1)?;
                let pk_type = names::format_type(&env, pkc.type_id.oid, -1)?;
                let fk_name = p.columns.get(i).map(|s| s.as_str()).unwrap_or(fkc.name.as_str());
                let pk_name = p.ref_columns.get(i).map(|s| s.as_str()).unwrap_or(pkc.name.as_str());
                Ok(errors::fk_cannot_be_implemented(name, fk_name, pk_name, &fk_type, &pk_type))
            };
            // PG `ATAddForeignKeyConstraint`: equality under a nondeterministic collation is that collation's own.
            let merges = |c: Oid| env.collation_info(c).is_some_and(|i| !i.builtin && !i.deterministic);
            if fkc.collation != pkc.collation && (merges(fkc.collation) || merges(pkc.collation)) {
                let shown = |c: Oid| env.format_collation(c).unwrap_or_default();
                let fk_name = p.columns.get(i).map(|s| s.as_str()).unwrap_or(fkc.name.as_str());
                let pk_name = p.ref_columns.get(i).map(|s| s.as_str()).unwrap_or(pkc.name.as_str());
                return Err(PgError::new(
                    SqlState::COLLATION_MISMATCH,
                    format!("foreign key constraint \"{name}\" cannot be implemented"),
                )
                .with_detail(format!(
                    "Key columns \"{fk_name}\" of the referencing table and \"{pk_name}\" of the referenced table have incompatible collations: \"{}\" and \"{}\".  If either collation is nondeterministic, then both collations have to be the same.",
                    shown(fkc.collation),
                    shown(pkc.collation)
                )));
            }
            if period && i + 1 == fk_attnums.len() {
                let overlaps = period_operator(&env, ref_idx.as_ref(), *pa)?;
                if fk_base != pk_base {
                    return Err(incompatible()?);
                }
                for operators in [&mut pf_ops, &mut pp_ops, &mut ff_ops] {
                    operators.push(overlaps);
                }
                continue;
            }
            let raw_opc = ref_idx
                .as_ref()
                .and_then(|ix| ix.key_columns().iter().find(|k| k.column == Some(*pa)).and_then(|k| opclass_intype(k.opclass)))
                .unwrap_or(pk_base);
            let opc = if is_pseudo_opcintype(raw_opc) { pk_base } else { raw_opc };
            let pp = eq_operator(&env, &cands, opc, opc);
            let mut pf = eq_operator(&env, &cands, opc, fk_base);
            let mut ff = if pf.is_some() { eq_operator(&env, &cands, fk_base, fk_base) } else { None };
            if pf.is_none() || ff.is_none() {
                if implicit_ok(&env, pkc.type_id.oid, opc) && implicit_ok(&env, fkc.type_id.oid, opc) {
                    pf = pp;
                    ff = pp;
                } else {
                    pf = None;
                    ff = None;
                }
            }
            let (Some(pf), Some(ff)) = (pf, ff) else {
                let fk_type = pgarbor_types::names::display_name(&env, fkc.type_id.oid);
                let pk_type = pgarbor_types::names::display_name(&env, pkc.type_id.oid);
                let fk_name = p.columns.get(i).map(|s| s.as_str()).unwrap_or(fkc.name.as_str());
                let pk_name = if p.ref_columns.is_empty() { pkc.name.as_str() } else { p.ref_columns[i].as_str() };
                return Err(errors::fk_cannot_be_implemented(name, fk_name, pk_name, &fk_type, &pk_type));
            };
            pf_ops.push(pf);
            ff_ops.push(ff);
            match pp {
                Some(o) => pp_ops.push(o),
                None => ops_complete = false,
            }
        }
        if !ops_complete {
            pf_ops.clear();
            pp_ops.clear();
            ff_ops.clear();
        }
        Ok((pf_ops, pp_ops, ff_ops))
    }

    /// FOREIGN KEY constraint (PG `ATAddForeignKeyConstraint`).
    pub(super) fn con_add_fk(&mut self, table: Oid, spec: &ConstraintSpec, p: &FkParams<'_>, creating: bool) -> Result<Vec<Oid>> {
        if p.match_type == FkMatch::Partial {
            return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "MATCH PARTIAL not yet implemented"));
        }
        let rel = self.con_rel(table)?;
        let ref_oid = if p.ref_table == SELF_REL { table } else { p.ref_table };
        let pkrel = self.con_rel(ref_oid)?;
        if !matches!(pkrel.kind, RelKind::Table | RelKind::PartitionedTable) {
            return Err(PgError::new(
                SqlState::WRONG_OBJECT_TYPE,
                format!("referenced relation \"{}\" is not a table", pkrel.name),
            ));
        }
        if pkrel.is_virtual() {
            return Err(errors::system_catalog_permission(&pkrel.name));
        }
        match rel.persistence {
            Persistence::Permanent if pkrel.persistence != Persistence::Permanent => {
                return Err(PgError::new(
                    SqlState::INVALID_TABLE_DEFINITION,
                    "constraints on permanent tables may reference only permanent tables",
                ));
            }
            Persistence::Unlogged if pkrel.persistence == Persistence::Temp => {
                return Err(PgError::new(
                    SqlState::INVALID_TABLE_DEFINITION,
                    "constraints on unlogged tables may reference only permanent or unlogged tables",
                ));
            }
            Persistence::Temp if pkrel.persistence != Persistence::Temp => {
                return Err(PgError::new(
                    SqlState::INVALID_TABLE_DEFINITION,
                    "constraints on temporary tables may reference only temporary tables",
                ));
            }
            _ => {}
        }

        // Referencing columns, ON DELETE SET column list.
        let fk_attnums = Self::con_fk_attnums(&rel, p.columns)?;
        let mut set_cols: Vec<i16> = Vec::new();
        if !p.delete_set_columns.is_empty() {
            let raw = Self::con_fk_attnums(&rel, p.delete_set_columns)?;
            for (i, a) in raw.iter().enumerate() {
                if !fk_attnums.contains(a) {
                    return Err(PgError::new(
                        SqlState::INVALID_COLUMN_REFERENCE,
                        format!(
                            "column \"{}\" referenced in ON DELETE SET action must be part of foreign key",
                            p.delete_set_columns[i]
                        ),
                    ));
                }
                if !set_cols.contains(a) {
                    set_cols.push(*a);
                }
            }
        }


        let (pk_attnums, ref_index) = self.check_fk_referenced_key(&pkrel, ref_oid, p.ref_columns, spec.period)?;

        if !self.con_may_reference(&pkrel, &pk_attnums)? {
            return Err(errors::permission_denied_for("table", &pkrel.name));
        }

        // Generated columns (PG tablecmds.c checks).
        for a in &fk_attnums {
            let Some(generated) = rel.column(*a).and_then(|c| c.generated) else { continue };
            if matches!(p.on_update, FkAction::SetNull | FkAction::SetDefault | FkAction::Cascade) {
                return Err(PgError::new(
                    SqlState::SYNTAX_ERROR,
                    "invalid ON UPDATE action for foreign key constraint containing generated column",
                ));
            }
            if matches!(p.on_delete, FkAction::SetNull | FkAction::SetDefault) {
                return Err(PgError::new(
                    SqlState::SYNTAX_ERROR,
                    "invalid ON DELETE action for foreign key constraint containing generated column",
                ));
            }
            if generated == GeneratedKind::Virtual {
                return Err(PgError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    "foreign key constraints on virtual generated columns are not supported",
                ));
            }
        }

        if spec.period {
            for (event, action) in [("UPDATE", p.on_update), ("DELETE", p.on_delete)] {
                if action != FkAction::NoAction {
                    return Err(PgError::new(
                        SqlState::FEATURE_NOT_SUPPORTED,
                        format!("unsupported ON {event} action for foreign key constraint using PERIOD"),
                    ));
                }
            }
        }

        if fk_attnums.len() != pk_attnums.len() {
            return Err(errors::fk_column_count_mismatch());
        }

        // Constraint name.
        let name = match &spec.name {
            Some(n) => {
                if self.con_find(table, n).is_some() {
                    return Err(errors::constraint_already_exists(n, &rel.name));
                }
                n.clone()
            }
            None => {
                let snap = self.snapshot()?;
                let addition = naming::column_list_addition(p.columns)?;
                naming::choose_constraint_name(&snap, rel.namespace, &rel.name, Some(&addition), "fkey", &[])?
            }
        };

        let (pf_ops, pp_ops, ff_ops) = self.resolve_fk_eq_operators(&FkEqOpsInput {
            name: &name,
            rel: &rel,
            pkrel: &pkrel,
            fk_attnums: &fk_attnums,
            pk_attnums: &pk_attnums,
            ref_index,
            period: spec.period,
            p,
        })?;

        let validated = spec.enforced && (creating || !spec.not_valid);
        let oid = self.new_oid()?;
        let mut con = Constraint {
            oid,
            name,
            namespace: rel.namespace,
            kind: ConstraintKind::ForeignKey,
            table,
            domain: 0,
            columns: fk_attnums,
            index: ref_index,
            deferrable: spec.deferrable,
            initially_deferred: spec.initially_deferred,
            validated,
            enforced: spec.enforced,
            is_local: true,
            inh_count: 0,
            exclusion_ops: Vec::new(),
            detached: false,
            referenced_side: false,
            no_inherit: false,
            period: spec.period,
            fk: Some(ForeignKey {
                ref_table: ref_oid,
                ref_columns: pk_attnums,
                ref_index,
                on_update: p.on_update,
                on_delete: p.on_delete,
                match_type: p.match_type,
                delete_set_columns: set_cols,
                pf_eq_ops: pf_ops,
                pp_eq_ops: pp_ops,
                ff_eq_ops: ff_ops,
                check_triggers: TriggerEnabled::Origin,
                action_triggers: TriggerEnabled::Origin,
                partition_check_triggers: Default::default(),
                partition_action_triggers: Default::default(),
            }),
            check: None,
            parent: 0,
            triggers: Vec::new(),
        };
        // PG makes the triggers on the referenced table, then the rows for its partitions, then the
        // triggers on the referencing table.
        let count = con.trigger_count();
        con.triggers = std::iter::repeat_with(|| self.new_oid()).take(count / 2).collect::<Result<_>>()?;
        self.put(CatalogObject::Constraint(con.clone()))?;
        self.record_created(ObjectAddress::constraint(oid));
        if !creating && validated {
            self.follow_up(FollowUp::ValidateForeignKey { table, constraint: oid });
        }
        self.add_referenced_rows(oid, None)?;
        for _ in con.triggers.len()..count {
            con.triggers.push(self.new_oid()?);
        }
        self.put(CatalogObject::Constraint(con))?;
        if rel.kind == RelKind::PartitionedTable {
            self.clone_foreign_key_to_partitions(oid)?;
        }
        Ok(vec![oid])
    }
}
