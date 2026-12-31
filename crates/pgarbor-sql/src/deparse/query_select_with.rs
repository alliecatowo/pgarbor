//! WITH, SEARCH, and CYCLE deparsing extracted from `query_select.rs`.
use super::super::*;
use super::Printer;

impl<'e> Printer<'e> {
    /// `get_with_clause`.
    pub(in crate::deparse::query) fn with_items(
        &mut self,
        ctes: &[BoundCte],
        outer: Option<&dyn ColumnNamer>,
        enc: &[String],
    ) -> Result<()> {
        if ctes.is_empty() {
            return Ok(());
        }
        if self.pretty {
            self.level += PRETTYINDENT_STD;
            self.buf.push(' ');
        }
        let recursive = ctes.iter().any(|c| c.recursive);
        let mut sep = if recursive {
            "WITH RECURSIVE "
        } else {
            "WITH "
        };
        for cte in ctes {
            self.buf.push_str(sep);
            let qname = self.quote_ident(&cte.name)?;
            self.buf.push_str(&qname);
            let written = match (&cte.body, &cte.search_cycle) {
                (CteBody::Query(bq), Some(spec)) => Some(without_search_cycle(bq, spec)?),
                _ => None,
            };
            let body = match (&written, &cte.body) {
                (Some(w), _) => Some(&w.query),
                (None, CteBody::Query(bq)) => Some(bq.as_ref()),
                _ => None,
            };
            let needs_list = cte.aliases > 0 || match body {
                Some(bq) => {
                    // The binder renames `bq.output` with the alias list, so compare against the
                    // names the body itself produces.
                    let natural = natural_output_names(bq);
                    let own = &cte.columns[..cte.columns.len().min(natural.len())];
                    !own.is_empty()
                        && (own.len() != natural.len() || own.iter().zip(natural.iter()).any(|(a, b)| a.name != *b))
                }
                None => false,
            };
            if needs_list {
                let added = written.as_ref().map_or(0, |w| w.added);
                let own = if cte.aliases > 0 { cte.aliases } else { cte.columns.len().saturating_sub(added) };
                let names: Vec<String> = cte.columns.iter().take(own).map(|c| c.name.clone()).collect();
                self.push_col_list(&names)?;
            }
            self.buf.push_str(" AS ");
            match cte.materialized {
                Some(true) => self.buf.push_str("MATERIALIZED "),
                Some(false) => self.buf.push_str("NOT MATERIALIZED "),
                None => {}
            }
            self.buf.push('(');
            if self.pretty {
                self.keyword("", 0, 0, 0);
            }
            match (body, &cte.body) {
                (Some(bq), _) => self.query_def(bq, outer, enc, true, None, true)?,
                (None, CteBody::Modify(stmt)) => self.statement(stmt, outer, enc)?,
                (None, CteBody::Query(_)) => {}
            }
            if self.pretty {
                self.keyword("", 0, 0, 0);
            }
            self.buf.push(')');
            if let (Some(w), Some(spec)) = (&written, &cte.search_cycle) {
                self.search_cycle_clauses(spec, w, outer)?;
            }
            sep = ", ";
        }
        if self.pretty {
            self.level -= PRETTYINDENT_STD;
            self.keyword("", 0, 0, 0);
        } else {
            self.buf.push(' ');
        }
        Ok(())
    }

    /// The `SEARCH` and `CYCLE` clauses after a WITH item's body.
    fn search_cycle_clauses(
        &mut self,
        spec: &SearchCycle,
        written: &WrittenCte,
        outer: Option<&dyn ColumnNamer>,
    ) -> Result<()> {
        let quote_all = self.io.quote_all_identifiers;
        let list = |names: &[String]| -> Result<String> {
            Ok(names
                .iter()
                .map(|n| pgarbor_types::text::format::quote_identifier_with(n, quote_all))
                .collect::<Result<Vec<_>>>()?
                .join(", "))
        };
        if let Some(s) = &spec.search {
            let order = if s.breadth { "BREADTH" } else { "DEPTH" };
            let cols = list(&s.columns)?;
            let seq = pgarbor_types::text::format::quote_identifier_with(&s.sequence, quote_all)?;
            self.buf.push_str(&format!(" SEARCH {order} FIRST BY {cols} SET {seq}"));
        }
        if let Some(c) = &spec.cycle {
            let cols = list(&c.columns)?;
            let mark = pgarbor_types::text::format::quote_identifier_with(&c.mark, quote_all)?;
            self.buf.push_str(&format!(" CYCLE {cols} SET {mark}"));
            if let Some((to, default)) = &written.mark_values {
                let booleans = matches!(to.kind, ExprKind::Const(pgarbor_types::Datum::Bool(true)))
                    && matches!(default.kind, ExprKind::Const(pgarbor_types::Datum::Bool(false)));
                if !booleans {
                    let namer = RangeColumns::default();
                    let ctx = DeparseCtx {
                        env: self.env,
                        catalog: self.env,
                        namer: outer.unwrap_or(&namer),
                        opts: self.opts,
                        io: self.io,
                    };
                    let (to, default) = (deparse_expr(&ctx, to)?, deparse_expr(&ctx, default)?);
                    self.buf.push_str(&format!(" TO {to} DEFAULT {default}"));
                }
            }
            self.buf.push_str(&format!(" USING {}", self.quote_ident(&c.path)?));
        }
        Ok(())
    }
}

/// A recursive WITH item as written, recovered from its `SEARCH` / `CYCLE` rewrite.
struct WrittenCte {
    query: BoundQuery,
    /// Columns the clauses added after the item's own.
    added: usize,
    /// The `TO` and `DEFAULT` values of the cycle mark.
    mark_values: Option<(BoundExpr, BoundExpr)>,
}

/// Undoes `binder::cte_search::Clauses::rewrite`: each term is the sub-query of its wrapper, and the
/// recursive one loses the passed-out previous values and the cycle condition.
fn without_search_cycle(bq: &BoundQuery, spec: &SearchCycle) -> Result<WrittenCte> {
    fn shape() -> PgError {
        PgError::internal("unexpected shape of a SEARCH or CYCLE query")
    }
    fn term(wrapper: &BoundQuery) -> Result<BoundQuery> {
        let QueryBody::Select(sel) = &wrapper.body else { return Err(shape()) };
        match sel.range_table.first().map(|r| &r.kind) {
            Some(RangeKind::Subquery { query }) => Ok((**query).clone()),
            // A VALUES term is a range entry of its own kind.
            Some(RangeKind::Values { values }) => {
                let mut term = wrapper.clone();
                term.output.truncate(values.types.len());
                term.body = QueryBody::Values(values.clone());
                Ok(term)
            }
            _ => Err(shape()),
        }
    }
    let mut query = bq.clone();
    let QueryBody::SetOp(set) = &mut query.body else { return Err(shape()) };
    let added = usize::from(spec.search.is_some()) + 2 * usize::from(spec.cycle.is_some());
    let mut mark_values = None;
    if spec.cycle.is_some() {
        // The recursive wrapper ends `..., CASE .. THEN to ELSE default END AS mark, path`, where each of the
        // two is `CASE WHEN .. THEN default ELSE to END`, which gives the values their common type.
        let QueryBody::Select(sel) = &set.right.body else { return Err(shape()) };
        let mark = sel.target_list.len().checked_sub(2).and_then(|i| sel.target_list.get(i));
        let Some(ExprKind::Case(case)) = mark.map(|t| &t.expr.kind) else { return Err(shape()) };
        let (Some(arm), Some(default)) = (case.arms.first(), &case.default) else { return Err(shape()) };
        let (ExprKind::Case(to), ExprKind::Case(default)) = (&arm.result.kind, &default.kind) else { return Err(shape()) };
        let (Some(to), Some(default)) = (&to.default, default.arms.first()) else { return Err(shape()) };
        mark_values = Some(((**to).clone(), default.result.clone()));
    }
    let left = term(&set.left)?;
    let mut right = term(&set.right)?;
    let QueryBody::Select(sel) = &mut right.body else { return Err(shape()) };
    let own = sel.target_list.len().checked_sub(added).ok_or_else(shape)?;
    sel.target_list.truncate(own);
    right.output.truncate(own);
    if spec.cycle.is_some() {
        sel.where_ = match sel.where_.take() {
            Some(mut cond) if matches!(&cond.kind, ExprKind::Bool(b) if b.op == crate::ir::BoolOp::And) => {
                let ExprKind::Bool(and) = &mut cond.kind else { return Err(shape()) };
                and.args.pop();
                if and.args.len() > 1 {
                    Some(cond)
                } else {
                    and.args.pop()
                }
            }
            _ => None,
        };
    }
    *set.left = left;
    *set.right = right;
    query.output.truncate(query.output.len().saturating_sub(added));
    Ok(WrittenCte { query, added, mark_values })
}
