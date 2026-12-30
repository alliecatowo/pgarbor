//! FROM clause, range-table entry, and JOIN deparsing extracted from `query.rs`.
use super::*;

impl<'e> Printer<'e> {
    /// `get_from_clause`.
    pub(super) fn emit_from_clause(
        &mut self,
        prefix: &str,
        sel: &BoundSelect,
        scope: &ScopeNamer<'_>,
        enc: &[String],
    ) -> Result<()> {
        if sel.from.is_empty() {
            return Ok(());
        }
        self.keyword(prefix, -PRETTYINDENT_STD, PRETTYINDENT_STD, 2);
        for (i, item) in sel.from.iter().enumerate() {
            if i == 0 {
                self.emit_from_item(item, sel, scope, enc)?;
                continue;
            }
            self.buf.push_str(", ");
            let line = std::mem::take(&mut self.buf);
            let printed = self.emit_from_item(item, sel, scope, enc);
            let text = std::mem::replace(&mut self.buf, line);
            printed?;
            if self.pretty && self.overflows(&text) {
                self.keyword("", -PRETTYINDENT_STD, PRETTYINDENT_STD, PRETTYINDENT_VAR);
            }
            self.buf.push_str(&text);
        }
        Ok(())
    }

    /// `get_from_clause_item`.
    pub(super) fn emit_from_item(
        &mut self,
        item: &FromItem,
        sel: &BoundSelect,
        scope: &ScopeNamer<'_>,
        enc: &[String],
    ) -> Result<()> {
        match item {
            FromItem::Range(idx) => self.range_item(*idx, sel, scope, enc),
            FromItem::Join(j) => self.join_item(j, sel, scope, enc),
        }
    }

    /// The view `query` is the expansion of: a view owns every output column of its expansion
    /// (`from::expand_view`), while no range entry of its own definition can show the same view.
    fn expanded_view(&self, query: &BoundQuery) -> Option<&'e pgarbor_catalog::model::Relation> {
        let view = expansion_owner(query)?;
        let env: &'e pgarbor_catalog::CatalogEnv = self.env;
        let relation = env.snapshot().relation(view).filter(|r| r.view.is_some() && r.kind == pgarbor_catalog::model::RelKind::View)?;
        Some(relation)
    }

    fn range_item(
        &mut self,
        idx: u32,
        sel: &BoundSelect,
        scope: &ScopeNamer<'_>,
        enc: &[String],
    ) -> Result<()> {
        let i = (idx as usize)
            .checked_sub(1)
            .ok_or_else(|| PgError::internal("FROM item refers to range table entry 0"))?;
        let entry = sel
            .range_table
            .get(i)
            .ok_or_else(|| PgError::internal("FROM item refers to a missing range table entry"))?;
        let refname = scope
            .names
            .get(i)
            .cloned()
            .ok_or_else(|| PgError::internal("FROM item has no range table name"))?;
        // Function scans, `JSON_TABLE` and `XMLTABLE` among them, are implicitly lateral; PG prints the
        // keyword only when one reads an earlier item.
        let uncorrelated_function = matches!(&entry.kind, RangeKind::Function { funcs, .. }
            if !funcs.iter().any(|f| reads_columns(&f.expr)));
        if entry.lateral && !uncorrelated_function {
            self.buf.push_str("LATERAL ");
        }
        match &entry.kind {
            RangeKind::Relation {
                oid, name, only, sample, ..
            } => {
                if *only {
                    self.buf.push_str("ONLY ");
                }
                let now = current_name(self.env, *oid, name).to_string();
                let rel = self.relation_name(*oid, &now)?;
                self.buf.push_str(&rel);
                // PG `get_rte_alias`: a relation whose columns show other names than it has now needs the
                // column alias list, which keeps those names for the references above it.
                let shown_names = scope.cols.get(i).map(|c| c.as_slice()).unwrap_or(&[]);
                let relation = self.env.snapshot().relation(*oid);
                // The list follows the relation's columns as they are now (PG `set_relation_column_names`): a
                // column shows the name the query has for it, one added since its own, made distinct from
                // those before it.
                let renamed: Option<Vec<String>> = relation.and_then(|r| {
                    let mut list: Vec<String> = Vec::new();
                    let mut differs = false;
                    for (j, column) in r.columns.iter().enumerate().filter(|(_, c)| !c.dropped) {
                        let wanted = shown_names.get(j).cloned().unwrap_or_else(|| column.name.to_string());
                        let mut shown = wanted.clone();
                        let mut n = 0u32;
                        while list.contains(&shown) {
                            n += 1;
                            shown = format!("{wanted}_{n}");
                        }
                        differs |= column.name != *shown;
                        list.push(shown);
                    }
                    differs.then_some(list)
                });
                let plain = current_name(self.env, *oid, name);
                if entry.written_alias {
                    let mut aliases = self.aliases.borrow_mut();
                    aliases.written.push(refname.clone());
                    // A written alias that had to give way to another name: `shown\u{1}written`.
                    if refname != entry.alias {
                        aliases.suffixed.push(format!("{refname}\u{1}{}", entry.alias));
                    }
                } else if refname != plain {
                    self.aliases.borrow_mut().generated.push(refname.clone());
                }
                if entry.written_alias || refname != plain || renamed.is_some() {
                    self.push_alias(&refname)?;
                }
                if let Some(cols) = &renamed {
                    self.push_col_list(cols)?;
                }
                if let Some(s) = sample {
                    let percent = self.expr(scope, &s.percent)?;
                    self.buf.push_str(&format!(" TABLESAMPLE {} ({percent})", s.method.name()));
                    if let Some(seed) = &s.repeatable {
                        let seed = self.expr(scope, seed)?;
                        self.buf.push_str(&format!(" REPEATABLE ({seed})"));
                    }
                }
            }
            RangeKind::Subquery { query } if self.expanded_view(query).is_some() => {
                // A view reference was expanded at bind time; the definition names the view.
                let view = self.expanded_view(query).ok_or_else(|| PgError::internal("view vanished"))?;
                let name = view.name.clone();
                let rel = self.relation_name(view.oid, &name)?;
                self.buf.push_str(&rel);
                if entry.written_alias || refname != name {
                    self.push_alias(&refname)?;
                }
            }
            RangeKind::Subquery { query } => {
                let outer_dyn: &dyn ColumnNamer = scope;
                self.buf.push('(');
                self.query_def(query, Some(outer_dyn), enc, true, None, true)?;
                self.buf.push(')');
                self.push_alias(&refname)?;
                // A column alias list is what renames the sub-query's own columns.
                let shown = scope.cols.get(i).map(|c| c.as_slice()).unwrap_or(&[]);
                let renamed = shown.len() == query.output.len() && shown.iter().zip(&query.output).any(|(c, o)| *c != o.name);
                if renamed {
                    let names = shown.iter().map(|c| quote_identifier(c)).collect::<Result<Vec<_>>>()?;
                    self.buf.push_str(&format!("({})", names.join(", ")));
                }
            }
            RangeKind::Function {
                funcs,
                with_ordinality,
            } => self.range_function_item(entry, i, &refname, funcs, *with_ordinality, scope)?,
            RangeKind::Values { values } => {
                // `*VALUES*` is PG's VALUES range entry, printed closed up; a written one is a sub-query.
                self.buf.push_str(if self.pretty && entry.alias != "*VALUES*" { "( " } else { "(" });
                self.values_rows(values, scope)?;
                self.buf.push(')');
                self.push_alias(&refname)?;
                let shown = scope.cols.get(i).map(|c| c.as_slice()).unwrap_or(&[]);
                let need_list = shown.iter().enumerate().any(|(n, c)| *c != format!("column{}", n + 1));
                if need_list {
                    let names: Vec<String> = shown.to_vec();
                    self.push_col_list(&names)?;
                }
            }
            RangeKind::Cte {
                cte_index,
                levels_up,
                ..
            } => {
                // The binder counts `levels_up` in WITH frames (`find_cte`), not query levels:
                // skip the enclosing levels that have no WITH clause.
                let depth = self
                    .cte_stack
                    .iter()
                    .enumerate()
                    .rev()
                    .filter(|(_, names)| !names.is_empty())
                    .nth(*levels_up as usize)
                    .map(|(i, _)| i)
                    .ok_or_else(|| PgError::internal("CTE reference to a missing query level"))?;
                let cte_name = self.cte_stack[depth]
                    .get(*cte_index as usize)
                    .cloned()
                    .ok_or_else(|| PgError::internal("CTE reference to a missing WITH item"))?;
                let q = quote_identifier(&cte_name)?;
                self.buf.push_str(&q);
                // PG `get_column_alias_list`: a reference that renames columns keeps its list.
                let renamed = entry.columns.iter().any(|c| c.mark == ColumnMark::Aliased);
                if refname != cte_name || renamed {
                    self.push_alias(&refname)?;
                }
                if renamed {
                    let shown = scope.cols.get(i).map(|c| c.as_slice()).unwrap_or(&[]);
                    self.push_col_list(shown)?;
                }
            }
            RangeKind::Computed { .. } => return Err(PgError::internal("a stored query with a planned range entry")),
            RangeKind::Transition { name, .. } => {
                self.buf.push_str(&quote_identifier(name)?);
                if refname != *name {
                    self.push_alias(&refname)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn join_item(
        &mut self,
        j: &JoinItem,
        sel: &BoundSelect,
        scope: &ScopeNamer<'_>,
        enc: &[String],
    ) -> Result<()> {
        let bare = self.opts.pretty_paren;
        let mut leaves = Vec::new();
        collect_range_leaves(&j.left, &mut leaves);
        collect_range_leaves(&j.right, &mut leaves);
        let named = scope.joins.iter().find(|n| j.alias.is_some() && same_entries(&n.leaves, &leaves));
        let outer_inside = scope.inside.replace(leaves);
        let parens = !bare || named.is_some();
        if parens {
            self.buf.push('(');
        }
        self.emit_from_item(&j.left, sel, scope, enc)?;
        let keyword = match (j.kind, j.quals.is_some()) {
            (JoinKind::Inner, true) => " JOIN ",
            (JoinKind::Inner, false) => " CROSS JOIN ",
            (JoinKind::Left, _) => " LEFT JOIN ",
            (JoinKind::Right, _) => " RIGHT JOIN ",
            (JoinKind::Full, _) => " FULL JOIN ",
            (JoinKind::Semi | JoinKind::Anti, _) => return Err(PgError::internal("a stored query with a planned join")),
        };
        self.keyword(
            keyword,
            -PRETTYINDENT_STD,
            PRETTYINDENT_STD,
            PRETTYINDENT_JOIN,
        );
        let right_parens = bare && matches!(j.right, FromItem::Join(_));
        if right_parens {
            self.buf.push('(');
        }
        self.emit_from_item(&j.right, sel, scope, enc)?;
        if right_parens {
            self.buf.push(')');
        }
        if !j.using.is_empty() {
            let names: Vec<String> = j
                .using
                .iter()
                .map(|(name, _)| quote_identifier(&using_name(j, name, &sel.range_table, &scope.cols)))
                .collect::<Result<_>>()?;
            self.buf.push_str(&format!(" USING ({})", names.join(", ")));
            if let Some(alias) = &j.using_alias {
                self.buf.push_str(&format!(" AS {}", quote_identifier(alias)?));
            }
        } else if let Some(q) = &j.quals {
            self.buf.push_str(" ON ");
            let t = self.expr(scope, q)?;
            if bare {
                self.buf.push_str(&t);
            } else {
                self.buf.push('(');
                self.buf.push_str(&t);
                self.buf.push(')');
            }
        } else if j.kind != JoinKind::Inner {
            self.buf.push_str(" ON TRUE");
        }
        if parens {
            self.buf.push(')');
        }
        scope.inside.replace(outer_inside);
        if let Some(named) = named {
            self.buf.push(' ');
            self.buf.push_str(&quote_identifier(&named.refname)?);
            if let Some(columns) = &named.printed {
                let quoted: Vec<String> = columns.iter().map(|c| quote_identifier(c)).collect::<Result<_>>()?;
                self.buf.push_str(&format!("({})", quoted.join(", ")));
            }
        }
        Ok(())
    }

    fn range_function_item(
        &mut self,
        entry: &RangeEntry,
        i: usize,
        refname: &str,
        funcs: &[RangeFunction],
        with_ordinality: bool,
        scope: &ScopeNamer<'_>,
    ) -> Result<()> {
        if funcs.is_empty() {
            return Err(PgError::internal("function FROM item without a function"));
        }
        let coldefs: Vec<bool> = funcs.iter().map(|f| needs_coldefs(self.env, &f.expr)).collect();
        // WITH ORDINALITY only accepts a column definition list inside ROWS FROM.
        let wrap_single = with_ordinality && coldefs.contains(&true);
        if funcs.len() == 1 && !wrap_single {
            let value = &funcs[0].expr;
            let t = self.expr(scope, value)?;
            if looks_like_function(value) {
                self.buf.push_str(&t);
            } else {
                // PG `get_rule_expr_funccall`: anything else in FROM needs function syntax.
                let ty = self.with_ctx(scope, |ctx| type_display_name(ctx, value.ty))?;
                self.buf.push_str(&format!("CAST({t} AS {ty})"));
            }
        } else {
            let all_unnest = funcs.iter().all(
                |f| matches!(&f.expr.kind, ExprKind::FuncCall(fc) if fc.name == "unnest"),
            );
            if all_unnest {
                self.buf.push_str("UNNEST(");
                let mut first = true;
                for f in funcs {
                    if let ExprKind::FuncCall(fc) = &f.expr.kind {
                        for a in &fc.args {
                            if !first {
                                self.buf.push_str(", ");
                            }
                            first = false;
                            let t = self.expr(scope, a)?;
                            self.buf.push_str(&t);
                        }
                    }
                }
                self.buf.push(')');
            } else {
                self.buf.push_str("ROWS FROM(");
                for (n, f) in funcs.iter().enumerate() {
                    if n > 0 {
                        self.buf.push_str(", ");
                    }
                    let t = self.expr(scope, &f.expr)?;
                    self.buf.push_str(&t);
                    if coldefs.get(n) == Some(&true) {
                        self.buf.push_str(" AS ");
                        self.push_coldefs(&f.columns)?;
                    }
                }
                self.buf.push(')');
            }
        }
        if with_ordinality {
            self.buf.push_str(" WITH ORDINALITY");
        }
        if let Some((default_name, declared)) = funcs.first().and_then(|f| table_syntax(&f.expr)) {
            // The names the alias gives: the entry's own columns, not the functions' (an alias list renames them).
            let own = &entry.columns[..entry.columns.len().saturating_sub(usize::from(with_ordinality))];
            let names: Vec<String> = own.iter().filter(|c| !c.dropped && c.mark != ColumnMark::Gone).map(|c| c.name.clone()).collect();
            // A column list can only follow an alias, whatever the alias is called.
            if entry.written_alias || refname != default_name || declared != names {
                self.push_alias(refname)?;
            }
            if declared != names {
                self.push_col_list(&names)?;
            }
            return Ok(());
        }
        self.push_alias(refname)?;
        if funcs.len() == 1 && !wrap_single && coldefs.contains(&true) {
            return self.push_coldefs(&entry.columns);
        }
        // The names are always listed: the function may change how it calls its columns.
        // PG does not list an attribute the composite type gained since.
        let shown = scope.cols.get(i).map(|c| c.as_slice()).unwrap_or(&[]);
        // Nor one that is dropped now, when the text is printed again for the catalog after the drop.
        let dropped_now = |position| composite_attribute(self.env, funcs, position).is_some_and(|(_, _, dropped)| dropped);
        let col_names: Vec<String> = entry
            .columns
            .iter()
            .zip(shown)
            .enumerate()
            .filter(|(position, (c, _))| !c.dropped && !matches!(c.mark, ColumnMark::Newer | ColumnMark::Gone) && !dropped_now(*position))
            .map(|(_, (_, name))| name.clone())
            .collect();
        // PG `set_relation_column_names`: a function RTE always gets its complete
        // column alias list ("to protect against possible instability of the default column
        // names"), so `generate_series(1,3) i(i)` even when the column is named like the alias.
        let need_list = !col_names.is_empty();
        if need_list {
            self.push_col_list(&col_names)?;
        }
        Ok(())
    }

}
