//! Relation/composite dependency checks split from `alter_table.rs`.

use super::*;

impl<'a> CatalogTxn<'a> {
    /// Ownership, system-catalog and relkind checks shared by ADD / DROP / ALTER TYPE (PG
    /// `RangeVarCallbackForAlterRelation` + `ATSimplePermissions`). Returns a copy of the relation.
    pub(super) fn alterable_relation(&mut self, oid: Oid, action: &str) -> Result<Relation> {
        let snap = self.snapshot()?;
        match snap.class(oid) {
            None => Err(errors::cache_lookup_failed("relation", oid)),
            Some(ClassRef::Relation(_)) => {
                let rel = snap.relation(oid).cloned().ok_or_else(|| errors::cache_lookup_failed("relation", oid))?;
                self.require_owner(&ObjectAddress::relation(oid))?;
                if !self.data.relations.contains_key(&oid) {
                    return Err(errors::system_catalog_permission(&rel.name));
                }
                if !structure_alterable(rel.kind) {
                    return Err(errors::alter_action_not_supported(action, &rel.name, kind_plural(rel.kind)));
                }
                Ok(rel)
            }
            Some(_) => {
                let (name, kind) = match snap.class_identity(oid) {
                    Some((_, n, k)) => (n.to_string(), k),
                    None => return Err(errors::cache_lookup_failed("relation", oid)),
                };
                self.require_owner(&ObjectAddress::relation(oid))?;
                Err(errors::alter_action_not_supported(action, &name, kind_plural(kind)))
            }
        }
    }


    /// The row type of `composite` and every type that holds values of it: arrays, domains, ranges,
    /// multiranges, composite types and the row types of tables and views.
    fn types_containing(&mut self, composite: &Relation) -> Result<BTreeSet<Oid>> {
        let snap = self.snapshot()?;
        let mut containing = BTreeSet::from([composite.rowtype]);
        if composite.array_type != 0 {
            containing.insert(composite.array_type);
        }
        loop {
            let before = containing.len();
            for ty in self.data().types.values() {
                let holds = match &ty.def {
                    TypeDef::Domain { base, .. } => containing.contains(&base.oid),
                    TypeDef::Range(range) => containing.contains(&range.subtype),
                    TypeDef::Multirange { range, .. } => containing.contains(range),
                    _ => false,
                };
                if holds {
                    containing.insert(ty.oid);
                    if ty.array_type != 0 {
                        containing.insert(ty.array_type);
                    }
                }
            }
            for r in snap.user_relations().filter(|r| r.rowtype != 0) {
                if r.visible_columns().any(|c| containing.contains(&c.type_id.oid)) {
                    containing.insert(r.rowtype);
                    if r.array_type != 0 {
                        containing.insert(r.array_type);
                    }
                }
            }
            if containing.len() == before {
                break;
            }
        }
        Ok(containing)
    }

    /// Every table column that stores values of `composite` (see [`Self::types_containing`]).
    fn columns_storing(&mut self, composite: &Relation) -> Result<Vec<(Oid, i16)>> {
        let containing = self.types_containing(composite)?;
        Ok(self
            .snapshot()?
            .user_relations()
            .filter(|r| matches!(r.kind, RelKind::Table | RelKind::PartitionedTable | RelKind::MatView))
            .flat_map(|r| r.visible_columns().filter(|c| containing.contains(&c.type_id.oid)).map(|c| (r.oid, c.attnum)))
            .collect())
    }

    /// The first column, `table.column`, whose stored values are or hold rows of `composite`; the columns of
    /// an index with key expressions count (PG `find_composite_type_dependencies`).
    fn row_type_use(&mut self, composite: &Relation) -> Result<Option<String>> {
        let name = |relation: &str, column: &str| format!("{relation}.{column}");
        if let Some(&(user, attnum)) = self.columns_storing(composite)?.first() {
            let table = self.data().relations.get(&user);
            let column = table.and_then(|t| t.column(attnum).map(|c| name(&t.name, &c.name)));
            return column.map(Some).ok_or_else(|| errors::cache_lookup_failed("relation", user));
        }
        let containing = self.types_containing(composite)?;
        Ok(self.data().indexes.values().find_map(|i| {
            let key = i.keys.iter().find(|k| k.expr.is_some() && containing.contains(&k.type_id.oid));
            key.map(|k| name(&i.name, &k.name))
        }))
    }

    /// A change of `composite` that rewrites its rows is refused while a column stores such rows, whether or
    /// not there are any. For a table PostgreSQL finds this out when it rewrites the table.
    pub(crate) fn refuse_row_type_use(&mut self, composite: &Relation) -> Result<()> {
        let Some(refusal) = self.row_type_refusal(composite)? else { return Ok(()) };
        if composite.kind == RelKind::CompositeType {
            return Err(refusal);
        }
        self.follow_up(FollowUp::Refuse(Box::new(refusal)));
        Ok(())
    }

    /// Why the rows of `composite` cannot change: a column stores them, or a stored expression over them was
    /// built for the present columns (18.7 `check_composite_type_dependency`).
    pub(super) fn row_type_refusal(&mut self, composite: &Relation) -> Result<Option<PgError>> {
        let (name, is_type) = (&composite.name, composite.kind == RelKind::CompositeType);
        // 18.7 `find_composite_type_dependencies` names the kind of a foreign table.
        let table = match composite.kind {
            RelKind::ForeignTable => "foreign table",
            _ => "table",
        };
        if let Some(column) = self.row_type_use(composite)? {
            return Ok(Some(match is_type {
                true => errors::cannot_alter_type_column_uses_it(name, &column),
                false => errors::cannot_alter_table_column_uses_row_type(table, name, &column),
            }));
        }
        let Some(object) = self.row_type_expression_use(composite)? else { return Ok(None) };
        let message = match is_type {
            true => format!("cannot alter type \"{name}\" because {object} uses it"),
            false => format!("cannot alter {table} \"{name}\" because {object} uses its row type"),
        };
        Ok(Some(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, message)))
    }

    /// The description of the first object with an expression that depends on a type that holds rows of
    /// `composite`. Column types are [`Self::row_type_use`]'s business; signatures of functions, operators and
    /// casts stay good, since they hold no values.
    fn row_type_expression_use(&mut self, composite: &Relation) -> Result<Option<String>> {
        // PG `check_composite_type_dependency`: a partition key of the table's own row is a dependency of the table.
        if keys_by_own_row(composite) {
            return Ok(Some(format!("table {}", composite.name)));
        }
        let containing = self.types_containing(composite)?;
        let env = self.env()?;
        let snapshot = env.snapshot();
        let graph = crate::depend::graph_for(&env)?;
        let uses = |expr: &StoredExpr, ty: Oid| expr.depends_on.contains(&ObjectAddress::type_(ty));
        for &ty in &containing {
            for edge in graph.dependents_of(&ObjectAddress::type_(ty)) {
                let dependent = edge.dependent;
                let mut rule = "";
                match dependent.class {
                    ObjClass::Relation if dependent.sub_id != 0 => continue,
                    ObjClass::Relation => match snapshot.relation(dependent.oid) {
                        // A typed table's columns follow the type, and so does a composite's row.
                        Some(r) if r.rowtype == ty || r.of_type == Some(ty) || r.kind == RelKind::CompositeType => continue,
                        Some(r) if matches!(r.kind, RelKind::View | RelKind::MatView) => rule = "rule _RETURN on ",
                        _ => {}
                    },
                    ObjClass::Proc => {
                        let found = snapshot.function(dependent.oid).is_some_and(|f| {
                            let defaults = f.args.iter().filter_map(|a| a.default.as_ref());
                            defaults.chain(f.sql_body.as_ref()).any(|e| uses(e, ty))
                        });
                        if !found {
                            continue;
                        }
                    }
                    // A type made of rows of `composite` is in `containing` itself; only its default counts.
                    ObjClass::Type => {
                        let found = snapshot.type_obj(dependent.oid).is_some_and(|t| match &t.def {
                            TypeDef::Domain { default: Some(default), .. } => uses(default, ty),
                            _ => false,
                        });
                        if !found {
                            continue;
                        }
                    }
                    // A constraint also depends on its domain; only its expression counts.
                    ObjClass::Constraint => {
                        let check = snapshot.constraint(dependent.oid).and_then(|c| c.check.as_ref());
                        if !check.is_some_and(|e| uses(e, ty)) {
                            continue;
                        }
                    }
                    ObjClass::Operator | ObjClass::Cast => continue,
                    _ => {}
                }
                if let Some(object) = crate::describe::describe(&env, &dependent)? {
                    return Ok(Some(format!("{rule}{object}")));
                }
            }
        }
        // PG `find_missing_composite_type_dependencies`: a partition key, or a statistics object, whose expression
        // yields one of these types is not in the dependency graph as a use of it.
        for &ty in &containing {
            let partitioned = snapshot.user_relations().filter(|r| {
                r.partition_key.as_ref().is_some_and(|k| k.expr_types.iter().any(|t| t.oid == ty))
            });
            if let Some(r) = partitioned.map(|r| r.oid).next()
                && let Some(object) = crate::describe::describe(&env, &ObjectAddress::relation(r))? {
                    return Ok(Some(object));
                }
            let statistic = self.data().statistics_objects().find(|s| s.expr_types.iter().any(|t| t.oid == ty));
            if let Some(s) = statistic
                && let Some(object) = crate::describe::describe(&env, &ObjectAddress::new(ObjClass::Statistic, s.oid))? {
                    return Ok(Some(object));
                }
        }
        Ok(None)
    }

    /// A relation other than an index or sequence that depends directly on `column` (a partition key reading a
    /// field of it). PG `RememberAllDependentForRebuilding` cannot rebuild such a relation, so it fails with an
    /// internal error rather than a refusal. Indexes are rebuilt and sequences do not care.
    pub(super) fn refuse_column_relation_dependents(&mut self, column: &ObjectAddress) -> Result<()> {
        let env = self.env()?;
        let graph = crate::depend::graph_for(&env)?;
        let snapshot = env.snapshot();
        for edge in graph.dependents_of(column) {
            let dependent = edge.dependent;
            if dependent.class != ObjClass::Relation || dependent.sub_id != 0 {
                continue;
            }
            // Indexes and sequences are not relations of the snapshot's table map; only tables and views are.
            let Some(r) = snapshot.relation(dependent.oid) else { continue };
            if matches!(r.kind, RelKind::Index | RelKind::Sequence) {
                continue;
            }
            if let Some(object) = crate::describe::describe(&env, &dependent)? {
                return Err(PgError::internal(format!("unexpected object depending on column: {object}")));
            }
        }
        Ok(())
    }

    /// `ty`, the type of a column of `rel`, may not hold rows of `rel` (PG `CheckAttributeType`).
    pub(super) fn check_not_member_of_itself(&mut self, rel: &Relation, ty: Oid) -> Result<()> {
        let containing = self.types_containing(rel)?;
        if rel.rowtype == 0 || !containing.contains(&ty) {
            return Ok(());
        }
        let name = pgarbor_types::names::display_name(&self.env()?, rel.rowtype);
        Err(PgError::new(
            SqlState::INVALID_TABLE_DEFINITION,
            format!("composite type {name} cannot be made a member of itself"),
        ))
    }

    /// A composite type, or a table's row type, gained or lost an attribute: rewrite the stored values that do not say with which
    /// attributes they were made, and the index entries, whose keys have a part for each attribute.
    pub(crate) fn queue_composite_conform(&mut self, before: &Relation) -> Result<()> {
        let old_dropped = dropped_flags(before);
        let new_dropped = match self.snapshot()?.relation(before.oid) {
            Some(after) => dropped_flags(after),
            None => return Err(PgError::internal(format!("composite type relation {} vanished", before.oid))),
        };
        let stored = self.columns_storing(before)?;
        // PostgreSQL compares an index entry with the attributes it lacks as NULLs; the keys here have a
        // part for each attribute, also those of values an expression made.
        let containing = self.types_containing(before)?;
        let made: BTreeSet<Oid> = self
            .data()
            .indexes
            .values()
            .filter(|i| i.keys.iter().any(|k| k.expr.is_some() && containing.contains(&k.type_id.oid)))
            .map(|i| i.table)
            .filter(|table| !stored.iter().any(|(t, _)| t == table))
            .collect();
        for table in made {
            self.follow_up(FollowUp::RebuildIndexes { table });
        }
        for (table, attnum) in stored {
            // Without a dropped attribute a short value is unambiguous: it lacks trailing attributes.
            if !new_dropped.contains(&true) && self.snapshot()?.indexes_of(table).is_empty() {
                continue;
            }
            // One statement can change the attributes more than once, and the values are rewritten after the
            // last change: from the layout they had before the first one.
            let queued = self.outcome.follow_ups.iter().position(|f| {
                matches!(f, FollowUp::ConformComposite { table: t, attnum: a, type_oid, .. }
                    if (*t, *a, *type_oid) == (table, attnum, before.rowtype))
            });
            let old_dropped = match queued.map(|i| self.outcome.follow_ups.remove(i)) {
                Some(FollowUp::ConformComposite { old_dropped: first, .. }) => first,
                _ => old_dropped.clone(),
            };
            self.follow_up(FollowUp::ConformComposite {
                table,
                attnum,
                type_oid: before.rowtype,
                old_dropped,
                new_dropped: new_dropped.clone(),
            });
        }
        Ok(())
    }
}
