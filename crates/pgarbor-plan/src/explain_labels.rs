//! Node labels, range table display names, and relation-scanning helpers for EXPLAIN.

use pgarbor_common::Result;
use pgarbor_sql::deparse::ColumnNamer;
use pgarbor_sql::ir::{BoundExpr, ColumnRef, ExprKind, OuterRef, XmlOp};
use pgarbor_types::text::format::quote_identifier;

use super::props::HAS_GROUPING_PROP;
use crate::context::PlannerState;
use crate::plan::{
    AggSplit, AggStrategy, DistinctStrategy, FunctionItem, FunctionScan, JoinType, ModifyOp, NodeKind, PlanNode,
    ScanDirection, SeqScan, SetOpCmd, ShownProject, TableRef,
};

/// Namer used while annotating: bind-time `Column` refs through the range names of the node's query
/// level (`PlannerState::range_names[node.level]`); `qualify` is decided PER PROPERTY by `annotate_all`
/// (scan quals: VERBOSE only; upper-node expressions: multi-relation plan or VERBOSE, see module docs).
/// `outer_params` is the stack of rendered parameter vectors for `OuterRef`: annotate pushes the rendered
/// (always qualified) `NestedLoop::inner_params` before descending into the inner subtree and the rendered
/// `SubPlanRef::args` before annotating a sub-plan body; `OuterRef{levels_up: n, index}` reads
/// `outer_params[len-1-n][index]`.
// CONTRACT
#[derive(Clone, Debug, Default)]
pub struct PlanColumnNamer {
    /// Range table names of the query level being annotated: (alias, column names by attnum-1).
    pub ranges: Vec<(String, Vec<String>)>,
    pub qualify: bool,
    pub outer_params: Vec<Vec<String>>,
}

impl ColumnNamer for PlanColumnNamer {
    fn column(&self, col: &ColumnRef) -> Option<String> {
        if col.levels_up != 0 || col.attnum < 1 {
            return None;
        }
        let (alias, cols) = self.ranges.get((col.rt_index as usize).checked_sub(1)?)?;
        if alias == "*MERGE ACTION*" {
            return Some("MERGE_ACTION()".to_string());
        }
        let name = pgarbor_types::text::format::quote_identifier(cols.get(col.attnum as usize - 1)?).ok()?;
        if self.qualify && !alias.is_empty() {
            Some(format!("{}.{}", pgarbor_types::text::format::quote_identifier(alias).ok()?, name))
        } else {
            Some(name)
        }
    }
    fn input_ref(&self, _index: u32) -> Option<String> {
        None
    }
    fn outer_ref(&self, outer: &OuterRef) -> Option<String> {
        let level = self.outer_params.len().checked_sub(1 + outer.levels_up as usize)?;
        self.outer_params.get(level)?.get(outer.index as usize).cloned()
    }
    fn subplan(&self, plan_id: u32) -> Option<String> {
        Some(format!("(SubPlan {})", plan_id + 1))
    }
}

/// First line of a node in text format (table above), without indentation or `->`.
pub fn node_label(node: &PlanNode, verbose: bool) -> Result<String> {
    label_of(node, verbose)
}

/// PG `get_namespace_name_or_temp`: a plan names the session's temporary schema `pg_temp`. No other session's can be
/// read.
pub(crate) fn schema_shown(schema: &str) -> &str {
    if schema.starts_with("pg_temp_") { "pg_temp" } else { schema }
}

/// `schema.name alias` for a relation (PG `ExplainTargetRel`): schema only in VERBOSE, alias only when it
/// differs from the relation name. Every identifier is quoted with `quote_identifier`.
pub(crate) fn rel_display(table: &TableRef, verbose: bool) -> Result<String> {
    let mut text = String::new();
    if verbose && !table.schema.is_empty() {
        text.push_str(&quote_identifier(schema_shown(&table.schema))?);
        text.push('.');
    }
    text.push_str(&quote_identifier(&table.name)?);
    if table.alias != table.name {
        text.push(' ');
        text.push_str(&quote_identifier(&table.alias)?);
    }
    Ok(text)
}

/// `Nested Loop` / `Hash Left Join` / ...: the join word is absent for an inner join.
fn join_word(join_type: JoinType) -> Option<&'static str> {
    match join_type {
        JoinType::Inner => None,
        JoinType::Left => Some("Left"),
        JoinType::Right => Some("Right"),
        JoinType::Full => Some("Full"),
        JoinType::Semi => Some("Semi"),
        JoinType::Anti => Some("Anti"),
        JoinType::RightSemi => Some("Right Semi"),
        JoinType::RightAnti => Some("Right Anti"),
    }
}

/// The variables of an index-only scan in the order of the index, the target list PostgreSQL gives it.
pub(super) fn entry_columns(vars: &[BoundExpr], columns: &[i16]) -> Vec<BoundExpr> {
    columns.iter().filter_map(|a| vars.get(usize::try_from(a - 1).ok()?).cloned()).collect()
}

/// The name of a scan that reads the table itself.
pub(crate) fn seq_scan_name(s: &SeqScan) -> &'static str {
    match &s.tid {
        Some(tid) if tid.is_range() => "Tid Range Scan",
        Some(_) => "Tid Scan",
        None if s.sample.is_some() => "Sample Scan",
        None => "Seq Scan",
    }
}

fn label_of(node: &PlanNode, verbose: bool) -> Result<String> {
    let text = match &node.kind {
        NodeKind::Gather(g) => if g.merge.is_empty() { "Gather" } else { "Gather Merge" }.to_string(),
        NodeKind::Result(_) => "Result".to_string(),
        NodeKind::SeqScan(s) => {
            let kind = seq_scan_name(s);
            format!("{kind} on {}", rel_display(&s.table, verbose)?)
        }
        NodeKind::IndexScan(s) => {
            let head = if s.index_only.is_some() { "Index Only Scan" } else { "Index Scan" };
            let way = match s.direction {
                ScanDirection::Forward => "",
                ScanDirection::Backward => " Backward",
            };
            format!("{head}{way} using {} on {}", s.index.name, rel_display(&s.table, verbose)?)
        }
        NodeKind::BitmapHeapScan(s) => format!("Bitmap Heap Scan on {}", rel_display(&s.table, verbose)?),
        NodeKind::BitmapIndexScan(s) => format!("Bitmap Index Scan on {}", s.index.name),
        NodeKind::BitmapOr(_) => "BitmapOr".to_string(),
        NodeKind::BitmapAnd(_) => "BitmapAnd".to_string(),
        NodeKind::ForeignScan(s) => format!("Foreign Scan on {}", rel_display(&s.table, verbose)?),
        NodeKind::VirtualScan(v) => {
            let kind = if v.sample.is_some() { "Sample Scan" } else { "Seq Scan" };
            format!("{kind} on {}", rel_display(&v.table, verbose)?)
        }
        NodeKind::ValuesScan(v) => format!("Values Scan on {}", quote_identifier(&v.alias)?),
        NodeKind::FunctionScan(f) => {
            if let Some(name) = table_function_name(f) {
                // PostgreSQL's TableFuncScan: XMLTABLE and JSON_TABLE name the table function, then the alias.
                let mut text = format!("Table Function Scan on {}", quote_identifier(name)?);
                if f.alias != name {
                    text.push_str(&format!(" {}", quote_identifier(&f.alias)?));
                }
                return Ok(text);
            }
            let mut text = "Function Scan on".to_string();
            if let Some(name) = f.function_name() {
                let schema = if verbose { format!("{}.", quote_identifier(schema_shown(&f.schema))?) } else { String::new() };
                text.push_str(&format!(" {schema}{}", quote_identifier(name)?));
            }
            if f.function_name() != Some(f.alias.as_str()) {
                text.push_str(&format!(" {}", quote_identifier(&f.alias)?));
            }
            text
        }
        NodeKind::TransitionScan(_) => "Named Tuplestore Scan".to_string(),
        NodeKind::CteScan(s) => {
            if s.alias.is_empty() {
                "CTE Scan".to_string()
            } else {
                format!("CTE Scan on {}", quote_identifier(&s.alias)?)
            }
        }
        NodeKind::WorkTableScan(s) => {
            if s.alias.is_empty() {
                "WorkTable Scan".to_string()
            } else {
                format!("WorkTable Scan on {}", quote_identifier(&s.alias)?)
            }
        }
        NodeKind::Filter(f) if f.gate => "Result".to_string(),
        NodeKind::Filter(f) => label_of(&f.input, verbose)?,
        NodeKind::Project(p) => match &p.shown {
            Some(ShownProject::Subquery { alias }) => format!("Subquery Scan on {}", quote_identifier(alias)?),
            Some(ShownProject::Result) => "Result".to_string(),
            None => label_of(&p.input, verbose)?,
        },
        NodeKind::BindCtes(b) => label_of(&b.input, verbose)?,
        NodeKind::ProjectSet(_) => "ProjectSet".to_string(),
        NodeKind::NestedLoop(n) => match join_word(n.join_type) {
            None => "Nested Loop".to_string(),
            Some(word) => format!("Nested Loop {word} Join"),
        },
        NodeKind::HashJoin(h) => match join_word(h.join_type) {
            None => "Hash Join".to_string(),
            Some(word) => format!("Hash {word} Join"),
        },
        NodeKind::MergeJoin(m) => match join_word(m.join_type) {
            None => "Merge Join".to_string(),
            Some(word) => format!("Merge {word} Join"),
        },
        NodeKind::Aggregate(a) if a.split != AggSplit::Simple => {
            let part = if a.split == AggSplit::Partial { "Partial" } else { "Finalize" };
            let kind = match a.strategy {
                AggStrategy::Plain => "Aggregate",
                AggStrategy::Hashed => "HashAggregate",
                AggStrategy::Sorted if a.aggs.is_empty() => "Group",
                AggStrategy::Sorted => "GroupAggregate",
            };
            format!("{part} {kind}")
        }
        NodeKind::Aggregate(a) => match a.strategy {
            AggStrategy::Plain => "Aggregate".to_string(),
            // The empty set takes no hash table.
            AggStrategy::Hashed if a.rollups.iter().any(|r| !r.hashed) => "MixedAggregate".to_string(),
            AggStrategy::Hashed => "HashAggregate".to_string(),
            // Grouping without aggregates is a node of its own (PG `Group`), except when `GROUPING(...)`
            // is present (PG `parse_agg.c:265` sets `p_hasAggs = true`, producing `GroupAggregate`).
            AggStrategy::Sorted
                if a.aggs.is_empty()
                    && !a.group_keys.is_empty()
                    && a.grouping_sets.is_none()
                    && !node.props.iter().any(|p| p.key == HAS_GROUPING_PROP) =>
            {
                "Group".to_string()
            }
            AggStrategy::Sorted => "GroupAggregate".to_string(),
        },
        NodeKind::WindowAgg(_) => "WindowAgg".to_string(),
        NodeKind::Sort(s) if s.presorted > 0 => "Incremental Sort".to_string(),
        NodeKind::Sort(_) => "Sort".to_string(),
        NodeKind::Limit(_) => "Limit".to_string(),
        NodeKind::Distinct(d) => match d.strategy {
            DistinctStrategy::Hashed => "HashAggregate".to_string(),
            DistinctStrategy::Sorted => "Unique".to_string(),
        },
        NodeKind::SetOp(s) => {
            let command = match s.cmd {
                SetOpCmd::Intersect => "Intersect",
                SetOpCmd::IntersectAll => "Intersect All",
                SetOpCmd::Except => "Except",
                SetOpCmd::ExceptAll => "Except All",
            };
            format!("{} {command}", if s.sorted { "SetOp" } else { "HashSetOp" })
        },
        NodeKind::Append(a) if !a.merge.is_empty() => "Merge Append".to_string(),
        NodeKind::Append(_) => "Append".to_string(),
        NodeKind::Materialize(_) => "Materialize".to_string(),
        NodeKind::Memoize(_) => "Memoize".to_string(),
        NodeKind::LockRows(_) => "LockRows".to_string(),
        NodeKind::ModifyTable(m) => {
            let head = match m.op {
                ModifyOp::Insert => "Insert on",
                ModifyOp::Update => "Update on",
                ModifyOp::Delete => "Delete on",
                ModifyOp::Merge => "Merge on",
            };
            format!("{head} {}", rel_display(&m.target.table, verbose)?)
        }
    };
    Ok(text)
}

pub(super) fn note_unshown(st: &mut PlannerState<'_>, node: &PlanNode) -> Result<()> {
    pgarbor_common::stack::check()?;
    if let NodeKind::Result(r) = &node.kind
        && r.one_time_filter.as_ref().is_some_and(BoundExpr::is_false_const)
    {
        let columns = node.vars.iter().filter_map(|v| match &v.kind {
            ExprKind::Column(c) if c.levels_up == 0 => Some((node.level, c.rt_index)),
            _ => None,
        });
        st.unshown.extend(columns);
    }
    node.children().into_iter().try_for_each(|child| note_unshown(st, child))?;
    // The relation written to has its name whether or not a scan reads it (`nominalRelation`).
    if let NodeKind::ModifyTable(m) = &node.kind {
        st.unshown.remove(&(node.level, m.target.rt));
    }
    Ok(())
}

/// Whether a node of the plan counts into PG `ExplainPreScanNode`'s `rels_used`: a scan or a `ModifyTable`.
pub(super) fn reads_a_relation(node: &PlanNode) -> bool {
    let children = node.children();
    matches!(node.kind, NodeKind::ModifyTable(_))
        || children.is_empty() && !matches!(node.kind, NodeKind::Result(_))
        || children.into_iter().any(reads_a_relation)
}

// ---------------------------------------------------------------------------------------------
// Rendering of expressions for properties
// ---------------------------------------------------------------------------------------------


/// `XMLTABLE` or `JSON_TABLE` as a table function, which PostgreSQL plans as a Table Function Scan.
pub(crate) fn table_function_name(f: &FunctionScan) -> Option<&'static str> {
    match f.funcs.as_slice() {
        [FunctionItem { expr: BoundExpr { kind: ExprKind::Xml(x), .. }, .. }] if matches!(x.op, XmlOp::Table { .. }) => Some("xmltable"),
        [FunctionItem { expr: BoundExpr { kind: ExprKind::JsonTable(_), .. }, .. }] => Some("json_table"),
        _ => None,
    }
}
