//! The fast-path interface (PG `tcop/fastpath.c`): a FunctionCall message runs one function by OID
//! with its arguments on the wire. libpq's large-object calls (`psql \lo_import`, `pg_dump`) use it.
//! The call runs as `SELECT schema.function($1, ...)`, so privileges and errors are those of SQL. For a user's
//! function the schema name pins the OID, so no overload can take the call.

use pgarbor_catalog::model::function::ArgMode;
use pgarbor_catalog::resolve::PINNED_FUNCTION;
use pgarbor_common::{stack, Oid, PgError, Result, SqlState};
use pgarbor_types::text::format::quote_identifier;

use crate::session::Session;
use crate::txn_block::BlockState;
use crate::types::{FormatCode, PortalOutput, TypeId};

/// Prefix of the statement and portal of a call. They are gone before the call returns.
const NAME_PREFIX: &str = "\u{1}fastpath";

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
                let name = s.fresh_fastpath_name();
                let out = s.run_function_call(&name, function, arg_formats, args, result_format);
                // Only the entries of this call are removed: `name` was free when the call began.
                let _removed = (s.prepared.remove(&name), s.portals.remove(&name));
                out
            })
        })
    }

    /// A name that no statement or portal of the client holds, so cleanup never removes one of theirs.
    fn fresh_fastpath_name(&self) -> String {
        let mut n: u64 = 0;
        loop {
            let name = format!("{NAME_PREFIX}{n}");
            if self.prepared.get(&name).is_none() && !self.portals.contains(&name) {
                return name;
            }
            n += 1;
        }
    }

    fn run_function_call(
        &mut self,
        name: &str,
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
        let (fname, namespace, arg_types, is_plain, variadic) = match pgarbor_types::catalog_data::builtin_proc(function) {
            Some(p) => (
                p.name.to_string(),
                p.namespace,
                p.arg_types.to_vec(),
                p.kind.as_char() == 'f' && !p.retset,
                p.variadic != 0,
            ),
            None => {
                let f = snap.function(function).ok_or_else(|| {
                    PgError::new(SqlState::UNDEFINED_FUNCTION, format!("function with OID {function} does not exist"))
                })?;
                let plain = f.kind.to_types().as_char() == 'f' && !f.retset;
                let variadic = f.args.iter().any(|a| a.mode == ArgMode::Variadic);
                (f.name.clone(), f.namespace, f.in_arg_types(), plain, variadic)
            }
        };
        if !is_plain {
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!("cannot call function \"{fname}\" via fastpath interface"),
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
        let schema = match pgarbor_types::catalog_data::builtin_proc(function) {
            // A built-in's own argument types match it exactly, and some are bound by name.
            Some(_) => {
                let name = snap
                    .namespace(namespace)
                    .map(|n| n.name.clone())
                    .ok_or_else(|| PgError::internal(format!("cache lookup failed for schema {namespace}")))?;
                quote_identifier(&name)?.to_string()
            }
            None => format!("\"{PINNED_FUNCTION}{function}\""),
        };
        // The array of a variadic function is passed as it is: `VARIADIC` keeps it from being read as one element.
        let placeholders: Vec<String> = (1..=args.len())
            .map(|n| if variadic && n == args.len() { format!("VARIADIC ${n}") } else { format!("${n}") })
            .collect();
        let sql = format!(
            "SELECT {schema}.{}({})",
            quote_identifier(&fname)?,
            placeholders.join(", ")
        );
        let declared: Vec<TypeId> = arg_types.iter().map(|&oid| TypeId::of(oid)).collect();
        self.prepare_statement(name, &sql, &declared, false)?;
        self.bind_message(name, name, arg_formats, args, &[result_format])?;
        self.run_portal(name, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::Database;
    use crate::types::SessionOptions;

    /// `jsonb_extract_path(jsonb, VARIADIC text[])` (pg_proc oid 3217): the array goes in as one argument.
    #[test]
    fn variadic_array_is_passed_as_one_argument() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        let args = vec![Some(br#"{"a":{"b":1}}"#.to_vec()), Some(b"{a,b}".to_vec())];
        let out = s.function_call(3217, &[FormatCode::Text], &args, FormatCode::Text).unwrap();
        assert_eq!(out.rows, vec![vec![Some(b"1".to_vec())]]);
    }

    /// The requested OID runs, though its name and argument types also fit an overload with a default.
    #[test]
    fn a_user_function_is_called_by_its_oid() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        s.simple_query(
            "CREATE FUNCTION f(a int) RETURNS text LANGUAGE sql AS $$ SELECT 'one ' || a $$;
             CREATE FUNCTION f(a int, b int DEFAULT 0) RETURNS text LANGUAGE sql AS $$ SELECT 'two ' || a $$;
             CREATE FUNCTION g(VARIADIC v int[]) RETURNS int LANGUAGE sql STRICT AS $$ SELECT cardinality(v) $$",
        )
        .unwrap();
        let oid = |s: &mut Session, signature: &str| {
            let out = s.simple_query(&format!("SELECT '{signature}'::regprocedure::oid")).unwrap();
            match &out[0].result {
                crate::types::StatementResult::Rows { rows, .. } => match rows[0][0] {
                    pgarbor_types::Datum::Oid(oid) => oid,
                    ref other => panic!("not an OID: {other:?}"),
                },
                other => panic!("no rows: {other:?}"),
            }
        };
        let f = oid(&mut s, "f(int)");
        let out = s.function_call(f, &[FormatCode::Text], &[Some(b"7".to_vec())], FormatCode::Text).unwrap();
        assert_eq!(out.rows, vec![vec![Some(b"one 7".to_vec())]]);
        let g = oid(&mut s, "g(int[])");
        let out = s.function_call(g, &[FormatCode::Text], &[Some(b"{1,2,3}".to_vec())], FormatCode::Text).unwrap();
        assert_eq!(out.rows, vec![vec![Some(b"3".to_vec())]]);
        let out = s.function_call(g, &[FormatCode::Text], &[None], FormatCode::Text).unwrap();
        assert_eq!(out.rows, vec![vec![None]]);
    }

    /// A call leaves the client's own statements and portals alone, even under the internal prefix.
    #[test]
    fn call_keeps_a_client_statement_with_the_internal_prefix() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        let client = format!("{NAME_PREFIX}0");
        s.parse(&client, "select 1", &[]).unwrap();
        let args = vec![Some(br#"{"a":{"b":1}}"#.to_vec()), Some(b"{a,b}".to_vec())];
        s.function_call(3217, &[FormatCode::Text], &args, FormatCode::Text).unwrap();
        assert!(s.describe_statement(&client).is_ok());
    }
}
