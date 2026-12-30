use pgarbor_common::{PgError, Result};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::physical::typical_width;
use pgarbor_types::TypeId;

use crate::explain::drops_junk;
use crate::plan::{
    AggSplit, JoinType, ModifyTableNode, NodeKind, PlanNode, ProjectNode, TableRef,
};
use crate::pushdown::is_volatile;
use crate::relstats::RelEstimate;

use super::{
    drops_junk_of_project_set, kept_targets, mark, name_slots, pass, pick, read_slots, relabel,
    renumber, reorder_split_srfs, retarget, under_filter_is_subquery_scan, whole, Cut, Cutter,
    Marks, Mode, Slots, ROW_IDENTITY_WIDTH,
};

impl Cutter<'_, '_> {
    /// Everything the node returns is read.
    pub(super) fn root(&mut self, node: &mut PlanNode) -> Result<()> {
        name_slots(node)?;
        let all: Vec<usize> = (0..node.width()).collect();
        self.cut(node, &all, Mode::Exact).map(|_| ())
    }

    fn typical(&self, ty: TypeId) -> f64 {
        typical_width(self.st.ctx.env, ty) as f64
    }

    /// Bytes of the columns of a table (PG `set_rel_width`).
    fn table_widths(&mut self, table: &TableRef) -> Result<Vec<f64>> {
        if let Some(known) = self.columns.get(&table.oid) {
            return Ok(known.clone());
        }
        let rel = RelEstimate::of(self.st, table.oid)?;
        let widths: Vec<f64> = (1i16..)
            .zip(&table.col_types)
            .map(|(attnum, ty)| match &rel {
                _ if ty.oid == 0 => 0.0,
                Some(rel) => rel.width(Some(&[attnum])),
                None => self.typical(*ty),
            })
            .collect();
        self.columns.insert(table.oid, widths.clone());
        Ok(widths)
    }

    /// Bytes of the value of `e`, evaluated over an input with the slots `vars`.
    fn width_of(&self, e: &BoundExpr, vars: &[BoundExpr], widths: &[f64]) -> f64 {
        let slot = match &e.kind {
            ExprKind::InputRef(i) => Some(*i as usize),
            _ => vars.iter().position(|v| v == e),
        };
        slot.and_then(|i| widths.get(i).copied()).unwrap_or_else(|| self.typical(e.ty))
    }

    /// Cut `node` down to the slots `need`, which may leave others, too: `mode` says what those cost.
    pub(super) fn cut(&mut self, node: &mut PlanNode, need: &[usize], mode: Mode) -> Result<Cut> {
        pgarbor_common::stack::check()?;
        for child in node.children_mut() {
            name_slots(child)?;
        }
        let marks = read_slots(node)?;
        let (cut, mode) = match &mut node.kind {
            NodeKind::Gather(n) => {
                let mut read = Slots::of(need);
                read.add_all(marks.own.0);
                read.add_all(marks.input.0);
                let cut = self.cut(&mut n.input, &read.0, Mode::Small)?;
                renumber(&mut node.kind, &cut)?;
                (pass(node, cut), if mode == Mode::Exact { mode } else { Mode::Projects })
            }
            NodeKind::SeqScan(_) | NodeKind::IndexScan(_) | NodeKind::BitmapHeapScan(_) => {
                self.cut_table_scan(node, need, &marks, mode)?
            }
            NodeKind::Result(n) if n.exprs.len() == node.vars.len() => {
                let kept = kept_targets(&n.exprs, need);
                let widths = kept.iter().map(|&i| self.typical(n.exprs[i].ty)).collect();
                n.exprs = pick(&n.exprs, &kept);
                (retarget(node, &kept, widths), mode)
            }
            NodeKind::ValuesScan(_) => (self.cut_values_scan(node, need, &marks)?, mode),
            NodeKind::Result(_)
            | NodeKind::VirtualScan(_)
            | NodeKind::ForeignScan(_)
            | NodeKind::FunctionScan(_)
            | NodeKind::CteScan(_)
            | NodeKind::WorkTableScan(_)
            | NodeKind::TransitionScan(_) => (Cut::same(node.out.iter().map(|c| self.typical(c.ty)).collect()), mode),
            NodeKind::BitmapIndexScan(_) | NodeKind::BitmapAnd(_) | NodeKind::BitmapOr(_) => (self.keep(node), mode),
            NodeKind::Filter(n) => {
                let mut read = Slots::of(need);
                read.add_all(marks.input.0);
                let below = if mode == Mode::Exact { Mode::Small } else { mode };
                let cut = self.cut(&mut n.input, &read.0, below)?;
                renumber(&mut node.kind, &cut)?;
                (pass(node, cut), mode)
            }
            NodeKind::Project(_) | NodeKind::ProjectSet(_) => (self.cut_project(node, need, mode)?, mode),
            NodeKind::NestedLoop(_) | NodeKind::HashJoin(_) | NodeKind::MergeJoin(_) => {
                let cut = self.cut_join(node, need, &marks.input)?;
                (cut, if mode == Mode::Loose { Mode::Small } else { mode })
            }
            // The final step of a partitionwise aggregation reads all the states of its parts, not columns of rows.
            NodeKind::Aggregate(n) if n.split == AggSplit::Final => {
                let all: Vec<usize> = (0..n.input.width()).collect();
                self.cut(&mut n.input, &all, Mode::Exact)?;
                (self.keep(node), mode)
            }
            NodeKind::Aggregate(n) => {
                let cut = self.cut(&mut n.input, &marks.input.0, Mode::Loose)?;
                let vars = n.input.vars.clone();
                let mut widths: Vec<f64> = n.group_keys.iter().map(|k| self.width_of(k, &vars, &cut.widths)).collect();
                widths.extend(n.aggs.iter().map(|a| self.typical(a.result_type)));
                widths.resize(node.vars.len(), 8.0);
                renumber(&mut node.kind, &cut)?;
                (Cut::same(widths), mode)
            }
            NodeKind::WindowAgg(n) => {
                let inputs = n.input.width();
                // The columns of the window first (PG `make_window_input_target`).
                let (mut read, rest): (Vec<usize>, Vec<usize>) = need.iter().filter(|&&s| s < inputs).partition(|s| marks.input.0.contains(s));
                read.extend(rest);
                let mut read = Slots(read);
                read.add_all(marks.input.0);
                let mut cut = self.cut(&mut n.input, &read.0, Mode::Small)?;
                let left = cut.widths.len();
                cut.widths.extend(n.funcs.iter().map(|f| self.typical(f.result_type)));
                cut.map.extend((0..n.funcs.len()).map(|i| Some(left + i)));
                if cut.map.len() != node.vars.len() {
                    return Err(PgError::internal("the output of a window aggregation does not match its input"));
                }
                renumber(&mut node.kind, &cut)?;
                relabel(node, &cut);
                // Its input columns are part of its output, for the windows above it too.
                (cut, if mode == Mode::Exact { mode } else { Mode::Projects })
            }
            NodeKind::Sort(_) | NodeKind::Materialize(_) | NodeKind::Memoize(_) | NodeKind::Limit(_) | NodeKind::Distinct(_) | NodeKind::BindCtes(_) => {
                self.cut_pass_through(node, need, &marks, mode)?
            }
            NodeKind::Append(n) => {
                // The keys it merges by come from the children, too, behind the columns that are wanted.
                let mut read = need.to_vec();
                read.extend(marks.own.0.iter().filter(|s| !need.contains(s)));
                let mut widths = vec![0f64; read.len()];
                for child in &mut n.children {
                    let cut = self.cut(child, &read, Mode::Exact)?;
                    widths.iter_mut().zip(&cut.widths).for_each(|(w, c)| *w = w.max(*c));
                }
                (retarget(node, &read, widths), mode)
            }
            NodeKind::SetOp(n) => {
                for child in [&mut n.left, &mut n.right] {
                    self.root(child)?;
                }
                (self.keep(node), mode)
            }
            // The slots of a locked table have to stay together, and those of a written row in their places.
            NodeKind::LockRows(_) | NodeKind::ModifyTable(_) => {
                for child in node.children_mut() {
                    self.root(child)?;
                }
                if let NodeKind::ModifyTable(m) = &mut node.kind {
                    self.update_dummy_input_width(m);
                }
                (self.keep(node), mode)
            }
        };
        self.finish(node, cut, need, mode)
    }

    fn cut_table_scan(&mut self, node: &mut PlanNode, need: &[usize], marks: &Marks, mode: Mode) -> Result<(Cut, Mode)> {
        let table = match &node.kind {
            NodeKind::SeqScan(n) => &n.table,
            NodeKind::IndexScan(n) => &n.table,
            NodeKind::BitmapHeapScan(n) => &n.table,
            _ => return Err(PgError::internal("not a table scan")),
        };
        let ncols = table.ncols as usize;
        let physical = need.iter().all(|&s| s < ncols) && table.col_types.iter().all(|t| t.oid != 0);
        let table = table.clone();
        if let NodeKind::IndexScan(crate::plan::IndexScan { index_only: Some(only), .. }) = &mut node.kind
            && !only.all_returnable
        {
            only.listed = Some((0..ncols).map(|slot| need.contains(&slot)).collect());
        }
        let needed = match &mut node.kind {
            NodeKind::SeqScan(n) => &mut n.needed,
            NodeKind::IndexScan(n) => &mut n.needed,
            NodeKind::BitmapHeapScan(n) => &mut n.needed,
            _ => return Err(PgError::internal("not a table scan")),
        };
        for (slot, flag) in needed.iter_mut().enumerate() {
            *flag = need.contains(&slot) || marks.own.0.contains(&slot);
        }
        let mut widths = self.table_widths(&table)?;
        widths.extend(node.out.iter().skip(widths.len()).map(|c| self.typical(c.ty)));
        widths.truncate(node.width());
        Ok((Cut::same(widths), if mode == Mode::Loose && !physical { Mode::Small } else { mode }))
    }

    fn cut_values_scan(&self, node: &mut PlanNode, need: &[usize], marks: &Marks) -> Result<Cut> {
        let NodeKind::ValuesScan(n) = &mut node.kind else {
            return Err(PgError::internal("not a values scan"));
        };
        // PG `create_valuesscan_plan`: drop unused non-volatile, non-SRF columns while
        // keeping any column referenced by the filter or carrying side effects / SRFs.
        let mut kept = Slots::of(need);
        kept.add_all(marks.own.0.iter().copied());
        if !n.all_const {
            for row in &n.rows {
                for (i, cell) in row.iter().enumerate() {
                    if cell.contains_srf() || is_volatile(cell) {
                        kept.add(i);
                    }
                }
            }
        }
        let mut kept = kept.0;
        kept.sort_unstable();
        kept.retain(|&i| i < node.vars.len());
        if kept.len() < node.vars.len() {
            for row in &mut n.rows {
                *row = pick(row, &kept);
            }
        }
        let widths = kept.iter().map(|&i| node.out.get(i).map_or(8.0, |c| self.typical(c.ty))).collect();
        Ok(retarget(node, &kept, widths))
    }

    fn cut_project(&mut self, node: &mut PlanNode, need: &[usize], mode: Mode) -> Result<Cut> {
        let shows_junk = drops_junk(node) || drops_junk_of_project_set(node);
        let exprs = match &node.kind {
            NodeKind::Project(n) => &n.exprs,
            NodeKind::ProjectSet(n) => &n.exprs,
            _ => return Err(PgError::internal("not a projection")),
        };
        let boundary = match &node.kind {
            NodeKind::Project(n) => n.scan.as_ref().map(|scan| (scan.level, scan.rt_index)),
            _ => None,
        };
        let apart = matches!(&node.kind, NodeKind::Project(n) if n.scan.as_ref().is_some_and(|scan| !scan.merged));
        let keep_input = matches!(&node.kind, NodeKind::Project(n) if n.keep_input);
        let mut kept = if keep_input {
            let input_w = match &node.kind {
                NodeKind::Project(n) => n.input.width(),
                _ => 0,
            };
            let mut all: Vec<usize> = (0..exprs.len().min(node.vars.len()))
                .filter(|&i| need.contains(&i) || i < input_w)
                .collect();
            all.sort_unstable();
            kept_targets(exprs, &all)
        } else {
            match boundary.filter(|_| mode == Mode::Small) {
                Some(entry) => kept_targets(exprs, &self.in_named_order(entry, &node.vars, need)),
                None => kept_targets(exprs, need),
            }
        };
        if matches!(node.kind, NodeKind::ProjectSet(_)) && mode == Mode::Projects && !shows_junk {
            reorder_split_srfs(exprs, &mut kept);
        }
        let exprs = pick(exprs, &kept);
        let (input, slot) = match &mut node.kind {
            NodeKind::Project(n) => (&mut n.input, &mut n.exprs),
            NodeKind::ProjectSet(n) => (&mut n.input, &mut n.exprs),
            _ => return Err(PgError::internal("not a projection")),
        };
        *slot = exprs;
        let whole = mode == Mode::Loose;
        let mut read = Slots::default();
        for e in slot.iter() {
            mark(e, &[(&input.vars, 0)], &mut read);
        }
        // The node below has the columns for sorting among its targets, as in PostgreSQL. A sub-select planned on its
        // own returns all its columns; those nobody reads are NULL already.
        if shows_junk || (apart && self.st.ctx.options.for_explain) {
            read = Slots((0..input.width()).collect());
        }
        let cut = self.cut(input, &read.0, Mode::Projects)?;
        let vars = input.vars.clone();
        renumber(&mut node.kind, &cut)?;
        let exprs = match &node.kind {
            NodeKind::Project(n) => &n.exprs,
            NodeKind::ProjectSet(n) => &n.exprs,
            _ => return Err(PgError::internal("not a projection")),
        };
        let widths = exprs.iter().map(|e| self.width_of(e, &vars, &cut.widths)).collect();
        if let NodeKind::Project(n) = &mut node.kind
            && let Some(scan) = &mut n.scan
        {
            scan.whole = whole;
        }
        Ok(retarget(node, &kept, widths))
    }

    fn cut_pass_through(&mut self, node: &mut PlanNode, need: &[usize], marks: &Marks, mode: Mode) -> Result<(Cut, Mode)> {
        let mut read = Slots::of(need);
        read.add_all(marks.input.0.iter().copied());
        let below = match &mut node.kind {
            NodeKind::Distinct(n) => {
                read.add_all(n.key_slots.iter().map(|&s| s as usize));
                Mode::Loose
            }
            NodeKind::Limit(_) if mode != Mode::Exact => mode,
            // A Materialize over a SubqueryScan (even with a Filter above the scan) preserves
            // the scan's full row shape so `trivial_subqueryscan` can elide unfiltered
            // boundaries and PG's Materialize keeps the Subquery Scan's targetlist (`subselect:1565`).
            NodeKind::Materialize(m) if under_filter_is_subquery_scan(&m.input) => Mode::Loose,
            _ => Mode::Small,
        };
        let input = match &mut node.kind {
            NodeKind::Sort(n) => &mut n.input,
            NodeKind::Materialize(n) => &mut n.input,
            NodeKind::Memoize(n) => &mut n.input,
            NodeKind::BindCtes(n) => &mut n.input,
            NodeKind::Limit(n) => &mut n.input,
            NodeKind::Distinct(n) => &mut n.input,
            _ => return Err(PgError::internal("not a node that passes rows on")),
        };
        let cut = self.cut(input, &read.0, below)?;
        if let NodeKind::Distinct(n) = &mut node.kind {
            for slot in &mut n.key_slots {
                *slot = cut.slot(*slot as usize)? as u32;
            }
        }
        renumber(&mut node.kind, &cut)?;
        // These do not project, whatever the parent would like.
        Ok((pass(node, cut), if mode == Mode::Exact { mode } else { Mode::Projects }))
    }

    fn update_dummy_input_width(&self, m: &mut ModifyTableNode) {
        if m.op == crate::plan::ModifyOp::Update
            && let Some(upd) = &m.update
            && m.returning.is_empty()
            && m.input.width() > 0
        {
            // Unwrap hidden `Project` nodes placed above a dummy `Result` (`inherit:698`).
            let mut is_dummy = false;
            {
                let mut cur = &m.input;
                while let NodeKind::Project(p) = &cur.kind && p.shown.is_none() {
                    cur = &p.input;
                }
                if let NodeKind::Result(r) = &cur.kind
                    && r.one_time_filter.as_ref().is_some_and(BoundExpr::is_false_const)
                {
                    is_dummy = true;
                }
            }
            if is_dummy {
                // PG computes a dummy UPDATE input's width from its assigned expressions
                // plus ctid (`inherit:698`: `Output: 2, ctid` => width 10).
                let assign_width: f64 = upd
                    .assignments
                    .iter()
                    .map(|(_, value)| self.typical(value.ty))
                    .sum();
                let width = whole(assign_width + ROW_IDENTITY_WIDTH);
                let mut cur = &mut m.input;
                loop {
                    cur.est.width = width;
                    match &mut cur.kind {
                        NodeKind::Project(p) if p.shown.is_none() => cur = &mut p.input,
                        _ => break,
                    }
                }
            }
        }
    }

    /// The node returns what it always did.
    fn keep(&self, node: &PlanNode) -> Cut {
        Cut::same(node.out.iter().map(|c| self.typical(c.ty)).collect())
    }

    /// The output of a join is that of its inputs side by side; a semijoin or antijoin returns one side only.
    fn cut_join(&mut self, node: &mut PlanNode, need: &[usize], read: &Slots) -> Result<Cut> {
        let split = node.children().first().map_or(0, |c| c.width());
        let join_type = match &node.kind {
            NodeKind::NestedLoop(n) => n.join_type,
            NodeKind::HashJoin(n) => n.join_type,
            NodeKind::MergeJoin(n) => n.join_type,
            _ => return Err(PgError::internal("a join without a join kind")),
        };
        let keeps_outer = matches!(join_type, JoinType::Semi | JoinType::Anti);
        let keeps_inner = matches!(join_type, JoinType::RightSemi | JoinType::RightAnti);
        let mut all = if keeps_inner {
            Slots::of(&need.iter().map(|&s| s + split).collect::<Vec<_>>())
        } else {
            Slots::of(need)
        };
        all.add_all(read.0.iter().copied());
        let outer_need: Vec<usize> = all.0.iter().copied().filter(|&s| s < split).collect();
        let inner_need: Vec<usize> = all.0.iter().filter(|&&s| s >= split).map(|&s| s - split).collect();
        let inner_mode = if matches!(node.kind, NodeKind::HashJoin(_)) { Mode::Small } else { Mode::Loose };
        let (outer_cut, inner_cut) = {
            let mut children = node.children_mut().into_iter();
            let (Some(outer), Some(inner)) = (children.next(), children.next()) else {
                return Err(PgError::internal("a join without two inputs"));
            };
            let outer_cut = self.cut(outer, &outer_need, Mode::Loose)?;
            (outer_cut, self.cut(inner, &inner_need, inner_mode)?)
        };
        let left = outer_cut.widths.len();
        let both = Cut {
            map: outer_cut.map.iter().copied().chain(inner_cut.map.iter().map(|s| s.map(|s| s + left))).collect(),
            widths: outer_cut.widths.iter().copied().chain(inner_cut.widths.iter().copied()).collect(),
        };
        renumber(&mut node.kind, &both)?;
        let out = if keeps_outer {
            outer_cut
        } else if keeps_inner {
            inner_cut
        } else {
            both
        };
        if out.map.len() != node.vars.len() {
            return Err(PgError::internal("the output of a join does not match its inputs"));
        }
        relabel(node, &out);
        Ok(out)
    }

    /// The order PostgreSQL has the columns of a scan or join in: that in which the query names them, and that of the two
    /// inputs.
    pub(super) fn in_shown_order(&self, node: &PlanNode, need: &[usize], slots: Vec<usize>) -> (Vec<usize>, Vec<usize>) {
        let mut both: Vec<(usize, usize)> = need.iter().copied().zip(slots).collect();
        match &node.kind {
            NodeKind::HashJoin(h) if h.join_type == JoinType::Inner => {}
            NodeKind::NestedLoop(_) | NodeKind::HashJoin(_) | NodeKind::MergeJoin(_) => {
                // PG appends PlaceHolderVars (`RangeKind::Computed`) after plain Vars in join
                // targetlists (`subselect:2427, 2540, 2610, 2681`), while keeping `need` order
                // among plain Vars (`subselect:2276, 2478`, `join:11392`).
                let is_phv = |slot: usize| {
                    matches!(
                        node.vars.get(slot).map(|e| &e.kind),
                        Some(ExprKind::Column(c)) if c.levels_up == 0 && self.st.computed.contains_key(&(node.level, c.rt_index))
                    )
                };
                both.sort_by_key(|b| is_phv(b.1));
            }
            NodeKind::SeqScan(_)
            | NodeKind::IndexScan(_)
            | NodeKind::BitmapHeapScan(_)
            | NodeKind::WorkTableScan(_)
            | NodeKind::CteScan(_)
            | NodeKind::ValuesScan(_)
            | NodeKind::FunctionScan(_) => {
                let place = |slot: usize| {
                    let ExprKind::Column(c) = &node.vars.get(slot)?.kind else { return None };
                    self.st.named_columns.get(&(node.level, c.rt_index))?.iter().position(|a| *a == c.attnum)
                };
                both.sort_by_key(|b| place(b.1).unwrap_or(usize::MAX));
            }
            _ => {}
        }
        both.into_iter().unzip()
    }

    /// The slots `need` of the scan of a sub-select, in the order in which the query names its columns.
    fn in_named_order(&self, entry: (u32, u32), vars: &[BoundExpr], need: &[usize]) -> Vec<usize> {
        let place = |slot: usize| {
            let ExprKind::Column(c) = &vars.get(slot)?.kind else { return None };
            self.st.named_columns.get(&entry)?.iter().position(|a| *a == c.attnum)
        };
        let mut need = need.to_vec();
        need.sort_by_key(|&s| place(s).unwrap_or(usize::MAX));
        need
    }

    /// Put a projection to the slots `need` on `node` if `mode` asks for one, and note how wide the rows are.
    fn finish(&mut self, node: &mut PlanNode, cut: Cut, need: &[usize], mode: Mode) -> Result<Cut> {
        let slots = need.iter().map(|&s| cut.slot(s)).collect::<Result<Vec<usize>>>()?;
        let bytes = |slots: &mut dyn Iterator<Item = f64>| whole(slots.sum());
        // A sort and its like return all they read.
        let passes = matches!(
            node.kind,
            NodeKind::Sort(_)
                | NodeKind::Materialize(_)
                | NodeKind::Memoize(_)
                | NodeKind::Limit(_)
                | NodeKind::Distinct(_)
                | NodeKind::Gather(_)
        );
        node.est.width = if passes { bytes(&mut cut.widths.iter().copied()) } else { bytes(&mut slots.iter().map(|&s| cut.widths[s])) };
        let reordered_hj = mode == Mode::Small
            && slots.len() == node.width()
            && matches!(&node.kind, NodeKind::HashJoin(h) if h.join_type == JoinType::Right)
            && slots.iter().enumerate().any(|(i, &s)| i != s);
        let project = match mode {
            Mode::Projects | Mode::Loose => false,
            Mode::Small => slots.len() < node.width() || reordered_hj,
            Mode::Exact => slots.len() != node.width() || slots.iter().enumerate().any(|(i, &s)| i != s),
        };
        if !project {
            return Ok(cut);
        }
        let (need, slots) = if mode == Mode::Small && !reordered_hj {
            self.in_shown_order(node, need, slots)
        } else {
            (need.to_vec(), slots)
        };
        let exprs = pick(&node.vars, &slots);
        let out = pick(&node.out, &slots);
        let (est, level) = (node.est, node.vars_level());
        let placeholder = PlanNode::new(NodeKind::BitmapOr(Vec::new()), Vec::new());
        let input = std::mem::replace(node, placeholder);
        // A volatile target is read by its place: another one that is written the same way has another value.
        let read = exprs.iter().zip(&slots).map(|(e, &slot)| match is_volatile(e) {
            true => BoundExpr { kind: ExprKind::InputRef(slot as u32), ty: e.ty, collation: e.collation },
            false => e.clone(),
        });
        *node = PlanNode::new(NodeKind::Project(Box::new(ProjectNode::new(input, read.collect()))), out);
        node.vars = exprs;
        node.est = est;
        node.est.width = bytes(&mut slots.iter().map(|&s| cut.widths[s]));
        node.level = level;
        let mut map = vec![None; cut.map.len()];
        for (new, &old) in need.iter().enumerate() {
            if let Some(slot) = map.get_mut(old) {
                *slot = Some(new);
            }
        }
        Ok(Cut { map, widths: pick(&cut.widths, &slots) })
    }
}
