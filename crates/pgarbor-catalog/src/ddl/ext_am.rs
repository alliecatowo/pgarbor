//! CREATE ACCESS METHOD (PG `commands/amcmds.c`, `CreateAccessMethod`).
//!
//! The handler must be a `pg_proc` function taking `internal` and returning `table_am_handler`
//! (TYPE TABLE) or `index_am_handler` (TYPE INDEX). Names are unique across the database and both
//! types, built-in names included. Only superusers may create one. The new row is an
//! `ExtObject::AccessMethod`, so it is transactional like the other extensibility objects.
//! Storage is not affected: PGArbor's table and index storage is fixed, so a user access method
//! only changes what `pg_am` reports and which name `USING` accepts.
use crate::ddl::ext_operator::{func_rettype, lookup_func_exact};
use crate::ddl::ext_spec::QName;
use crate::model::*;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::oids;

impl<'a> CatalogTxn<'a> {
    /// CREATE ACCESS METHOD name TYPE TABLE|INDEX HANDLER handler.
    pub fn create_access_method(&mut self, name: &str, index: bool, handler: &QName) -> Result<Oid> {
        if !self.current_is_superuser_ext()? {
            return Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("permission denied to create access method \"{name}\""))
                .with_hint("Must be superuser to create an access method."));
        }
        let env = self.env()?;
        if env.access_method_oid(name).is_some() {
            return Err(PgError::new(SqlState::DUPLICATE_OBJECT, format!("access method \"{name}\" already exists")));
        }
        let handler_oid = lookup_func_exact(&env, handler, &[oids::INTERNAL], false)?.unwrap_or(0);
        let wanted = if index { oids::INDEX_AM_HANDLER } else { oids::TABLE_AM_HANDLER };
        if func_rettype(&env, handler_oid) != wanted {
            let type_name = if index { "index_am_handler" } else { "table_am_handler" };
            return Err(PgError::new(
                SqlState::WRONG_OBJECT_TYPE,
                format!("function {} must return type {type_name}", handler.display()),
            ));
        }
        let oid = self.new_oid()?;
        self.put_ext(ExtObject::AccessMethod(AccessMethod { oid, name: name.to_string(), index, handler: handler_oid }))?;
        self.record_created(ObjectAddress::new(ObjClass::AccessMethod, oid));
        Ok(oid)
    }
}
