//! ALTER COLUMN TYPE planning and index-rewrite helpers split from `alter_table.rs`.

use super::*;
use crate::snapshot::CatalogSnapshot;

pub(super) type FkTypeUpdate = (Oid, Vec<Oid>, Vec<Oid>, Vec<Oid>);

pub(super) struct ColumnTypeTarget<'a> {
    pub(super) rel: &'a Relation,
    pub(super) attnum: i16,
    pub(super) old_col: &'a Column,
    pub(super) new_type: TypeId,
    pub(super) collation: Oid,
}

pub(super) struct IndexTypePlan {
    pub(super) index_updates: Vec<(Oid, Vec<usize>, bool)>,
    pub(super) new_opclasses: Vec<(Oid, usize, Oid)>,
}

pub(super) fn plan_fk_type_updates(
    snap: &CatalogSnapshot,
    env: &CatalogEnv,
    table: Oid,
    attnum: i16,
    new_type: TypeId,
) -> Result<Vec<FkTypeUpdate>> {
    // Foreign keys on either side.
    let type_of = |r: Oid, a: i16| -> Option<Oid> {
        if r == table && a == attnum {
            return Some(new_type.oid);
        }
        snap.relation(r).and_then(|x| x.column(a)).map(|c| c.type_id.oid)
    };
    let col_name_of = |r: Oid, a: i16| -> String {
        snap.relation(r).and_then(|x| x.column(a)).map(|c| c.name.clone()).unwrap_or_default()
    };
    type FkUpdate = (Oid, Vec<Oid>, Vec<Oid>, Vec<Oid>);
    let mut fk_updates: Vec<FkUpdate> = Vec::new();
    for c in snap.constraints_of(table).into_iter().chain(snap.foreign_keys_referencing(table)) {
        let fk = match (&c.kind, &c.fk) {
            (ConstraintKind::ForeignKey, Some(fk)) => fk,
            _ => continue,
        };
        let touches_fk_side = c.table == table && c.columns.contains(&attnum);
        let touches_pk_side = fk.ref_table == table && fk.ref_columns.contains(&attnum);
        if !touches_fk_side && !touches_pk_side {
            continue;
        }
        if fk_updates.iter().any(|u| u.0 == c.oid) {
            continue;
        }
        let (mut pf, mut pp, mut ff) = (Vec::new(), Vec::new(), Vec::new());
        let mut all_ops = true;
        for (fa, pa) in c.columns.iter().zip(fk.ref_columns.iter()) {
            let ft = type_of(c.table, *fa).ok_or_else(|| errors::cache_lookup_failed("column", c.table))?;
            let pt = type_of(fk.ref_table, *pa).ok_or_else(|| errors::cache_lookup_failed("column", fk.ref_table))?;
            if !fk_types_compatible(env, ft, pt) {
                let fts = pgarbor_types::names::display_name(env, ft);
                let pts = pgarbor_types::names::display_name(env, pt);
                return Err(errors::fk_cannot_be_implemented(
                    &c.name,
                    &col_name_of(c.table, *fa),
                    &col_name_of(fk.ref_table, *pa),
                    &fts,
                    &pts,
                ));
            }
            if c.period && pf.len() + 1 == c.columns.len() {
                // The two sides have the same type, so `&&` is that of the referenced index.
                let class = index_am::default_opclass(env, pt, IndexMethod::Gist);
                let class = class.ok_or_else(|| errors::no_default_opclass(&pt.to_string(), "gist"))?;
                let overlaps = index_am::compare_operator(env, class, index_am::Compare::Overlap)?;
                for operators in [&mut pf, &mut pp, &mut ff] {
                    operators.push(overlaps);
                }
                continue;
            }
            match (eq_operator(env, pt, ft), eq_operator(env, pt, pt), eq_operator(env, ft, ft)) {
                (Some(a), Some(b), Some(d)) => {
                    pf.push(a);
                    pp.push(b);
                    ff.push(d);
                }
                _ => all_ops = false,
            }
        }
        if !all_ops {
            pf.clear();
            pp.clear();
            ff.clear();
        }
        fk_updates.push((c.oid, pf, pp, ff));
    }
    Ok(fk_updates)
}

pub(super) fn plan_index_type_updates(
    snap: &CatalogSnapshot,
    env: &CatalogEnv,
    target: &ColumnTypeTarget<'_>,
) -> Result<IndexTypePlan> {
    let table = target.rel.oid;
    let attnum = target.attnum;
    let old_col = target.old_col;
    let new_type = target.new_type;
    let collation = target.collation;
    let addr = ObjectAddress::column(table, attnum);
    // Plain index keys on the column. Expression keys take their collations from the expression as it
    // binds to the altered table, which the caller does ([`Self::set_index_key_collation`]).
    let mut index_updates: Vec<(Oid, Vec<usize>, bool)> = Vec::new();
    for ix in snap.indexes_of(table) {
        let positions: Vec<usize> =
            ix.keys.iter().enumerate().filter(|(_, k)| k.column == Some(attnum)).map(|(i, _)| i).collect();
        // Another collation can change what an expression or predicate over the column says of a row,
        // even where the entries stay in the same order (`a = 'x'`).
        let reads = |e: &StoredExpr| e.depends_on.contains(&addr);
        let reevaluate = collation != old_col.collation
            && (ix.predicate.as_ref().is_some_and(reads)
                || ix.keys.iter().any(|k| k.expr.as_ref().is_some_and(reads)));
        if !positions.is_empty() || reevaluate {
            index_updates.push((ix.oid, positions, reevaluate));
        }
    }
    // Each index is rebuilt for the new type, under its own access method (PG `ResolveOpClass`
    // over the definition `pg_get_indexdef` prints, which omits a default operator class).
    let tid = TypeId::new(new_type.oid, new_type.typmod);
    let mut new_opclasses: Vec<(Oid, usize, Oid)> = Vec::new();
    for (ix_oid, positions, ..) in &index_updates {
        let Some(ix) = snap.index(*ix_oid) else { continue };
        let constraint = ix.constraint.filter(|_| ix.exclusion).and_then(|c| snap.constraint(c));
        if constraint.is_some_and(|c| c.period) && positions.contains(&(usize::from(ix.n_key_columns) - 1)) {
            let base = env.type_info(pgarbor_types::registry::base_type(env, new_type.oid));
            if !base.is_some_and(|t| t.is_range() || t.is_multirange()) {
                return Err(PgError::new(
                    SqlState::DATATYPE_MISMATCH,
                    format!("column \"{}\" in WITHOUT OVERLAPS is not a range or multirange type", old_col.name),
                ));
            }
        }
        for &p in positions.iter().filter(|p| **p < ix.n_key_columns as usize) {
            let Some(key) = ix.keys.get(p) else { continue };
            let was_default = Some(key.opclass) == index_am::default_opclass_of(env, old_col.type_id.oid, ix.am_oid());
            let opclass = if was_default {
                match index_am::default_opclass_of(env, new_type.oid, ix.am_oid()) {
                    Some(o) => o,
                    None => {
                        let tn = pgarbor_types::names::display_name(env, new_type.oid);
                        let am = env.access_method_display_name(ix.am_oid()).unwrap_or_default();
                        return Err(errors::no_default_opclass(&tn, &am));
                    }
                }
            } else {
                // A class that was named stays, if it takes the new type.
                if let Some(class) = env.opclass_info(key.opclass)
                    && !is_binary_coercible(env, new_type.oid, class.input_type)? {
                        let tn = pgarbor_types::names::display_name(env, new_type.oid);
                        return Err(PgError::new(
                            SqlState::DATATYPE_MISMATCH,
                            format!("operator class \"{}\" does not accept data type {tn}", class.name),
                        ));
                    }
                key.opclass
            };
            if ix.method != IndexMethod::Btree {
                index_am::require_key_rule(env, opclass, tid)?;
            }
            new_opclasses.push((*ix_oid, p, opclass));
        }
    }
    Ok(IndexTypePlan { index_updates, new_opclasses })
}

impl<'a> CatalogTxn<'a> {
    pub(super) fn apply_index_type_updates(
        &mut self,
        target: &ColumnTypeTarget<'_>,
        needs_rewrite: bool,
        plan: IndexTypePlan,
    ) -> Result<()> {
        let table = target.rel.oid;
        let rel = target.rel;
        let old_col = target.old_col;
        let new_type = target.new_type;
        let collation = target.collation;
        let tid = TypeId::new(new_type.oid, new_type.typmod);
        let IndexTypePlan { index_updates, new_opclasses } = plan;
        for (ix_oid, positions, reevaluate) in index_updates {
            let classes: Vec<(usize, Oid)> =
                new_opclasses.iter().filter(|(i, _, _)| *i == ix_oid).map(|(_, p, o)| (*p, *o)).collect();
            let old_collation = old_col.collation;
            let orders: Vec<(Oid, Oid)> = match self.data.indexes.get(&ix_oid) {
                Some(ix) => ix.keys.iter().map(|k| (k.collation, k.opclass)).collect(),
                None => return Err(errors::cache_lookup_failed("index", ix_oid)),
            };
            let env = self.env()?;
            let declared: Vec<(Oid, Oid)> = orders
                .iter()
                .enumerate()
                .map(|(p, (own, opclass))| {
                    let follows = positions.contains(&p) && (*own == old_collation || collation == 0);
                    let own = if follows { collation } else { *own };
                    (own, classes.iter().find(|(at, _)| *at == p).map_or(*opclass, |(_, o)| *o))
                })
                .collect();
            let entry_collations: Vec<Oid> =
                declared.iter().map(|&(own, opclass)| crate::ddl::index::entry_collation(&env, own, opclass)).collect();
            if let Some(ix) = self.data.indexes.get(&ix_oid).filter(|ix| ix.method == IndexMethod::Btree) {
                for &p in positions.iter().filter(|p| **p < ix.n_key_columns as usize) {
                    if let Some(entry) = entry_collations.get(p) {
                        index_am::require_key_order(&env, *entry, tid)?;
                    }
                    if let Some(&(own, opclass)) = declared.get(p) {
                        crate::ddl::index::require_deterministic_pattern(&env, own, opclass)?;
                    }
                }
            }
            // The entries are no longer right or in order: write them again (a rewrite does it anyway).
            let stale = |ix: &Index| ix.keys.iter().zip(&entry_collations).any(|(k, c)| k.entry_collation != *c);
            let rebuild_oid = self
                .data
                .indexes
                .get(&ix_oid)
                .is_some_and(|ix| rel.kind == RelKind::PartitionedTable || ix.parent != 0);
            if !rebuild_oid
                && !needs_rewrite
                && rel.kind.has_storage()
                && self.data.indexes.get(&ix_oid).is_some_and(|ix| reevaluate || stale(ix))
            {
                self.follow_up(FollowUp::DropRelationData { relation: ix_oid });
                self.follow_up(FollowUp::BuildIndex { index: ix_oid, table });
            }
            self.update_index(ix_oid, move |ix| {
                for (k, c) in ix.keys.iter_mut().zip(&entry_collations) {
                    k.entry_collation = *c;
                }
                for p in positions {
                    if let Some(k) = ix.keys.get_mut(p) {
                        k.type_id = tid;
                        // A key written with its own COLLATE keeps it.
                        if k.collation == old_collation || collation == 0 {
                            k.collation = collation;
                        }
                        if let Some((_, o)) = classes.iter().find(|(at, _)| *at == p) {
                            k.opclass = *o;
                        }
                    }
                }
                Ok(())
            })?;
            if rebuild_oid {
                self.recreate_partition_index_oid(table, ix_oid, rel.kind.has_storage(), needs_rewrite)?;
            }
        }
        Ok(())
    }

    /// Recreate a partitioned index or child partition index (and its owning constraint, if any)
    /// under fresh OIDs during `ALTER COLUMN TYPE`, matching PG `ATPostAlterTypeCleanup`.
    /// Local/parent comments (`parent == 0`) are preserved; child partition comments (`parent != 0`)
    /// are cleared.
    fn recreate_partition_index_oid(
        &mut self,
        table: Oid,
        old_ix: Oid,
        has_storage: bool,
        needs_rewrite: bool,
    ) -> Result<()> {
        let Some(src_ix) = self.data.indexes.get(&old_ix).cloned() else {
            return Err(errors::cache_lookup_failed("index", old_ix));
        };
        let new_ix = self.new_oid()?;
        let old_con = src_ix.constraint;
        let new_con = match old_con {
            Some(_) => Some(self.new_oid()?),
            None => None,
        };
        let ix_class = ObjClass::Relation.classid();
        let con_class = ObjClass::Constraint.classid();

        let ix_comments: Vec<(DescriptionKey, String)> = self
            .data
            .descriptions
            .iter()
            .filter(|(k, _)| k.classoid == ix_class && k.objoid == old_ix)
            .map(|(k, text)| (*k, text.clone()))
            .collect();
        for (key, _) in &ix_comments {
            self.set_description(*key, None)?;
        }
        if src_ix.parent == 0 {
            for (key, text) in ix_comments {
                self.set_description(DescriptionKey { objoid: new_ix, ..key }, Some(&text))?;
            }
        }

        let new_index = Index {
            oid: new_ix,
            constraint: new_con,
            filenode: 0,
            ..src_ix.clone()
        };
        self.remove(ObjKind::Index, old_ix)?;
        self.put(CatalogObject::Index(new_index))?;

        // Repoint child partition indexes and REINDEX followers.
        let child_ixs: Vec<Index> = self
            .data
            .indexes
            .values()
            .filter(|i| i.parent == old_ix || i.checked_with == old_ix)
            .cloned()
            .collect();
        for mut ci in child_ixs {
            if ci.parent == old_ix {
                ci.parent = new_ix;
            }
            if ci.checked_with == old_ix {
                ci.checked_with = new_ix;
            }
            self.put(CatalogObject::Index(ci))?;
        }

        // Repoint constraints referencing old_ix (and recreate owning constraint if present).
        let ref_cons: Vec<Oid> = self
            .data
            .constraints
            .values()
            .filter(|c| c.index == old_ix || c.fk.as_ref().is_some_and(|fk| fk.ref_index == old_ix))
            .map(|c| c.oid)
            .collect();
        for coid in ref_cons {
            if Some(coid) == old_con {
                continue;
            }
            self.update_constraint(coid, |c| {
                if c.index == old_ix {
                    c.index = new_ix;
                }
                if let Some(fk) = c.fk.as_mut().filter(|fk| fk.ref_index == old_ix) {
                    fk.ref_index = new_ix;
                }
                Ok(())
            })?;
        }
        self.replace_dependent(&ObjectAddress::relation(old_ix), &ObjectAddress::relation(new_ix))?;

        if let (Some(old_c), Some(new_c)) = (old_con, new_con)
            && let Some(src_c) = self.data.constraints.get(&old_c).cloned() {
                let con_comments: Vec<(DescriptionKey, String)> = self
                    .data
                    .descriptions
                    .iter()
                    .filter(|(k, _)| k.classoid == con_class && k.objoid == old_c)
                    .map(|(k, text)| (*k, text.clone()))
                    .collect();
                for (key, _) in &con_comments {
                    self.set_description(*key, None)?;
                }
                if src_c.parent == 0 {
                    for (key, text) in con_comments {
                        self.set_description(DescriptionKey { objoid: new_c, ..key }, Some(&text))?;
                    }
                }
                let new_constraint = Constraint {
                    oid: new_c,
                    index: new_ix,
                    ..src_c
                };
                self.remove(ObjKind::Constraint, old_c)?;
                self.put(CatalogObject::Constraint(new_constraint))?;

                let child_cons: Vec<Oid> = self
                    .data
                    .constraints
                    .values()
                    .filter(|c| c.parent == old_c)
                    .map(|c| c.oid)
                    .collect();
                for coid in child_cons {
                    self.update_constraint(coid, |c| {
                        c.parent = new_c;
                        Ok(())
                    })?;
                }
                self.replace_dependent(&ObjectAddress::constraint(old_c), &ObjectAddress::constraint(new_c))?;
            }

        if self.data.stats.contains_key(&table) {
            self.update_stats(table, |s| {
                for ix_stat in &mut s.indexes {
                    if ix_stat.index == old_ix {
                        ix_stat.index = new_ix;
                    }
                }
            })?;
        }

        if has_storage {
            self.follow_up(FollowUp::DropRelationData { relation: old_ix });
            if !needs_rewrite {
                self.follow_up(FollowUp::BuildIndex { index: new_ix, table });
            }
        }
        Ok(())
    }
}
