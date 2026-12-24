//! CREATE ACCESS METHOD (PG `commands/amcmds.c`, `CreateAccessMethod`).
//!
//! The handler must be a `pg_proc` function taking `internal` and returning `table_am_handler`
//! (TYPE TABLE) or `index_am_handler` (TYPE INDEX). Names are unique across the database and both
//! types, built-in names included. Only superusers may create one. The new row is an
//! `ExtObject::AccessMethod`, so it is transactional like the other extensibility objects.
//! A table access method does not affect storage: it only changes what `pg_am` reports and which name
//! `USING` accepts. An index access method works as the builtin method its handler implements
//! (`index_am::method_of`), with the operator classes that were made for it.
use crate::ddl::ext_operator::{func_rettype, lookup_func_exact};
use crate::builtin;
use crate::ddl::ext_spec::QName;
use crate::errors;
use crate::model::*;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::oids;

/// `relam` of a partitioned table that names `heap` (`pg_am` OID 2). A partitioned table has 0 when it names no
/// method, and a table has it for `heap`.
pub(crate) const HEAP_OF_PARTITIONED: Oid = 2;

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

    /// The access method of a new table (PG `DefineRelation`): the one it names, else that of the partitioned table
    /// `parent` it is a partition of, if that has one.
    pub(crate) fn new_table_access_method(&mut self, name: Option<&str>, parent: Option<Oid>, partitioned: bool) -> Result<Oid> {
        let method = match (name, parent) {
            (Some("heap"), _) if partitioned => HEAP_OF_PARTITIONED,
            (Some(name), _) => self.table_access_method(name)?,
            (None, Some(parent)) => self.snapshot()?.relation(parent).map_or(0, |p| p.access_method),
            (None, None) => 0,
        };
        Ok(if method == HEAP_OF_PARTITIONED && !partitioned { 0 } else { method })
    }

    /// The `relam` value for a table that names access method `name` (PG `get_table_am_oid`);
    /// 0 stands for the built-in `heap`.
    pub(crate) fn table_access_method(&mut self, name: &str) -> Result<Oid> {
        if let Some(a) = self.snapshot()?.user_access_method_by_name(name) {
            if !a.index {
                return Ok(a.oid);
            }
        } else if name == "heap" {
            return Ok(0);
        } else if !builtin::ACCESS_METHODS.iter().any(|a| a.name == name) {
            return Err(errors::access_method_does_not_exist(name));
        }
        Err(PgError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            format!("access method \"{name}\" is not of type TABLE"),
        ))
    }

    /// DROP ACCESS METHOD [IF EXISTS] name [, ...] [CASCADE | RESTRICT].
    pub fn drop_access_methods(&mut self, if_exists: bool, names: &[String], cascade: bool) -> Result<()> {
        let snap = self.snapshot()?;
        let mut targets = Vec::new();
        for name in names {
            let user = snap.user_access_method_by_name(name);
            let builtin = builtin::ACCESS_METHODS.iter().any(|a| a.name == name);
            if (user.is_some() || builtin) && !self.current_is_superuser_ext()? {
                return Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, "must be superuser"));
            }
            if let Some(a) = user {
                let addr = ObjectAddress::new(ObjClass::AccessMethod, a.oid);
                if !targets.contains(&addr) {
                    targets.push(addr);
                }
            } else if builtin {
                return Err(PgError::new(
                    SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
                    format!("cannot drop access method {name} because it is required by the database system"),
                ));
            } else if if_exists {
                self.notice(PgError::notice(format!("access method \"{name}\" does not exist, skipping")));
            } else {
                return Err(errors::access_method_does_not_exist(name));
            }
        }
        if !targets.is_empty() {
            self.drop_objects(&targets, if cascade { DropBehavior::Cascade } else { DropBehavior::Restrict })?;
        }
        Ok(())
    }
}
