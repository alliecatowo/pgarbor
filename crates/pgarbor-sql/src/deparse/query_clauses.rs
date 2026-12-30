//! VALUES, set-operation, ORDER BY / LIMIT / locking, GROUP BY, and WINDOW deparsing extracted from `query.rs`.
use super::*;

impl<'e> Printer<'e> {
    /// `VALUES (..), (..)` rows (PG `get_values_def`).
    pub(super) fn values_rows(&mut self, v: &BoundValues, scope: &ScopeNamer<'_>) -> Result<()> {
        self.buf.push_str("VALUES ");
        for (i, row) in v.rows.iter().enumerate() {
            if i > 0 {
                self.buf.push_str(", ");
            }
            self.buf.push('(');
            for (j, cell) in row.iter().enumerate() {
                if j > 0 {
                    self.buf.push(',');
                }
                let t = self.toplevel_expr(scope, cell)?;
                self.buf.push_str(&t);
            }
            self.buf.push(')');
        }
        Ok(())
    }

    /// `get_setop_query` for a set-operation node (PG `SetOperationStmt`).
    pub(super) fn setop_body(
        &mut self,
        s: &SetOpBody,
        scope: &ScopeNamer<'_>,
        enc: &[String],
        result_names: Option<&[String]>,
        col_names_visible: bool,
    ) -> Result<()> {
        let need_paren_left =
            plain_setop(&s.left).is_some_and(|l| l.op != s.op || l.all != s.all);
        let mut subindent = 0;
        if need_paren_left {
            self.buf.push('(');
            subindent = PRETTYINDENT_STD;
            self.keyword("", subindent, 0, 0);
        }
        self.setop_node(&s.left, scope, enc, result_names, col_names_visible)?;
        if need_paren_left {
            self.keyword(") ", -subindent, 0, 0);
        } else if self.pretty {
            self.keyword("", 0, 0, 0);
        } else {
            self.buf.push(' ');
        }
        self.buf.push_str(match s.op {
            SetOpKind::Union => "UNION ",
            SetOpKind::Intersect => "INTERSECT ",
            SetOpKind::Except => "EXCEPT ",
        });
        if s.all {
            self.buf.push_str("ALL ");
        }
        let need_paren_right = plain_setop(&s.right).is_some();
        let mut subindent = 0;
        if need_paren_right {
            self.buf.push('(');
            subindent = PRETTYINDENT_STD;
        }
        self.keyword("", subindent, 0, 0);
        self.setop_node(&s.right, scope, enc, result_names, false)?;
        if self.pretty {
            self.level -= subindent;
        }
        if need_paren_right {
            self.keyword(")", 0, 0, 0);
        }
        Ok(())
    }

    /// One operand of a set operation: a nested plain set operation, or a leaf query (PG RangeTblRef).
    fn setop_node(
        &mut self,
        node: &BoundQuery,
        scope: &ScopeNamer<'_>,
        enc: &[String],
        result_names: Option<&[String]>,
        col_names_visible: bool,
    ) -> Result<()> {
        if let Some(inner) = plain_setop(node) {
            return self.setop_body(inner, scope, enc, result_names, col_names_visible);
        }
        let need_paren = !node.ctes.is_empty()
            || !node.order_by.is_empty()
            || node.limit.is_some()
            || node.limit_all
            || node.offset.is_some()
            || !node.locking.is_empty()
            || matches!(node.body, QueryBody::SetOp(_));
        if need_paren {
            self.buf.push('(');
        }
        let outer_dyn: &dyn ColumnNamer = scope;
        self.query_def(
            node,
            Some(outer_dyn),
            enc,
            true,
            result_names,
            col_names_visible,
        )?;
        if need_paren {
            self.buf.push(')');
        }
        Ok(())
    }

    /// ORDER BY, OFFSET, LIMIT / FETCH and locking clauses after the query body.
    pub(super) fn tail_clauses(
        &mut self,
        q: &BoundQuery,
        sel: Option<&BoundSelect>,
        scope: &ScopeNamer<'_>,
        result_names: Option<&[String]>,
    ) -> Result<()> {
        if !q.order_by.is_empty() {
            self.keyword(" ORDER BY ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 1);
            for (i, k) in q.order_by.iter().enumerate() {
                if i > 0 {
                    self.buf.push_str(", ");
                }
                let text = match sel {
                    Some(s) => self.order_ref_text(s, scope, k.target_idx, result_names)?,
                    // A VALUES list sorts by its own column, which has the name `columnN` (PG `*VALUES*` RTE).
                    None if matches!(q.body, QueryBody::Values(_)) => format!("column{}", k.target_idx + 1),
                    None => (k.target_idx + 1).to_string(),
                };
                self.buf.push_str(&text);
                self.buf.push_str(&direction_text(
                    k.descending,
                    k.nulls_first,
                    explicit_sort_op(self.env, k.using_op.as_ref(), k.descending),
                ));
            }
        }
        if let Some(off) = &q.offset {
            self.keyword(" OFFSET ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 0);
            let t = self.expr(scope, off)?;
            self.buf.push_str(&t);
        }
        if let Some(lim) = &q.limit {
            if q.limit_with_ties {
                self.keyword(" FETCH FIRST ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 0);
                let t = self.expr(scope, lim)?;
                self.buf.push('(');
                self.buf.push_str(&t);
                self.buf.push_str(") ROWS WITH TIES");
            } else {
                self.keyword(" LIMIT ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 0);
                if lim.is_null_const() {
                    self.buf.push_str("ALL");
                } else {
                    let t = self.expr(scope, lim)?;
                    self.buf.push_str(&t);
                }
            }
        } else if q.limit_all {
            self.keyword(" LIMIT ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 0);
            self.buf.push_str("ALL");
        }
        if let Some(s) = sel {
            for lc in &q.locking {
                let kw = match lc.strength {
                    LockStrength::Update => " FOR UPDATE",
                    LockStrength::NoKeyUpdate => " FOR NO KEY UPDATE",
                    LockStrength::Share => " FOR SHARE",
                    LockStrength::KeyShare => " FOR KEY SHARE",
                };
                let targets: Vec<u32> = if lc.of.is_empty() {
                    let mut all = Vec::new();
                    for (n, e) in s.range_table.iter().enumerate() {
                        if matches!(e.kind, RangeKind::Relation { .. } | RangeKind::Subquery { .. }) {
                            all.push(n as u32 + 1);
                        }
                    }
                    all
                } else {
                    lc.of.clone()
                };
                for idx in targets {
                    self.keyword(kw, -PRETTYINDENT_STD, PRETTYINDENT_STD, 0);
                    let name =
                        scope
                            .names
                            .get((idx as usize).wrapping_sub(1))
                            .ok_or_else(|| {
                                PgError::internal(
                                    "locking clause refers to a missing range table entry",
                                )
                            })?;
                    self.buf.push_str(" OF ");
                    let qn = quote_identifier(name)?;
                    self.buf.push_str(&qn);
                    match lc.wait {
                        LockWait::Block => {}
                        LockWait::NoWait => self.buf.push_str(" NOWAIT"),
                        LockWait::SkipLocked => self.buf.push_str(" SKIP LOCKED"),
                    }
                }
            }
        }
        Ok(())
    }

    /// `GROUP BY` clause (grouping sets are printed as `GROUPING SETS`).
    pub(super) fn group_clause(&mut self, sel: &BoundSelect, scope: &ScopeNamer<'_>) -> Result<()> {
        let gb = &sel.group_by;
        if gb.exprs.is_empty() && gb.sets.is_none() {
            return Ok(());
        }
        self.keyword(" GROUP BY ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 1);
        if gb.distinct {
            self.buf.push_str("DISTINCT ");
        }
        match &gb.sets {
            None => {
                for (i, idx) in gb.exprs.iter().enumerate() {
                    if i > 0 {
                        self.buf.push_str(", ");
                    }
                    let t = self.target_ref_text(sel, scope, *idx)?;
                    self.buf.push_str(&t);
                }
            }
            Some(_) if gb.written.is_empty() => self.buf.push_str("()"),
            Some(_) => {
                let mut parts = Vec::with_capacity(gb.written.len());
                for item in &gb.written {
                    parts.push(self.grouping_item_text(sel, scope, item)?);
                }
                self.buf.push_str(&parts.join(", "));
            }
        }
        Ok(())
    }

    /// One item of a GROUP BY with grouping sets.
    fn grouping_item_text(&self, sel: &BoundSelect, scope: &ScopeNamer<'_>, item: &GroupingItem) -> Result<String> {
        let units = |units: &[Vec<usize>]| {
            let unit = |unit: &Vec<usize>| {
                let text = self.grouping_set_text(sel, scope, unit)?;
                Ok(if unit.len() == 1 { text } else { format!("({text})") })
            };
            units.iter().map(unit).collect::<Result<Vec<String>>>()
        };
        Ok(match item {
            GroupingItem::Keys(keys) => self.grouping_set_text(sel, scope, keys)?,
            GroupingItem::Rollup(list) => format!("ROLLUP({})", units(list)?.join(", ")),
            GroupingItem::Cube(list) => format!("CUBE({})", units(list)?.join(", ")),
            GroupingItem::Sets(sets) => {
                let mut parts = Vec::with_capacity(sets.len());
                for set in sets {
                    let text = self.grouping_item_text(sel, scope, set)?;
                    parts.push(if matches!(set, GroupingItem::Keys(_)) { format!("({text})") } else { text });
                }
                format!("GROUPING SETS ({})", parts.join(", "))
            }
        })
    }

    /// The keys of one grouping set.
    fn grouping_set_text(&self, sel: &BoundSelect, scope: &ScopeNamer<'_>, set: &[usize]) -> Result<String> {
        let mut keys = Vec::with_capacity(set.len());
        for idx in set {
            let key = sel.group_by.exprs.get(*idx);
            let key = *key.ok_or_else(|| PgError::internal("grouping set refers to a missing key"))?;
            keys.push(self.target_ref_text(sel, scope, key)?);
        }
        Ok(keys.join(", "))
    }

    /// `WINDOW name AS (...)` clause for the named window definitions.
    pub(super) fn window_clause(&mut self, sel: &BoundSelect, scope: &ScopeNamer<'_>) -> Result<()> {
        let mut first = true;
        for w in &sel.windows {
            if let Some(name) = &w.name {
                if first {
                    self.keyword(" WINDOW ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 1);
                    first = false;
                } else {
                    self.buf.push_str(", ");
                }
                let qn = quote_identifier(name)?;
                self.buf.push_str(&qn);
                self.buf.push_str(" AS ");
                let spec = self.window_spec(w, scope)?;
                self.buf.push_str(&spec);
            }
        }
        Ok(())
    }

    /// `get_rule_windowspec`: `(PARTITION BY .. ORDER BY .. frame)`.
    pub(super) fn window_spec(&self, w: &WindowDef, scope: &ScopeNamer<'_>) -> Result<String> {
        let mut out = String::from("(");
        let mut needspace = false;
        if let Some(copied) = &w.copies {
            out.push_str(&quote_identifier(copied)?);
            needspace = true;
        }
        if !w.partition_by.is_empty() && w.copies.is_none() {
            if needspace {
                out.push(' ');
            }
            out.push_str("PARTITION BY ");
            for (i, e) in w.partition_by.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                let t = self.sort_ref_expr(scope, e)?;
                out.push_str(&t);
            }
            needspace = true;
        }
        if !w.order_by.is_empty() && !w.copied_order {
            if needspace {
                out.push(' ');
            }
            out.push_str("ORDER BY ");
            for (i, s) in w.order_by.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                let t = self.sort_ref_expr(scope, &s.expr)?;
                out.push_str(&t);
                out.push_str(&direction_text(
                    s.descending,
                    s.nulls_first,
                    explicit_sort_op(self.env, s.using_op.as_ref(), s.descending),
                ));
            }
            needspace = true;
        }
        if !w.frame_is_default {
            if needspace {
                out.push(' ');
            }
            let frame = self.frame_text(w, scope)?;
            out.push_str(&frame);
        }
        out.push(')');
        Ok(out)
    }

    /// `get_window_frame_options` for an explicit frame, in the form it was written in.
    fn frame_text(&self, w: &WindowDef, scope: &ScopeNamer<'_>) -> Result<String> {
        let mut s = String::new();
        s.push_str(match w.units {
            FrameUnits::Rows => "ROWS ",
            FrameUnits::Range => "RANGE ",
            FrameUnits::Groups => "GROUPS ",
        });
        if w.between {
            s.push_str("BETWEEN ");
        }
        s.push_str(&self.frame_bound(&w.start, scope)?);
        if w.between {
            s.push_str("AND ");
            s.push_str(&self.frame_bound(&w.end, scope)?);
        }
        match w.exclusion {
            FrameExclusion::NoOthers => {}
            FrameExclusion::CurrentRow => s.push_str("EXCLUDE CURRENT ROW "),
            FrameExclusion::Group => s.push_str("EXCLUDE GROUP "),
            FrameExclusion::Ties => s.push_str("EXCLUDE TIES "),
        }
        while s.ends_with(' ') {
            s.pop();
        }
        Ok(s)
    }

    fn frame_bound(&self, b: &FrameBound, scope: &ScopeNamer<'_>) -> Result<String> {
        Ok(match b {
            FrameBound::UnboundedPreceding => "UNBOUNDED PRECEDING ".to_string(),
            FrameBound::CurrentRow => "CURRENT ROW ".to_string(),
            FrameBound::Preceding(e) => format!("{} PRECEDING ", self.expr(scope, e)?),
            FrameBound::Following(e) => format!("{} FOLLOWING ", self.expr(scope, e)?),
            FrameBound::UnboundedFollowing => "UNBOUNDED FOLLOWING ".to_string(),
        })
    }
}
