//! Scope naming, `USING` column resolution, and query-level helper utilities extracted from `query.rs`.
use super::*;

/// Names visible at one query level (PG `deparse_namespace`): the unique refname and the column names of
/// every range-table entry. `outer` is the enclosing level, used for correlated (`levels_up > 0`) references.
/// A `transparent` level (a set-operation node, which has no range table of its own) forwards every
/// reference unchanged.
pub(super) struct ScopeNamer<'a> {
    pub(super) outer: Option<&'a dyn ColumnNamer>,
    /// Unique refname per range-table entry (index = `rt_index - 1`).
    pub(super) names: Vec<String>,
    /// Column names per range-table entry (index = `attnum - 1`); dropped columns hold an empty string.
    pub(super) cols: Vec<Vec<String>>,
    /// Qualify columns with the refname (PG `varprefix`).
    pub(super) qualify: bool,
    pub(super) quote_all: bool,
    pub(super) transparent: bool,
    /// This level has a range table in PostgreSQL's query tree (decides how routine parameters print).
    pub(super) has_range_table: bool,
    /// Range-table index of the `merge_action()` pseudo entry of a MERGE, else 0.
    pub(super) merge_action_rt: u32,
    /// Merged `USING` columns of this level's joins.
    pub(super) merged: Vec<(BoundExpr, String)>,
    pub(super) joins: Vec<JoinNames>,
    /// The entries under the join being printed: inside it, its own alias and those around it do not
    /// exist.
    pub(super) inside: RefCell<Vec<u32>>,
}

impl ScopeNamer<'_> {
    fn quote_ident(&self, s: &str) -> Option<String> {
        pgarbor_types::text::format::quote_identifier_with(s, self.quote_all).ok()
    }

    /// The aliased join a reference to `id` goes through, with the column's name there.
    fn through_join(&self, id: ColumnId) -> Option<(&JoinNames, &str)> {
        let inside = self.inside.borrow();
        let visible = |j: &&JoinNames| inside.is_empty() || !inside.iter().all(|leaf| j.leaves.contains(leaf));
        let join = self.joins.iter().rev().filter(|j| j.leaves.contains(&id.0)).find(visible)?;
        Some((join, join.column(id)?))
    }

    fn join_reference(&self, id: ColumnId, qualify: bool) -> Option<String> {
        let (join, name) = self.through_join(id)?;
        let name = self.quote_ident(name)?;
        if !qualify {
            return Some(name);
        }
        Some(format!("{}.{name}", self.quote_ident(&join.refname)?))
    }

    /// PG `get_variable`. References to an enclosing level are qualified whether or not that level
    /// qualifies its own.
    fn reference(&self, col: &ColumnRef, qualify: bool) -> Option<String> {
        if let Some(up) = self.outwards(col) {
            return self.outer?.outer_column(&up);
        }
        if self.merge_action_rt != 0 && col.rt_index == self.merge_action_rt {
            return Some("MERGE_ACTION()".to_string());
        }
        let id = u32::try_from(col.attnum).ok().filter(|a| *a > 0).map(|a| (col.rt_index, a));
        if let Some(through) = id.and_then(|id| self.join_reference(id, qualify)) {
            return Some(through);
        }
        let idx = (col.rt_index as usize).checked_sub(1)?;
        let alias = self.quote_ident(self.names.get(idx)?)?;
        if col.attnum == 0 {
            return Some(format!("{alias}.*"));
        }
        let name = self.quote_ident(&self.column_name(col)?)?;
        Some(if qualify { format!("{alias}.{name}") } else { name })
    }

    /// `col` as the enclosing level sees it, when it is not a column of this one.
    fn outwards(&self, col: &ColumnRef) -> Option<ColumnRef> {
        if self.transparent {
            return Some(*col);
        }
        (col.levels_up > 0).then(|| ColumnRef { levels_up: col.levels_up - 1, ..*col })
    }
}

impl ColumnNamer for ScopeNamer<'_> {
    fn join_refname(&self, alias: &str) -> Option<String> {
        match self.joins.iter().rev().find(|j| j.alias == alias) {
            Some(join) => self.quote_ident(&join.refname),
            None => self.outer?.join_refname(alias),
        }
    }

    fn merged_column(&self, e: &BoundExpr) -> Option<String> {
        let Some((_, name)) = self.merged.iter().find(|(value, _)| value == e) else {
            // A merged column of an enclosing level, read from below it. This is asked of every node, so
            // only one small enough to be such a column is copied and looked through.
            let limit = self.outer.map_or(0, |outer| outer.merged_size());
            if limit == 0 || larger_than(e, limit) {
                return None;
            }
            let mut lowered = e.clone();
            return lower_levels(&mut lowered).then(|| self.outer?.merged_column(&lowered)).flatten();
        };
        let through = first_column(e).and_then(|id| self.join_reference(id, self.qualify));
        through.or_else(|| self.quote_ident(name))
    }

    fn merged_size(&self) -> usize {
        let own = self.merged.iter().map(|(value, _)| node_count(value)).max().unwrap_or(0);
        own.max(self.outer.map_or(0, |outer| outer.merged_size()))
    }

    fn column(&self, col: &ColumnRef) -> Option<String> {
        self.reference(col, self.qualify)
    }
    fn outer_column(&self, col: &ColumnRef) -> Option<String> {
        self.reference(col, true)
    }
    fn column_name(&self, col: &ColumnRef) -> Option<String> {
        if let Some(up) = self.outwards(col) {
            return self.outer?.column_name(&up);
        }
        let system = match col.attnum {
            0 => return None,
            -1 => "ctid",
            -2 => "xmin",
            -3 => "cmin",
            -4 => "xmax",
            -5 => "cmax",
            -6 => "tableoid",
            _ => {
                let attnum = u32::try_from(col.attnum).ok()?;
                if let Some((_, name)) = self.through_join((col.rt_index, attnum)) {
                    return Some(name.to_string());
                }
                let cols = self.cols.get((col.rt_index as usize).checked_sub(1)?)?;
                let name = cols.get(usize::try_from(col.attnum).ok()?.checked_sub(1)?)?;
                return (!name.is_empty()).then(|| name.clone());
            }
        };
        Some(system.to_string())
    }
    fn refnames(&self) -> Vec<String> {
        let mut names = self.outer.map(|o| o.refnames()).unwrap_or_default();
        names.extend(self.names.iter().cloned());
        names
    }
    fn input_ref(&self, _index: u32) -> Option<String> {
        None
    }
    fn outer_ref(&self, _outer: &OuterRef) -> Option<String> {
        None
    }
    fn param(&self, n: u32, qualified: bool) -> Option<String> {
        self.outer?.param(n, qualified || self.has_range_table)
    }
}

/// The name the relation `oid` has in `env`. A query bound before a rename and printed after it still
/// carries the old one.
pub(super) fn current_name<'n>(env: &'n pgarbor_catalog::CatalogEnv, oid: Oid, bound: &'n str) -> &'n str {
    env.snapshot().relation(oid).map_or(bound, |r| r.name.as_str())
}

/// The refname of an entry: a relation's own name follows a rename, an alias stays.
pub(super) fn entry_alias(env: &pgarbor_catalog::CatalogEnv, entry: &RangeEntry) -> String {
    match &entry.kind {
        RangeKind::Relation { oid, name, pseudo: None, .. } if entry.alias == *name => {
            current_name(env, *oid, name).to_string()
        }
        _ => entry.alias.clone(),
    }
}

/// Unique refnames of a range table (PG `set_rtable_names`): an alias already used by an enclosing level
/// or an earlier entry gets `_1`, `_2`, ... appended.
#[cfg(test)]
pub(super) fn make_names(rt: &[RangeEntry], alias: impl Fn(&RangeEntry) -> String, enclosing: &[String]) -> Vec<String> {
    make_names_with_joins(rt, alias, enclosing, &mut [])
}

/// `make_names`, also naming the aliased joins: each follows the last entry under it.
pub(super) fn make_names_with_joins(
    rt: &[RangeEntry],
    alias: impl Fn(&RangeEntry) -> String,
    enclosing: &[String],
    joins: &mut [JoinNames],
) -> Vec<String> {
    let mut taken: HashMap<String, u32> = HashMap::new();
    for name in enclosing {
        taken.insert(name.clone(), 0);
    }
    let excluded = |entry: &RangeEntry| matches!(entry.kind, RangeKind::Relation { pseudo: Some(PseudoRelation::Excluded), .. });
    if rt.iter().any(excluded) {
        taken.insert("excluded".to_string(), 0);
    }
    let mut out = Vec::with_capacity(rt.len());
    for (entry, index) in rt.iter().zip(1u32..) {
        // ON CONFLICT's undeclared pseudo-relation always has this qualifier.
        if excluded(entry) {
            out.push("excluded".to_string());
            continue;
        }
        out.push(take_name(&mut taken, alias(entry)));
        for join in joins.iter_mut().filter(|j| j.leaves.iter().max() == Some(&index)) {
            join.refname = take_name(&mut taken, join.alias.clone());
        }
    }
    out
}

fn take_name(taken: &mut HashMap<String, u32>, base: String) -> String {
        if taken.contains_key(&base) {
            let candidate = loop {
                let counter = taken.entry(base.clone()).or_insert(0);
                *counter += 1;
                let c = format!("{}_{}", base, *counter);
                if !taken.contains_key(&c) {
                    break c;
                }
            };
            taken.insert(candidate.clone(), 0);
            candidate
        } else {
            taken.insert(base.clone(), 0);
            base
        }
}

/// Column names of a range-table entry by attnum, as the relation calls them now (dropped columns become
/// empty strings). A name a column alias list gave stays.
pub(super) fn entry_cols(env: &pgarbor_catalog::CatalogEnv, entry: &RangeEntry) -> Vec<String> {
    let relation = match &entry.kind {
        RangeKind::Relation { oid, .. } => env.snapshot().relation(*oid),
        _ => None,
    };
    let mut names: Vec<String> = entry
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| {
            if c.dropped {
                String::new()
            } else if c.mark == ColumnMark::Aliased {
                c.name.clone()
            } else {
                relation.and_then(|r| r.columns.get(i)).map_or_else(
                    || c.name.clone(),
                    |now| if now.dropped { String::new() } else { now.name.clone() },
                )
            }
        })
        .collect();
    // Columns added since the query was bound (a definition printed again after `ADD COLUMN`).
    let added = relation.into_iter().flat_map(|r| r.columns.iter().skip(entry.columns.len()));
    names.extend(added.map(|c| if c.dropped { String::new() } else { c.name.clone() }));
    names
}

/// Whether the input column `column` is one that a `USING` of `name` can merge.
fn merges(column: &RangeColumn, name: &str) -> bool {
    !column.dropped && column.mark != ColumnMark::Newer && column.name == name
}

/// PG `make_colname_unique`: `name`, or the first `name_N` that `taken` does not hold.
pub(in crate::deparse) fn unique_name(name: &str, taken: impl Fn(&str) -> bool) -> String {
    let mut shown = name.to_string();
    let mut n = 0u32;
    while taken(&shown) {
        n += 1;
        shown = format!("{name}_{n}");
    }
    shown
}

/// The names `USING` joins give to columns of one query level (PG `set_using_names`).
struct UsingNames<'r> {
    rt: &'r [RangeEntry],
    /// Some merged column is not one of its inputs, so it prints unqualified: every other column of the
    /// level keeps away from the `USING` names.
    unique: bool,
    level: Vec<String>,
    /// `(range-table position, column position)` to the name its join gave it.
    assigned: HashMap<(usize, usize), String>,
    /// Per range-table position, the `USING` names of the joins above it.
    above: Vec<Vec<String>>,
}

impl UsingNames<'_> {
    fn visit(&mut self, item: &FromItem, above: &[String]) {
        let join = match item {
            FromItem::Range(idx) => {
                if let Some(slot) = (*idx as usize).checked_sub(1).and_then(|i| self.above.get_mut(i)) {
                    *slot = above.to_vec();
                }
                return;
            }
            FromItem::Join(join) => join,
        };
        let mut below = above.to_vec();
        let mut leaves = Vec::new();
        collect_range_leaves(item, &mut leaves);
        for (name, _) in &join.using {
            let columns: Vec<(usize, usize)> = leaves
                .iter()
                .filter_map(|idx| (*idx as usize).checked_sub(1))
                .filter_map(|i| {
                    let entry = self.rt.get(i);
                    let found = entry.and_then(|e| e.columns.iter().position(|c| merges(c, name)));
                    found.map(|j| (i, j))
                })
                .collect();
            // A join above has named the column already.
            let shown = columns.iter().find_map(|c| self.assigned.get(c).cloned()).unwrap_or_else(|| {
                unique_name(name, |n| above.iter().any(|a| a == n) || self.level.iter().any(|a| a == n))
            });
            if self.unique {
                self.level.push(shown.clone());
            }
            below.push(shown.clone());
            for column in columns {
                self.assigned.insert(column, shown.clone());
            }
        }
        self.visit(&join.left, &below);
        self.visit(&join.right, &below);
    }
}

fn merges_unqualified(item: &FromItem) -> bool {
    let FromItem::Join(join) = item else { return false };
    join.using.iter().any(|(_, value)| !matches!(value.kind, ExprKind::Column(_)))
        || merges_unqualified(&join.left)
        || merges_unqualified(&join.right)
}

/// Column names of every range-table entry of a level (PG `set_using_names`, then
/// `set_relation_column_names`).
pub(super) fn level_column_names(env: &pgarbor_catalog::CatalogEnv, from: &[FromItem], rt: &[RangeEntry]) -> Vec<Vec<String>> {
    let mut using = UsingNames {
        rt,
        unique: from.iter().any(merges_unqualified),
        level: Vec::new(),
        assigned: HashMap::new(),
        above: vec![Vec::new(); rt.len()],
    };
    for item in from {
        using.visit(item, &[]);
    }
    rt.iter()
        .enumerate()
        .map(|(i, entry)| {
            let mut names = entry_cols(env, entry);
            if using.level.is_empty() && using.assigned.is_empty() {
                return names;
            }
            let mut taken: Vec<String> =
                (0..names.len()).filter_map(|j| using.assigned.get(&(i, j)).cloned()).collect();
            for (j, name) in names.iter_mut().enumerate() {
                if let Some(given) = using.assigned.get(&(i, j)) {
                    *name = given.clone();
                } else if !name.is_empty() {
                    let above = using.above.get(i).map_or(&[][..], Vec::as_slice);
                    *name = unique_name(name, |n| {
                        taken.iter().chain(above).chain(&using.level).any(|t| t == n)
                    });
                    taken.push(name.clone());
                }
            }
            names
        })
        .collect()
}

fn node_count(e: &BoundExpr) -> usize {
    let mut n = 0;
    e.walk(&mut |_| {
        n += 1;
        true
    });
    n
}

/// Whether `e` has more than `limit` nodes, looking at no more than that.
fn larger_than(e: &BoundExpr, limit: usize) -> bool {
    let mut n = 0;
    e.any(&mut |_| {
        n += 1;
        n > limit
    })
}

/// Move every column reference of `e` one query level inwards. False when some reference is to
/// this level, or there is none.
fn lower_levels(e: &mut BoundExpr) -> bool {
    if let ExprKind::Column(c) = &mut e.kind {
        let outer = c.levels_up > 0;
        c.levels_up = c.levels_up.saturating_sub(1);
        return outer;
    }
    let (mut columns, mut all) = (false, true);
    e.for_each_child_mut(&mut |child| {
        let lowered = lower_levels(child);
        columns |= lowered;
        all &= lowered || !child.any(&mut |x| matches!(x.kind, ExprKind::Column(_)));
    });
    columns && all
}

/// PG `looks_like_function`: whether the expression prints as `func_expr_windowless`.
pub(super) fn looks_like_function(e: &BoundExpr) -> bool {
    match &e.kind {
        // Of the SQL-syntax calls, the grammar does not take these in FROM.
        ExprKind::FuncCall(f) => {
            !(f.sql_at_time_zone || f.sql_at_local || (f.sql_normalize && matches!(f.name.as_str(), "is_normalized" | "overlaps")))
        }
        ExprKind::Coalesce(_)
        | ExprKind::NullIf(_)
        | ExprKind::MinMax(_)
        | ExprKind::SqlValue(_)
        | ExprKind::Xml(_)
        | ExprKind::SqlJson(_)
        | ExprKind::JsonTable(_)
        | ExprKind::JsonCtor(_) => true,
        ExprKind::Cast(c) => c.form == CoercionForm::ExplicitCall,
        _ => false,
    }
}

pub(super) fn same_entries(a: &[u32], b: &[u32]) -> bool {
    a.len() == b.len() && a.iter().all(|x| b.contains(x))
}

/// The name a `USING` column of `join` shows: that of the input column it merges.
pub(in crate::deparse) fn using_name(join: &JoinItem, name: &str, rt: &[RangeEntry], cols: &[Vec<String>]) -> String {
    let mut leaves = Vec::new();
    collect_range_leaves(&join.left, &mut leaves);
    leaves
        .iter()
        .filter_map(|idx| (*idx as usize).checked_sub(1))
        .find_map(|i| {
            let j = rt.get(i)?.columns.iter().position(|c| merges(c, name))?;
            cols.get(i)?.get(j).cloned()
        })
        .unwrap_or_else(|| name.to_string())
}

pub(in crate::deparse) fn collect_range_leaves(item: &FromItem, out: &mut Vec<u32>) {
    match item {
        FromItem::Range(idx) => out.push(*idx),
        FromItem::Join(j) => {
            collect_range_leaves(&j.left, out);
            collect_range_leaves(&j.right, out);
        }
    }
}

/// Plain set operation without ORDER BY / LIMIT / OFFSET / locking / WITH: PG `SetOperationStmt`.
/// Output column names a query body produces before any alias list (PG `targetList` resnames).
pub(super) fn merged_columns(from: &[FromItem], rt: &[RangeEntry], cols: &[Vec<String>]) -> Vec<(BoundExpr, String)> {
    from.iter().flat_map(|item| visible_merges(item, rt, cols)).collect()
}

/// The merged columns a FROM item outputs. A join's `USING` column hides the same-named column of its
/// inputs, so an inner merged column that an outer join merges again is not an output of the level
/// (PG: only the outer join's merged column is visible, and a bare name binds to it).
fn visible_merges(item: &FromItem, rt: &[RangeEntry], cols: &[Vec<String>]) -> Vec<(BoundExpr, String)> {
    let FromItem::Join(j) = item else { return Vec::new() };
    let mut out: Vec<(BoundExpr, String)> =
        j.using.iter().map(|(name, value)| (value.clone(), using_name(j, name, rt, cols))).collect();
    for input in [&j.left, &j.right] {
        out.extend(
            visible_merges(input, rt, cols)
                .into_iter()
                .filter(|(_, name)| !j.using.iter().any(|(using, _)| using == name)),
        );
    }
    out
}

pub(super) fn natural_output_names(q: &BoundQuery) -> Vec<String> {
    match &q.body {
        QueryBody::Select(s) => s.target_list.iter().filter(|t| !t.junk).map(|t| t.name.clone()).collect(),
        QueryBody::Values(v) => (1..=v.types.len()).map(|n| format!("column{n}")).collect(),
        QueryBody::SetOp(s) => natural_output_names(&s.left),
    }
}

pub(super) fn plain_setop(q: &BoundQuery) -> Option<&SetOpBody> {
    if !q.ctes.is_empty()
        || !q.order_by.is_empty()
        || q.limit.is_some()
        || q.offset.is_some()
        || !q.locking.is_empty()
    {
        return None;
    }
    match &q.body {
        QueryBody::SetOp(s) => Some(s),
        _ => None,
    }
}

/// The `USING` operator of a sort, unless it is the one the default operator class of the type names.
pub(super) fn explicit_sort_op<'o>(env: &pgarbor_catalog::CatalogEnv, op: Option<&'o OpRef>, descending: bool) -> Option<&'o OpRef> {
    let op = op?;
    let default = env.operator_info(op.op).and_then(|i| index_am::user_sort_operator(env, i.left, descending));
    (default != Some(op.op)).then_some(op)
}

/// `ORDER BY` / `WITHIN GROUP` direction suffix (PG `get_rule_orderby`): the default operators print
/// nothing (ASC) or `DESC` (with `NULLS LAST` unless nulls first); any other operator prints `USING op`.
pub(super) fn direction_text(descending: bool, nulls_first: bool, using: Option<&OpRef>) -> String {
    let is_lt = match using {
        None => !descending,
        Some(o) => o.name == "<" && !descending,
    };
    let is_gt = match using {
        None => descending,
        Some(o) => o.name == ">" && descending,
    };
    let mut s = String::new();
    if is_lt {
        if nulls_first {
            s.push_str(" NULLS FIRST");
        }
    } else if is_gt {
        s.push_str(" DESC");
        if !nulls_first {
            s.push_str(" NULLS LAST");
        }
    } else {
        let name = match using {
            Some(o) => o.name.as_str(),
            None => "<",
        };
        s.push_str(" USING ");
        s.push_str(name);
        s.push_str(if nulls_first {
            " NULLS FIRST"
        } else {
            " NULLS LAST"
        });
    }
    s
}

/// For a table function written as syntax, the name its range entry has without an alias and the
/// column names it declares.
pub(super) fn table_syntax(e: &BoundExpr) -> Option<(&'static str, Vec<String>)> {
    match &e.kind {
        ExprKind::JsonTable(table) => Some(("json_table", super::super::json::column_names(&table.root))),
        ExprKind::Xml(x) => match &x.op {
            XmlOp::Table { columns, .. } => Some(("xmltable", columns.iter().map(|c| c.name.clone()).collect())),
            _ => None,
        },
        _ => None,
    }
}

pub(super) fn reads_columns(e: &BoundExpr) -> bool {
    let mut found = matches!(e.kind, ExprKind::Column(_));
    e.for_each_child(&mut |child| found |= reads_columns(child));
    found
}
