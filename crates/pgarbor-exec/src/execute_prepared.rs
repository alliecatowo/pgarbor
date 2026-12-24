//! SQL `EXECUTE` and `EXPLAIN EXECUTE` run by procedural code: the prepared statement of the session is
//! analysed again under the current settings, its arguments are evaluated, and what it holds takes the place
//! of the `EXECUTE` (PG `ExecuteQuery`, `ExplainExecuteQuery`).

use std::rc::Rc;

use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_plan::context::PlannedSizes;
use pgarbor_sql::ir::{BoundExecute, BoundExplain, BoundStatement};
use pgarbor_types::{Datum, TypeId};

use crate::context::ExecContext;
use crate::spi::SpiResult;

/// The statement to run in place of an `EXECUTE`, and the parameters it runs with.
pub(crate) struct Prepared {
    pub statement: BoundStatement,
    pub types: Vec<TypeId>,
    pub values: Vec<Datum>,
    /// Set for `EXPLAIN` of a generic plan, which shows `$n` instead of the values.
    pub generic: Option<Rc<PlannedSizes>>,
}

impl Prepared {
    pub(crate) fn plan(&self, cx: &ExecContext) -> Result<Option<pgarbor_plan::Plan>> {
        crate::spi::plan_custom(cx, &self.statement, &self.types, Some(&self.values))
    }

    pub(crate) fn run(self, cx: &mut ExecContext, plan: Option<&pgarbor_plan::Plan>) -> Result<SpiResult> {
        let outer = std::mem::replace(&mut cx.stmt.generic_plan, self.generic);
        let run = crate::spi::execute_bound(cx, &self.statement, plan, &self.types, &self.values);
        cx.stmt.generic_plan = outer;
        // Only rows count: a statement that returns none leaves ROW_COUNT at zero.
        run.map(|r| SpiResult { processed: if r.returns_rows { r.rows.len() as u64 } else { 0 }, ..r })
    }
}

/// What `stmt` runs, when it is an `EXECUTE` or explains one.
pub(crate) fn resolve(cx: &mut ExecContext, stmt: &BoundStatement) -> Result<Option<Prepared>> {
    match stmt {
        BoundStatement::Execute(exe) => prepared(cx, exe).map(Some),
        BoundStatement::Explain(explain) => {
            let BoundStatement::Execute(exe) = explain.statement.as_ref() else { return Ok(None) };
            let mut inner = prepared(cx, exe)?;
            let generic = cx.se.guc.get("plan_cache_mode").is_some_and(|mode| mode == "force_generic_plan");
            inner.generic = generic.then(|| Rc::new(PlannedSizes::default()));
            inner.statement = BoundStatement::Explain(Box::new(BoundExplain {
                options: explain.options.clone(),
                statement: Box::new(inner.statement),
                option_error: explain.option_error.clone(),
            }));
            Ok(Some(inner))
        }
        _ => Ok(None),
    }
}

fn prepared(cx: &mut ExecContext, exe: &BoundExecute) -> Result<Prepared> {
    let missing = || {
        PgError::new(SqlState::INVALID_SQL_STATEMENT_NAME, format!("prepared statement \"{}\" does not exist", exe.name))
    };
    let prepared = cx.se.services.prepared_statement(&exe.name).ok_or_else(missing)?;
    let Some(raw) = prepared.statement else {
        return Ok(Prepared { statement: BoundStatement::Empty, types: Vec::new(), values: Vec::new(), generic: None });
    };
    let analysed = crate::spi::bind(cx, &raw, &prepared.param_types, None)?;
    crate::spi::lock_views(cx, &analysed)?;
    let types = crate::spi::merged_types(&prepared.param_types, &analysed.param_types);
    // A statement prepared by SQL `PREPARE` keeps that whole command as its source.
    let statement = match analysed.statement {
        BoundStatement::Prepare(prepare) => *prepare.statement,
        other => other,
    };
    if let Some(before) = &prepared.columns {
        let now: Vec<TypeId> = statement.result_columns().unwrap_or_default().iter().map(|c| c.ty).collect();
        let same = before.len() == now.len() && before.iter().zip(&now).all(|(a, b)| a.oid == b.oid && a.typmod == b.typmod);
        if !same {
            return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "cached plan must not change result type"));
        }
    }
    for notice in analysed.notices {
        cx.notice(notice);
    }
    let args = {
        let context = crate::spi::bind_context(cx, &cx.se.env, &[], crate::spi::transform_null_equals(cx));
        pgarbor_sql::binder::utility::coerce_execute_args_at(
            &context,
            &pgarbor_sql::SourceMap::new(""),
            &exe.name,
            exe.args.clone(),
            &prepared.param_types,
            &exe.arg_positions,
        )?
    };
    let values = args
        .iter()
        .enumerate()
        .map(|(i, arg)| {
            crate::eval::eval_standalone(cx, arg, &[]).map_err(|mut error| {
                // A domain check runs at execution, where PG has no source position for it.
                if error.position.is_none() && !matches!(arg.kind, pgarbor_sql::ir::ExprKind::CoerceToDomain(_)) {
                    error.position = exe.arg_positions.get(i).copied().flatten();
                }
                error
            })
        })
        .collect::<Result<Vec<Datum>>>()?;
    Ok(Prepared { statement, types, values, generic: None })
}
