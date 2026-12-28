//! ALTER TABLE recursion into inheritance children and partitions (tablecmds.c `ATExecAddColumn`,
//! `ATExecDropColumn`, `ATExecSetNotNull`, `ATAddCheckNNConstraint`, `dropconstraint_internal`,
//! `rename_constraint_internal`, `ATExecValidateConstraint`, `ATExecSetExpression`,
//! `ATPrepDropExpression`, `ATExecAddIdentity`, `renameatt_internal`). Each operation applies the
//! single-table change to the named relation and then maintains `inh_count` / `is_local` below it.

use super::common::is_system_column_name;
use super::alter_column::ColumnAttribute;
use super::constraint::NewCheck;
use super::spec::ChildCheck;
use super::inherit::{reads_whole_row, remap_expr};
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

    /// DROP CONSTRAINT with recursion for CHECK and NOT NULL constraints.
    pub fn alter_drop_constraint(
        &mut self,
        table: Oid,
        name: &str,
        behavior: DropBehavior,
        missing_ok: bool,
        only: bool,
    ) -> Result<()> {
        let rel = self.rec_rel(table)?;
        let con = self.rec_constraint(table, name)?;
        let children = self.rec_children(table)?;
        let inheritable = con.as_ref().is_some_and(|c| {
            matches!(c.kind, ConstraintKind::Check | ConstraintKind::NotNull) && !c.no_inherit
        });
        // A NOT NULL constraint is matched in the children by column, not by name.
        let column = con
            .as_ref()
            .filter(|c| c.kind == ConstraintKind::NotNull)
            .and_then(|c| c.columns.first())
            .and_then(|a| rel.column(*a))
            .map(|c| c.name.clone());
        if !self.drop_constraint(table, name, behavior, missing_ok)? {
            return Ok(());
        }
        match con {
            Some(con) if inheritable => self.release_below(&children, &con, column.as_deref(), behavior, only),
            _ => Ok(()),
        }
    }

    /// The parent's `con` is gone: each child loses one inheritance source.
    fn release_below(
        &mut self,
        children: &[Oid],
        con: &Constraint,
        column: Option<&str>,
        behavior: DropBehavior,
        only: bool,
    ) -> Result<()> {
        for &child in children {
            let found = match column {
                Some(name) => match self.rec_rel(child)?.column_by_name(name).map(|c| c.attnum) {
                    Some(a) => self.rec_not_null(child, a)?,
                    None => None,
                },
                None => self.rec_constraint(child, &con.name)?,
            };
            let Some(c) = found else { continue };
            if !only && c.inh_count <= 1 && !c.is_local {
                self.drop_constraint(child, &c.name, behavior, false)?;
                let below = self.rec_children(child)?;
                self.release_below(&below, &c, column, behavior, false)?;
            } else {
                self.update_constraint(c.oid, |c| {
                    c.inh_count = (c.inh_count - 1).max(0);
                    c.is_local |= only && c.inh_count == 0;
                    Ok(())
                })?;
            }
        }
        Ok(())
    }

    /// A new sequence for a column of `rel` goes to the schema of the table.
    fn require_create_for_sequence(&mut self, rel: &Relation) -> Result<()> {
        self.require_owner(&ObjectAddress::relation(rel.oid))?;
        self.require_schema_create(rel.namespace)
    }

    /// ADD CONSTRAINT with recursion: CHECK and NOT NULL are inherited, and a primary key on a
    /// plain inheritance parent makes its columns NOT NULL in the children.
    pub fn alter_add_constraint(&mut self, table: Oid, spec: &ConstraintSpec, only: bool) -> Result<()> {
        let rel = self.rec_rel(table)?;
        let partitioned = rel.kind == RelKind::PartitionedTable;
        // A primary key added to an existing table names a missing column as the relation's
        // (`ATPrepAddPrimaryKey`), unlike other keys.
        if let ConstraintSpecKind::PrimaryKey { columns, .. } = &spec.kind {
            if let Some(missing) = columns.iter().find(|c| rel.column_by_name(c).is_none() && !is_system_column_name(c)) {
                return Err(crate::errors::column_of_relation_does_not_exist(missing, &rel.name));
            }
        }
        if let (true, ConstraintSpecKind::PrimaryKey { columns, .. }) = (only, &spec.kind) {
            self.not_null_for_only_primary_key(&rel, columns)?;
        }
        if matches!(&spec.kind, ConstraintSpecKind::PrimaryKey { .. } | ConstraintSpecKind::Unique { .. } | ConstraintSpecKind::Exclusion { .. }) {
            self.require_owner(&ObjectAddress::relation(table))?;
            self.require_create_for_indexes(&rel)?;
        }
        match &spec.kind {
            ConstraintSpecKind::NotNull { column, .. } => self.not_null_recursing(table, column, only, false, |ddl| {
                ddl.add_constraint(table, spec).map(|_| ())
            }),
            ConstraintSpecKind::Check { no_inherit, .. } => {
                if *no_inherit && partitioned {
                    return Err(table_definition(format!(
                        "cannot add NO INHERIT constraint to partitioned table \"{}\"",
                        rel.name
                    )));
                }
                let created = self.add_constraint(table, spec)?;
                let children = self.rec_children(table)?;
                if *no_inherit || children.is_empty() {
                    return Ok(());
                }
                if only {
                    return Err(table_definition("constraint must be added to child tables too".into()));
                }
                for oid in created {
                    let con = self.snapshot()?.constraint(oid).cloned();
                    if let Some(con) = con {
                        self.add_check_below(&children, &con, &spec.child_checks)?;
                    }
                }
                Ok(())
            }
            ConstraintSpecKind::PrimaryKey { .. } | ConstraintSpecKind::UsingIndex { primary: true, .. }
                if !partitioned =>
            {
                let children = self.rec_children(table)?;
                let mut had = Vec::new();
                for column in &rel.columns {
                    if self.rec_not_null(table, column.attnum)?.is_some() {
                        had.push(column.attnum);
                    }
                }
                let created = self.add_constraint(table, spec)?;
                if children.is_empty() {
                    return Ok(());
                }
                let keys: Vec<i16> = created
                    .iter()
                    .filter_map(|c| self.data().constraints.get(c))
                    .filter(|c| c.kind == ConstraintKind::PrimaryKey)
                    .flat_map(|c| c.columns.clone())
                    .collect();
                for attnum in keys.into_iter().filter(|a| !had.contains(a)) {
                    let Some(column) = rel.column(attnum) else { continue };
                    if let Some(con) = self.rec_not_null(table, attnum)? {
                        for &child in &children {
                            self.propagate_not_null(child, &column.name, &con.name, con.validated, false)?;
                        }
                    }
                }
                Ok(())
            }
            ConstraintSpecKind::PrimaryKey { .. }
            | ConstraintSpecKind::Unique { .. }
            | ConstraintSpecKind::Exclusion { .. }
                if partitioned =>
            {
                if let ConstraintSpecKind::PrimaryKey { columns, .. } = &spec.kind {
                    self.primary_key_not_null(&rel, columns, only)?;
                }
                if only {
                    return self.add_index_constraint_only(table, spec);
                }
                self.add_constraint(table, spec).map(|_| ())
            }
            _ => self.add_constraint(table, spec).map(|_| ()),
        }
    }

    /// `ONLY` with a primary key (`ATPrepAddPrimaryKey`): a column that is not yet NOT NULL needs every
    /// child to have the constraint already; the parent's then becomes one more source of theirs.
    fn not_null_for_only_primary_key(&mut self, rel: &Relation, columns: &[String]) -> Result<()> {
        let children = self.rec_children(rel.oid)?;
        if children.is_empty() {
            return Ok(());
        }
        self.require_owner(&ObjectAddress::relation(rel.oid))?;
        for column in columns {
            let Some(attnum) = rel.column_by_name(column).map(|c| c.attnum) else { continue };
            if self.rec_not_null(rel.oid, attnum)?.is_some() {
                continue;
            }
            for &child in &children {
                let crel = self.rec_rel(child)?;
                let found = match crel.column_by_name(column).map(|c| c.attnum) {
                    Some(a) => self.rec_not_null(child, a)?,
                    None => None,
                };
                let Some(found) = found else {
                    return Err(PgError::new(
                        SqlState::INTERNAL_ERROR,
                        format!("column \"{column}\" of table \"{}\" is not marked NOT NULL", crel.name),
                    ));
                };
                super::constraint::verify_not_null_for_key(&found, column, &crel.name)?;
            }
            self.not_null_recursing(rel.oid, column, false, false, |ddl| {
                ddl.ensure_not_null(rel.oid, attnum, None, true).map(|_| ())
            })?;
        }
        Ok(())
    }

    fn add_check_below(&mut self, children: &[Oid], con: &Constraint, rebound: &[ChildCheck]) -> Result<()> {
        let parent = self.rec_rel(con.table)?;
        for &child in children {
            self.require_owner(&ObjectAddress::relation(child))?;
            let rel = self.rec_rel(child)?;
            let names = |n: i16| parent.column(n).and_then(|c| rel.column_by_name(&c.name)).map(|c| c.attnum);
            // PG parses the constraint again for each child, where the name of the parent's whole row may mean
            // something else or nothing.
            let (check, columns) = match rebound.iter().find(|(oid, _)| *oid == child) {
                Some((_, bound)) => {
                    let (expr, read) = bound.clone()?;
                    let columns = read.iter().filter_map(|n| rel.column_by_name(n)).map(|c| c.attnum).collect();
                    (Some(expr), columns)
                }
                None if con.check.as_ref().is_some_and(|e| reads_whole_row(e, con.table)) => {
                    return Err(PgError::new(SqlState::UNDEFINED_COLUMN, format!("column \"{}\" does not exist", parent.name)));
                }
                None => (
                    con.check.as_ref().map(|e| remap_expr(e, con.table, child, &names)),
                    con.columns.iter().filter_map(|a| names(*a)).collect(),
                ),
            };
            if let Some(old) = self.rec_constraint(child, &con.name)? {
                let new = NewCheck {
                    sql: check.as_ref().map(|e| e.sql.as_str()).unwrap_or_default(),
                    local: false,
                    enforced: con.enforced,
                    validated: con.validated,
                    no_inherit: false,
                };
                self.merge_with_existing_check(&rel, &old, &new, true)?;
                continue;
            }
            let oid = self.new_oid()?;
            let mut copy = con.clone();
            copy.oid = oid;
            copy.table = child;
            copy.namespace = rel.namespace;
            copy.columns = columns;
            copy.check = check;
            copy.is_local = false;
            copy.inh_count = 1;
            self.put(CatalogObject::Constraint(copy.clone()))?;
            self.record_created(ObjectAddress::constraint(oid));
            if copy.validated {
                self.follow_up(FollowUp::ValidateCheck { table: child, constraint: oid });
            }
            let below = self.rec_children(child)?;
            self.add_check_below(&below, &copy, rebound)?;
        }
        Ok(())
    }

    /// RENAME CONSTRAINT, under the same new name in every inheritor (PG
    /// `rename_constraint_internal`). As for columns, an inheritor that also gets the constraint
    /// from a parent outside the renamed tree blocks the whole rename.
    pub fn alter_rename_constraint(&mut self, table: Oid, old: &str, new: &str, only: bool) -> Result<()> {
        let con = self.rec_constraint(table, old)?;
        self.rename_constraint(table, old, new)?;
        let inheritable = con.is_some_and(|c| {
            matches!(c.kind, ConstraintKind::Check | ConstraintKind::NotNull) && !c.no_inherit
        });
        let snap = self.snapshot()?;
        let tree = snap.inheritance_tree(table);
        let below = tree.get(1..).unwrap_or_default();
        if !inheritable || below.is_empty() {
            return Ok(());
        }
        if only {
            return Err(table_definition(format!(
                "inherited constraint \"{old}\" must be renamed in child tables too"
            )));
        }
        for &child in below {
            let Some(rel) = snap.relation(child) else { continue };
            let in_tree = rel.inherits.iter().filter(|p| tree.contains(p)).count();
            let inherited = self.rec_constraint(child, old)?.map_or(0, |c| c.inh_count);
            if usize::try_from(inherited).is_ok_and(|n| n > in_tree) {
                return Err(table_definition(format!("cannot rename inherited constraint \"{old}\"")));
            }
        }
        for &child in below {
            if self.rec_constraint(child, old)?.is_some() {
                self.rename_constraint(child, old, new)?;
            }
        }
        Ok(())
    }

    /// VALIDATE CONSTRAINT, also in every inheritor that holds the CHECK.
    pub fn alter_validate_constraint(&mut self, table: Oid, name: &str, only: bool) -> Result<()> {
        let con = self.rec_constraint(table, name)?;
        self.validate_constraint(table, name)?;
        let pending = con
            .as_ref()
            .is_some_and(|c| matches!(c.kind, ConstraintKind::Check | ConstraintKind::NotNull) && !c.validated && !c.no_inherit);
        // Inherited NOT NULL constraints are matched by column, as their names may differ.
        let not_null_column = match con.as_ref().filter(|c| c.kind == ConstraintKind::NotNull) {
            Some(c) => self.rec_rel(table)?.column(c.columns.first().copied().unwrap_or(0)).map(|c| c.name.clone()),
            None => None,
        };
        let below = self.snapshot()?.inheritance_tree(table).into_iter().skip(1).collect::<Vec<_>>();
        if !pending || below.is_empty() {
            return Ok(());
        }
        if only {
            return Err(table_definition("constraint must be validated on child tables too".into()));
        }
        for child in below {
            let target = match &not_null_column {
                Some(column) => match self.rec_relation_attnum(child, column)? {
                    Some(a) => self.rec_not_null(child, a)?.map(|c| c.name),
                    None => None,
                },
                None => self.rec_constraint(child, name)?.map(|c| c.name),
            };
            if let Some(target) = target {
                let child = self.rec_rel(child)?.clone();
                if child.kind == RelKind::ForeignTable {
                    self.validate_constraint_of(&child, &target)?;
                } else {
                    self.validate_constraint(child.oid, &target)?;
                }
            }
        }
        Ok(())
    }

    /// Every inheritor of `table` (without `table`), each with the number of its direct parents that
    /// belong to the tree (pg_inherits.c `find_all_inheritors`, `numparents`).
    pub fn inheritors_with_parents(&mut self, table: Oid) -> Result<Vec<(Oid, usize)>> {
        let snap = self.snapshot()?;
        let tree = snap.inheritance_tree(table);
        Ok(tree
            .iter()
            .skip(1)
            .map(|&oid| {
                let parents = snap.relation(oid).map_or(0, |r| r.inherits.iter().filter(|p| tree.contains(p)).count());
                (oid, parents)
            })
            .collect())
    }

    /// RENAME COLUMN, under the same new name in every inheritor. An inheritor whose column also
    /// comes from a parent outside the tree refuses the rename.
    pub fn alter_rename_column(
        &mut self,
        table: Oid,
        old: &str,
        new: &str,
        only: bool,
        rewriter: &dyn ExprRewriter,
    ) -> Result<()> {
        let below = self.inheritors_with_parents(table)?;
        if !below.is_empty() {
            self.require_owner(&ObjectAddress::relation(table))?;
        }
        if only && !below.is_empty() {
            return Err(table_definition(format!("inherited column \"{old}\" must be renamed in child tables too")));
        }
        for (oid, parents) in below.into_iter().chain([(table, 0)]) {
            let sources = self
                .snapshot()?
                .relation(oid)
                .and_then(|r| r.column_by_name(old))
                .map_or(0, |c| usize::try_from(c.inh_count).unwrap_or(0));
            if sources > parents {
                return Err(table_definition(format!("cannot rename inherited column \"{old}\"")));
            }
            self.rename_column(oid, old, new, rewriter)?;
        }
        Ok(())
    }

    /// SET EXPRESSION on `table` and, without `ONLY`, on every inheritor. Returns the
    /// `(relation, attnum)` of each changed column.
    pub fn alter_set_expression(
        &mut self,
        table: Oid,
        column: &str,
        expr: StoredExpr,
        only: bool,
    ) -> Result<Vec<(Oid, i16)>> {
        self.set_generation_expression(table, column, expr)?;
        let parent = self.rec_rel(table)?;
        let missing = || PgError::internal(format!("column \"{column}\" lost its generation expression"));
        let pcol = parent.column_by_name(column).ok_or_else(missing)?;
        let stored = pcol.default.as_ref().map(|d| d.expr.clone()).ok_or_else(missing)?;
        let mut changed = vec![(table, pcol.attnum)];
        let inheritors = if only { Vec::new() } else { self.inheritors_with_parents(table)? };
        for (child, _) in inheritors {
            let rel = self.rec_rel(child)?;
            let names = |n: i16| parent.column(n).and_then(|c| rel.column_by_name(&c.name)).map(|c| c.attnum);
            self.set_generation_expression(child, column, remap_expr(&stored, table, child, &names))?;
            changed.push((child, names(pcol.attnum).ok_or_else(missing)?));
        }
        // The new values are checked against the foreign keys of a rewritten column.
        for &(relation, attnum) in &changed {
            let keys: Vec<Oid> = self
                .data()
                .constraints
                .values()
                .filter(|c| c.table == relation && c.kind == ConstraintKind::ForeignKey && !c.referenced_side)
                .filter(|c| c.enforced && c.validated && c.columns.contains(&attnum))
                .map(|c| c.oid)
                .collect();
            for constraint in keys {
                self.follow_up(FollowUp::ValidateForeignKey { table: relation, constraint });
            }
        }
        Ok(changed)
    }

    /// DROP EXPRESSION on `table` and every inheritor: a child column may not stay generated when
    /// its parent column no longer is, so `ONLY` and inherited columns are refused.
    pub fn alter_drop_expression(&mut self, table: Oid, column: &str, missing_ok: bool, only: bool) -> Result<()> {
        let below = self.inheritors_with_parents(table)?;
        if only && !below.is_empty() {
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                "ALTER TABLE / DROP EXPRESSION must be applied to child tables too",
            ));
        }
        let snap = self.snapshot()?;
        if snap.relation(table).and_then(|r| r.column_by_name(column)).is_some_and(|c| c.inh_count > 0) {
            return Err(table_definition("cannot drop generation expression from inherited column".into()));
        }
        self.drop_expression(table, column, missing_ok)?;
        for (child, _) in below {
            self.drop_expression(child, column, missing_ok)?;
        }
        Ok(())
    }

    /// SET STATISTICS / STORAGE recurse (`ATSimpleRecursion`); COMPRESSION and the attribute options
    /// change the named table only.
    pub fn alter_column_attribute(&mut self, table: Oid, column: &str, attr: &ColumnAttribute, only: bool) -> Result<()> {
        self.set_column_attribute(table, column, attr)?;
        if only || !matches!(attr, ColumnAttribute::Statistics(_) | ColumnAttribute::Storage(_)) {
            return Ok(());
        }
        for (child, _) in self.inheritors_with_parents(table)? {
            self.set_column_attribute(child, column, attr)?;
        }
        Ok(())
    }

    /// ADD GENERATED AS IDENTITY: partitions take the property and share the sequence; plain
    /// inheritance children do not.
    pub fn alter_add_identity(&mut self, table: Oid, column: &str, identity: &IdentitySpec, only: bool) -> Result<()> {
        let integer = |c: &Column| matches!(c.type_id.oid, 20 | 21 | 23);
        self.identity_needs_partitions(table, only, "cannot add identity to a column of only the partitioned table", |r| {
            r.column_by_name(column).is_some_and(integer)
        })?;
        let rel = self.rec_rel(table)?;
        if rel.column_by_name(column).is_some() {
            self.require_create_for_sequence(&rel)?;
        }
        self.add_identity(table, column, identity)?;
        for child in self.identity_partitions(table)? {
            let rel = self.rec_rel(child)?;
            let Some(col) = rel.column_by_name(column) else { continue };
            if col.identity.is_some() {
                return Err(crate::errors::column_already_identity(column, &rel.name));
            }
            if col.default.is_some() || col.generated.is_some() {
                return Err(PgError::new(
                    SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    format!("column \"{column}\" of relation \"{}\" already has a default value", rel.name),
                ));
            }
        }
        self.copy_identity_below(table, column)
    }

    /// SET GENERATED / sequence options of an identity column, on the partitions too.
    pub fn alter_set_identity(
        &mut self,
        table: Oid,
        column: &str,
        kind: Option<IdentityKind>,
        options: &SequenceOptions,
        only: bool,
    ) -> Result<()> {
        self.identity_needs_partitions(table, only, "cannot change identity column of only the partitioned table", |r| {
            r.column_by_name(column).is_some()
        })?;
        self.set_identity(table, column, kind, options)?;
        self.copy_identity_below(table, column)
    }

    /// DROP IDENTITY, on the partitions too.
    pub fn alter_drop_identity(&mut self, table: Oid, column: &str, missing_ok: bool, only: bool) -> Result<()> {
        self.identity_needs_partitions(table, only, "cannot drop identity from a column of only the partitioned table", |_| true)?;
        self.drop_identity(table, column, missing_ok)?;
        self.copy_identity_below(table, column)
    }

    /// `ONLY` on a partitioned table would leave its partitions with another identity property.
    fn identity_needs_partitions(
        &mut self,
        table: Oid,
        only: bool,
        msg: &str,
        applies: impl Fn(&Relation) -> bool,
    ) -> Result<()> {
        let snap = self.snapshot()?;
        match snap.relation(table) {
            Some(r) if only && r.kind == RelKind::PartitionedTable && applies(r) => {
                self.require_owner(&ObjectAddress::relation(table))?;
                Err(table_definition(msg.into()).with_hint(NO_ONLY_HINT))
            }
            _ => Ok(()),
        }
    }

    /// The partitions below `table`; empty unless it is partitioned.
    fn identity_partitions(&mut self, table: Oid) -> Result<Vec<Oid>> {
        let snap = self.snapshot()?;
        let partitioned = snap.relation(table).is_some_and(|r| r.kind == RelKind::PartitionedTable);
        Ok(if partitioned { snap.inheritance_tree(table).into_iter().skip(1).collect() } else { Vec::new() })
    }

    /// Give `column` of every partition the identity property (or its absence) of `table`.
    fn copy_identity_below(&mut self, table: Oid, column: &str) -> Result<()> {
        let below = self.identity_partitions(table)?;
        let identity = self.rec_column_identity(table, column)?;
        for child in below {
            if self.rec_column_identity(child, column)? == identity {
                continue;
            }
            self.update_relation(child, |r| {
                if let Some(c) = r.columns.iter_mut().find(|c| !c.dropped && c.name == column) {
                    c.identity = identity;
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    fn rec_column_identity(&mut self, table: Oid, column: &str) -> Result<Option<Identity>> {
        Ok(self.snapshot()?.relation(table).and_then(|r| r.column_by_name(column)).and_then(|c| c.identity))
    }
}
