//! ALTER TABLE recursion into inheritance children and partitions (tablecmds.c `ATExecAddColumn`,
//! `ATExecDropColumn`, `ATExecSetNotNull`, `ATAddCheckNNConstraint`, `dropconstraint_internal`,
//! `rename_constraint_internal`, `ATExecValidateConstraint`, `ATExecSetExpression`,
//! `ATPrepDropExpression`, `ATExecAddIdentity`, `renameatt_internal`). Each operation applies the
//! single-table change to the named relation and then maintains `inh_count` / `is_local` below it.

use super::inherit::remap_expr;
use super::spec::*;
use crate::model::*;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};

fn table_definition(msg: String) -> PgError {
    PgError::new(SqlState::INVALID_TABLE_DEFINITION, msg)
}

const NO_ONLY_HINT: &str = "Do not specify the ONLY keyword.";

impl<'a> CatalogTxn<'a> {
    fn rec_rel(&mut self, table: Oid) -> Result<Relation> {
        self.snapshot()?
            .relation(table)
            .cloned()
            .ok_or_else(|| PgError::internal(format!("relation {table} missing during ALTER TABLE")))
    }

    fn rec_children(&mut self, table: Oid) -> Result<Vec<Oid>> {
        Ok(self.snapshot()?.inheritance_children(table))
    }

    fn rec_constraint(&mut self, table: Oid, name: &str) -> Result<Option<Constraint>> {
        Ok(self.snapshot()?.constraints_of(table).into_iter().find(|c| c.name == name).cloned())
    }

    fn rec_not_null(&mut self, table: Oid, attnum: i16) -> Result<Option<Constraint>> {
        Ok(self
            .snapshot()?
            .constraints_of(table)
            .into_iter()
            .find(|c| c.kind == ConstraintKind::NotNull && c.columns.contains(&attnum))
            .cloned())
    }

    fn no_inherit_conflict(&mut self, con: &Constraint) -> Result<PgError> {
        let rel = self.rec_rel(con.table)?;
        Ok(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("cannot change NO INHERIT status of NOT NULL constraint \"{}\" on relation \"{}\"", con.name, rel.name),
        ))
    }

    /// The conflict `AdjustNotNullInheritance` (pg_constraint.c) raises when a NOT NULL constraint is added
    /// with a different NO INHERIT status: 55000, with a hint. ATExecSetNotNull has its own (`no_inherit_conflict`).
    fn adjust_no_inherit_conflict(&mut self, con: &Constraint) -> Result<PgError> {
        let rel = self.rec_rel(con.table)?;
        Ok(PgError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            format!("cannot change NO INHERIT status of NOT NULL constraint \"{}\" on relation \"{}\"", con.name, rel.name),
        )
        .with_hint("You might need to make the existing constraint inheritable using ALTER TABLE ... ALTER CONSTRAINT ... INHERIT."))
    }

    /// ADD COLUMN on `table` and, unless the column is merged into an existing one, on its
    /// inheritors. Returns every `(relation, attnum)` that physically gained the column.
    pub fn alter_add_column(
        &mut self,
        table: Oid,
        spec: &ColumnSpec,
        if_not_exists: bool,
        only: bool,
    ) -> Result<Vec<(Oid, i16)>> {
        let rel = self.rec_rel(table)?;
        for parent in &rel.inherits {
            if self.rec_rel(*parent)?.kind == RelKind::PartitionedTable {
                return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, "cannot add column to a partition"));
            }
        }
        if (spec.serial.is_some() || spec.identity.is_some()) && !(if_not_exists && rel.column_by_name(&spec.name).is_some()) {
            self.require_create_for_sequence(&rel)?;
        }
        let Some(attnum) = self.add_column(table, spec, if_not_exists)? else { return Ok(Vec::new()) };
        let mut added = vec![(table, attnum)];
        let children = self.rec_children(table)?;
        if children.is_empty() {
            return Ok(added);
        }
        if only {
            return Err(table_definition("column must be added to child tables too".into()));
        }
        if spec.identity.is_some() && rel.kind != RelKind::PartitionedTable {
            return Err(table_definition(
                "cannot recursively add identity column to table that has child tables".into(),
            ));
        }
        self.add_column_below(table, attnum, spec, &children, &mut added)?;
        Ok(added)
    }

    fn add_column_below(
        &mut self,
        parent: Oid,
        parent_attnum: i16,
        spec: &ColumnSpec,
        children: &[Oid],
        added: &mut Vec<(Oid, i16)>,
    ) -> Result<()> {
        let prel = self.rec_rel(parent)?;
        let pcol = prel
            .column(parent_attnum)
            .cloned()
            .ok_or_else(|| PgError::internal("added column missing from parent"))?;
        let pnn = self.rec_not_null(parent, parent_attnum)?.filter(|c| !c.no_inherit);
        for &child in children {
            let crel = self.rec_rel(child)?;
            if let Some(existing) = crel.column_by_name(&spec.name) {
                if existing.type_id != pcol.type_id {
                    return Err(PgError::new(
                        SqlState::DATATYPE_MISMATCH,
                        format!("child table \"{}\" has different type for column \"{}\"", crel.name, spec.name),
                    ));
                }
                if existing.collation != pcol.collation {
                    return Err(PgError::new(
                        SqlState::COLLATION_MISMATCH,
                        format!("child table \"{}\" has different collation for column \"{}\"", crel.name, spec.name),
                    ));
                }
                let n = existing.attnum;
                self.notice(PgError::notice(format!(
                    "merging definition of column \"{}\" for child \"{}\"",
                    spec.name, crel.name
                )));
                self.update_relation(child, |r| {
                    if let Some(c) = r.columns.iter_mut().find(|c| c.attnum == n) {
                        c.inh_count += 1;
                    }
                    Ok(())
                })?;
                if let Some(nn) = &pnn {
                    self.propagate_not_null(child, &spec.name, &nn.name, nn.validated, false)?;
                }
                continue;
            }
            // Serial and identity columns share the parent's sequence; NOT NULL keeps its name.
            let mut cspec = spec.clone();
            cspec.not_null = None;
            cspec.identity = None;
            let names = |n: i16| prel.column(n).and_then(|c| crel.column_by_name(&c.name)).map(|c| c.attnum);
            if cspec.serial.take().is_some() {
                cspec.default = pcol.default.as_ref().map(|d| d.expr.clone());
                cspec.default_is_volatile = true;
            }
            if let Some(g) = cspec.generated.as_mut() {
                let parent_expr = pcol.default.as_ref()
                    .ok_or_else(|| PgError::internal("generated parent column missing expression"))?;
                g.expr = remap_expr(&parent_expr.expr, parent, child, &names);
            }
            let Some(attnum) = self.add_column(child, &cspec, false)? else { continue };
            self.update_relation(child, |r| {
                if let Some(c) = r.columns.iter_mut().find(|c| c.attnum == attnum) {
                    c.is_local = false;
                    c.inh_count = 1;
                    if pcol.identity.is_some() {
                        c.identity = pcol.identity;
                    }
                }
                Ok(())
            })?;
            // The rows are filled from the sequence before NOT NULL is checked on them.
            if pcol.identity.is_some() {
                self.follow_up(FollowUp::RewriteTable { table: child });
            }
            // Only this edge: the column recursion below counts every edge under `child`.
            if let Some(nn) = &pnn {
                self.inherit_not_null(child, &spec.name, &nn.name, nn.validated, false)?;
            }
            added.push((child, attnum));
            let below = self.rec_children(child)?;
            self.add_column_below(child, attnum, spec, &below, added)?;
        }
        Ok(())
    }

    /// DROP COLUMN, dropping it below too where it has no other source.
    pub fn alter_drop_column(
        &mut self,
        table: Oid,
        column: &str,
        behavior: DropBehavior,
        missing_ok: bool,
        only: bool,
    ) -> Result<()> {
        let rel = self.rec_rel(table)?;
        let children = self.rec_children(table)?;
        if only && !children.is_empty() && rel.kind == RelKind::PartitionedTable && rel.column_by_name(column).is_some() {
            return Err(table_definition(
                "cannot drop column from only the partitioned table when partitions exist".into(),
            )
            .with_hint(NO_ONLY_HINT));
        }
        if !self.drop_column(table, column, behavior, missing_ok)? {
            return Ok(());
        }
        for child in children {
            let crel = self.rec_rel(child)?;
            let Some(col) = crel.column_by_name(column) else { continue };
            let (attnum, count, local) = (col.attnum, col.inh_count, col.is_local);
            if !only && count <= 1 && !local {
                self.alter_drop_column(child, column, behavior, false, false)?;
            } else {
                self.update_relation(child, |r| {
                    if let Some(c) = r.columns.iter_mut().find(|c| c.attnum == attnum) {
                        c.inh_count = (c.inh_count - 1).max(0);
                        c.is_local |= only;
                    }
                    Ok(())
                })?;
            }
        }
        Ok(())
    }

    /// SET NOT NULL / ADD NOT NULL below `table`, after `add` made the change on `table` itself.
    fn not_null_recursing(
        &mut self,
        table: Oid,
        column: &str,
        only: bool,
        set_not_null: bool,
        add: impl FnOnce(&mut Self) -> Result<()>,
    ) -> Result<()> {
        let rel = self.rec_rel(table)?;
        let children = self.rec_children(table)?;
        let attnum = rel.column_by_name(column).map(|c| c.attnum);
        let before = match attnum {
            Some(a) => self.rec_not_null(table, a)?,
            None => None,
        };
        add(self)?;
        let Some(attnum) = attnum else { return Ok(()) };
        let Some(con) = self.rec_not_null(table, attnum)? else { return Ok(()) };
        if children.is_empty() {
            return Ok(());
        }
        if let Some(old) = before {
            // ALTER COLUMN SET NOT NULL refuses in ATExecSetNotNull; ADD NOT NULL in AdjustNotNullInheritance.
            if !(old.no_inherit && !only) {
                return Ok(());
            }
            return Err(if set_not_null { self.no_inherit_conflict(&old)? } else { self.adjust_no_inherit_conflict(&old)? });
        }
        if only {
            if rel.kind == RelKind::PartitionedTable {
                let e = table_definition("constraint must be added to child tables too".into());
                // PG gives the hint for SET NOT NULL only, not for ADD CONSTRAINT.
                return Err(if set_not_null { e.with_hint(NO_ONLY_HINT) } else { e });
            }
            return self.update_constraint(con.oid, |c| {
                c.no_inherit = true;
                Ok(())
            });
        }
        if !con.no_inherit {
            for child in children {
                self.propagate_not_null(child, column, &con.name, con.validated, set_not_null)?;
            }
        }
        Ok(())
    }

    fn rec_relation_attnum(&mut self, table: Oid, column: &str) -> Result<Option<i16>> {
        Ok(self.rec_rel(table)?.column_by_name(column).map(|c| c.attnum))
    }

    /// ALTER COLUMN SET NOT NULL with recursion.
    pub fn alter_set_not_null(&mut self, table: Oid, column: &str, only: bool) -> Result<()> {
        self.not_null_on_tree(table, column, only, true)
    }

    /// The NOT NULL of `column` on `table` and below, for SET NOT NULL or else as ADD CONSTRAINT makes one.
    fn not_null_on_tree(&mut self, table: Oid, column: &str, only: bool, set_not_null: bool) -> Result<()> {
        self.not_null_recursing(table, column, only, set_not_null, |ddl| {
            ddl.set_not_null(table, column)?;
            let inherited = match ddl.rec_relation_attnum(table, column)? {
                Some(a) => ddl.rec_not_null(table, a)?.filter(|c| !c.is_local),
                None => None,
            };
            if let Some(con) = inherited {
                ddl.update_constraint(con.oid, |c| {
                    c.is_local = true;
                    Ok(())
                })?;
            }
            // SET NOT NULL validates an existing NOT VALID constraint.
            let attnum = ddl.rec_relation_attnum(table, column)?;
            if let Some(con) = match attnum {
                Some(a) => ddl.rec_not_null(table, a)?.filter(|c| !c.validated),
                None => None,
            } {
                ddl.alter_validate_constraint(table, &con.name, only)?;
            }
            Ok(())
        })
    }

    /// `ALTER CONSTRAINT ... [NO] INHERIT` on a NOT NULL constraint whose status changes: the
    /// children start inheriting it (gaining one where they have none, all the way down), or the
    /// direct children keep theirs as their own.
    pub(crate) fn set_not_null_inheritability(&mut self, rel: &Relation, con: &Constraint, inherit: bool) -> Result<()> {
        self.update_constraint(con.oid, |c| {
            c.no_inherit = !inherit;
            Ok(())
        })?;
        let column = con
            .columns
            .first()
            .and_then(|a| rel.column(*a))
            .map(|c| c.name.clone())
            .ok_or_else(|| PgError::internal("a NOT NULL constraint without its column"))?;
        for child in self.rec_children(rel.oid)? {
            if inherit {
                self.propagate_not_null(child, &column, &con.name, con.validated, true)?;
                continue;
            }
            let Some(attnum) = self.rec_rel(child)?.column_by_name(&column).map(|c| c.attnum) else { continue };
            if let Some(below) = self.rec_not_null(child, attnum)? {
                self.update_constraint(below.oid, |c| {
                    c.inh_count -= 1;
                    c.is_local = true;
                    Ok(())
                })?;
            }
        }
        Ok(())
    }

    /// Give `child` the inherited NOT NULL constraint of `column`, merging into an existing one;
    /// a constraint new to `child` is inherited further down.
    fn propagate_not_null(&mut self, child: Oid, column: &str, name: &str, valid: bool, set_not_null: bool) -> Result<()> {
        if self.inherit_not_null(child, column, name, valid, set_not_null)? {
            for grandchild in self.rec_children(child)? {
                self.propagate_not_null(grandchild, column, name, valid, set_not_null)?;
            }
        }
        Ok(())
    }

    /// Count one inheritance source of NOT NULL on `child` alone. True when the constraint is new.
    fn inherit_not_null(&mut self, child: Oid, column: &str, name: &str, valid: bool, set_not_null: bool) -> Result<bool> {
        self.require_owner(&ObjectAddress::relation(child))?;
        let rel = self.rec_rel(child)?;
        let Some(attnum) = rel.column_by_name(column).map(|c| c.attnum) else { return Ok(false) };
        if let Some(con) = self.rec_not_null(child, attnum)? {
            if con.no_inherit {
                // PG `ATExecSetNotNull` refuses with a different code, and no hint, than `AdjustNotNullInheritance`.
                let conflict = self.no_inherit_conflict(&con)?;
                if set_not_null {
                    return Err(conflict);
                }
                return Err(PgError::new(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, conflict.into_inner().message)
                    .with_hint("You might need to make the existing constraint inheritable using ALTER TABLE ... ALTER CONSTRAINT ... INHERIT."));
            }
            // PG `ATExecSetNotNull` leaves a child's NOT VALID constraint as it is, `AdjustNotNullInheritance`
            // refuses to make a valid one of it.
            if valid && !con.validated && !set_not_null {
                return Err(PgError::new(
                    SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    format!("incompatible NOT VALID constraint \"{}\" on relation \"{}\"", con.name, rel.name),
                )
                .with_hint("You might need to validate it using ALTER TABLE ... VALIDATE CONSTRAINT."));
            }
            self.update_constraint(con.oid, |c| {
                c.inh_count += 1;
                Ok(())
            })?;
            return Ok(false);
        }
        let (oid, _) = self.ensure_not_null(child, attnum, Some(name), valid)?;
        self.update_constraint(oid, |c| {
            c.validated = valid;
            c.is_local = false;
            c.inh_count = 1;
            Ok(())
        })?;
        Ok(true)
    }

    /// ALTER COLUMN DROP NOT NULL with recursion.
    pub fn alter_drop_not_null(&mut self, table: Oid, column: &str, only: bool) -> Result<()> {
        let rel = self.rec_rel(table)?;
        let con = match rel.column_by_name(column) {
            Some(c) => self.rec_not_null(table, c.attnum)?,
            None => None,
        };
        let children = self.rec_children(table)?;
        self.drop_not_null(table, column)?;
        match con {
            Some(con) if !con.no_inherit => {
                self.release_below(&children, &con, Some(column), DropBehavior::Restrict, only)
            }
            _ => Ok(()),
        }
    }

    /// The NOT NULL constraints a primary key gives a partitioned table, which its partitions
    /// inherit (PG `ATPrepAddPrimaryKey`). With ONLY the partitions must have theirs already.
    fn primary_key_not_null(&mut self, rel: &Relation, columns: &[String], only: bool) -> Result<()> {
        if only {
            for child in self.rec_children(rel.oid)? {
                let crel = self.rec_rel(child)?;
                for column in columns {
                    let Some(attnum) = crel.column_by_name(column).map(|c| c.attnum) else { continue };
                    match self.rec_not_null(child, attnum)? {
                        None => {
                            return Err(PgError::internal(format!(
                                "column \"{column}\" of table \"{}\" is not marked NOT NULL",
                                crel.name
                            )))
                        }
                        Some(con) => super::constraint::verify_not_null_for_key(&con, column, &crel.name)?,
                    }
                }
            }
        }
        // A second primary key is refused when the constraint itself is added.
        let has_key =
            self.data().constraints.values().any(|c| c.table == rel.oid && c.kind == ConstraintKind::PrimaryKey);
        for column in columns.iter().filter(|_| !has_key) {
            let Some(attnum) = rel.column_by_name(column).map(|c| c.attnum) else { continue };
            if self.rec_not_null(rel.oid, attnum)?.is_none() {
                // PG `ATPrepAddPrimaryKey` queues an ADD CONSTRAINT.
                self.not_null_on_tree(rel.oid, column, false, false)?;
            }
        }
        Ok(())
    }
}

#[path = "recurse_constraints.rs"]
mod recurse_constraints;
