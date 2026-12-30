//! Apply a single foreign-table or foreign-column `OPTIONS` sub-command inside an open
//! `ALTER [FOREIGN] TABLE` catalog transaction.

use pgarbor_common::{Oid, PgError, Result, SqlState};

use super::foreign::{OptionChange, OptionCheck};
use crate::txn::CatalogTxn;

impl<'a> CatalogTxn<'a> {
    /// Apply one `OPTIONS (...)` (`column = None`) or `ALTER COLUMN col OPTIONS (...)`
    /// (`column = Some(name)`) sub-command to `table`, returning the validator checks to run.
    pub fn apply_foreign_options(
        &mut self,
        table: Oid,
        column: Option<&str>,
        changes: &[OptionChange],
    ) -> Result<Vec<OptionCheck>> {
        let env = self.env()?;
        let snap = self.snapshot()?;
        let rel = snap.relation(table).ok_or_else(|| crate::errors::cache_lookup_failed("relation", table))?;
        let Some(mut row) = rel.foreign.clone() else {
            let action = if column.is_some() { "ALTER COLUMN ... OPTIONS" } else { "OPTIONS" };
            return Err(PgError::new(
                SqlState::WRONG_OBJECT_TYPE,
                format!("ALTER action {action} cannot be performed on relation \"{}\"", rel.name),
            )
            .with_detail(format!("This operation is not supported for {}.", super::alter_table::kind_plural(rel.kind))));
        };
        let (checks, applied) = super::foreign::change_table_options(
            &env,
            &snap,
            table,
            &mut row,
            &[(column.map(str::to_string), changes.to_vec())],
        );
        applied?;
        self.update_relation(table, |r| {
            r.foreign = Some(row);
            Ok(())
        })?;
        Ok(checks)
    }

    /// Return the FDW validator check for a single newly added foreign column's `OPTIONS`.
    /// Built-in validators run immediately; PL/SQL validators return `Some(OptionCheck)`.
    pub fn check_added_column_options(&mut self, table: Oid, column: &str) -> Result<Option<OptionCheck>> {
        let env = self.env()?;
        let snap = self.snapshot()?;
        let Some(rel) = snap.relation(table) else { return Ok(None) };
        let Some(foreign) = rel.foreign.as_ref() else { return Ok(None) };
        let Some(attnum) = rel.columns.iter().find(|c| !c.dropped && c.name == column).map(|c| c.attnum) else {
            return Ok(None);
        };
        let Some(options) = foreign.columns.get(&attnum) else { return Ok(None) };
        let validator = snap
            .foreign_server(foreign.server)
            .and_then(|s| snap.foreign_wrapper(s.wrapper))
            .map_or(0, |w| w.validator);
        super::foreign::check_options(&env, validator, options, crate::model::class_oid::PG_ATTRIBUTE)
    }
}
