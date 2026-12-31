//! Query printer state, WITH/SEARCH/CYCLE handling, and basic SELECT deparsing extracted from `query.rs`.
use super::*;

/// Pretty-printer state for one deparse (PG `deparse_context` + the `StringInfo` buffer).
pub(super) struct Printer<'e> {
    pub(super) env: &'e pgarbor_catalog::CatalogEnv,
    pub(super) opts: DeparseOptions,
    /// Session output settings for the constants the text prints.
    pub(super) io: &'e IoConfig,
    /// `PRETTYFLAG_INDENT`: newlines and indentation (view definitions) instead of single-line output.
    pub(super) pretty: bool,
    /// PG `indentLevel`.
    pub(super) level: i32,
    pub(super) buf: String,
    /// CTE names of every enclosing query level, innermost last (`RangeKind::Cte::levels_up`).
    pub(super) cte_stack: Vec<Vec<String>>,
    pub(super) cur_windows: Vec<String>,
    pub(super) cur_grouping_keys: Vec<String>,
    /// Enclosing refnames of the current query level (the `enclosing` list of `query_def`).
    pub(super) cur_enc: Vec<String>,
    /// The next select list belongs to a routine's `RETURN expr` (PG `Query.isReturn`).
    pub(super) is_return: bool,
    /// Deparsing a routine body: output column names do not matter there (PG `colNamesVisible` false).
    pub(super) routine_body: bool,
    /// The relation aliases printed so far, shared with the printers of the sub-links.
    pub(super) aliases: SharedAliases,
}

impl<'e> Printer<'e> {
    pub(super) fn new(
        env: &'e pgarbor_catalog::CatalogEnv,
        io: &'e IoConfig,
        opts: DeparseOptions,
        pretty: bool,
    ) -> Printer<'e> {
        Printer {
            env,
            io,
            opts,
            pretty,
            level: 0,
            buf: String::new(),
            cte_stack: Vec::new(),
            cur_windows: Vec::new(),
            cur_grouping_keys: Vec::new(),
            cur_enc: Vec::new(),
            is_return: false,
            routine_body: false,
            aliases: SharedAliases::default(),
        }
    }

    pub(super) fn strip_trailing_spaces(&mut self) {
        while self.buf.ends_with(' ') {
            self.buf.pop();
        }
    }

    /// `appendContextKeyword` (ruleutils.c). Single-line mode appends `s` verbatim.
    pub(super) fn keyword(&mut self, s: &str, before: i32, after: i32, plus: i32) {
        if !self.pretty {
            self.buf.push_str(s);
            return;
        }
        self.level += before;
        break_line(&mut self.buf, self.level, plus);
        self.buf.push_str(s);
        self.level += after;
        if self.level < 0 {
            self.level = 0;
        }
    }

    /// Expression text through the expression deparser (SQL-43) with this level's namer.
    pub(super) fn expr(&self, scope: &dyn ColumnNamer, e: &BoundExpr) -> Result<String> {
        self.with_ctx(scope, |ctx| deparse_expr(ctx, e))
    }

    /// Run `f` with an expression-deparse context at this printer's level.
    pub(super) fn with_ctx(&self, scope: &dyn ColumnNamer, f: impl FnOnce(&DeparseCtx) -> Result<String>) -> Result<String> {
        let frame = InlineFrame {
            aliases: self.aliases.clone(),
            pretty: self.pretty,
            level: self.level,
            enclosing: self.cur_enc.clone(),
            cte_stack: self.cte_stack.clone(),
            windows: self.cur_windows.clone(),
            grouping_keys: self.cur_grouping_keys.clone(),
        };
        INLINE_FRAMES.with(|f| f.borrow_mut().push(frame));
        let _pop = InlinePop;
        let ctx = DeparseCtx {
            env: self.env,
            catalog: self.env,
            namer: scope,
            opts: self.opts,
            io: self.io,
        };
        f(&ctx)
    }

    pub(super) fn quote_ident(&self, s: &str) -> Result<String> {
        pgarbor_types::text::format::quote_identifier_with(s, self.io.quote_all_identifiers)
    }

    pub(super) fn push_alias(&mut self, refname: &str) -> Result<()> {
        self.buf.push(' ');
        let q = self.quote_ident(refname)?;
        self.buf.push_str(&q);
        Ok(())
    }

    /// `(name type, ..)`.
    pub(super) fn push_coldefs(&mut self, columns: &[RangeColumn]) -> Result<()> {
        let mut parts = Vec::with_capacity(columns.len());
        for c in columns {
            let ty = names::format_type(self.env, c.ty.oid, c.ty.typmod)?;
            parts.push(format!("{} {ty}", self.quote_ident(&c.name)?));
        }
        self.buf.push('(');
        self.buf.push_str(&parts.join(", "));
        self.buf.push(')');
        Ok(())
    }

    pub(super) fn push_col_list(&mut self, names: &[String]) -> Result<()> {
        self.buf.push('(');
        for (i, n) in names.iter().enumerate() {
            if i > 0 {
                self.buf.push_str(", ");
            }
            let q = self.quote_ident(n)?;
            self.buf.push_str(&q);
        }
        self.buf.push(')');
        Ok(())
    }

    /// `get_rule_sortgroupclause` for an expression used as a sort, group or partition key: columns print
    /// bare or qualified, function-like calls are parenthesized.
    pub(super) fn sort_ref_expr(&self, scope: &ScopeNamer<'_>, e: &BoundExpr) -> Result<String> {
        if let ExprKind::Column(c) = &e.kind
            && let Some(text) = scope.column(c) {
                return Ok(text);
            }
        self.with_ctx(scope, |ctx| {
            let mut out = String::new();
            sort_key(ctx, e, &mut out)?;
            Ok(out)
        })
    }

    /// Key expression of the target-list entry `idx` (sort / group / distinct-on reference).
    pub(super) fn target_ref_text(
        &self,
        sel: &BoundSelect,
        scope: &ScopeNamer<'_>,
        idx: usize,
    ) -> Result<String> {
        let tle = sel
            .target_list
            .get(idx)
            .ok_or_else(|| PgError::internal("query key refers to a missing target-list entry"))?;
        self.sort_ref_expr(scope, &tle.expr)
    }

    /// An ORDER BY or DISTINCT ON key. A bare name there means an output column first, so a column whose name
    /// a different output column has is qualified (PG `get_variable` with `varInOrderBy`).
    pub(super) fn order_ref_text(
        &self,
        sel: &BoundSelect,
        scope: &ScopeNamer<'_>,
        idx: usize,
        result_names: Option<&[String]>,
    ) -> Result<String> {
        if let Some(ExprKind::Column(c)) = sel.target_list.get(idx).map(|t| &t.expr.kind) {
            let name = scope.column_name(c);
            let taken = sel.target_list.iter().filter(|t| !t.junk).enumerate().any(|(i, t)| {
                let output = result_names.and_then(|n| n.get(i)).unwrap_or(&t.name);
                name.as_ref() == Some(output) && t.expr.kind != ExprKind::Column(*c)
            });
            if let (true, Some(text)) = (taken, scope.outer_column(c)) {
                return Ok(text);
            }
        }
        self.target_ref_text(sel, scope, idx)
    }

    /// `get_query_def`: the text of one query block, starting at the current indent level. Restores the
    /// indent level on return (PG keeps it in a per-call context).
    pub(super) fn query_def(
        &mut self,
        q: &BoundQuery,
        outer: Option<&dyn ColumnNamer>,
        enclosing: &[String],
        nested: bool,
        result_names: Option<&[String]>,
        col_names_visible: bool,
    ) -> Result<()> {
        let saved_level = self.level;
        let rt: &[RangeEntry] = match &q.body {
            QueryBody::Select(s) => s.range_table.as_slice(),
            _ => &[],
        };
        let transparent = matches!(q.body, QueryBody::SetOp(_));
        let rt_size = match &q.body {
            QueryBody::Select(s) => s.range_table.len(),
            QueryBody::Values(_) => 1,
            QueryBody::SetOp(_) => 2,
        };
        let cols: Vec<Vec<String>> = match &q.body {
            QueryBody::Select(sel) => level_column_names(self.env, &sel.from, rt),
            _ => rt.iter().map(|e| entry_cols(self.env, e)).collect(),
        };
        let mut joins = match &q.body {
            QueryBody::Select(sel) => join_names(&sel.from, rt, &cols),
            _ => Vec::new(),
        };
        let names = make_names_with_joins(rt, |e| entry_alias(self.env, e), enclosing, &mut joins);
        let merged = match &q.body {
            QueryBody::Select(sel) => merged_columns(&sel.from, rt, &cols),
            _ => Vec::new(),
        };
        let scope = ScopeNamer {
            outer,
            names,
            cols,
            qualify: nested || rt_size != 1,
            quote_all: self.io.quote_all_identifiers,
            transparent,
            has_range_table: rt_size > 0,
            merge_action_rt: 0,
            merged,
            joins,
            inside: RefCell::default(),
        };
        let mut child_enc: Vec<String> = enclosing.to_vec();
        child_enc.extend(scope.names.iter().cloned());
        child_enc.extend(scope.joins.iter().map(|j| j.refname.clone()));
        self.cte_stack
            .push(q.ctes.iter().map(|c| c.name.clone()).collect());
        let saved_enc = std::mem::replace(&mut self.cur_enc, child_enc.clone());
        let result = self.query_body(q, &scope, &child_enc, result_names, col_names_visible);
        self.cur_enc = saved_enc;
        self.cte_stack.pop();
        self.level = saved_level;
        result
    }

    /// PG `generate_relation_name`: the name under which the text reads relation `oid`. A WITH query of this or an
    /// enclosing level that is called the same would be read instead, so the schema is written then.
    pub(super) fn relation_name(&self, oid: Oid, now: &str) -> Result<String> {
        if !self.opts.qualify_non_visible {
            return self.quote_ident(now);
        }
        if self.cte_stack.iter().flatten().any(|cte| cte == now) {
            let snapshot = self.env.snapshot();
            if let Some(ns) = snapshot.class_identity(oid).and_then(|(ns, ..)| snapshot.namespace(ns)) {
                return Ok(format!("{}.{}", self.quote_ident(&ns.name)?, self.quote_ident(now)?));
            }
        }
        self.env.qualified_class_name_with(oid, self.io.quote_all_identifiers)
    }

    fn query_body(
        &mut self,
        q: &BoundQuery,
        scope: &ScopeNamer<'_>,
        enc: &[String],
        result_names: Option<&[String]>,
        col_names_visible: bool,
    ) -> Result<()> {
        // A WITH query sees the columns of the queries around this one, not those of this one.
        self.with_items(&q.ctes, scope.outer, enc)?;
        match &q.body {
            QueryBody::Select(sel) => {
                self.basic_select(sel, scope, enc, result_names, col_names_visible)?;
                self.tail_clauses(q, Some(sel), scope, result_names)
            }
            QueryBody::Values(v) => {
                if self.pretty {
                    self.level += PRETTYINDENT_STD;
                    self.buf.push(' ');
                }
                // PG `get_simple_values_rte`: VALUES stands alone only while its columns keep their names.
                let natural = natural_output_names(q);
                match result_names.filter(|names| names.iter().zip(&natural).any(|(a, b)| a != b)) {
                    Some(names) => self.renamed_values(v, scope, &natural, names)?,
                    None => self.values_rows(v, scope)?,
                }
                self.tail_clauses(q, None, scope, None)
            }
            QueryBody::SetOp(s) => {
                self.setop_body(s, scope, enc, result_names, col_names_visible)?;
                self.tail_clauses(q, None, scope, None)
            }
        }
    }

    /// The select over a VALUES list whose columns were given other names.
    fn renamed_values(&mut self, v: &BoundValues, scope: &ScopeNamer<'_>, natural: &[String], names: &[String]) -> Result<()> {
        self.buf.push_str("SELECT");
        for (i, own) in natural.iter().enumerate() {
            let mut target = own.clone();
            if let Some(name) = names.get(i).filter(|name| *name != own) {
                target.push_str(" AS ");
                target.push_str(&self.quote_ident(name)?);
            }
            self.buf.push_str(if i == 0 { " " } else { ", " });
            if self.pretty && i > 0 && self.overflows(&target) {
                self.keyword("", -PRETTYINDENT_STD, PRETTYINDENT_STD, PRETTYINDENT_VAR);
            }
            self.buf.push_str(&target);
        }
        self.keyword(" FROM ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 2);
        self.buf.push('(');
        self.values_rows(v, scope)?;
        self.buf.push_str(") \"*VALUES*\"");
        Ok(())
    }

    /// `get_with_clause`.
    pub(super) fn with_items(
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

    /// `get_basic_select_query`.
    fn basic_select(
        &mut self,
        sel: &BoundSelect,
        scope: &ScopeNamer<'_>,
        enc: &[String],
        result_names: Option<&[String]>,
        col_names_visible: bool,
    ) -> Result<()> {
        let keys = sel.group_by.exprs.iter().filter_map(|&idx| sel.target_list.get(idx));
        let keys = keys.map(|key| self.expr(scope, &key.expr)).collect::<Result<Vec<String>>>()?;
        let saved_keys = std::mem::replace(&mut self.cur_grouping_keys, keys);
        let windows = sel.windows.iter().map(|def| match &def.name {
            Some(n) => self.quote_ident(n),
            None => self.window_spec(def, scope),
        });
        let windows = windows.collect::<Result<Vec<String>>>()?;
        let saved = std::mem::replace(&mut self.cur_windows, windows);
        let printed = self.basic_select_body(sel, scope, enc, result_names, col_names_visible);
        self.cur_windows = saved;
        self.cur_grouping_keys = saved_keys;
        printed
    }

    fn basic_select_body(
        &mut self,
        sel: &BoundSelect,
        scope: &ScopeNamer<'_>,
        enc: &[String],
        result_names: Option<&[String]>,
        col_names_visible: bool,
    ) -> Result<()> {
        if self.pretty {
            self.level += PRETTYINDENT_STD;
            self.buf.push(' ');
        }
        let is_return = std::mem::take(&mut self.is_return);
        self.buf.push_str(if is_return { "RETURN" } else { "SELECT" });
        match &sel.distinct {
            DistinctSpec::None => {}
            DistinctSpec::All => self.buf.push_str(" DISTINCT"),
            DistinctSpec::On(idxs) => {
                self.buf.push_str(" DISTINCT ON (");
                for (i, idx) in idxs.iter().enumerate() {
                    if i > 0 {
                        self.buf.push_str(", ");
                    }
                    let t = self.order_ref_text(sel, scope, *idx, result_names)?;
                    self.buf.push_str(&t);
                }
                self.buf.push(')');
            }
        }
        if let (true, [tle]) = (is_return, sel.target_list.as_slice()) {
            // The value of `RETURN expr` has no name, so it never gets an alias.
            let (text, _) = self.target_text(scope, &tle.expr, col_names_visible)?;
            self.buf.push(' ');
            self.buf.push_str(&text);
            return Ok(());
        }
        self.target_list(sel, scope, result_names, col_names_visible)?;
        self.emit_from_clause(" FROM ", sel, scope, enc)?;
        if let Some(w) = &sel.where_ {
            self.keyword(" WHERE ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 1);
            let t = self.expr(scope, w)?;
            self.buf.push_str(&t);
        }
        self.group_clause(sel, scope)?;
        if let Some(h) = &sel.having {
            self.keyword(" HAVING ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 0);
            let t = self.expr(scope, h)?;
            self.buf.push_str(&t);
        }
        self.window_clause(sel, scope)
    }

    /// Target-list entry text and its unqualified attribute name (PG `get_target_list` helper).
    /// PG `get_variable` with `istoplevel`: a whole row standing alone in a target or VALUES list
    /// prints as `alias.*::rowtype`, so that reading it back does not expand it into columns.
    pub(super) fn toplevel_expr(&mut self, scope: &ScopeNamer<'_>, e: &BoundExpr) -> Result<String> {
        let mut text = self.expr(scope, e)?;
        if matches!(&e.kind, ExprKind::Column(c) if c.attnum == 0) {
            let ty = self.with_ctx(scope, |ctx| type_display_name(ctx, e.ty))?;
            text.push_str("::");
            text.push_str(&ty);
        }
        Ok(text)
    }

    fn target_text(
        &mut self,
        scope: &ScopeNamer<'_>,
        e: &BoundExpr,
        col_names_visible: bool,
    ) -> Result<(String, Option<String>)> {
        if let ExprKind::Column(c) = &e.kind {
            if c.attnum == 0 {
                // A whole row has no column name of its own.
                return Ok((self.toplevel_expr(scope, e)?, None));
            }
            if let Some(text) = scope.column(c) {
                return Ok((text, scope.column_name(c)));
            }
        }
        if let ExprKind::SqlValue(crate::ir::SqlValueOp::LostColumn { rt_index, levels_up, attnum, has: Some(_), .. }) = &e.kind {
            let c = ColumnRef { rt_index: *rt_index, levels_up: *levels_up, attnum: *attnum, pos: 0 };
            if let Some(text) = scope.column(&c) {
                return Ok((text, scope.column_name(&c)));
            }
        }
        if let Some(name) = scope.merged.iter().find(|(value, _)| value == e).map(|(_, name)| name.clone()) {
            return Ok((self.toplevel_expr(scope, e)?, Some(name)));
        }
        let non_var_attname = if col_names_visible {
            None
        } else {
            Some("?column?".to_string())
        };
        let text = self.expr(scope, e)?;
        Ok((text, non_var_attname))
    }

    /// `get_target_list`: the projection, one entry per line in pretty mode.
    pub(super) fn target_list(
        &mut self,
        sel: &BoundSelect,
        scope: &ScopeNamer<'_>,
        result_names: Option<&[String]>,
        col_names_visible: bool,
    ) -> Result<()> {
        let mut sep = " ";
        let mut colno = 0usize;
        let mut last_multiline = false;
        for tle in sel.target_list.iter().filter(|t| !t.junk) {
            colno += 1;
            let (text, attname) = self.target_text(scope, &tle.expr, col_names_visible)?;
            let colname = match result_names.and_then(|n| n.get(colno - 1)) {
                Some(n) => n.clone(),
                None => tle.name.clone(),
            };
            let mut target = text;
            if attname.as_deref() != Some(colname.as_str()) {
                target.push_str(" AS ");
                let q = self.quote_ident(&colname)?;
                target.push_str(&q);
            }
            self.buf.push_str(sep);
            sep = ", ";
            if self.pretty && target.starts_with('\n') {
                self.strip_trailing_spaces();
                self.buf.push_str(&target);
            } else {
                if self.pretty && colno > 1 && (last_multiline || self.overflows(&target)) {
                    self.keyword("", -PRETTYINDENT_STD, PRETTYINDENT_STD, PRETTYINDENT_VAR);
                }
                self.buf.push_str(&target);
            }
            last_multiline = target.contains('\n');
        }
        Ok(())
    }

    /// Appending `item` to the current line would pass the wrap column.
    pub(super) fn overflows(&self, item: &str) -> bool {
        let line_start = self.buf.rfind('\n').map_or(0, |at| at + 1);
        self.buf.len() - line_start + item.len() > self.opts.wrap_column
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
