//! The fast-path interface (PG `tcop/fastpath.c`): a FunctionCall message runs one function by OID
//! with its arguments on the wire. libpq's large-object calls (`psql \lo_import`, `pg_dump`) use it.
//! The call runs as `SELECT schema.function($1, ...)`, so privileges and errors are those of SQL.

use pgarbor_common::{stack, Oid, PgError, Result, SqlState};
use pgarbor_types::text::format::quote_identifier;

use crate::session::Session;
use crate::txn_block::BlockState;
use crate::types::{FormatCode, PortalOutput, TypeId};

/// Name of the statement and portal of a call. They are gone before the call returns.
const NAME: &str = "\u{1}fastpath";

impl Session {
    /// FunctionCall message. The result is the one row of the call; the caller then ends the
    /// implicit transaction with [`Session::sync`].
    pub fn function_call(
        &mut self,
        function: Oid,
        arg_formats: &[FormatCode],
        args: &[Option<Vec<u8>>],
        result_format: FormatCode,
    ) -> Result<PortalOutput> {
        stack::deep(|| {
            self.message(|s: &mut Session| {
                let out = s.run_function_call(function, arg_formats, args, result_format);
                let _removed = (s.prepared.remove(NAME), s.portals.remove(NAME));
                out
            })
        })
    }

    fn run_function_call(
        &mut self,
        function: Oid,
        arg_formats: &[FormatCode],
        args: &[Option<Vec<u8>>],
        result_format: FormatCode,
    ) -> Result<PortalOutput> {
        if self.block == BlockState::Failed {
            return Err(pgarbor_core::error::in_failed_transaction());
        }
        let env = self.refresh_env()?;
        let snap = env.snapshot();
        let (name, namespace, arg_types, is_plain) = match pgarbor_types::catalog_data::builtin_proc(function) {
            Some(p) => {
                (p.name.to_string(), p.namespace, p.arg_types.to_vec(), p.kind.as_char() == 'f' && !p.retset)
            }
            None => {
                let f = snap.function(function).ok_or_else(|| {
                    PgError::new(SqlState::UNDEFINED_FUNCTION, format!("function with OID {function} does not exist"))
                })?;
                let plain = f.kind.to_types().as_char() == 'f' && !f.retset;
                (f.name.clone(), f.namespace, f.in_arg_types(), plain)
            }
        };
        if !is_plain {
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!("cannot call function \"{name}\" via fastpath interface"),
            ));
        }
        if args.len() != arg_types.len() {
            return Err(PgError::new(
                SqlState::PROTOCOL_VIOLATION,
                format!(
                    "function call message contains {} arguments but function requires {}",
                    args.len(),
                    arg_types.len()
                ),
            ));
        }
        if arg_formats.len() > 1 && arg_formats.len() != args.len() {
            return Err(PgError::new(
                SqlState::PROTOCOL_VIOLATION,
                format!(
                    "function call message contains {} argument formats but {} arguments",
                    arg_formats.len(),
                    args.len()
                ),
            ));
        }
        let schema = snap
            .namespace(namespace)
            .map(|n| n.name.clone())
            .ok_or_else(|| PgError::internal(format!("cache lookup failed for schema {namespace}")))?;
        let placeholders: Vec<String> = (1..=args.len()).map(|n| format!("${n}")).collect();
        let sql = format!(
            "SELECT {}.{}({})",
            quote_identifier(&schema)?,
            quote_identifier(&name)?,
            placeholders.join(", ")
        );
        let declared: Vec<TypeId> = arg_types.iter().map(|&oid| TypeId::of(oid)).collect();
        self.prepare_statement(NAME, &sql, &declared, false)?;
        self.bind_message(NAME, NAME, arg_formats, args, &[result_format])?;
        self.run_portal(NAME, 0)
    }
}
