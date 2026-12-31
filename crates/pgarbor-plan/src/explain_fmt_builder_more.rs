//! Node building, runtime property assembly, and node description for EXPLAIN output.
use super::builder::{space_props, Builder, Hidden};
use super::fmt_render::{buffer_entries, buffer_lines, expand_sampling_prop, with_removed_by_filter};
use super::walk::{
    appends_below, hidden_input, hidden_node, is_disabled, join_name, parallel_aware,
    passes_inherited, scans_below, table_extra,
};
use super::{int_prop, vstr, NodeActual, TNode, Val};
use crate::explain::{node_label, ATTACH_CTES_PROP, HASH_OUTPUT, HAS_GROUPING_PROP};
use crate::plan::{
    AggSplit, AggStrategy, DistinctStrategy, Estimate, ModifyOp, NodeKind, PlanNode, Prop,
    PropValue, ScanDirection, SetOpCmd, ShownProject,
};
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_sql::ir::ExplainFormat;

impl<'a> Builder<'a> {
    pub(super) fn build_node(&mut self, node: &PlanNode, rel: &'static str, heading: Option<String>) -> Result<TNode> {
        let above = self.hidden.take();
        let own = self.next_actual();
        let mut forwarded = if passes_inherited(&node.kind) {
            std::mem::take(&mut self.inherited)
        } else {
            Vec::new()
        };
        let (init_blocks, sub_blocks) = self.owned_blocks(node)?;
        if let Some(input) = hidden_input(&node.kind) {
            // Project / Filter are not shown: their child is rendered in their place and their
            // sub-plan blocks move onto the child.
            let filters = matches!(node.kind, NodeKind::Filter(_));
            self.hidden = match above {
                Some(hidden) => Some(Hidden { filters: hidden.filters || filters, ..hidden }),
                None => own.map(|result| Hidden { result, filters }),
            };
            self.inherited = forwarded;
            let mut inner = self.build_node(input, rel, heading)?;
            // The visible node represents the output of the folded operation.
            // Keep the projection width and post-filter cardinality.
            inner.cost = Some(node.est);
            let mut children = init_blocks;
            if matches!(node.kind, NodeKind::Project(_)) && inner.node_type == "Aggregate" && !sub_blocks.is_empty() {
                // PG `ExecInitAgg` initializes `targetlist` before `qual`/`aggref` args, so
                // sub-plans from the hidden `Project` above `Aggregate` print before `Aggregate`'s own.
                let at = inner.children.iter().position(|c| c.rel == "SubPlan").unwrap_or(inner.children.len());
                inner.children.splice(at..at, sub_blocks);
                children.append(&mut inner.children);
            } else {
                children.append(&mut inner.children);
                children.extend(sub_blocks);
            }
            inner.children = children;
            return Ok(inner);
        }
        let (node_type, extra) = self.describe(node)?;
        let label = match &node.kind {
            _ if !self.want_labels => String::new(),
            NodeKind::CteScan(s) => self.cte_label("CTE Scan", s.cte_id, &s.alias)?,
            NodeKind::WorkTableScan(s) => self.cte_label("WorkTable Scan", s.cte_id, &s.alias)?,
            _ => node_label(node, self.opts.verbose)?,
        };
        let aware = self.aware.contains(&std::ptr::from_ref(node));
        let label = if aware && !label.is_empty() { format!("Parallel {label}") } else { label };
        if let NodeKind::Gather(g) = &node.kind
            && !g.single_copy {
                parallel_aware(&g.input, &mut self.aware);
                if !g.append_aware {
                    let mut appends = Vec::new();
                    appends_below(&g.input, &mut appends);
                    self.aware.retain(|found| !appends.contains(found));
                }
                let mut scans = Vec::new();
                g.input.driving_scans(&mut scans);
                for scan in g.serial.iter().filter_map(|&at| scans.get(at)) {
                    self.aware.retain(|found| !std::ptr::eq(*found, *scan));
                }
            }
        let actual = match (own, above) {
            (Some(own), Some(hidden)) => Some(hidden.over(own)),
            (own, _) => own,
        };
        let is_append = matches!(node.kind, NodeKind::Append(_) | NodeKind::BitmapAnd(_) | NodeKind::BitmapOr(_));
        let is_binary = matches!(
            node.kind,
            NodeKind::NestedLoop(_) | NodeKind::HashJoin(_) | NodeKind::MergeJoin(_) | NodeKind::SetOp(_)
        );
        let is_hash = matches!(node.kind, NodeKind::HashJoin(_));
        let is_subquery = matches!(&node.kind, NodeKind::Project(p) if matches!(p.shown, Some(ShownProject::Subquery { .. })));
        let mut children = init_blocks;
        for (i, kid) in node.children().into_iter().enumerate() {
            if i == 0 {
                self.inherited = if !forwarded.is_empty() {
                    std::mem::take(&mut forwarded)
                } else {
                    self.input_subplans(node)
                };
            }
            if is_hash && i == 1 {
                // PG shows the inner side of a hash join under a `Hash` node.
                let inner = self.build_node(kid, "Outer", None)?;
                // The hash table is complete when all rows are in it.
                let cost = inner.cost.map(|c| Estimate { startup_cost: c.total_cost, ..c });
                // The join knows the table; the node ran as long as its input, once for each build.
                let table = actual.as_ref().and_then(|a| a.scan.hash_table);
                let filled = inner.actual.as_ref().map(|input| match table {
                    Some(t) if t.builds > 0 => NodeActual {
                        rows: t.rows as f64 / t.builds as f64,
                        loops: t.builds,
                        startup_ms: input.total_ms,
                        total_ms: input.total_ms,
                        ..NodeActual::default()
                    },
                    _ => NodeActual::default(),
                });
                let text = self.opts.format == ExplainFormat::Text;
                let hash_parallel = aware && matches!(&node.kind, NodeKind::HashJoin(h) if h.parallel);
                let mut hash_children = vec![inner];
                for id in self.hash_subplans(node) {
                    if let Some(block) = self.subplan_block(id as usize)? {
                        hash_children.push(block);
                    }
                }
                children.push(TNode {
                    label: if hash_parallel { "Parallel Hash" } else { "Hash" }.to_string(),
                    node_type: "Hash".to_string(),
                    extra: Vec::new(),
                    rel: "Inner",
                    heading: None,
                    cost,
                    actual: filled,
                    aware: hash_parallel,
                    disabled: false,
                    members: Vec::new(),
                    // It returns the rows of its input as they are, named as the values that this one computed.
                    props: node.props.iter().filter(|p| p.key == HASH_OUTPUT).map(|p| Prop { key: "Output".into(), ..p.clone() }).chain(table.map(|t| t.props(text)).unwrap_or_default()).collect(),
                    worker_sorts: Vec::new(),
                    children: hash_children,
                });
            } else {
                let child_rel: &'static str = if is_append {
                    "Member"
                } else if is_subquery {
                    "Subquery"
                } else if is_binary && i > 0 {
                    "Inner"
                } else {
                    "Outer"
                };
                children.push(self.build_node(kid, child_rel, None)?);
            }
        }
        let split = actual.as_ref().and_then(|a| a.scan.merge_tuples).map_or(0, |m| m.split);
        if let Some(input) = children.first_mut().and_then(|c| c.actual.as_mut()) {
            input.rows += split as f64;
        }
        children.extend(sub_blocks);
        let mut members = Vec::new();
        if let NodeKind::ModifyTable(m) = &node.kind {
            let verb = label.split(' ').next().unwrap_or_default();
            // PG leaves the result relations of subplans pruned when the plan starts out too.
            let (mut scanned, mut removed) = (Vec::new(), false);
            scans_below(&m.input, &mut scanned, &mut removed);
            let shown = m
                .target
                .members
                .iter()
                .filter(|mem| {
                    !removed
                        || scanned.iter().any(|(lvl, rt, oid, alias)| match rt {
                            Some(rt) => (*lvl, *rt) == (m.input.level, mem.rt),
                            // `setrefs::finalize` clears `node.vars`, so `rt` is `None` during
                            // post-finalization rendering; match MERGE target partitions by
                            // `(oid, alias)` so a source scan of the same partition OID (`pt1`)
                            // does not retain a pruned target (`partition_prune:4802`).
                            None if matches!(m.op, ModifyOp::Merge) => {
                                *oid == mem.table.oid && alias == &mem.table.alias
                            }
                            None => *oid == mem.table.oid,
                        })
                })
                .map(|mem| &mem.table);
            for table in shown {
                members.push(format!("{verb} on {}", crate::explain::rel_display(table, self.opts.verbose)?));
            }
        }
        let props = self.runtime_props(node, actual.as_ref());
        let worker_sorts = actual.as_ref().map(|a| a.scan.worker_sorts.clone()).unwrap_or_default();
        Ok(TNode {
            label,
            node_type,
            extra,
            rel,
            heading,
            cost: Some(node.est),
            actual: actual.map(NodeActual::per_loop),
            aware,
            disabled: is_disabled(&node.kind, &self.session.planner),
            members,
            props,
            worker_sorts,
            children,
        })
    }

    /// The properties of a node with what is known of its run.
    fn runtime_props(&self, node: &PlanNode, actual: Option<&NodeActual>) -> Vec<Prop> {
        let text = self.opts.format == ExplainFormat::Text;
        let mut props = with_removed_by_filter(&node.props, actual, text);
        props.retain(|p| p.key != HASH_OUTPUT && p.key != HAS_GROUPING_PROP && p.key != ATTACH_CTES_PROP);
        props.retain(|p| self.opts.costs || p.key != "Foreign File Size");
        if !text && (matches!(&node.kind, NodeKind::SeqScan(s) if s.sample.is_some()) || matches!(&node.kind, NodeKind::VirtualScan(s) if s.sample.is_some())) {
            let mut expanded = Vec::with_capacity(props.len() + 2);
            for p in props {
                if p.key == "Sampling"
                    && let PropValue::Text(s) = &p.value
                    && let Some(items) = expand_sampling_prop(s)
                {
                    expanded.extend(items);
                } else {
                    expanded.push(p);
                }
            }
            props = expanded;
        }
        if let NodeKind::Append(a) = &node.kind
            && a.removed > 0 {
                props.push(int_prop("Subplans Removed", a.removed as u64));
            }
        if let Some(launched) = actual.and_then(|a| a.scan.workers_launched) {
            let at = props.iter().position(|p| p.key == "Workers Planned").map_or(props.len(), |i| i + 1);
            props.insert(at, int_prop("Workers Launched", launched));
        }
        let shown = |p: &Prop| !text || (self.opts.verbose && matches!(p.value, PropValue::Bool(true)));
        props.retain(|p| p.key != crate::explain::INNER_UNIQUE || shown(p));
        let int = int_prop;
        let hashed = match &node.kind {
            NodeKind::Aggregate(a) => a.strategy == AggStrategy::Hashed,
            NodeKind::Distinct(d) => matches!(d.strategy, DistinctStrategy::Hashed),
            _ => false,
        };
        // PG `show_hashagg_info`, between the filter and the rows it removed.
        let mut hash = Vec::new();
        if hashed && !text && self.opts.costs {
            hash.push(int("Planned Partitions", 0));
        }
        let batches = actual.and_then(|a| a.scan.hash_batches).unwrap_or(1);
        let disk_kb = actual.and_then(|a| a.scan.hash_disk_kilobytes).unwrap_or(0);
        match actual.and_then(|a| a.scan.hash_kilobytes) {
            Some(n) if text => {
                let mut line = format!("{batches}  Memory Usage: {n}kB");
                if batches > 1 {
                    line.push_str(&format!("  Disk Usage: {disk_kb}kB"));
                }
                hash.push(Prop { key: "Batches".to_string(), value: PropValue::Text(line) });
            }
            Some(n) => {
                hash.extend([int("HashAgg Batches", batches), int("Peak Memory Usage", n), int("Disk Usage", disk_kb)]);
            }
            None => {}
        }
        let at = props.iter().position(|p| p.key == "Filter").map_or(props.len(), |i| i + 1);
        props.splice(at..at, hash);
        props.extend(actual.iter().flat_map(|a| space_props(&a.scan, text)));
        // Without ANALYZE a node has used nothing: the text shows no line, the other formats zeros.
        if self.opts.buffers {
            let used = actual.map(|a| a.buffers).unwrap_or_default();
            if !text {
                props.extend(buffer_entries(used, self.session.io_timing).into_iter().map(|(key, value)| {
                    let Val::Num(n) = value else { return Prop { key, value: PropValue::Text(String::new()) } };
                    Prop { key, value: PropValue::Number(n) }
                }));
            } else {
                let lines = buffer_lines(used, self.session.io_timing);
                props.extend(lines.map(|(key, v)| Prop { key: key.to_string(), value: PropValue::Text(v) }));
            }
        }
        props
    }

    /// PG `ExplainTargetRel` of a scan of a WITH query: its name, and the alias where that differs.
    fn cte_label(&self, scan: &str, id: u32, alias: &str) -> Result<String> {
        let name = self.cte_name(id)?;
        let mut label = format!("{scan} on {}", pgarbor_types::text::format::quote_identifier(&name)?);
        if !alias.is_empty() && alias != name {
            label = format!("{label} {}", pgarbor_types::text::format::quote_identifier(alias)?);
        }
        Ok(label)
    }

    fn cte_name(&self, id: u32) -> Result<String> {
        self.plan
            .ctes
            .iter()
            .find(|c| c.id == id)
            .map(|c| c.name.clone())
            .ok_or_else(|| PgError::new(SqlState::INTERNAL_ERROR, format!("EXPLAIN: CTE {} is not defined", id)))
    }

    /// JSON `Node Type` and the extra keys of a shown node.
    fn describe(&self, node: &PlanNode) -> Result<(String, Vec<(&'static str, Val)>)> {
        let verbose = self.opts.verbose;
        let (name, extra): (&str, Vec<(&'static str, Val)>) = match &node.kind {
            NodeKind::Gather(g) => (if g.merge.is_empty() { "Gather" } else { "Gather Merge" }, Vec::new()),
            NodeKind::Result(_) => ("Result", Vec::new()),
            NodeKind::SeqScan(s) if s.sample.is_some() => ("Sample Scan", table_extra(&s.table, verbose)),
            NodeKind::SeqScan(s) => (crate::explain::seq_scan_name(s), table_extra(&s.table, verbose)),
            NodeKind::IndexScan(s) => {
                let dir = match s.direction {
                    ScanDirection::Forward => "Forward",
                    ScanDirection::Backward => "Backward",
                };
                let mut x = vec![("Scan Direction", vstr(dir)), ("Index Name", vstr(&s.index.name))];
                x.extend(table_extra(&s.table, verbose));
                (if s.index_only.is_some() { "Index Only Scan" } else { "Index Scan" }, x)
            }
            NodeKind::BitmapHeapScan(s) => ("Bitmap Heap Scan", table_extra(&s.table, verbose)),
            NodeKind::BitmapIndexScan(s) => ("Bitmap Index Scan", vec![("Index Name", vstr(&s.index.name))]),
            NodeKind::BitmapOr(_) => ("BitmapOr", Vec::new()),
            NodeKind::BitmapAnd(_) => ("BitmapAnd", Vec::new()),
            NodeKind::ForeignScan(s) => ("Foreign Scan", table_extra(&s.table, verbose)),
            NodeKind::VirtualScan(s) => (if s.sample.is_some() { "Sample Scan" } else { "Seq Scan" }, table_extra(&s.table, verbose)),
            NodeKind::ValuesScan(v) => ("Values Scan", vec![("Alias", vstr(&v.alias))]),
            NodeKind::FunctionScan(s) => {
                if let Some(name) = crate::explain::table_function_name(s) {
                    ("Table Function Scan", vec![("Table Function Name", vstr(name)), ("Alias", vstr(&s.alias))])
                } else {
                let mut x = Vec::new();
                if let Some(name) = s.function_name() {
                    x.push(("Function Name", vstr(name)));
                    if verbose {
                        x.push(("Schema", vstr(crate::explain::schema_shown(&s.schema))));
                    }
                }
                x.push(("Alias", vstr(&s.alias)));
                ("Function Scan", x)
                }
            }
            NodeKind::CteScan(s) => ("CTE Scan", vec![("CTE Name", vstr(&self.cte_name(s.cte_id)?))]),
            NodeKind::WorkTableScan(s) => ("WorkTable Scan", vec![("CTE Name", vstr(&self.cte_name(s.cte_id)?))]),
            NodeKind::TransitionScan(s) => ("Named Tuplestore Scan", vec![("Tuplestore Name", vstr(&s.name))]),
            NodeKind::ProjectSet(_) => ("ProjectSet", Vec::new()),
            NodeKind::NestedLoop(n) => ("Nested Loop", vec![("Join Type", vstr(join_name(n.join_type)))]),
            NodeKind::HashJoin(n) => ("Hash Join", vec![("Join Type", vstr(join_name(n.join_type)))]),
            NodeKind::MergeJoin(n) => ("Merge Join", vec![("Join Type", vstr(join_name(n.join_type)))]),
            NodeKind::Aggregate(a) => {
                let partial_mode = match a.split {
                    AggSplit::Simple => "Simple",
                    AggSplit::Partial => "Partial",
                    AggSplit::Final => "Finalize",
                };
                let strategy = match &a.strategy {
                    AggStrategy::Plain => "Plain",
                    AggStrategy::Hashed if a.rollups.iter().any(|r| !r.hashed) => "Mixed",
                    AggStrategy::Hashed => "Hashed",
                    AggStrategy::Sorted => "Sorted",
                };
                ("Aggregate", vec![("Strategy", vstr(strategy)), ("Partial Mode", vstr(partial_mode))])
            }
            NodeKind::WindowAgg(_) => ("WindowAgg", Vec::new()),
            NodeKind::Sort(s) if s.presorted > 0 => ("Incremental Sort", Vec::new()),
            NodeKind::Sort(_) => ("Sort", Vec::new()),
            NodeKind::Limit(_) => ("Limit", Vec::new()),
            NodeKind::Distinct(d) => match &d.strategy {
                DistinctStrategy::Hashed => {
                    ("Aggregate", vec![("Strategy", vstr("Hashed")), ("Partial Mode", vstr("Simple"))])
                }
                DistinctStrategy::Sorted => ("Unique", Vec::new()),
            },
            NodeKind::SetOp(s) => {
                let command = match &s.cmd {
                    SetOpCmd::Intersect => "Intersect",
                    SetOpCmd::IntersectAll => "Intersect All",
                    SetOpCmd::Except => "Except",
                    SetOpCmd::ExceptAll => "Except All",
                };
                ("SetOp", vec![("Strategy", vstr(if s.sorted { "Sorted" } else { "Hashed" })), ("Command", vstr(command))])
            }
            NodeKind::Append(a) if !a.merge.is_empty() => ("Merge Append", Vec::new()),
            NodeKind::Append(_) => ("Append", Vec::new()),
            NodeKind::Materialize(_) => ("Materialize", Vec::new()),
            NodeKind::Memoize(_) => ("Memoize", Vec::new()),
            NodeKind::LockRows(_) => ("LockRows", Vec::new()),
            NodeKind::ModifyTable(m) => {
                let operation = match &m.op {
                    ModifyOp::Insert => "Insert",
                    ModifyOp::Update => "Update",
                    ModifyOp::Delete => "Delete",
                    ModifyOp::Merge => "Merge",
                };
                let mut x = vec![("Operation", vstr(operation))];
                x.extend(table_extra(&m.target.table, verbose));
                ("ModifyTable", x)
            }
            NodeKind::Project(p) => match &p.shown {
                Some(ShownProject::Subquery { alias }) => ("Subquery Scan", vec![("Alias", vstr(alias))]),
                Some(ShownProject::Result) => ("Result", Vec::new()),
                None => return Err(hidden_node()),
            },
            NodeKind::Filter(f) if f.gate => ("Result", Vec::new()),
            NodeKind::Filter(_) | NodeKind::BindCtes(_) => return Err(hidden_node()),
        };
        Ok((name.to_string(), extra))
    }
}
