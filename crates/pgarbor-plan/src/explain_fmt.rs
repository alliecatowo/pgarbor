//! EXPLAIN support, part 2: output formats (PLN-16). PG reference: `commands/explain.c`
//! (`ExplainPrintPlan`, `ExplainNode`, `ExplainProperty*`, `ExplainOpenGroup`, `ExplainBeginOutput`,
//! `ExplainEndOutput`) and `explain_format.c`.
//!
//! [`render`] turns a FINALIZED `Plan` whose nodes carry `props` (the plan was made with
//! `PlanOptions::for_explain`) into lines. The `costs`, `verbose`, `analyze`, `summary`, `timing`,
//! `buffers`, `settings`, `wal` options come from `ExplainOptions` (only `costs` and `verbose` change
//! output in v1: `ANALYZE` is accepted by the executor, which supplies actual rows/time separately
//! through [`ActualStats`]).
//!
//! ## Text format
//! * Root line has no prefix; child lines are indented by 6 spaces per level and start with `->  `;
//!   node property lines are indented 2 spaces deeper than their node label (`  Filter: (a = 1)` under
//!   the root; `        Filter:` under a `->  ` child at depth 1: the property indent is `indent + 2`
//!   where `indent` is the column of the `->` plus 4 for non-root nodes; see fixtures in `explain.rs`).
//!   Exact rule (PG): a non-root node's label line is `"{pad}->  {label}"` with `pad = " " * (6 * depth - 4)`
//!   (depth 1 -> 2 spaces); its property lines use `pad = " " * (6 * depth)`; the root's properties use 2
//!   spaces.
//! * With `COSTS` on, the label line ends with `  (cost=0.00..2.25 rows=1 width=12)` using
//!   `Estimate` (2-decimal costs, integer rows, width bytes). With `COSTS OFF` nothing is appended.
//! * Sub-plan / CTE blocks as described in `explain.rs`: `"{pad}{Name}"` then the block's plan indented
//!   with `->  `.
//! * Hash joins print the inner child under an extra `Hash` node (`->  Hash` with its own indentation).
//! * Trailing lines (only with `ANALYZE`/`SUMMARY`): `Planning Time: 0.123 ms`, `Execution Time: ...`
//!   are the executor's job; v1 prints none.
//!
//! ## JSON format (`FORMAT JSON`), key order and exact layout (2-space indent, `"key": value`):
//! ```json
//! [
//!   {
//!     "Plan": {
//!       "Node Type": "Seq Scan",
//!       "Parallel Aware": false,
//!       "Async Capable": false,
//!       "Relation Name": "t",
//!       "Alias": "t",
//!       "Disabled": false,
//!       "Filter": "(a = 5)"
//!     }
//!   }
//! ]
//! ```
//! Node object key order: `Node Type`, (`Strategy`, `Partial Mode`, `Operation`,) `Parent Relationship`
//! (`Outer`, `Inner`, `Member`, `InitPlan`, `SubPlan`, for non-root), `Subplan Name` (for sub-plans),
//! `Parallel Aware`, `Async Capable`, scan nodes: `Relation Name`, `Schema` (VERBOSE), `Alias`,
//! index scans: `Scan Direction`, `Index Name`; then costs (`Startup Cost`, `Total Cost`, `Plan Rows`,
//! `Plan Width`) when COSTS on, then `Disabled`, then the properties (`Index Cond`, `Filter`, `Hash Cond`,
//! `Sort Key` as arrays of strings, `Group Key` array...), then `Plans` (array of child nodes). Booleans
//! `true`/`false`, strings quoted and JSON-escaped. The top-level is always an array with one object
//! (`"Plan"`), plus `"Planning Time"` only with SUMMARY.
//! ## YAML (`FORMAT YAML`): same structure, block style (`- Plan: ` ... as in the oracle sample below).
//! ## XML (`FORMAT XML`): `<explain xmlns="http://www.postgresql.org/2009/explain">` with
//! `<Query><Plan><Node-Type>Seq Scan</Node-Type>...`; keys with spaces become dashes.
//! Oracle YAML sample:
//! ```text
//! - Plan: 
//!     Node Type: "Seq Scan"
//!     Parallel Aware: false
//!     Async Capable: false
//!     Relation Name: "t"
//!     Alias: "t"
//!     Disabled: false
//!     Filter: "(a = 5)"
//! ```
//! (note the trailing space after `Plan:`).

use pgarbor_common::iocounts::IoCounts;
use pgarbor_common::memcount::MemoryUse;
use pgarbor_common::Result;
use pgarbor_sql::ir::{ExplainFormat, ExplainOptions, ExplainSerialize};

use crate::context::PlanOptions;
use crate::plan::{CteBodyPlan, Estimate, Plan, PlanNode, Prop, PropValue};

#[path = "explain_fmt_builder.rs"]
mod builder;
#[path = "explain_fmt_builder_more.rs"]
mod builder_more;
#[path = "explain_fmt_walk.rs"]
mod walk;
#[path = "explain_fmt_render.rs"]
mod fmt_render;

use builder::Builder;
use fmt_render::{buffer_lines, json_write, serialize_name, text_node, top_entries, yaml_obj, xml_element};
pub(crate) use walk::is_disabled;

/// The index in the actuals of the first node of each sub-plan, and then of the first CTE.
fn first_nodes(plan: &Plan) -> (Vec<usize>, Vec<usize>) {
    fn nodes(node: &PlanNode) -> usize {
        1 + node.children().into_iter().map(nodes).sum::<usize>()
    }
    let mut next = nodes(&plan.root);
    let mut first = vec![next];
    for sub in &plan.subplans {
        next += nodes(&sub.plan);
        first.push(next);
    }
    let mut cte_first = Vec::with_capacity(plan.ctes.len());
    for cte in &plan.ctes {
        cte_first.push(next);
        next += match &cte.body {
            CteBodyPlan::Query(n) | CteBodyPlan::Modify(n) => nodes(n),
            CteBodyPlan::Recursive { non_recursive, recursive, .. } => 1 + nodes(non_recursive) + nodes(recursive),
        };
    }
    (first, cte_first)
}

/// Actual execution statistics for `EXPLAIN ANALYZE`, provided by the executor, per plan node in
/// pre-order (root = 0).
// CONTRACT
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ActualStats {
    pub nodes: Vec<NodeActual>,
    pub triggers: TriggerReport,
    /// The pages planning used.
    pub execution_ms: f64,
    /// What `SERIALIZE` measured; `None` when the option is off.
    pub serialization: Option<Serialization>,
}

/// The triggers the statement fired, in the order they are listed.
// CONTRACT
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TriggerReport {
    pub triggers: Vec<TriggerActual>,
    /// The statement changed more than one table, so the text format says which one each trigger is on.
    pub name_tables: bool,
}

// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct TriggerActual {
    pub name: String,
    pub constraint: Option<String>,
    pub table: String,
    pub calls: u64,
    pub total_ms: f64,
}

impl TriggerActual {
    fn line(&self, options: &ExplainOptions, name_table: bool) -> String {
        let mut line = "Trigger".to_string();
        if options.verbose || self.constraint.is_none() {
            line.push_str(&format!(" {}", self.name));
        }
        if let Some(constraint) = &self.constraint {
            line.push_str(&format!(" for constraint {constraint}"));
        }
        if name_table {
            line.push_str(&format!(" on {}", self.table));
        }
        let time = if options.timing { format!("time={:.3} ", self.total_ms) } else { String::new() };
        format!("{line}: {time}calls={}", self.calls)
    }

    fn entries(&self, options: &ExplainOptions) -> Val {
        let mut entries = vec![("Trigger Name".to_string(), vstr(&self.name))];
        if let Some(constraint) = &self.constraint {
            entries.push(("Constraint Name".to_string(), vstr(constraint)));
        }
        entries.push(("Relation".to_string(), vstr(&self.table)));
        if options.timing {
            entries.push(("Time".to_string(), vnum(self.total_ms, 3)));
        }
        entries.push(("Calls".to_string(), vnum(self.calls as f64, 0)));
        Val::Obj(entries)
    }
}

/// The cost of turning the result rows into wire messages.
// CONTRACT
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Serialization {
    /// Bytes of the row message bodies.
    pub bytes: u64,
    pub time_ms: f64,
}

/// Actuals of one node.
// CONTRACT
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NodeActual {
    pub rows: f64,
    pub loops: u64,
    pub startup_ms: f64,
    pub total_ms: f64,
    /// Tuples removed by the node's own `Filter` over all loops (`Rows Removed by Filter`). `None`
    /// when the operator does not count them, so no line is shown.
    pub removed_by_filter: Option<f64>,
    pub scan: ScanCounters,
    /// The pages the node and its children used, over all loops (`Buffers`).
    pub buffers: IoCounts,
}

impl NodeActual {
    /// Rows and times of an average loop, which is what a node shows.
    fn per_loop(self) -> NodeActual {
        let loops = self.loops.max(1) as f64;
        NodeActual { rows: self.rows / loops, startup_ms: self.startup_ms / loops, total_ms: self.total_ms / loops, ..self }
    }
}

/// Work of a scan over all loops. `None` where the node does not do such work, so no line is shown.
// CONTRACT
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScanCounters {
    /// Descents of a btree, or searches of another index (`Index Searches`).
    pub index_searches: Option<u64>,
    /// Rows the recheck of an index condition removed (`Rows Removed by Index Recheck`).
    pub removed_by_recheck: Option<u64>,
    /// Pairs of rows the `Join Filter` of a join removed (`Rows Removed by Join Filter`).
    pub removed_by_join_filter: Option<u64>,
    /// Workers a `Gather` started.
    pub workers_launched: Option<u64>,
    /// Heap pages a bitmap scan visits (`Heap Blocks: exact`), by PostgreSQL's page layout.
    pub heap_blocks: Option<u64>,
    /// Row ids a bitmap producer found; its output rows are ranges of them.
    pub bitmap_rows: Option<u64>,
    /// Entries of an index-only scan whose heap page PostgreSQL would have to visit, because VACUUM has not
    /// marked it all-visible or it changed since (`Heap Fetches`).
    pub heap_fetches: Option<u64>,
    /// Kilobytes PostgreSQL's hash table takes for the groups of hashed grouping (`Memory Usage`).
    pub hash_kilobytes: Option<u64>,
    /// Batches executed by hashed grouping (`Batches` / `HashAgg Batches`). Defaults to 1 when `None`.
    pub hash_batches: Option<u64>,
    /// Peak temporary disk space used by spilled hashed grouping, in KiB (`Disk Usage`). Defaults to 0 when `None`.
    pub hash_disk_kilobytes: Option<u64>,
    /// How a sort was done (`Sort Method`).
    pub sort: Option<SortReport>,
    /// Per-worker sort statistics collected from parallel workers (`Worker N:  Sort Method: ...`).
    pub worker_sorts: Vec<(usize, SortReport)>,
    /// How the batches of an incremental sort were done.
    pub incremental: Option<IncrementalReport>,
    /// The table of a hash join, which stands under its `Hash` node (`Buckets`).
    pub hash_table: Option<HashTableReport>,
    /// Rows a node keeps to return them again, or until they are needed (`Storage`).
    pub storage: Option<Space>,
    /// The cache of a `Memoize` node.
    pub cache: Option<CacheReport>,
    /// What a `MERGE` did with the rows of its input (`Tuples`).
    pub merge_tuples: Option<MergeTuples>,
}

/// The input rows of a `MERGE` by what became of them.
// CONTRACT
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MergeTuples {
    pub inserted: u64,
    pub updated: u64,
    pub deleted: u64,
    pub skipped: u64,
    /// Input rows that stopped joining under a concurrent update and ran both NOT MATCHED actions:
    /// PG counts each once more among the rows of the join (`ExecMergeMatched`).
    pub split: u64,
}

/// What a `Memoize` node did.
// CONTRACT
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CacheReport {
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub overflows: u64,
    pub kilobytes: u64,
}

/// Space PostgreSQL takes for the rows a node keeps.
// CONTRACT
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Space {
    pub disk: bool,
    pub kilobytes: u64,
}

impl Space {
    fn name(self) -> &'static str {
        if self.disk { "Disk" } else { "Memory" }
    }
}

/// PG `TuplesortMethod`.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SortMethod {
    InProgress,
    TopN,
    Quicksort,
    ExternalSort,
    ExternalMerge,
}

impl SortMethod {
    fn name(self) -> &'static str {
        match self {
            SortMethod::InProgress => "still in progress",
            SortMethod::TopN => "top-N heapsort",
            SortMethod::Quicksort => "quicksort",
            SortMethod::ExternalSort => "external sort",
            SortMethod::ExternalMerge => "external merge",
        }
    }
}

// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SortReport {
    pub method: SortMethod,
    pub space: Space,
}

/// The batches of one kind in an incremental sort (PG `IncrementalSortGroupInfo`).
// CONTRACT
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GroupsReport {
    pub groups: u64,
    /// The methods used, in the order of [`GroupsReport::METHODS`].
    methods: [bool; 5],
    /// Kilobytes over all batches and of the largest one, in memory and on disk.
    memory: (u64, u64),
    disk: (u64, u64),
}

impl GroupsReport {
    const METHODS: [SortMethod; 5] =
        [SortMethod::InProgress, SortMethod::TopN, SortMethod::Quicksort, SortMethod::ExternalSort, SortMethod::ExternalMerge];

    /// Count another batch. How it was sorted is not known where the size of a row is not.
    pub fn note(&mut self, sort: Option<SortReport>) {
        self.groups += 1;
        let Some(SortReport { method, space }) = sort else { return };
        for (used, known) in self.methods.iter_mut().zip(Self::METHODS) {
            *used |= known == method;
        }
        let of = if space.disk { &mut self.disk } else { &mut self.memory };
        *of = (of.0 + space.kilobytes, of.1.max(space.kilobytes));
    }

    /// PG `show_incremental_sort_group_info`.
    fn prop(&self, label: &str, text: bool) -> Option<Prop> {
        if self.groups == 0 {
            return None;
        }
        let used = self.methods.iter().zip(Self::METHODS).filter(|(used, _)| **used);
        let methods: Vec<String> = used.map(|(_, m)| m.name().to_string()).collect();
        let spaces = [(false, self.memory), (true, self.disk)].into_iter().filter(|(_, space)| space.1 > 0);
        let spaces = spaces.map(|(disk, (all, most))| (Space { disk, kilobytes: 0 }.name(), all / self.groups, most));
        let value = if text {
            let several = if methods.len() > 1 { "s" } else { "" };
            let mut line = format!("{}  Sort Method{several}: {}", self.groups, methods.join(", "));
            for (name, average, most) in spaces {
                line.push_str(&format!("  Average {name}: {average}kB  Peak {name}: {most}kB"));
            }
            PropValue::Text(line)
        } else {
            let mut all = vec![int_prop("Group Count", self.groups), Prop { key: "Sort Methods Used".to_string(), value: PropValue::List(methods) }];
            for (name, average, most) in spaces {
                let sizes = vec![int_prop("Average Sort Space Used", average), int_prop("Peak Sort Space Used", most)];
                all.push(Prop { key: format!("Sort Space {name}"), value: PropValue::Group(sizes) });
            }
            PropValue::Group(all)
        };
        Some(Prop { key: format!("{label} Groups"), value })
    }
}

/// The batches of an incremental sort that were sorted by all keys, and those of rows equal on the presorted ones.
// CONTRACT
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct IncrementalReport {
    pub full: GroupsReport,
    pub prefix: GroupsReport,
}

/// PG `HashInstrumentation`: the most of each over all builds. `first_*`: as planned.
// CONTRACT
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HashTableReport {
    pub buckets: u64,
    pub first_buckets: u64,
    pub batches: u64,
    pub first_batches: u64,
    pub kilobytes: u64,
    /// Rows put into it, over all builds.
    pub rows: u64,
    pub builds: u64,
}

impl HashTableReport {
    /// With the next build of the same join.
    pub fn and(self, next: HashTableReport) -> HashTableReport {
        HashTableReport {
            buckets: self.buckets.max(next.buckets),
            first_buckets: self.first_buckets.max(next.first_buckets),
            batches: self.batches.max(next.batches),
            first_batches: self.first_batches.max(next.first_batches),
            kilobytes: self.kilobytes.max(next.kilobytes),
            rows: self.rows + next.rows,
            builds: self.builds + next.builds,
        }
    }

    fn props(self, text: bool) -> Vec<Prop> {
        if !text {
            return vec![
                int_prop("Hash Buckets", self.buckets),
                int_prop("Original Hash Buckets", self.first_buckets),
                int_prop("Hash Batches", self.batches),
                int_prop("Original Hash Batches", self.first_batches),
                int_prop("Peak Memory Usage", self.kilobytes),
            ];
        }
        let HashTableReport { buckets, first_buckets, batches, first_batches, kilobytes, .. } = self;
        let grown = buckets != first_buckets || batches != first_batches;
        let was = |n: u64| if grown { format!(" (originally {n})") } else { String::new() };
        let (buckets, batches) = (format!("{buckets}{}", was(first_buckets)), format!("{batches}{}", was(first_batches)));
        vec![text_prop("Buckets", format!("{buckets}  Batches: {batches}  Memory Usage: {kilobytes}kB"))]
    }
}

fn int_prop(key: &str, n: u64) -> Prop {
    Prop { key: key.to_string(), value: PropValue::Int(i64::try_from(n).unwrap_or(i64::MAX)) }
}

fn text_prop(key: &str, value: String) -> Prop {
    Prop { key: key.to_string(), value: PropValue::Text(value) }
}

/// What the rendering shows of the session besides the plan itself.
#[derive(Clone, Debug, Default)]
pub struct ExplainSession {
    /// The planner switches the plan was made with: a node of a kind that is switched off was used for
    /// want of an alternative and is marked `Disabled`.
    pub planner: PlanOptions,
    /// `EXPLAIN (SETTINGS)`: planner-relevant parameters that differ from their built-in defaults, with
    /// their `SHOW` values.
    pub settings: Vec<(String, String)>,
    /// The identifier of the statement, which `VERBOSE` shows while `compute_query_id` is `on`.
    pub query_id: Option<i64>,
    /// What planning took, for `BUFFERS` and `MEMORY`.
    pub planning: PlanningUsage,
    /// `track_io_timing`: show the time spent on the file.
    pub io_timing: bool,
}

/// What planning a statement took.
#[derive(Clone, Copy, Debug, Default)]
pub struct PlanningUsage {
    /// Shown with `SUMMARY`, with and without `ANALYZE`.
    pub ms: f64,
    pub buffers: IoCounts,
    /// Set with `MEMORY`.
    pub memory: Option<MemoryUse>,
}

/// Render the plan (module docs). Dispatches on `options.format`.
pub fn render(plan: &Plan, options: &ExplainOptions, session: &ExplainSession) -> Result<Vec<String>> {
    build_and_emit(plan, options, session, None)
}

/// Render with ANALYZE actuals (`(actual time=0.010..0.020 rows=5 loops=1)` appended after the cost
/// annotation; `Planning Time:` / `Execution Time:` footer lines).
pub fn render_analyze(
    plan: &Plan,
    options: &ExplainOptions,
    session: &ExplainSession,
    actual: &ActualStats,
) -> Result<Vec<String>> {
    build_and_emit(plan, options, session, Some(actual))
}

// ---------------------------------------------------------------------------------------------
// Tree model shared by the text, JSON and YAML writers.
// ---------------------------------------------------------------------------------------------

/// One rendered node (a plan node, the synthetic `Hash` wrapper, or a sub-plan / CTE block root).
struct TNode {
    /// First line of the node without the `->` prefix (`node_label`); empty when labels are not needed.
    label: String,
    /// JSON `Node Type`.
    node_type: String,
    /// Extra JSON keys (`Strategy`, `Partial Mode`, `Operation` before `Parent Relationship` and flags; `Join Type`, `Relation Name`, `Alias`, ... after `Async Capable`), in order.
    extra: Vec<(&'static str, Val)>,
    /// `""` for the root; `Outer`, `Inner`, `Member` for children; `InitPlan` / `SubPlan` for blocks.
    rel: &'static str,
    /// Block heading (`InitPlan 2`, `SubPlan 1`, `CTE x`) for sub-plan / CTE blocks.
    heading: Option<String>,
    cost: Option<Estimate>,
    actual: Option<NodeActual>,
    /// The participants of a parallel plan share the work of the node.
    aware: bool,
    /// The planner had to use a node of a kind that is switched off.
    disabled: bool,
    /// Tables that are changed instead of the one the statement names, which is the head of their tree.
    members: Vec<String>,
    props: Vec<Prop>,
    /// Per-worker sort instrumentation emitted under `"Workers"` in non-text formats.
    worker_sorts: Vec<(usize, SortReport)>,
    children: Vec<TNode>,
}

/// Structured value for the JSON and YAML writers (keys keep their output order).
#[derive(Clone, Debug)]
enum Val {
    Str(String),
    /// Pre-formatted number or `true`-less literal (digits already rounded as PG does).
    Num(String),
    Bool(bool),
    Arr(Vec<Val>),
    Obj(Vec<(String, Val)>),
    /// A group that was opened and got no member (PG `ExplainOpenGroup` / `ExplainCloseGroup`).
    EmptyGroup,
}

fn vstr(s: &str) -> Val {
    Val::Str(s.to_string())
}

fn vnum(x: f64, digits: usize) -> Val {
    if x.is_finite() {
        Val::Num(format!("{:.*}", digits, x))
    } else {
        Val::Num("null".to_string())
    }
}

fn build_and_emit(
    plan: &Plan,
    options: &ExplainOptions,
    session: &ExplainSession,
    actual: Option<&ActualStats>,
) -> Result<Vec<String>> {
    let (first_nodes, cte_first_nodes) = actual.map(|_| first_nodes(plan)).unwrap_or_default();
    let mut builder = Builder {
        plan,
        opts: options,
        session,
        actual,
        want_labels: options.format == ExplainFormat::Text,
        next_index: 0,
        first_nodes,
        cte_first_nodes,
        hidden: None,
        aware: Vec::new(),
        printed: vec![false; plan.subplans.len()],
        cte_printed: vec![false; plan.ctes.len()],
        below_top: Default::default(),
        inherited: Vec::new(),
    };
    let root = builder.build_root()?;
    match options.format {
        ExplainFormat::Text => {
            let mut lines = Vec::new();
            text_node(&mut lines, &root, None, options);
            if options.settings && !session.settings.is_empty() {
                let list: Vec<String> = session.settings.iter().map(|(name, value)| format!("{name} = '{value}'")).collect();
                lines.push(format!("Settings: {}", list.join(", ")));
            }
            if let Some(id) = session.query_id.filter(|_| options.verbose) {
                lines.push(format!("Query Identifier: {id}"));
            }
            let mut planning = Vec::new();
            if options.buffers {
                planning.extend(buffer_lines(session.planning.buffers, session.io_timing).map(|(k, v)| format!("{k}: {v}")));
            }
            if let Some(m) = session.planning.memory {
                planning.push(format!("Memory: used={}kB  allocated={}kB", m.used.div_ceil(1024), m.allocated.div_ceil(1024)));
            }
            if !planning.is_empty() {
                lines.push("Planning:".to_string());
                lines.extend(planning.into_iter().map(|line| format!("  {line}")));
            }
            if options.summary {
                lines.push(format!("Planning Time: {:.3} ms", session.planning.ms));
            }
            if let Some(a) = actual {
                lines.extend(a.triggers.triggers.iter().map(|t| t.line(options, a.triggers.name_tables)));
                if let (Some(format), Some(s)) = (options.serialize, a.serialization) {
                    let time = if options.timing { format!("time={:.3} ms  ", s.time_ms) } else { String::new() };
                    lines.push(format!(
                        "Serialization: {time}output={}kB  format={}",
                        s.bytes.div_ceil(1024),
                        serialize_name(format)
                    ));
                }
                if options.summary {
                    lines.push(format!("Execution Time: {:.3} ms", a.execution_ms));
                }
            }
            Ok(lines)
        }
        ExplainFormat::Json => {
            let doc = Val::Arr(vec![Val::Obj(top_entries(&root, options, session, actual))]);
            let mut s = String::new();
            json_write(&doc, 0, &mut s);
            Ok(s.split('\n').map(str::to_string).collect())
        }
        ExplainFormat::Yaml => {
            let mut lines = Vec::new();
            yaml_obj(&top_entries(&root, options, session, actual), 2, Some("- "), &mut lines);
            Ok(lines)
        }
        ExplainFormat::Xml => {
            let mut lines = vec!["<explain xmlns=\"http://www.postgresql.org/2009/explain\">".to_string()];
            xml_element("Query", &Val::Obj(top_entries(&root, options, session, actual)), 2, &mut lines);
            lines.push("</explain>".to_string());
            Ok(lines)
        }
    }
}

#[cfg(test)]
#[path = "explain_fmt_tests_a.rs"]
mod tests;

#[cfg(test)]
#[path = "explain_fmt_tests_b.rs"]
mod string_list_tests;

#[cfg(test)]
#[path = "explain_fmt_tests_c.rs"]
mod string_list_tests_more;
