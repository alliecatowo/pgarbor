use super::*;

/// Give every range entry the plan shows a name of its own: the alias, or if an earlier entry has that, the alias with a
/// number. Entries are named in query-level (`rtable`) order, then by their place within the level.
pub(crate) fn name_ranges(st: &mut PlannerState<'_>, root: &mut PlanNode) {
    let root_level = root.level;
    let (root_entries, primary, union_all_primary, deferred, cte_entries, subplan_entries) = {
        let mut collector = NameCollector {
            st,
            root_level,
            root_entries: BTreeSet::new(),
            primary: Vec::new(),
            union_all_primary: BTreeMap::new(),
            deferred: BTreeMap::new(),
            cte_entries: Vec::new(),
            subplan_entries: Vec::new(),
            pending_subplans: VecDeque::new(),
            pending_ctes: VecDeque::new(),
        };
        collector.walk(root, Bucket::Primary);
        // Save main-query subplans so CTE bodies are drained first in FIFO order (matching PG 18.7
        // `planner.c:568-575`: `CTE x` claims bare `returning_e2` ahead of `SubPlan 2`/`SubPlan 3`
        // in `returning:1023`, while root-level `CTE Scan on test` stays ahead of `WorkTable Scan`).
        let root_subplans = std::mem::take(&mut collector.pending_subplans);
        collector.pending_ctes.extend(0..st.ctes.len() as u32);
        let mut visited_ctes = HashSet::new();
        let mut visited_subplans = HashSet::new();
        loop {
            let mut progressed = false;
            while let Some(cte_id) = collector.pending_ctes.pop_front() {
                let idx = cte_id as usize;
                if !visited_ctes.insert(idx) {
                    continue;
                }
                if let Some(cte) = st.ctes.get(idx) {
                    progressed = true;
                    match &cte.body {
                        CteBodyPlan::Query(n) | CteBodyPlan::Modify(n) => collector.walk(n, Bucket::Cte),
                        CteBodyPlan::Recursive { non_recursive, recursive, .. } => {
                            collector.walk(non_recursive, Bucket::Cte);
                            collector.walk(recursive, Bucket::Cte);
                        }
                    }
                }
            }
            while let Some(sub_id) = collector.pending_subplans.pop_front() {
                let idx = sub_id as usize;
                if !visited_subplans.insert(idx) {
                    continue;
                }
                if let Some(sub) = st.subplans.get(idx) {
                    progressed = true;
                    collector.walk(&sub.plan, Bucket::Cte);
                }
            }
            if !progressed {
                break;
            }
        }
        // Drain main-query subplans in ascending `sub_id` order (matching PG 18.7 `planner.c:572`
        // `glob->subplans` order: `InitPlan 2` (`sub_id = 1`) claims `r_1` ahead of `SubPlan 4`
        // (`sub_id = 3`) `r_2` in `merge:1844`, `InitPlan 1` ahead of `InitPlan 2` in
        // `rowsecurity_sje`, and `SubPlan 2` ahead of `SubPlan 3` in `returning:1023`), while
        // correlated subplans referenced only inside `GROUPING(...)` are never executed and
        // skipped (`groupingsets:2405,2455`).
        let mut reachable_subplans: BTreeSet<u32> = BTreeSet::new();
        let mut work: VecDeque<u32> = VecDeque::new();
        for (i, sub) in st.subplans.iter().enumerate() {
            if sub.n_params == 0 {
                work.push_back(i as u32);
            }
        }
        work.extend(root_subplans);
        loop {
            let mut progressed = false;
            while let Some(sub_id) = work.pop_front() {
                let idx = sub_id as usize;
                if visited_subplans.contains(&idx) || !reachable_subplans.insert(sub_id) {
                    continue;
                }
                if let Some(sub) = st.subplans.get(idx) {
                    let mut nested_subs = Vec::new();
                    let mut nested_ctes = Vec::new();
                    collect_exec_refs(&sub.plan, &mut nested_subs, &mut nested_ctes);
                    work.extend(nested_subs);
                    collector.pending_ctes.extend(nested_ctes);
                }
            }
            let mut ordered: Vec<u32> = std::mem::take(&mut reachable_subplans).into_iter().collect();
            ordered.sort_by_key(|&id| st.subplans.get(id as usize).map_or(id, |s| s.plan_num));
            for sub_id in ordered {
                let idx = sub_id as usize;
                if !visited_subplans.insert(idx) {
                    continue;
                }
                if let Some(sub) = st.subplans.get(idx) {
                    progressed = true;
                    collector.walk(&sub.plan, Bucket::SubPlan);
                }
            }
            while let Some(cte_id) = collector.pending_ctes.pop_front() {
                let idx = cte_id as usize;
                if !visited_ctes.insert(idx) {
                    continue;
                }
                if let Some(cte) = st.ctes.get(idx) {
                    progressed = true;
                    match &cte.body {
                        CteBodyPlan::Query(n) | CteBodyPlan::Modify(n) => collector.walk(n, Bucket::Cte),
                        CteBodyPlan::Recursive { non_recursive, recursive, .. } => {
                            collector.walk(non_recursive, Bucket::Cte);
                            collector.walk(recursive, Bucket::Cte);
                        }
                    }
                    work.extend(collector.pending_subplans.drain(..));
                }
            }
            if !progressed && work.is_empty() {
                break;
            }
        }
        (
            collector.root_entries,
            collector.primary,
            collector.union_all_primary,
            collector.deferred,
            collector.cte_entries,
            collector.subplan_entries,
        )
    };
    // How often a number was put behind each name.
    let mut names: HashMap<String, u32> = HashMap::new();
    let mut given: HashMap<(u32, u32), String> = HashMap::new();
    for (level, entries) in std::iter::once((root_level, root_entries))
        .chain(primary)
        .chain(union_all_primary)
        .chain(deferred)
        .chain(cte_entries)
        .chain(subplan_entries)
    {
        for rt in rtable_explain_order(&st.append_rels, level, &entries) {
            if given.contains_key(&(level, rt)) {
                continue;
            }
            let at = usize::try_from(rt).ok().and_then(|rt| rt.checked_sub(1));
            let Some((name, _)) = at.and_then(|at| st.range_names.get_mut(level as usize)?.get_mut(at)) else { continue };
            if name.is_empty() {
                continue;
            }
            if let Some(count) = names.get(name).copied() {
                let next = next_rtable_counter(&names, name, count, count);
                let modname = unique_rtable_name(name, next);
                names.insert(name.clone(), next);
                *name = modname;
            }
            names.insert(name.clone(), 0);
            given.insert((level, rt), name.clone());
        }
    }
    each_node(st, root, &mut |node| {
        let level = node.level;
        if let NodeKind::ModifyTable(m) = &mut node.kind {
            let members = m.target.members.iter_mut().map(|m| (m.rt, &mut m.table.alias));
            for (rt, alias) in members.chain([(m.target.rt, &mut m.target.table.alias)]) {
                if let Some(name) = given.get(&(level, rt)) {
                    alias.clone_from(name);
                }
            }
            // When an updatable view expands to a `Subquery Scan` with the same `(level, rt)`
            // as the `ModifyTable` target, PostgreSQL assigns the nominal target its own RTE name
            // (`Update on rw_view1 rw_view1_1` above `Subquery Scan on rw_view1`).
            if has_subquery_scan_for(&m.input, level, m.target.rt) && !m.target.table.alias.is_empty() {
                let base = m.target.table.alias.clone();
                let count = names.get(&base).copied().unwrap_or(0);
                let next = next_rtable_counter(&names, &base, count, count.saturating_add(1));
                let modname = unique_rtable_name(&base, next);
                names.insert(base, next);
                names.insert(modname.clone(), 0);
                m.target.table.alias = modname;
            }
        }
        if let Some(name) = named_entry(node).and_then(|entry| given.get(&entry)) {
            if let Some(alias) = scan_alias(node) {
                alias.clone_from(name);
            }
            return;
        }
        // PG `ExplainPreScanNode` adds `scanrelid` even for zero-column tables (e.g. `onerow()`),
        // whose scans have empty `vars` so `scanned_entry` returns `None` (`join:4353`).
        let is_table_scan = matches!(
            node.kind,
            NodeKind::SeqScan(_)
                | NodeKind::IndexScan(_)
                | NodeKind::BitmapHeapScan(_)
                | NodeKind::ForeignScan(_)
                | NodeKind::VirtualScan(_)
        );
        if is_table_scan && let Some(alias) = scan_alias(node) && !alias.is_empty() {
            if let Some(count) = names.get(alias.as_str()).copied() {
                let next = next_rtable_counter(&names, alias, count, count);
                let modname = unique_rtable_name(alias, next);
                names.insert(alias.clone(), next);
                *alias = modname;
            }
            names.insert(alias.clone(), 0);
        }
    });
    // PG 18.7 `flatten_simple_union_all` reserves `"*SELECT* 1"` on the parent `UNION ALL` `Append`
    // when its arms keep `Subquery Scan` wrappers for `WindowAgg` (`partition_prune:4955`:
    // `Subquery Scan on "*SELECT* 1_1"` and `Subquery Scan on "*SELECT* 2"`).
    let mut renamed_select1 = Vec::new();
    each_node(st, root, &mut |node| {
        let is_union_all_win = match &node.kind {
            NodeKind::Append(a) if a.rels.is_empty() && !a.partitionwise && a.children.len() >= 2 => {
                a.children.iter().any(|c| {
                    matches!(&c.kind, NodeKind::Project(p) if matches!(&p.shown, Some(ShownProject::Subquery { alias }) if alias == "*SELECT* 1") && contains_window_agg(&p.input))
                })
            }
            _ => false,
        };
        if is_union_all_win && let NodeKind::Append(a) = &mut node.kind {
            for child in &mut a.children {
                if let NodeKind::Project(p) = &mut child.kind
                    && let Some(ShownProject::Subquery { alias }) = &mut p.shown
                    && alias == "*SELECT* 1"
                {
                    *alias = "*SELECT* 1_1".to_string();
                    if let Some(scan) = &p.scan {
                        renamed_select1.push((scan.level, scan.rt_index));
                    }
                }
            }
        }
    });
    for (level, rt) in renamed_select1 {
        if let Some(at) = usize::try_from(rt).ok().and_then(|r| r.checked_sub(1))
            && let Some((name, _)) = st.range_names.get_mut(level as usize).and_then(|v| v.get_mut(at))
            && name == "*SELECT* 1"
        {
            *name = "*SELECT* 1_1".to_string();
        }
    }
}

fn next_rtable_counter(names: &HashMap<String, u32>, base: &str, count: u32, fallback: u32) -> u32 {
    count
        .checked_add(1)
        .and_then(|start| (start..=u32::MAX).find(|n| !names.contains_key(&unique_rtable_name(base, *n))))
        .unwrap_or(fallback)
}

fn contains_window_agg(node: &PlanNode) -> bool {
    let mut cur = node;
    loop {
        match &cur.kind {
            NodeKind::WindowAgg(_) => return true,
            NodeKind::Project(p) if p.shown.is_none() => cur = &p.input,
            NodeKind::Filter(f) if !f.gate => cur = &f.input,
            NodeKind::BindCtes(b) => cur = &b.input,
            _ => return false,
        }
    }
}

/// By query level and range entry of an inheritance parent: the entry whose name stands for it in the expressions of
/// `node`. PG resolves a variable of an `Append` to the first of its inputs, and that to the parent again if the `Append`
/// has the rows of the parent.
pub(crate) fn stand_ins(st: &PlannerState<'_>, node: &PlanNode) -> HashMap<(u32, u32), u32> {
    if st.append_rels.is_empty() {
        return HashMap::new();
    }
    // For a partitioned `ModifyTable` (no `Result` wrapper above `Append`), PG attaches assignment
    // sub-plans to the first partition scan, so parent RTE Vars resolve to that first child (`inherit:2088`).
    if let NodeKind::ModifyTable(m) = &node.kind {
        let mut input = &m.input;
        while let NodeKind::Project(p) = &input.kind
            && p.shown.is_none()
        {
            input = &p.input;
        }
        if let NodeKind::Append(a) = &input.kind {
            if !m.returning.is_empty()
                && let Some(first) = m.target.members.first()
            {
                let mut out = HashMap::new();
                let mut rt = first.rt;
                while let Some(rel) = st.append_rels.get(&(node.level, rt)).filter(|rel| rel.parent != rt) {
                    rt = rel.parent;
                    out.insert((node.level, rt), first.rt);
                }
                if !out.is_empty() {
                    return out;
                }
            }
            return a.children.first().map(|child| collect(st, child)).unwrap_or_default();
        }
    }
    collect(st, node)
}

/// The parent of entry `rt` that is no member itself, or `rt`.
fn topmost(st: &PlannerState<'_>, level: u32, mut rt: u32) -> u32 {
    while let Some(rel) = st.append_rels.get(&(level, rt)).filter(|rel| rel.parent != rt) {
        rt = rel.parent;
    }
    rt
}

fn collect(st: &PlannerState<'_>, node: &PlanNode) -> HashMap<(u32, u32), u32> {
    let mut out = HashMap::new();
    if let Some(leaf) = scanned_entry(node) {
        let mut rt = leaf;
        while let Some(rel) = st.append_rels.get(&(node.level, rt)).filter(|rel| rel.parent != rt) {
            rt = rel.parent;
            out.insert((node.level, rt), leaf);
        }
        return out;
    }
    if let NodeKind::Append(a) = &node.kind {
        out = a.children.first().map(|child| collect(st, child)).unwrap_or_default();
        for ((level, _), shown) in &mut out {
            let top = topmost(st, *level, *shown);
            if a.rels.contains(&top) {
                *shown = top;
            }
        }
        return out;
    }
    for child in node.children() {
        for (parent, shown) in collect(st, child) {
            out.entry(parent).or_insert(shown);
        }
    }
    out
}
