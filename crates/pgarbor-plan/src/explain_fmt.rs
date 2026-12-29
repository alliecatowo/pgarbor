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
use crate::explain::{ATTACH_CTES_PROP, HASH_OUTPUT, HAS_GROUPING_PROP};
use pgarbor_common::iocounts::IoCounts;
use pgarbor_common::memcount::MemoryUse;
use pgarbor_sql::ir::SubLinkKind;
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_sql::ir::{BoundExpr, ExplainFormat, ExplainOptions, ExplainSerialize, ExprKind, FrameBound};

use crate::context::PlanOptions;
use crate::explain::node_label;
use crate::plan::{
    SubPlanDef,
    AggSplit, AggStrategy, CteBodyPlan, DistinctStrategy, Estimate, JoinType, KeyEq, ModifyOp, NodeKind, Plan, PlanNode,
    Prop, PropValue, ScanDirection, SetOpCmd, ShownProject, TableRef, TidTest,
};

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

/// `Sort Method` and `Storage`, which stand behind everything else.
fn space_props(scan: &ScanCounters, text: bool) -> Vec<Prop> {
    let mut props = Vec::new();
    if let Some(SortReport { method, space }) = scan.sort {
        if text {
            props.push(text_prop("Sort Method", format!("{}  {}: {}kB", method.name(), space.name(), space.kilobytes)));
        } else {
            props.push(text_prop("Sort Method", method.name().to_string()));
            props.push(int_prop("Sort Space Used", space.kilobytes));
            props.push(text_prop("Sort Space Type", space.name().to_string()));
        }
    }
    if text {
        for &(worker, SortReport { method, space }) in &scan.worker_sorts {
            if method == SortMethod::InProgress {
                continue;
            }
            props.push(text_prop(
                &format!("Worker {worker}"),
                format!(" Sort Method: {}  {}: {}kB", method.name(), space.name(), space.kilobytes),
            ));
        }
    }
    if let Some(IncrementalReport { full, prefix }) = scan.incremental {
        props.extend(full.prop("Full-sort", text));
        props.extend(prefix.prop("Pre-sorted", text));
    }
    if let Some(CacheReport { hits, misses, evictions, overflows, kilobytes }) = scan.cache {
        if text {
            let rest = format!("Evictions: {evictions}  Overflows: {overflows}  Memory Usage: {kilobytes}kB");
            props.push(text_prop("Hits", format!("{hits}  Misses: {misses}  {rest}")));
        } else {
            props.push(int_prop("Cache Hits", hits));
            props.push(int_prop("Cache Misses", misses));
            props.push(int_prop("Cache Evictions", evictions));
            props.push(int_prop("Cache Overflows", overflows));
            props.push(int_prop("Peak Memory Usage", kilobytes));
        }
    }
    if let Some(space) = scan.storage {
        if text {
            props.push(text_prop("Storage", format!("{}  Maximum Storage: {}kB", space.name(), space.kilobytes)));
        } else {
            props.push(text_prop("Storage", space.name().to_string()));
            props.push(int_prop("Maximum Storage", space.kilobytes));
        }
    }
    props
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

fn serialize_name(format: ExplainSerialize) -> &'static str {
    match format {
        ExplainSerialize::Text => "text",
        ExplainSerialize::Binary => "binary",
    }
}

/// Entries of the single top-level object: `Plan`, `Settings`, then the footer keys (ANALYZE only).
fn top_entries(
    root: &TNode,
    options: &ExplainOptions,
    session: &ExplainSession,
    actual: Option<&ActualStats>,
) -> Vec<(String, Val)> {
    let mut top = vec![("Plan".to_string(), node_val(root, options))];
    if options.settings {
        let entries = session.settings.iter().map(|(name, value)| (name.clone(), vstr(value))).collect();
        top.push(("Settings".to_string(), Val::Obj(entries)));
    }
    if let Some(id) = session.query_id.filter(|_| options.verbose) {
        top.push(("Query Identifier".to_string(), vnum(id as f64, 0)));
    }
    let mut planning = Vec::new();
    if options.buffers {
        planning.extend(buffer_entries(session.planning.buffers, session.io_timing));
    }
    if let Some(m) = session.planning.memory {
        planning.push(("Memory Used".to_string(), vnum(m.used.div_ceil(1024) as f64, 0)));
        planning.push(("Memory Allocated".to_string(), vnum(m.allocated.div_ceil(1024) as f64, 0)));
    }
    if !planning.is_empty() {
        top.push(("Planning".to_string(), Val::Obj(planning)));
    }
    if options.summary {
        top.push(("Planning Time".to_string(), vnum(session.planning.ms, 3)));
    }
    if let Some(a) = actual {
        let triggers: Vec<Val> = a.triggers.triggers.iter().map(|t| t.entries(options)).collect();
        top.push(("Triggers".to_string(), if triggers.is_empty() { Val::EmptyGroup } else { Val::Arr(triggers) }));
        if let (Some(format), Some(s)) = (options.serialize, a.serialization) {
            let mut entries = Vec::new();
            if options.timing {
                entries.push(("Time".to_string(), vnum(s.time_ms, 3)));
            }
            // PG rounds the volume up to whole kilobytes.
            entries.push(("Output Volume".to_string(), vnum(s.bytes.div_ceil(1024) as f64, 0)));
            entries.push(("Format".to_string(), vstr(serialize_name(format))));
            // Serializing reads no pages.
            if options.buffers {
                entries.extend(buffer_entries(IoCounts::default(), session.io_timing));
            }
            top.push(("Serialization".to_string(), Val::Obj(entries)));
        }
        // PG: `Execution Time` is printed only with SUMMARY on (`es->summary && es->analyze`).
        if options.summary {
            top.push(("Execution Time".to_string(), vnum(a.execution_ms, 3)));
        }
    }
    top
}

// ---------------------------------------------------------------------------------------------
// Building the tree
// ---------------------------------------------------------------------------------------------

/// Actuals of `Project` and `Filter` nodes, which are shown as part of the node below them.
#[derive(Clone)]
struct Hidden {
    /// Of the uppermost one.
    result: NodeActual,
    filters: bool,
}

impl Hidden {
    /// The actuals of the node below, which returns what the hidden nodes do.
    fn over(self, node: NodeActual) -> NodeActual {
        let NodeActual { rows, loops, startup_ms, total_ms, buffers, .. } = self.result;
        let removed_by_filter = match node.removed_by_filter {
            removed if self.filters => Some(removed.unwrap_or(0.0) + (node.rows - rows).max(0.0)),
            removed => removed,
        };
        NodeActual { rows, loops, startup_ms, total_ms, removed_by_filter, scan: node.scan, buffers }
    }
}

struct Builder<'a> {
    plan: &'a Plan,
    opts: &'a ExplainOptions,
    session: &'a ExplainSession,
    actual: Option<&'a ActualStats>,
    /// Labels come from `node_label` only for the text format.
    want_labels: bool,
    /// Index of the next node in the actuals: pre-order over the main tree, each sub-plan and each CTE.
    next_index: usize,
    /// Where each sub-plan starts in the actuals (`first_nodes`); empty without them.
    first_nodes: Vec<usize>,
    /// Where each CTE starts in the actuals (`first_nodes`); empty without them.
    cte_first_nodes: Vec<usize>,
    /// The nodes right above the next one that are not shown.
    hidden: Option<Hidden>,
    /// The nodes the participants of a `Gather` shown above them share the work of.
    aware: Vec<*const PlanNode>,
    /// Sub-plans already rendered (each is printed once, under the first node that owns it).
    printed: Vec<bool>,
    /// CTEs already rendered (each is printed once, under its owning `BindCtes` node or root).
    cte_printed: Vec<bool>,
    /// Nodes under the top node of their query level, which prints their init plans.
    below_top: std::collections::HashSet<*const PlanNode>,
    /// Sub-plans that the new values of an UPDATE compute in its input: the input owns them, as PG's target list does.
    inherited: Vec<u32>,
}

impl<'a> Builder<'a> {
    /// Root node, the CTE blocks, and every sub-plan no node of the tree references (so nothing is lost).
    fn build_root(&mut self) -> Result<TNode> {
        let plan = self.plan;
        let mut root = self.build_node(&plan.root, "", None)?;
        let mut root_inits = Vec::new();
        let mut arrows = Vec::new();
        let mut root_subs = Vec::new();
        for child in root.children.drain(..) {
            let rel = child.rel;
            match rel {
                "InitPlan" => root_inits.push(child),
                "SubPlan" => root_subs.push(child),
                _ => arrows.push(child),
            }
        }
        let mut cte_blocks = Vec::new();
        for id in 0..plan.ctes.len() {
            if let Some(block) = self.cte_block(id)? {
                cte_blocks.push(block);
            }
        }
        let mut fb_inits = Vec::new();
        let mut fb_subs = Vec::new();
        for id in 0..plan.subplans.len() {
            if plan.subplans[id].n_params > 0 {
                continue;
            }
            if let Some(block) = self.subplan_block(id)? {
                if block.rel == "InitPlan" {
                    fb_inits.push(block);
                } else {
                    fb_subs.push(block);
                }
            }
        }
        if !fb_inits.is_empty() {
            root_inits.append(&mut fb_inits);
            root_inits.sort_by_key(|b| {
                b.heading
                    .as_deref()
                    .and_then(|h| h.strip_prefix("InitPlan "))
                    .and_then(|n| n.parse::<usize>().ok())
                    .unwrap_or(usize::MAX)
            });
        }
        let mut children = cte_blocks;
        children.append(&mut root_inits);
        children.append(&mut arrows);
        children.append(&mut root_subs);
        children.append(&mut fb_subs);
        root.children = children;
        Ok(root)
    }

    /// Block for CTE `id`, or `None` when it was already printed.
    fn cte_block(&mut self, id: usize) -> Result<Option<TNode>> {
        let cte = self.plan.ctes.get(id).ok_or_else(|| {
            PgError::new(SqlState::INTERNAL_ERROR, format!("EXPLAIN: CTE {} is not defined", id))
        })?;
        if self.cte_printed[id] {
            return Ok(None);
        }
        self.cte_printed[id] = true;
        let first = self.cte_first_nodes.get(id).copied().unwrap_or(0);
        let next = std::mem::replace(&mut self.next_index, first);
        let heading = format!("CTE {}", cte.name);
        let block = match &cte.body {
            CteBodyPlan::Query(n) | CteBodyPlan::Modify(n) => {
                self.build_node(n, "InitPlan", Some(heading))?
            }
            CteBodyPlan::Recursive { non_recursive, recursive, .. } => {
                let actual = self.next_actual();
                let first = self.build_node(non_recursive, "Outer", None)?;
                let second = self.build_node(recursive, "Inner", None)?;
                let text = self.opts.format == ExplainFormat::Text;
                let worker_sorts = actual.as_ref().map(|a| a.scan.worker_sorts.clone()).unwrap_or_default();
                let props = actual.as_ref().map(|a| space_props(&a.scan, text)).unwrap_or_default();
                TNode {
                    label: "Recursive Union".to_string(),
                    node_type: "Recursive Union".to_string(),
                    extra: Vec::new(),
                    rel: "InitPlan",
                    heading: Some(heading),
                    cost: first.cost.is_some().then(|| crate::initplans::cte_estimate(&cte.body)),
                    actual: actual.map(NodeActual::per_loop),
                    aware: false,
                    disabled: false,
                    members: Vec::new(),
                    props,
                    worker_sorts,
                    children: vec![first, second],
                }
            }
        };
        self.next_index = next;
        Ok(Some(block))
    }

    /// Block for sub-plan `id`, or `None` when it was already printed.
    fn subplan_block(&mut self, id: usize) -> Result<Option<TNode>> {
        let plan = self.plan;
        let body = plan.subplans.get(id).ok_or_else(|| {
            PgError::new(SqlState::INTERNAL_ERROR, format!("EXPLAIN: sub-plan {} is not defined", id))
        })?;
        if self.printed[id] {
            return Ok(None);
        }
        self.printed[id] = true;
        let first = self.first_node(id);
        let next = std::mem::replace(&mut self.next_index, first);
        let block = if shown_as_init_plan(body) {
            self.build_node(&body.plan, "InitPlan", Some(format!("InitPlan {}", body.plan_num + 1)))
        } else {
            self.build_node(&body.plan, "SubPlan", Some(format!("SubPlan {}", body.plan_num + 1)))
        };
        self.next_index = next;
        block.map(Some)
    }

    /// Index in the actuals of the first node of sub-plan `id`; one past the last sub-plan for the CTEs.
    fn first_node(&self, id: usize) -> usize {
        self.first_nodes.get(id).copied().unwrap_or(0)
    }

    /// The actuals of the node that comes next in their order.
    fn next_actual(&mut self) -> Option<NodeActual> {
        self.next_index += 1;
        self.actual.and_then(|stats| stats.nodes.get(self.next_index - 1).cloned())
    }

    /// Correlated sub-plans in the new values of an UPDATE, which PG evaluates in the input of the ModifyTable (its target
    /// list); the input shows them. Init plans stay with the ModifyTable.
    fn input_subplans(&self, node: &PlanNode) -> Vec<u32> {
        let NodeKind::ModifyTable(m) = &node.kind else { return Vec::new() };
        let Some(update) = &m.update else { return Vec::new() };
        let mut ids = Vec::new();
        for (_, e) in &update.assignments {
            e.walk(&mut |x: &BoundExpr| {
                if let ExprKind::SubPlan(sp) = &x.kind {
                    ids.push(sp.plan_id);
                }
                true
            });
        }
        ids.retain(|id| self.plan.subplans.get(*id as usize).is_some_and(|d| !d.is_initplan));
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// Sub-plan IDs referenced only by a `HashJoin`'s `inner_keys` (evaluated inside its `Hash` child).
    fn hash_subplans(&self, node: &PlanNode) -> Vec<u32> {
        let NodeKind::HashJoin(h) = &node.kind else { return Vec::new() };
        let collect = |exprs: &[BoundExpr], out: &mut Vec<u32>| {
            for e in exprs {
                e.walk(&mut |x: &BoundExpr| {
                    if let ExprKind::SubPlan(sp) = &x.kind {
                        out.push(sp.plan_id);
                    }
                    true
                });
            }
        };
        let mut inner_ids = Vec::new();
        collect(&h.inner_keys, &mut inner_ids);
        let mut outer_ids = Vec::new();
        collect(&h.outer_keys, &mut outer_ids);
        if let Some(q) = &h.qual {
            collect(std::slice::from_ref(q), &mut outer_ids);
        }
        inner_ids.retain(|id| {
            !outer_ids.contains(id)
                && self.plan.subplans.get(*id as usize).is_some_and(|d| !d.is_initplan)
        });
        inner_ids.sort_unstable();
        inner_ids.dedup();
        inner_ids
    }

    /// Non-initplan sub-plan IDs from `MergeSpec::on_condition` that are also referenced inside
    /// `ModifyTable`'s input subtree (so the input join node renders them instead of `Merge`).
    fn merge_on_subplans(&self, node: &PlanNode) -> Vec<u32> {
        let NodeKind::ModifyTable(m) = &node.kind else { return Vec::new() };
        let Some(mg) = &m.merge else { return Vec::new() };
        let Some(on) = &mg.on_condition else { return Vec::new() };
        let mut on_ids = Vec::new();
        on.walk(&mut |x: &BoundExpr| {
            if let ExprKind::SubPlan(sp) = &x.kind {
                on_ids.push(sp.plan_id);
            }
            true
        });
        if on_ids.is_empty() {
            return Vec::new();
        }
        let mut input_ids = Vec::new();
        collect_subtree_subplans(&m.input, &mut input_ids);
        on_ids.retain(|id| {
            input_ids.contains(id)
                && self.plan.subplans.get(*id as usize).is_some_and(|d| !shown_as_init_plan(d))
        });
        on_ids.sort_unstable();
        on_ids.dedup();
        on_ids
    }

    /// Sub-plan blocks owned by `node` (referenced by its own expressions): initplans, correlated subplans.
    fn owned_blocks(&mut self, node: &PlanNode) -> Result<(Vec<TNode>, Vec<TNode>)> {
        let mut inits = Vec::new();
        let mut subs = Vec::new();
        if let NodeKind::BindCtes(b) = &node.kind {
            for bind in &b.binds {
                if let Some(block) = self.cte_block(bind.cte_id as usize)? {
                    inits.push(block);
                }
            }
        }
        for prop in &node.props {
            if prop.key == ATTACH_CTES_PROP
                && let PropValue::List(items) = &prop.value
            {
                for s in items {
                    if let Ok(id) = s.parse::<usize>()
                        && let Some(block) = self.cte_block(id)?
                    {
                        inits.push(block);
                    }
                }
            }
        }
        let mut ids = owned_subplan_ids(node);
        // The sub-plans of the new values belong to the input of the UPDATE (see `input_subplans`),
        // those of a HashJoin's inner_keys belong to its synthetic `Hash` child, and those of a
        // MergeSpec::on_condition present in the input join belong to that join node.
        let moved = self.input_subplans(node);
        let hash_moved = self.hash_subplans(node);
        let merge_on_moved = self.merge_on_subplans(node);
        ids.retain(|id| !moved.contains(id) && !hash_moved.contains(id) && !merge_on_moved.contains(id));
        ids.extend(std::mem::take(&mut self.inherited));
        // For `UPDATE` on nested `security_barrier` views (bug #17972), an outer view's `InitPlan`
        // may be pushed into the inner view's `Subquery Scan` as a gated `Filter`. Collect target
        // OIDs so `same_query_level` can hoist that `InitPlan` onto `Update` without hoisting
        // `OFFSET 0` subquery `InitPlan`s.
        let barrier_targets: Vec<pgarbor_common::Oid> = match &node.kind {
            NodeKind::ModifyTable(m) if !self.plan.view_access.is_empty() => {
                std::iter::once(m.target.table.oid)
                    .chain(m.target.members.iter().map(|mem| mem.table.oid))
                    .collect()
            }
            _ => Vec::new(),
        };
        // PG `SS_attach_initplans`: the top node of a query level has the init plans of the whole level.
        if !self.below_top.contains(&std::ptr::from_ref(node)) {
            let under = |parent| PlanNode::children(parent).into_iter().map(move |child| (parent, child));
            let mut level: Vec<(&PlanNode, &PlanNode)> = under(node).collect();
            let mut extra_inits = Vec::new();
            let is_init = |id: &u32| self.plan.subplans.get(*id as usize).is_some_and(shown_as_init_plan);
            while let Some((parent, below)) = level.pop() {
                if !same_query_level(parent, below) {
                    if let Some(gate) = barrier_view_gate_node(parent, node.level, &barrier_targets)
                        .or_else(|| barrier_view_gate_node(below, node.level, &barrier_targets))
                    {
                        self.below_top.insert(std::ptr::from_ref(gate));
                        extra_inits.extend(owned_subplan_ids(gate).into_iter().filter(is_init));
                    }
                    continue;
                }
                // PG `select_parallel:1217`: keep `InitPlan`s on each `Gather` child of an `Append`
                // instead of hoisting them above the `Append` onto an enclosing `Sort`.
                if matches!(parent.kind, NodeKind::Append(_)) && matches!(below.kind, NodeKind::Gather(_)) {
                    continue;
                }
                // PG `partition_prune:4371`: keep distinct uncorrelated `InitPlan`s attached to
                // their own inner `Append` inside a nested `Parallel Append` rather than hoisting
                // both onto `Gather` (since `setrefs::finalize` clears `PlanNode::level` to 0).
                if let NodeKind::Append(outer) = &parent.kind
                    && crate::optimizer::parallel_append_agg::nested_append_has_distinct_initplans(&self.plan.subplans, outer)
                {
                    continue;
                }
                self.below_top.insert(std::ptr::from_ref(below));
                extra_inits.extend(owned_subplan_ids(below).into_iter().filter(is_init));
                level.extend(under(below));
            }
            extra_inits.sort_unstable();
            extra_inits.dedup();
            for id in extra_inits {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        // Keep `InitPlan`s sorted by id while preserving `Merge` action `SubPlan` order
        // (PG `ExecInitMerge` initializes `action->qual` before `action->targetList`).
        if !matches!(&node.kind, NodeKind::ModifyTable(m) if m.merge.is_some()) {
            ids.sort_unstable();
            ids.dedup();
        }
        for id in ids {
            if let Some(block) = self.subplan_block(id as usize)? {
                if block.rel == "InitPlan" {
                    inits.push(block);
                } else {
                    subs.push(block);
                }
            }
        }
        Ok((inits, subs))
    }

    fn build_node(&mut self, node: &PlanNode, rel: &'static str, heading: Option<String>) -> Result<TNode> {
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
                hash.push(Prop { key: "Batches".to_string(), value: PropValue::Text(line) })
            }
            Some(n) => {
                hash.extend([int("HashAgg Batches", batches), int("Peak Memory Usage", n), int("Disk Usage", disk_kb)])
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

/// Whether nodes of this kind are switched off by an `enable_*` parameter.
pub(crate) fn is_disabled(kind: &NodeKind, on: &PlanOptions) -> bool {
    match kind {
        NodeKind::SeqScan(s) => match &s.tid {
            Some(tid) => !tid.tests.contains(&TidTest::Current) && !on.enable_tidscan,
            None => s.sample.is_none() && !on.enable_seqscan,
        },
        NodeKind::VirtualScan(s) => s.sample.is_none() && !on.enable_seqscan,
        NodeKind::IndexScan(_) => !on.enable_indexscan,
        NodeKind::BitmapHeapScan(_) => !on.enable_bitmapscan,
        NodeKind::NestedLoop(_) => !on.enable_nestloop,
        NodeKind::HashJoin(_) => !on.enable_hashjoin,
        NodeKind::MergeJoin(_) => !on.enable_mergejoin,
        NodeKind::Aggregate(a) => matches!(a.strategy, AggStrategy::Hashed) && !on.enable_hashagg,
        NodeKind::Distinct(d) => matches!(d.strategy, DistinctStrategy::Hashed) && !on.enable_hashagg,
        NodeKind::SetOp(s) => !s.sorted && !on.enable_hashagg,
        NodeKind::Sort(s) => s.presorted == 0 && !on.enable_sort,
        NodeKind::Materialize(_) => !on.enable_material,
        NodeKind::Memoize(_) => !on.enable_memoize,
        _ => false,
    }
}

fn join_name(join: JoinType) -> &'static str {
    match join {
        JoinType::Inner => "Inner",
        JoinType::Left => "Left",
        JoinType::Right => "Right",
        JoinType::Full => "Full",
        JoinType::Semi => "Semi",
        JoinType::Anti => "Anti",
        JoinType::RightSemi => "Right Semi",
        JoinType::RightAnti => "Right Anti",
    }
}

fn table_extra(table: &TableRef, verbose: bool) -> Vec<(&'static str, Val)> {
    let mut x = vec![("Relation Name", vstr(&table.name))];
    if verbose {
        x.push(("Schema", vstr(crate::explain::schema_shown(&table.schema))));
    }
    x.push(("Alias", vstr(&table.alias)));
    x
}

/// The scans and Appends that the participants above `node` share out.
fn parallel_aware(node: &PlanNode, found: &mut Vec<*const PlanNode>) {
    match &node.kind {
        NodeKind::SeqScan(_) | NodeKind::IndexScan(_) | NodeKind::BitmapHeapScan(_) => found.push(node),
        NodeKind::Append(_) => {
            found.push(node);
            node.children().into_iter().for_each(|c| parallel_aware(c, found));
        }
        NodeKind::HashJoin(n) => {
            if n.parallel {
                found.push(node);
                parallel_aware(&n.inner, found);
            }
            parallel_aware(&n.outer, found);
        }
        NodeKind::NestedLoop(n) => parallel_aware(&n.outer, found),
        NodeKind::MergeJoin(n) => parallel_aware(&n.left, found),
        NodeKind::Aggregate(a) if a.split != AggSplit::Partial => {}
        _ => node.children().into_iter().for_each(|c| parallel_aware(c, found)),
    }
}

fn appends_below(node: &PlanNode, found: &mut Vec<*const PlanNode>) {
    if matches!(node.kind, NodeKind::Append(_)) {
        found.push(node);
    }
    node.children().into_iter().for_each(|child| appends_below(child, found));
}

fn hidden_node() -> PgError {
    PgError::new(SqlState::INTERNAL_ERROR, "EXPLAIN: a hidden plan node reached the renderer")
}

/// The child that replaces a hidden (`Project` / `Filter`) node.
fn hidden_input(kind: &NodeKind) -> Option<&PlanNode> {
    match kind {
        NodeKind::Project(p) if p.shown.is_none() => Some(&p.input),
        NodeKind::Filter(f) if !f.gate => Some(&f.input),
        NodeKind::Gather(g) if g.hidden => Some(&g.input),
        NodeKind::BindCtes(b) => Some(&b.input),
        _ => None,
    }
}

/// Every expression stored directly in a node (not in its children, not inside sub-plan bodies).
fn node_exprs(kind: &NodeKind) -> Vec<&BoundExpr> {
    let mut v: Vec<&BoundExpr> = Vec::new();
    match kind {
        NodeKind::Gather(_) => {}
        NodeKind::Result(n) => {
            v.extend(n.exprs.iter());
            v.extend(n.one_time_filter.iter());
        }
        NodeKind::SeqScan(n) => {
            v.extend(n.sample.iter().flat_map(|s| s.exprs()));
            v.extend(n.filter.iter());
        }
        NodeKind::IndexScan(n) => {
            for k in &n.bounds.eq {
                match k {
                    KeyEq::Value(e) | KeyEq::AnyOf(e) => v.push(e),
                    KeyEq::IsNull => {}
                }
            }
            if let Some(r) = &n.bounds.lower {
                v.push(&r.value);
            }
            if let Some(r) = &n.bounds.upper {
                v.push(&r.value);
            }
            v.extend(n.method.iter().flat_map(|m| m.values()));
            v.extend(n.index_cond.iter());
            v.extend(n.method.iter().flat_map(|m| &m.order_by));
            v.extend(n.filter.iter());
        }
        NodeKind::BitmapHeapScan(n) => {
            v.extend(n.recheck.iter());
            v.extend(n.filter.iter());
        }
        NodeKind::BitmapIndexScan(n) => {
            v.extend(n.probes.iter().filter_map(|p| p.test.value()));
            v.extend(n.bounds.iter().flat_map(|b| b.values()));
        }
        NodeKind::BitmapAnd(_) | NodeKind::BitmapOr(_) => {}
        NodeKind::ForeignScan(s) => v.extend(s.filter.iter()),
        NodeKind::VirtualScan(n) => {
            v.extend(n.sample.iter().flat_map(|s| s.exprs()));
            for (_, e) in n.eq_filters.iter() {
                v.push(e);
            }
            v.extend(n.filter.iter());
        }
        NodeKind::ValuesScan(n) => {
            for row in &n.rows {
                v.extend(row.iter());
            }
            v.extend(n.filter.iter());
        }
        NodeKind::FunctionScan(n) => {
            for f in &n.funcs {
                v.push(&f.expr);
            }
            v.extend(n.filter.iter());
        }
        NodeKind::CteScan(n) => v.extend(n.filter.iter()),
        NodeKind::WorkTableScan(n) => v.extend(n.filter.iter()),
        NodeKind::TransitionScan(n) => v.extend(n.filter.iter()),
        NodeKind::Filter(n) => v.push(&n.predicate),
        NodeKind::BindCtes(n) => v.extend(n.binds.iter().flat_map(|b| &b.params)),
        NodeKind::Project(n) => v.extend(n.exprs.iter()),
        NodeKind::ProjectSet(n) => v.extend(n.exprs.iter()),
        NodeKind::NestedLoop(n) => {
            v.extend(n.inner_params.iter());
            v.extend(n.qual.iter());
        }
        NodeKind::HashJoin(n) => {
            v.extend(n.outer_keys.iter());
            v.extend(n.inner_keys.iter());
            v.extend(n.qual.iter());
        }
        NodeKind::MergeJoin(n) => {
            for k in n.left_keys.iter().chain(n.right_keys.iter()) {
                v.push(&k.expr);
            }
            v.extend(n.qual.iter());
        }
        NodeKind::Aggregate(n) => {
            v.extend(n.group_keys.iter());
            for a in &n.aggs {
                v.extend(a.args.iter());
                v.extend(a.direct_args.iter());
                v.extend(a.filter.iter());
                for s in &a.order_by {
                    v.push(&s.expr);
                }
            }
            v.extend(n.having.iter());
        }
        NodeKind::WindowAgg(n) => {
            v.extend(n.partition_by.iter());
            for s in &n.order_by {
                v.push(&s.expr);
            }
            for b in [&n.frame.start, &n.frame.end] {
                match b {
                    FrameBound::Preceding(e) | FrameBound::Following(e) => v.push(e),
                    FrameBound::UnboundedPreceding | FrameBound::CurrentRow | FrameBound::UnboundedFollowing => {}
                }
            }
            for f in &n.funcs {
                v.extend(f.args.iter());
                v.extend(f.filter.iter());
            }
            v.extend(n.run_condition.iter());
            v.extend(n.filter.iter());
        }
        NodeKind::Sort(n) => {
            for s in &n.keys {
                v.push(&s.expr);
            }
        }
        NodeKind::Limit(n) => {
            v.extend(n.count.iter());
            v.extend(n.offset.iter());
            for s in &n.ties_keys {
                v.push(&s.expr);
            }
        }
        NodeKind::ModifyTable(n) => {
            if let Some(ins) = &n.insert {
                for (_, e) in ins.defaults.iter().chain(ins.generated.iter()) {
                    v.push(e);
                }
                if let Some(cs) = &ins.on_conflict
                    && let crate::plan::ConflictPlanAction::DoUpdate { assignments, where_ } = &cs.action {
                        for (_, e) in assignments {
                            v.push(e);
                        }
                        v.extend(where_.iter());
                    }
            }
            if let Some(upd) = &n.update {
                for (_, e) in upd.assignments.iter().chain(upd.generated.iter()) {
                    v.push(e);
                }
            }
            v.extend(n.returning.iter());
            if let Some(mg) = &n.merge {
                v.extend(mg.on_condition.iter());
                for action in &mg.actions {
                    v.extend(action.condition.iter());
                    match &action.kind {
                        crate::plan::MergePlanActionKind::Update(u) => {
                            for (_, e) in u.assignments.iter().chain(&u.generated) {
                                v.push(e);
                            }
                        }
                        crate::plan::MergePlanActionKind::Insert { values, spec } => {
                            v.extend(values.iter());
                            for (_, e) in spec.defaults.iter().chain(&spec.generated) {
                                v.push(e);
                            }
                        }
                        _ => {}
                    }
                }
            }
            for (_, _, e) in &n.target.checks {
                v.push(e);
            }
            v.extend(n.target.wco.iter().map(|w| &w.expr));
        }
        NodeKind::Memoize(_)
        | NodeKind::Distinct(_)
        | NodeKind::SetOp(_)
        | NodeKind::Materialize(_)
        | NodeKind::LockRows(_) => {}
        NodeKind::Append(n) => v.extend(n.merge.iter().map(|k| &k.expr)),
    }
    v
}

/// Whether `node` forwards `self.inherited` sub-plans (from `UPDATE` assignments) through to its
/// first child instead of attaching them to itself (PG `inherit:2088`).
fn passes_inherited(kind: &NodeKind) -> bool {
    matches!(kind, NodeKind::Append(a) if !a.children.is_empty())
        || hidden_input(kind).is_some_and(|input| passes_inherited(&input.kind))
}

/// Whether `below` is planned as part of the query of `top`: at its level, or in a sub-select that PostgreSQL merges into it.
fn same_query_level(parent: &PlanNode, below: &PlanNode) -> bool {
    let merged = |n: &PlanNode| matches!(&n.kind, NodeKind::Project(p) if p.scan.as_ref().is_some_and(|s| s.merged));
    // The scan of a sub-query that was not merged ends its level: the init plans of the sub-query stay below it (PG
    // attaches them to the top node of the sub-query's own plan).
    let boundary = matches!(&parent.kind, NodeKind::Project(p) if p.scan.as_ref().is_some_and(|s| !s.merged));
    (!boundary && parent.level == below.level) || merged(parent) || merged(below)
}

/// Allow `ModifyTable` (`UPDATE v2 SET ...` over nested `security_barrier` views, bug #17972) to
/// hoist an `InitPlan` carried by a gated `Filter` directly inside the unmerged `Subquery Scan`
/// on the target table, while keeping `OFFSET 0` subquery `InitPlan`s inside the subquery.
fn barrier_view_gate_node<'a>(
    node: &'a PlanNode,
    outer_level: u32,
    target_oids: &[pgarbor_common::Oid],
) -> Option<&'a PlanNode> {
    if target_oids.is_empty() {
        return None;
    }
    let NodeKind::Project(p) = &node.kind else { return None };
    if !p.scan.as_ref().is_some_and(|s| !s.merged && s.level == outer_level) {
        return None;
    }
    let mut cur = &p.input;
    while let Some(input) = hidden_input(&cur.kind) {
        cur = input;
    }
    let NodeKind::Filter(f) = &cur.kind else { return None };
    if !f.gate {
        return None;
    }
    let matches_target = match &f.input.kind {
        NodeKind::SeqScan(s) => target_oids.contains(&s.table.oid),
        NodeKind::IndexScan(s) => target_oids.contains(&s.table.oid),
        NodeKind::BitmapHeapScan(s) => target_oids.contains(&s.table.oid),
        _ => false,
    };
    matches_target.then_some(cur)
}

/// Sub-plan ids referenced by the node's own expressions (sorted, unique).
/// Whether the sub-plan is an init plan for PostgreSQL, which never makes one of `ANY` or `ALL`, whether or not their
/// rows are kept.
fn shown_as_init_plan(def: &SubPlanDef) -> bool {
    def.is_initplan && !matches!(def.kind, SubLinkKind::Any | SubLinkKind::All)
}

fn collect_subtree_subplans(node: &PlanNode, out: &mut Vec<u32>) {
    for e in node_exprs(&node.kind) {
        e.walk(&mut |x: &BoundExpr| {
            if let ExprKind::SubPlan(sp) = &x.kind {
                out.push(sp.plan_id);
            }
            true
        });
    }
    for child in node.children() {
        collect_subtree_subplans(child, out);
    }
}

fn owned_subplan_ids(node: &PlanNode) -> Vec<u32> {
    let mut ids: Vec<u32> = Vec::new();
    for e in node_exprs(&node.kind) {
        e.walk(&mut |x: &BoundExpr| {
            if let ExprKind::SubPlan(sp) = &x.kind {
                ids.push(sp.plan_id);
            }
            true
        });
    }
    // The init plans whose values say which partitions an `Append` reads are shown with it, not with its first child.
    if let NodeKind::Append(append) = &node.kind
        && let Some(prune) = &append.prune {
            prune.init_plans(&mut ids);
        }
    if matches!(&node.kind, NodeKind::ModifyTable(m) if m.merge.is_some()) {
        // Preserve `node_exprs` order for MERGE actions (`action->qual` before `action->targetList`,
        // matching PG `ExecInitMerge`).
        let mut seen = Vec::with_capacity(ids.len());
        ids.retain(|id| {
            if seen.contains(id) {
                false
            } else {
                seen.push(*id);
                true
            }
        });
    } else {
        ids.sort_unstable();
        ids.dedup();
    }
    ids
}

// ---------------------------------------------------------------------------------------------
// Text format
// ---------------------------------------------------------------------------------------------

/// Print a node: `arrow` is the column of its `->` (`None` for the root). Properties sit two columns
/// right of the label text (root: column 2; child: arrow column + 6). Each heading block (`InitPlan 2`,
/// `SubPlan 1`, `CTE x`) is printed at the owner's property column, its plan one step further right.
fn text_node(out: &mut Vec<String>, t: &TNode, arrow: Option<usize>, opts: &ExplainOptions) {
    let (prefix, props_col) = match arrow {
        None => (String::new(), 2usize),
        Some(col) => (format!("{}->  ", " ".repeat(col)), col + 6),
    };
    let mut line = format!("{}{}", prefix, t.label);
    if opts.costs
        && let Some(e) = t.cost {
            line.push_str(&format!(
                "  (cost={:.2}..{:.2} rows={:.0} width={})",
                e.startup_cost, e.total_cost, e.rows, e.width
            ));
        }
    if let Some(a) = &t.actual {
        if a.loops == 0 {
            line.push_str(" (never executed)");
        } else if opts.timing {
            line.push_str(&format!(
                " (actual time={:.3}..{:.3} rows={:.2} loops={})",
                a.startup_ms, a.total_ms, a.rows, a.loops
            ));
        } else {
            line.push_str(&format!(" (actual rows={:.2} loops={})", a.rows, a.loops));
        }
    }
    out.push(line);
    let pad = " ".repeat(props_col);
    if t.disabled {
        out.push(format!("{pad}Disabled: true"));
    }
    // PG `ExplainNode` shows the target list before `show_modifytable_info` names the result relations.
    let output = t.props.iter().take_while(|p| p.key == "Output").count();
    for (i, p) in t.props.iter().enumerate() {
        if i == output {
            out.extend(t.members.iter().map(|m| format!("{pad}{m}")));
        }
        out.push(format!("{}{}: {}", pad, p.key, prop_text(&p.value)));
    }
    if output == t.props.len() {
        out.extend(t.members.iter().map(|m| format!("{pad}{m}")));
    }
    for c in &t.children {
        match &c.heading {
            Some(h) => {
                out.push(format!("{}{}", pad, h));
                text_node(out, c, Some(props_col + 2), opts);
            }
            None => text_node(out, c, Some(props_col), opts),
        }
    }
}

/// The buffer counts of a node under their names (PG `show_buffer_usage`). Pages are written when a
/// transaction commits, never dirtied by a plan node, and nothing is spilled to temporary files. Local buffers are those of temporary tables.
fn buffer_entries(use_: IoCounts, io_timing: bool) -> Vec<(String, Val)> {
    let mut out: Vec<(String, Val)> = [
        ("Shared Hit Blocks", use_.hits),
        ("Shared Read Blocks", use_.reads),
        ("Shared Dirtied Blocks", 0),
        ("Shared Written Blocks", use_.writes),
        ("Local Hit Blocks", use_.local_hits),
        ("Local Read Blocks", use_.local_reads),
        ("Local Dirtied Blocks", 0),
        ("Local Written Blocks", 0),
        ("Temp Read Blocks", 0),
        ("Temp Written Blocks", 0),
    ]
    .into_iter()
    .map(|(key, n)| (key.to_string(), vnum(n as f64, 0)))
    .collect();
    if io_timing {
        for (of, read_ns, write_ns) in [("Shared", use_.read_ns, use_.write_ns), ("Local", 0, 0), ("Temp", 0, 0)] {
            out.push((format!("{of} I/O Read Time"), vnum(read_ns as f64 / 1e6, 3)));
            out.push((format!("{of} I/O Write Time"), vnum(write_ns as f64 / 1e6, 3)));
        }
    }
    out
}

/// The `Buffers` and `I/O Timings` lines of the text format, each only with what is not zero.
fn buffer_lines(use_: IoCounts, io_timing: bool) -> impl Iterator<Item = (&'static str, String)> {
    let pools: [(&str, &[(&str, u64)]); 2] = [
        ("shared", &[("hit", use_.hits), ("read", use_.reads), ("written", use_.writes)]),
        ("local", &[("hit", use_.local_hits), ("read", use_.local_reads)]),
    ];
    let shown: Vec<String> = pools
        .iter()
        .filter_map(|(pool, counts)| {
            let parts: Vec<String> =
                counts.iter().filter(|(_, n)| *n > 0).map(|(name, n)| format!("{name}={n}")).collect();
            (!parts.is_empty()).then(|| format!("{pool} {}", parts.join(" ")))
        })
        .collect();
    let buffers = (!shown.is_empty()).then(|| ("Buffers", shown.join(", ")));
    let times: Vec<String> = [("read", use_.read_ns), ("write", use_.write_ns)]
        .iter()
        .filter(|(_, ns)| io_timing && *ns > 0)
        .map(|(name, ns)| format!("{name}={:.3}", *ns as f64 / 1e6))
        .collect();
    let timings = (!times.is_empty()).then(|| ("I/O Timings", format!("shared {}", times.join(" "))));
    buffers.into_iter().chain(timings)
}

/// EXPLAIN ANALYZE: a scan with a `Filter` shows `Rows Removed by Filter` right after it (PG:
/// `show_instrumentation_count`, averaged per loop). Nodes without a filter or without a count get
/// no extra line, and the text format also omits it when no row was removed. The other counters of a
/// scan ([`ScanCounters`]) follow PostgreSQL's order: the recheck count after its condition, heap blocks,
/// heap fetches and index searches last, as totals.
fn with_removed_by_filter(props: &[Prop], actual: Option<&NodeActual>, text: bool) -> Vec<Prop> {
    let mut out = props.to_vec();
    let removed = actual.and_then(|a| a.removed_by_filter.map(|n| (n, a.loops))).filter(|(n, _)| !text || *n > 0.0);
    if let (Some((total, loops)), Some(pos)) = (removed, props.iter().position(|p| p.key == "Filter")) {
        let per_loop = if loops == 0 { 0.0 } else { total / loops as f64 };
        out.insert(
            pos + 1,
            Prop { key: "Rows Removed by Filter".to_string(), value: PropValue::Int(per_loop.round_ties_even() as i64) },
        );
    }
    let Some(actual) = actual else { return out };
    let int = int_prop;
    if let Some(m) = actual.scan.merge_tuples {
        // PG `show_modifytable_info`: the text line names only the counts that are not zero.
        let counts = [("Inserted", m.inserted), ("Updated", m.updated), ("Deleted", m.deleted), ("Skipped", m.skipped)];
        if !text {
            out.extend(counts.iter().map(|(name, n)| int(&format!("Tuples {name}"), *n)));
        } else if counts.iter().any(|(_, n)| *n > 0) {
            let shown = counts.iter().filter(|(_, n)| *n > 0).map(|(name, n)| format!("{}={n}", name.to_lowercase()));
            let value = PropValue::Text(shown.collect::<Vec<_>>().join(" "));
            out.push(Prop { key: "Tuples".to_string(), value });
        }
    }
    if let Some(total) = actual.scan.removed_by_recheck.filter(|n| !text || *n > 0)
        && let Some(pos) = props.iter().position(|p| p.key == "Recheck Cond" || p.key == "Index Cond") {
            let per_loop = (total as f64 / actual.loops.max(1) as f64).round_ties_even() as u64;
            out.insert(pos + 1, int("Rows Removed by Index Recheck", per_loop));
        }
    if let Some(total) = actual.scan.removed_by_join_filter.filter(|n| !text || *n > 0)
        && let Some(pos) = out.iter().position(|p| p.key == "Join Filter") {
            let per_loop = (total as f64 / actual.loops.max(1) as f64).round_ties_even() as u64;
            out.insert(pos + 1, int("Rows Removed by Join Filter", per_loop));
        }
    if let Some(n) = actual.scan.heap_blocks {
        if !text {
            out.push(int("Exact Heap Blocks", n));
            out.push(int("Lossy Heap Blocks", 0));
        } else if n > 0 {
            out.push(Prop { key: "Heap Blocks".to_string(), value: PropValue::Text(format!("exact={n}")) });
        }
    }
    if let Some(n) = actual.scan.heap_fetches {
        out.push(int("Heap Fetches", n));
    }
    if let Some(n) = actual.scan.index_searches {
        out.push(int("Index Searches", n));
    }
    out
}

fn expand_sampling_prop(s: &str) -> Option<Vec<Prop>> {
    let (method, rest) = s.split_once(" (")?;
    let mut depth = 1usize;
    let mut quote: Option<char> = None;
    let mut params = Vec::new();
    let mut start = 0usize;
    let mut chars = rest.char_indices().peekable();
    let mut close_idx = None;
    while let Some((i, ch)) = chars.next() {
        if let Some(q) = quote {
            if ch == q {
                if matches!(chars.peek(), Some(&(_, next)) if next == q) {
                    chars.next();
                } else {
                    quote = None;
                }
            }
            continue;
        }
        match ch {
            '\'' | '"' => quote = Some(ch),
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    close_idx = Some(i);
                    break;
                }
            }
            ',' if depth == 1 => {
                params.push(rest[start..i].trim().to_string());
                start = i + 1;
            }
            _ => {}
        }
    }
    let close = close_idx?;
    let last = rest[start..close].trim();
    if !last.is_empty() || !params.is_empty() {
        params.push(last.to_string());
    }
    let tail = rest[close + 1..].trim_start();
    let mut out = vec![
        Prop { key: "Sampling Method".to_string(), value: PropValue::Text(method.to_string()) },
        Prop { key: "Sampling Parameters".to_string(), value: PropValue::List(params) },
    ];
    if let Some(seed_rest) = tail.strip_prefix("REPEATABLE (")
        && let Some(seed) = seed_rest.strip_suffix(')')
    {
        out.push(Prop { key: "Repeatable Seed".to_string(), value: PropValue::Text(seed.to_string()) });
    }
    Some(out)
}

fn prop_text(v: &PropValue) -> String {
    match v {
        PropValue::Text(s) => s.clone(),
        PropValue::List(items) => items.join(", "),
        PropValue::Int(i) => i.to_string(),
        PropValue::Number(n) => n.clone(),
        PropValue::Bool(b) => b.to_string(),
        PropValue::Group(props) => props.iter().map(|p| format!("{}: {}", p.key, prop_text(&p.value))).collect::<Vec<_>>().join("  "),
    }
}

fn prop_val(v: &PropValue) -> Val {
    match v {
        PropValue::Text(s) => Val::Str(s.clone()),
        PropValue::List(items) => Val::Arr(items.iter().map(|s| Val::Str(s.clone())).collect()),
        PropValue::Int(i) => Val::Num(i.to_string()),
        PropValue::Number(n) => Val::Num(n.clone()),
        PropValue::Bool(b) => Val::Bool(*b),
        PropValue::Group(props) => Val::Obj(props.iter().map(|p| (p.key.clone(), prop_val(&p.value))).collect()),
    }
}

// ---------------------------------------------------------------------------------------------
// JSON format
// ---------------------------------------------------------------------------------------------

/// The node object: `Node Type`, `Strategy`, `Partial Mode`, `Operation`, `Parent Relationship`, `Subplan Name`,
/// `Parallel Aware`, `Async Capable`, remaining extra keys, cost keys (COSTS), actual keys (ANALYZE), `Disabled`,
/// properties, `Plans`.
fn node_val(t: &TNode, opts: &ExplainOptions) -> Val {
    let mut o: Vec<(String, Val)> = Vec::new();
    o.push(("Node Type".to_string(), vstr(&t.node_type)));
    // PG `ExplainNode` emits `Strategy`, `Partial Mode`, and `Operation` right after `Node Type`,
    // ahead of `Parent Relationship`, `Subplan Name`, and the parallel/async flags.
    for key in ["Strategy", "Partial Mode", "Operation"] {
        for (k, v) in t.extra.iter().filter(|(k, _)| *k == key) {
            o.push(((*k).to_string(), v.clone()));
        }
    }
    if !t.rel.is_empty() {
        o.push(("Parent Relationship".to_string(), vstr(t.rel)));
    }
    if let Some(h) = &t.heading {
        o.push(("Subplan Name".to_string(), vstr(h)));
    }
    o.push(("Parallel Aware".to_string(), Val::Bool(t.aware)));
    o.push(("Async Capable".to_string(), Val::Bool(false)));
    for (k, v) in t.extra.iter().filter(|(k, _)| !matches!(*k, "Strategy" | "Partial Mode" | "Operation")) {
        o.push(((*k).to_string(), v.clone()));
    }
    if opts.costs
        && let Some(e) = t.cost {
            o.push(("Startup Cost".to_string(), vnum(e.startup_cost, 2)));
            o.push(("Total Cost".to_string(), vnum(e.total_cost, 2)));
            o.push(("Plan Rows".to_string(), vnum(e.rows, 0)));
            o.push(("Plan Width".to_string(), Val::Num(e.width.to_string())));
        }
    if let Some(a) = &t.actual {
        if opts.timing {
            o.push(("Actual Startup Time".to_string(), vnum(a.startup_ms, 3)));
            o.push(("Actual Total Time".to_string(), vnum(a.total_ms, 3)));
        }
        // PG: `Actual Rows` has two decimals when the node ran, and none for a node that never did.
        let row_digits = if a.loops == 0 { 0 } else { 2 };
        o.push(("Actual Rows".to_string(), vnum(a.rows, row_digits)));
        o.push(("Actual Loops".to_string(), Val::Num(a.loops.to_string())));
    }
    o.push(("Disabled".to_string(), Val::Bool(t.disabled)));
    for p in &t.props {
        o.push((p.key.clone(), prop_val(&p.value)));
    }
    let workers: Vec<Val> = t
        .worker_sorts
        .iter()
        .filter(|(_, r)| r.method != SortMethod::InProgress)
        .map(|&(worker, SortReport { method, space })| {
            Val::Obj(vec![
                ("Worker Number".to_string(), Val::Num(worker.to_string())),
                ("Sort Method".to_string(), vstr(method.name())),
                ("Sort Space Used".to_string(), Val::Num(space.kilobytes.to_string())),
                ("Sort Space Type".to_string(), vstr(space.name())),
            ])
        })
        .collect();
    if !workers.is_empty() {
        o.push(("Workers".to_string(), Val::Arr(workers)));
    }
    if !t.children.is_empty() {
        o.push(("Plans".to_string(), Val::Arr(t.children.iter().map(|c| node_val(c, opts)).collect())));
    }
    Val::Obj(o)
}

fn json_quote(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            '\u{8}' => o.push_str("\\b"),
            '\u{c}' => o.push_str("\\f"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// Pretty-print with 2-space indentation, `"key": value`, one array item per line, no trailing commas.
/// The XML form of one value (PG `ExplainPropertyXML` / `ExplainOpenGroup`): the tag is the key with
/// every other character replaced by `-`, list members are `Item` or the singular of the list's name.
fn xml_element(name: &str, v: &Val, indent: usize, out: &mut Vec<String>) {
    let tag: String =
        name.chars().map(|c| if c.is_ascii_alphanumeric() || "-_.".contains(c) { c } else { '-' }).collect();
    let pad = " ".repeat(indent);
    let scalar = match v {
        Val::Str(s) => s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('\r', "&#x0d;"),
        Val::Num(n) => n.clone(),
        Val::Bool(b) => b.to_string(),
        Val::EmptyGroup => {
            out.push(format!("{pad}<{tag}>"));
            out.push(format!("{pad}</{tag}>"));
            return;
        }
        Val::Obj(entries) => {
            out.push(format!("{pad}<{tag}>"));
            for (key, value) in entries {
                xml_element(key, value, indent + 2, out);
            }
            out.push(format!("{pad}</{tag}>"));
            return;
        }
        Val::Arr(items) => {
            out.push(format!("{pad}<{tag}>"));
            for item in items {
                let member = match (item, name) {
                    (Val::Obj(_), "Plans") => "Plan",
                    (Val::Obj(_), "Workers") => "Worker",
                    (Val::Obj(_), "Triggers") => "Trigger",
                    (Val::Obj(_), "Grouping Sets") => "Grouping Set",
                    _ => "Item",
                };
                xml_element(member, item, indent + 2, out);
            }
            out.push(format!("{pad}</{tag}>"));
            return;
        }
    };
    out.push(format!("{pad}<{tag}>{scalar}</{tag}>"));
}

fn json_write(v: &Val, indent: usize, out: &mut String) {
    match v {
        Val::Str(s) => out.push_str(&json_quote(s)),
        Val::Num(n) => out.push_str(n),
        Val::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Val::EmptyGroup => {
            out.push_str("[\n");
            out.push_str(&" ".repeat(indent));
            out.push(']');
        }
        Val::Arr(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            // PG `ExplainPropertyList` keeps a list of strings on the key's line.
            if items.iter().all(|i| matches!(i, Val::Str(_))) {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    json_write(item, indent, out);
                }
                out.push(']');
                return;
            }
            out.push_str("[\n");
            let last = items.len() - 1;
            for (i, item) in items.iter().enumerate() {
                out.push_str(&" ".repeat(indent + 2));
                json_write(item, indent + 2, out);
                if i != last {
                    out.push(',');
                }
                out.push('\n');
            }
            out.push_str(&" ".repeat(indent));
            out.push(']');
        }
        Val::Obj(entries) => {
            // PG closes a group on a line of its own even when nothing is in it.
            out.push_str("{\n");
            let last = entries.len().saturating_sub(1);
            for (i, (k, item)) in entries.iter().enumerate() {
                out.push_str(&" ".repeat(indent + 2));
                out.push_str(&json_quote(k));
                out.push_str(": ");
                json_write(item, indent + 2, out);
                if i != last {
                    out.push(',');
                }
                out.push('\n');
            }
            out.push_str(&" ".repeat(indent));
            out.push('}');
        }
    }
}

// ---------------------------------------------------------------------------------------------
// YAML format
// ---------------------------------------------------------------------------------------------

/// Block-style YAML: a key whose value is a mapping or sequence ends with `: ` (trailing space, as PG
/// writes `- Plan: `); mapping keys sit two columns right of their parent key; sequence items start with
/// `- ` two columns right of their key, and the first key of a mapping item shares that line.
fn yaml_obj(entries: &[(String, Val)], indent: usize, first: Option<&str>, out: &mut Vec<String>) {
    for (i, (k, v)) in entries.iter().enumerate() {
        let lead: String = match (i, first) {
            (0, Some(f)) => f.to_string(),
            _ => " ".repeat(indent),
        };
        match v {
            Val::Obj(o) => {
                out.push(format!("{}{}: ", lead, k));
                yaml_obj(o, indent + 2, None, out);
            }
            Val::EmptyGroup => out.push(format!("{}{}: ", lead, k)),
            Val::Arr(items) if items.is_empty() => out.push(format!("{}{}: []", lead, k)),
            Val::Arr(items) => {
                out.push(format!("{}{}: ", lead, k));
                yaml_items(items, indent + 2, out);
            }
            other => out.push(format!("{}{}: {}", lead, k, yaml_scalar(other))),
        }
    }
}

fn yaml_items(items: &[Val], col: usize, out: &mut Vec<String>) {
    for item in items {
        match item {
            Val::Obj(o) => {
                let first = format!("{}- ", " ".repeat(col));
                yaml_obj(o, col + 2, Some(first.as_str()), out);
            }
            other => out.push(format!("{}- {}", " ".repeat(col), yaml_scalar(other))),
        }
    }
}

fn yaml_scalar(v: &Val) -> String {
    match v {
        Val::Str(s) => json_quote(s),
        Val::Num(n) => n.clone(),
        Val::Bool(b) => b.to_string(),
        Val::Arr(_) | Val::Obj(_) | Val::EmptyGroup => String::new(),
    }
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

/// The tables that the scans under `node` read, and whether an `Append` there lost children when the plan started.
fn scans_below(node: &PlanNode, scans: &mut Vec<(u32, Option<u32>, pgarbor_common::Oid, String)>, removed: &mut bool) {
    // Match `(level, rt)` when the scan exposes a range entry (pre-setrefs), or `(oid, alias)`
    // after `setrefs::finalize` clears `node.vars`, so a MERGE source scan of the same partition
    // leaf does not keep a pruned target partition in `Merge on <part>` (`partition_prune:4802`).
    let table_info = match &node.kind {
        NodeKind::SeqScan(scan) => Some((scan.table.oid, scan.table.alias.clone())),
        NodeKind::IndexScan(scan) => Some((scan.table.oid, scan.table.alias.clone())),
        NodeKind::BitmapHeapScan(scan) => Some((scan.table.oid, scan.table.alias.clone())),
        _ => None,
    };
    if let Some((oid, alias)) = table_info {
        let rt = crate::explain_names::scanned_table(node).map(|(_, rt)| rt);
        scans.push((node.level, rt, oid, alias));
    }
    *removed |= matches!(&node.kind, NodeKind::Append(a) if a.removed > 0);
    for child in node.children() {
        scans_below(child, scans, removed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{PlanKind, SeqScan};
    use pgarbor_catalog::invalidation::PlanDeps;
    use pgarbor_catalog::persist::CatalogVersion;

    fn opts(costs: bool) -> ExplainOptions {
        ExplainOptions { costs, ..ExplainOptions::default() }
    }

    /// Node in the tree model (no labels from PLN-15 needed).
    fn tn(label: &str, props: &[(&str, &str)], children: Vec<TNode>) -> TNode {
        TNode {
            label: label.to_string(),
            node_type: label.to_string(),
            extra: Vec::new(),
            rel: "Outer",
            heading: None,
            cost: None,
            actual: None,
            aware: false,
            disabled: false,
            members: Vec::new(),
            props: props
                .iter()
                .map(|(k, v)| Prop { key: k.to_string(), value: PropValue::Text(v.to_string()) })
                .collect(),
            worker_sorts: Vec::new(),
            children,
        }
    }

    fn block(mut t: TNode, rel: &'static str, heading: &str) -> TNode {
        t.rel = rel;
        t.heading = Some(heading.to_string());
        t
    }

    fn text_of(root: &TNode, o: &ExplainOptions) -> String {
        let mut out = Vec::new();
        text_node(&mut out, root, None, o);
        out.join("\n")
    }

    fn seq_scan_plan() -> Plan {
        let table = TableRef {
            check_as: None,
            select_cols: Vec::new(),
            select_acl: None,
            oid: 0,
            schema: "public".to_string(),
            name: "t".to_string(),
            alias: "t".to_string(),
            ncols: 0,
            col_types: Vec::new(),
        };
        let mut root = PlanNode::new(
            NodeKind::SeqScan(SeqScan { table, filter: None, with_rowid: false, system: Vec::new(), needed: Vec::new(), sample: None, tid: None }),
            Vec::new(),
        );
        root.props.push(Prop { key: "Filter".to_string(), value: PropValue::Text("(a = 5)".to_string()) });
        Plan {
            kind: PlanKind::Select,
            root,
            subplans: Vec::new(),
            ctes: Vec::new(),
            output: Vec::new(),
            param_types: Vec::new(),
            view_access: Vec::new(),
            depends_on_role: false,
            deps: PlanDeps::default(),
            unscanned: Vec::new(),
            partitioned: Vec::new(),
            catalog_version: CatalogVersion::default(),
        }
    }

    #[test]
    fn serialization_line_rounds_up_to_kilobytes() {
        let o = ExplainOptions { analyze: true, serialize: Some(ExplainSerialize::Text), ..opts(false) };
        let actual = ActualStats {
            nodes: Vec::new(),
            triggers: TriggerReport::default(),
            execution_ms: 0.0,
            serialization: Some(Serialization { bytes: 1025, time_ms: 0.0 }),
        };
        let entries = top_entries(&tn("Result", &[], vec![]), &o, &ExplainSession::default(), Some(&actual));
        let mut json = String::new();
        json_write(&Val::Obj(entries), 0, &mut json);
        assert!(json.contains("\"Output Volume\": 2"), "{json}");
    }

    #[test]
    fn text_hash_join_fixture() {
        let root = tn(
            "Hash Join",
            &[("Hash Cond", "(u.a = t.a)")],
            vec![
                tn("Seq Scan on u", &[], vec![]),
                tn("Hash", &[], vec![tn("Seq Scan on t", &[], vec![])]),
            ],
        );
        let expected = [
            "Hash Join",
            "  Hash Cond: (u.a = t.a)",
            "  ->  Seq Scan on u",
            "  ->  Hash",
            "        ->  Seq Scan on t",
        ]
        .join("\n");
        assert_eq!(text_of(&root, &opts(false)), expected);
    }

    #[test]
    fn text_update_fixture_property_indent() {
        let root = tn(
            "Update on t",
            &[],
            vec![tn(
                "Nested Loop",
                &[],
                vec![
                    tn("Seq Scan on u", &[("Filter", "(d = 1)")], vec![]),
                    tn("Index Scan using t_pkey on t", &[("Index Cond", "(a = u.a)")], vec![]),
                ],
            )],
        );
        let expected = [
            "Update on t",
            "  ->  Nested Loop",
            "        ->  Seq Scan on u",
            "              Filter: (d = 1)",
            "        ->  Index Scan using t_pkey on t",
            "              Index Cond: (a = u.a)",
        ]
        .join("\n");
        assert_eq!(text_of(&root, &opts(false)), expected);
    }

    #[test]
    fn text_cost_annotation() {
        let mut root = tn("Seq Scan on t", &[], vec![]);
        root.cost = Some(Estimate { startup_cost: 0.0, total_cost: 2.25, rows: 1.0, width: 12 });
        assert_eq!(text_of(&root, &opts(true)), "Seq Scan on t  (cost=0.00..2.25 rows=1 width=12)");
        assert_eq!(text_of(&root, &opts(false)), "Seq Scan on t");
    }

    #[test]
    fn text_initplan_fixture() {
        let limit = tn(
            "Limit",
            &[],
            vec![tn("Index Only Scan Backward using u_a_idx on u", &[("Index Cond", "(a IS NOT NULL)")], vec![])],
        );
        let mut result = tn("Result", &[], vec![]);
        result.children.push(block(limit, "InitPlan", "InitPlan 1"));
        let mut root = tn("Seq Scan on t", &[("Filter", "(a = (InitPlan 2).col1)")], vec![]);
        root.children.push(block(result, "InitPlan", "InitPlan 2"));
        let expected = [
            "Seq Scan on t",
            "  Filter: (a = (InitPlan 2).col1)",
            "  InitPlan 2",
            "    ->  Result",
            "          InitPlan 1",
            "            ->  Limit",
            "                  ->  Index Only Scan Backward using u_a_idx on u",
            "                        Index Cond: (a IS NOT NULL)",
        ]
        .join("\n");
        assert_eq!(text_of(&root, &opts(false)), expected);
    }

    #[test]
    fn text_subplan_fixture() {
        let mut root = tn("Seq Scan on t", &[], vec![]);
        let agg = tn("Aggregate", &[], vec![tn("Bitmap Heap Scan on u", &[], vec![])]);
        root.children.push(block(agg, "SubPlan", "SubPlan 1"));
        let expected = [
            "Seq Scan on t",
            "  SubPlan 1",
            "    ->  Aggregate",
            "          ->  Bitmap Heap Scan on u",
        ]
        .join("\n");
        assert_eq!(text_of(&root, &opts(false)), expected);
    }

    #[test]
    fn text_analyze_never_executed_and_actual() {
        let mut root = tn("Seq Scan on t", &[], vec![]);
        root.actual = Some(NodeActual { rows: 5.0, loops: 1, startup_ms: 0.01, total_ms: 0.02, removed_by_filter: None, scan: ScanCounters::default(), buffers: Default::default() });
        let o = ExplainOptions { timing: true, ..opts(false) };
        assert_eq!(text_of(&root, &o), "Seq Scan on t (actual time=0.010..0.020 rows=5.00 loops=1)");
        root.actual = Some(NodeActual { rows: 0.0, loops: 0, startup_ms: 0.0, total_ms: 0.0, removed_by_filter: None, scan: ScanCounters::default(), buffers: Default::default() });
        assert_eq!(text_of(&root, &opts(false)), "Seq Scan on t (never executed)");
    }

    #[test]
    fn analyze_footer_times_need_summary() {
        let actual = ActualStats {
            serialization: None,
            triggers: TriggerReport::default(),
            nodes: vec![NodeActual { rows: 2.0, loops: 1, startup_ms: 0.0, total_ms: 0.0, removed_by_filter: None, scan: ScanCounters::default(), buffers: Default::default() }],
            execution_ms: 0.2,
        };
        let off = ExplainOptions { analyze: true, summary: false, timing: false, ..opts(false) };
        let lines = render_analyze(&seq_scan_plan(), &off, &ExplainSession::default(), &actual).expect("render");
        assert!(lines.iter().all(|l| !l.starts_with("Execution Time") && !l.starts_with("Planning Time")));
        assert!(lines[0].ends_with("(actual rows=2.00 loops=1)"), "got {:?}", lines[0]);
        let on = ExplainOptions { analyze: true, summary: true, timing: false, ..opts(false) };
        let lines = render_analyze(&seq_scan_plan(), &on, &ExplainSession::default(), &actual).expect("render");
        assert_eq!(lines.last().map(String::as_str), Some("Execution Time: 0.200 ms"));
    }

    #[test]
    fn json_seq_scan_matches_doc_fixture() {
        let o = ExplainOptions { format: ExplainFormat::Json, ..opts(false) };
        let lines = render(&seq_scan_plan(), &o, &ExplainSession::default()).expect("render");
        let expected = [
            "[",
            "  {",
            "    \"Plan\": {",
            "      \"Node Type\": \"Seq Scan\",",
            "      \"Parallel Aware\": false,",
            "      \"Async Capable\": false,",
            "      \"Relation Name\": \"t\",",
            "      \"Alias\": \"t\",",
            "      \"Disabled\": false,",
            "      \"Filter\": \"(a = 5)\"",
            "    }",
            "  }",
            "]",
        ]
        .join("\n");
        assert_eq!(lines.join("\n"), expected);
    }

    #[test]
    fn yaml_seq_scan_matches_doc_fixture() {
        let lines = render(&seq_scan_plan(), &ExplainOptions { format: ExplainFormat::Yaml, ..opts(false) }, &ExplainSession::default())
            .expect("render");
        let expected = [
            "- Plan: ",
            "    Node Type: \"Seq Scan\"",
            "    Parallel Aware: false",
            "    Async Capable: false",
            "    Relation Name: \"t\"",
            "    Alias: \"t\"",
            "    Disabled: false",
            "    Filter: \"(a = 5)\"",
        ]
        .join("\n");
        assert_eq!(lines.join("\n"), expected);
    }

    #[test]
    fn xml_wraps_the_plan_in_a_query_element() {
        let o = ExplainOptions { format: ExplainFormat::Xml, ..opts(false) };
        let lines = render(&seq_scan_plan(), &o, &ExplainSession::default()).expect("xml");
        assert_eq!(lines.get(1).map(String::as_str), Some("  <Query>"));
        assert!(lines.iter().any(|l| l == "      <Node-Type>Seq Scan</Node-Type>"), "{lines:?}");
    }

    #[test]
    fn text_seq_scan_from_plan_uses_node_label() {
        let lines = render(&seq_scan_plan(), &opts(false), &ExplainSession::default()).expect("render");
        assert_eq!(lines, vec!["Seq Scan on t".to_string(), "  Filter: (a = 5)".to_string()]);
    }

    #[test]
    fn removed_by_filter_follows_filter_per_loop() {
        let props = vec![Prop { key: "Filter".to_string(), value: PropValue::Text("(a > 1)".to_string()) }];
        let actual = NodeActual { rows: 2.0, loops: 2, startup_ms: 0.0, total_ms: 0.0, removed_by_filter: Some(6.0), scan: ScanCounters::default(), buffers: Default::default() };
        let out = with_removed_by_filter(&props, Some(&actual), true);
        assert_eq!(out.len(), 2);
        assert_eq!(out[1].key, "Rows Removed by Filter");
        assert!(matches!(out[1].value, PropValue::Int(3)));
        // No count reported: no line.
        let none = NodeActual { removed_by_filter: None, ..actual.clone() };
        assert_eq!(with_removed_by_filter(&props, Some(&none), true).len(), 1);
        let zero = NodeActual { removed_by_filter: Some(0.0), ..actual.clone() };
        assert_eq!(with_removed_by_filter(&props, Some(&zero), true).len(), 1);
        assert_eq!(with_removed_by_filter(&props, Some(&zero), false).len(), 2);
        let scan = ScanCounters { index_searches: Some(1), heap_blocks: Some(2), ..ScanCounters::default() };
        let keys = |text| -> Vec<String> {
            with_removed_by_filter(&props, Some(&NodeActual { scan: scan.clone(), ..none.clone() }), text).into_iter().map(|p| p.key).collect()
        };
        assert_eq!(keys(true), ["Filter", "Heap Blocks", "Index Searches"]);
        assert_eq!(keys(false), ["Filter", "Exact Heap Blocks", "Lossy Heap Blocks", "Index Searches"]);
        // A count without a Filter property has nowhere to go: no line.
        assert_eq!(with_removed_by_filter(&[], Some(&actual), true).len(), 0);
    }

    #[test]
    fn hashagg_spill_stats_surface_batches_and_disk_usage() {
        let mut plan = seq_scan_plan();
        let child = plan.root.clone();
        plan.root = PlanNode::new(
            NodeKind::Aggregate(Box::new(crate::plan::AggregateNode {
                strategy: AggStrategy::Hashed,
                input: child,
                group_keys: Vec::new(),
                aggs: Vec::new(),
                grouping_sets: None,
                expected_groups: Vec::new(),
                having: None,
                split: AggSplit::Simple,
                rollups: Vec::new(),
                dependent: Vec::new(),
                key_order: Vec::new(),
            })),
            Vec::new(),
        );
        let run = |format: ExplainFormat, batches: Option<u64>, disk_kb: Option<u64>| {
            let agg_actual = NodeActual {
                rows: 1.0,
                loops: 1,
                startup_ms: 0.0,
                total_ms: 0.0,
                removed_by_filter: None,
                scan: ScanCounters {
                    hash_kilobytes: Some(64),
                    hash_batches: batches,
                    hash_disk_kilobytes: disk_kb,
                    ..ScanCounters::default()
                },
                buffers: Default::default(),
            };
            let child_actual = NodeActual {
                rows: 1.0,
                loops: 1,
                startup_ms: 0.0,
                total_ms: 0.0,
                removed_by_filter: None,
                scan: ScanCounters::default(),
                buffers: Default::default(),
            };
            let actual = ActualStats {
                serialization: None,
                triggers: TriggerReport::default(),
                nodes: vec![agg_actual, child_actual],
                execution_ms: 0.1,
            };
            let o = ExplainOptions { format, analyze: true, summary: false, timing: false, ..opts(false) };
            render_analyze(&plan, &o, &ExplainSession::default(), &actual).expect("render").join("\n")
        };
        let one = run(ExplainFormat::Text, Some(1), Some(0));
        assert!(one.contains("Batches: 1  Memory Usage: 64kB\n"), "got:\n{one}");
        assert!(!one.contains("Disk Usage:"), "got:\n{one}");
        let spilled = run(ExplainFormat::Text, Some(4), Some(128));
        assert!(spilled.contains("Batches: 4  Memory Usage: 64kB  Disk Usage: 128kB\n"), "got:\n{spilled}");
        let json_spilled = run(ExplainFormat::Json, Some(4), Some(128));
        assert!(json_spilled.contains("\"HashAgg Batches\": 4"), "got:\n{json_spilled}");
        assert!(json_spilled.contains("\"Peak Memory Usage\": 64"), "got:\n{json_spilled}");
        assert!(json_spilled.contains("\"Disk Usage\": 128"), "got:\n{json_spilled}");
    }
}

#[cfg(test)]
mod string_list_tests {
    use super::{json_write, Val};

    #[test]
    fn json_string_lists_stay_on_one_line() {
        let mut out = String::new();
        json_write(&Val::Arr(vec![Val::Str("a".into()), Val::Str("b".into())]), 0, &mut out);
        assert_eq!(out, "[\"a\", \"b\"]");
    }

    #[test]
    fn node_val_orders_strategy_partial_mode_and_operation_before_parent_and_flags() {
        let keys_of = |node: &super::TNode| {
            let opts = pgarbor_sql::ir::ExplainOptions::default();
            match super::node_val(node, &opts) {
                Val::Obj(entries) => entries.into_iter().map(|(k, _)| k).collect::<Vec<_>>(),
                _ => Vec::new(),
            }
        };
        let node = super::TNode {
            label: "Aggregate".into(),
            node_type: "Aggregate".into(),
            extra: vec![("Strategy", super::vstr("Plain")), ("Partial Mode", super::vstr("Simple"))],
            rel: "Subquery",
            heading: Some("SubPlan 1".into()),
            aware: false,
            disabled: false,
            cost: None,
            actual: None,
            props: Vec::new(),
            worker_sorts: Vec::new(),
            children: Vec::new(),
            members: Vec::new(),
        };
        assert_eq!(
            keys_of(&node),
            [
                "Node Type",
                "Strategy",
                "Partial Mode",
                "Parent Relationship",
                "Subplan Name",
                "Parallel Aware",
                "Async Capable",
                "Disabled",
            ]
        );

        let setop = super::TNode {
            label: "SetOp".into(),
            node_type: "SetOp".into(),
            extra: vec![("Strategy", super::vstr("Sorted")), ("Command", super::vstr("Intersect"))],
            rel: "",
            heading: None,
            aware: false,
            disabled: false,
            cost: None,
            actual: None,
            props: Vec::new(),
            worker_sorts: Vec::new(),
            children: Vec::new(),
            members: Vec::new(),
        };
        assert_eq!(keys_of(&setop), ["Node Type", "Strategy", "Parallel Aware", "Async Capable", "Command", "Disabled"]);

        let modify = super::TNode {
            label: "Update".into(),
            node_type: "ModifyTable".into(),
            extra: vec![("Operation", super::vstr("Update")), ("Relation Name", super::vstr("t"))],
            rel: "",
            heading: None,
            aware: false,
            disabled: false,
            cost: None,
            actual: None,
            props: Vec::new(),
            worker_sorts: Vec::new(),
            children: Vec::new(),
            members: Vec::new(),
        };
        assert_eq!(keys_of(&modify), ["Node Type", "Operation", "Parallel Aware", "Async Capable", "Relation Name", "Disabled"]);
    }

    fn subplan_ref(plan_id: u32) -> pgarbor_sql::ir::BoundExpr {
        use pgarbor_sql::ir::{ExprKind, SubLinkKind, SubPlanRef};
        use pgarbor_types::TypeId;
        pgarbor_sql::ir::BoundExpr::new(
            ExprKind::SubPlan(Box::new(SubPlanRef {
                plan_id,
                kind: SubLinkKind::Scalar,
                test: None,
                ops: Vec::new(),
                eq_ops: Vec::new(),
                args: Vec::new(),
                use_hash: false,
                unknown_eq_false: false,
            })),
            TypeId::INT4,
        )
    }

    fn subplan_def(id: u32, plan_num: u32, plan: crate::plan::PlanNode) -> crate::plan::SubPlanDef {
        crate::plan::SubPlanDef {
            id,
            plan_num,
            kind: pgarbor_sql::ir::SubLinkKind::Scalar,
            plan,
            n_params: 1,
            is_initplan: false,
            volatility: pgarbor_types::catalog_data::Volatility::Immutable,
        }
    }

    fn plain_node(kind: crate::plan::NodeKind) -> crate::plan::PlanNode {
        crate::plan::PlanNode::new(kind, Vec::new())
    }

    fn result_leaf() -> crate::plan::PlanNode {
        plain_node(crate::plan::NodeKind::Result(crate::plan::ResultNode {
            exprs: Vec::new(),
            one_time_filter: None,
            unscanned: Vec::new(),
        }))
    }

    fn table_ref(oid: u32, name: &str, alias: &str) -> crate::plan::TableRef {
        crate::plan::TableRef {
            oid,
            schema: "public".into(),
            name: name.into(),
            alias: alias.into(),
            ncols: 0,
            col_types: Vec::new(),
            check_as: None,
            select_cols: Vec::new(),
            select_acl: None,
        }
    }

    fn target_meta(oid: u32, name: &str, kind: pgarbor_catalog::model::RelKind) -> pgarbor_sql::ir::TargetTable {
        pgarbor_sql::ir::TargetTable {
            oid,
            namespace: 2200,
            schema: "public".into(),
            name: name.into(),
            kind,
            columns: Vec::new(),
            checks: Vec::new(),
            wco: Vec::new(),
            check_as: None,
            requires: Vec::new(),
        }
    }

    fn plan_of(root: crate::plan::PlanNode, subplans: Vec<crate::plan::SubPlanDef>) -> crate::plan::Plan {
        crate::plan::Plan {
            kind: crate::plan::PlanKind::Select,
            root,
            subplans,
            ctes: Vec::new(),
            output: Vec::new(),
            param_types: Vec::new(),
            view_access: Vec::new(),
            depends_on_role: false,
            deps: pgarbor_catalog::invalidation::PlanDeps::default(),
            unscanned: Vec::new(),
            partitioned: Vec::new(),
            catalog_version: pgarbor_catalog::persist::CatalogVersion::default(),
        }
    }

    fn text_opts() -> super::ExplainOptions {
        super::ExplainOptions { costs: false, ..super::ExplainOptions::default() }
    }

    #[test]
    fn merge_on_subplan_moves_to_input_and_action_qual_precedes_targetlist() {
        use crate::plan::{
            HashJoinNode, JoinType, MergePlanAction, MergePlanActionKind, MergeSpec, ModifyOp, ModifyTableNode,
            ModifyTarget, NodeKind, SeqScan, UpdateSpec,
        };
        use pgarbor_catalog::model::RelKind;
        use pgarbor_sql::ir::MergeMatchKind;

        let table = table_ref(100, "tgt", "t");
        let src = table_ref(101, "src", "s");
        let outer = plain_node(NodeKind::SeqScan(SeqScan {
            table: table.clone(),
            filter: None,
            with_rowid: true,
            system: Vec::new(),
            needed: Vec::new(),
            sample: None,
            tid: None,
        }));
        let inner = plain_node(NodeKind::SeqScan(SeqScan {
            table: src,
            filter: None,
            with_rowid: true,
            system: Vec::new(),
            needed: Vec::new(),
            sample: None,
            tid: None,
        }));
        let hj = plain_node(NodeKind::HashJoin(Box::new(HashJoinNode {
            join_type: JoinType::Inner,
            inner_unique: false,
            outer,
            inner,
            outer_keys: Vec::new(),
            inner_keys: Vec::new(),
            eq_ops: Vec::new(),
            qual: Some(subplan_ref(0)),
            parallel: false,
        })));
        let target = ModifyTarget {
            table,
            rt: 1,
            members: Vec::new(),
            meta: target_meta(100, "tgt", RelKind::Table),
            checks: Vec::new(),
            wco: Vec::new(),
        };
        let mt = plain_node(NodeKind::ModifyTable(Box::new(ModifyTableNode {
            op: ModifyOp::Merge,
            target,
            input: hj,
            rowid_slot: Some(0),
            insert: None,
            update: None,
            returning: Vec::new(),
            returning_extra_from: None,
            target_system: Vec::new(),
            returning_system: Vec::new(),
            returning_versions: false,
            returning_routed_system: false,
            returning_routed_old_system: false,
            merge: Some(MergeSpec {
                source_marker_slot: 1,
                target_slots: Vec::new(),
                on_condition: Some(subplan_ref(0)),
                actions: vec![MergePlanAction {
                    match_kind: MergeMatchKind::Matched,
                    condition: Some(subplan_ref(3)),
                    kind: MergePlanActionKind::Update(UpdateSpec {
                        assignments: vec![(1, subplan_ref(2))],
                        generated: Vec::new(),
                        carried: Vec::new(),
                    }),
                }],
            }),
        })));
        let plan = plan_of(
            mt,
            vec![
                subplan_def(0, 0, result_leaf()),
                subplan_def(1, 1, result_leaf()),
                subplan_def(2, 2, result_leaf()),
                subplan_def(3, 3, result_leaf()),
            ],
        );
        let text = super::render(&plan, &text_opts(), &super::ExplainSession::default()).expect("render").join("\n");
        let p_hj = text.find("->  Hash Join").expect("Hash Join");
        let p_s1 = text.find("        SubPlan 1").expect("SubPlan 1 under Hash Join");
        let p_s4 = text.find("  SubPlan 4").expect("SubPlan 4 under Merge");
        let p_s3 = text.find("  SubPlan 3").expect("SubPlan 3 under Merge");
        assert!(p_hj < p_s1 && p_s1 < p_s4 && p_s4 < p_s3, "unexpected order:\n{text}");
    }

    #[test]
    fn hidden_project_over_aggregate_orders_targetlist_subplan_first() {
        use crate::plan::{AggCall, AggSplit, AggStrategy, AggregateNode, NodeKind, ProjectNode};
        use pgarbor_types::TypeId;

        let agg = plain_node(NodeKind::Aggregate(Box::new(AggregateNode {
            strategy: AggStrategy::Plain,
            input: result_leaf(),
            group_keys: Vec::new(),
            aggs: vec![AggCall {
                agg: 2116,
                name: "max".into(),
                args: vec![subplan_ref(0)],
                direct_args: Vec::new(),
                distinct: false,
                filter: None,
                order_by: Vec::new(),
                star: false,
                result_type: TypeId::INT4,
                arg_types: vec![TypeId::INT4],
            }],
            grouping_sets: None,
            expected_groups: Vec::new(),
            having: None,
            split: AggSplit::Simple,
            rollups: Vec::new(),
            dependent: Vec::new(),
            key_order: Vec::new(),
        })));
        let proj = plain_node(NodeKind::Project(Box::new(ProjectNode::new(agg, vec![subplan_ref(1)]))));
        let plan = plan_of(proj, vec![subplan_def(0, 0, result_leaf()), subplan_def(1, 1, result_leaf())]);
        let text = super::render(&plan, &text_opts(), &super::ExplainSession::default()).expect("render").join("\n");
        let p_s2 = text.find("  SubPlan 2").expect("SubPlan 2");
        let p_s1 = text.find("  SubPlan 1").expect("SubPlan 1");
        assert!(p_s2 < p_s1, "expected SubPlan 2 before SubPlan 1:\n{text}");
    }

    #[test]
    fn merge_pruned_target_not_kept_by_source_scan_of_same_oid() {
        use crate::plan::{
            AppendNode, ChangedMember, JoinType, MergeSpec, ModifyOp, ModifyTableNode, ModifyTarget, NestedLoopNode,
            NodeKind, SeqScan,
        };
        use pgarbor_catalog::model::RelKind;

        let part2_src = plain_node(NodeKind::SeqScan(SeqScan {
            table: table_ref(202, "part_abc_2", "pt2"),
            filter: None,
            with_rowid: true,
            system: Vec::new(),
            needed: Vec::new(),
            sample: None,
            tid: None,
        }));
        let pruned_target = plain_node(NodeKind::Append(AppendNode {
            children: Vec::new(),
            merge: Vec::new(),
            rels: Vec::new(),
            prune: None,
            removed: 2,
            partitionwise: false,
        }));
        let join = plain_node(NodeKind::NestedLoop(Box::new(NestedLoopNode {
            join_type: JoinType::Left,
            inner_unique: false,
            outer: part2_src,
            inner: pruned_target,
            qual: None,
            inner_params: Vec::new(),
        })));
        let target = ModifyTarget {
            table: table_ref(200, "part_abc", "pt"),
            rt: 1,
            members: vec![ChangedMember { rt: 4, table: table_ref(202, "part_abc_2", "pt") }],
            meta: target_meta(200, "part_abc", RelKind::PartitionedTable),
            checks: Vec::new(),
            wco: Vec::new(),
        };
        let mt = plain_node(NodeKind::ModifyTable(Box::new(ModifyTableNode {
            op: ModifyOp::Merge,
            target,
            input: join,
            rowid_slot: Some(0),
            insert: None,
            update: None,
            returning: Vec::new(),
            returning_extra_from: None,
            target_system: Vec::new(),
            returning_system: Vec::new(),
            returning_versions: false,
            returning_routed_system: false,
            returning_routed_old_system: false,
            merge: Some(MergeSpec { source_marker_slot: 1, target_slots: Vec::new(), on_condition: None, actions: Vec::new() }),
        })));
        let plan = plan_of(mt, Vec::new());
        let text = super::render(&plan, &text_opts(), &super::ExplainSession::default()).expect("render").join("\n");
        assert!(!text.contains("Merge on part_abc_2"), "unexpected Merge on part_abc_2:\n{text}");
    }

    #[test]
    fn append_gather_keeps_initplans_on_each_gather() {
        use crate::plan::{AppendNode, GatherNode, NodeKind, SeqScan, SortNode};

        let make_branch = |id: u32, alias: &str| {
            let mut scan = plain_node(NodeKind::SeqScan(SeqScan {
                table: table_ref(300, "tenk1", alias),
                filter: Some(subplan_ref(id)),
                with_rowid: false,
                system: Vec::new(),
                needed: Vec::new(),
                sample: None,
                tid: None,
            }));
            scan.props.push(crate::plan::Prop {
                key: "Filter".into(),
                value: crate::plan::PropValue::Text(format!("(fivethous = (InitPlan {}).col1)", id + 1)),
            });
            let mut g = plain_node(NodeKind::Gather(Box::new(GatherNode {
                input: scan,
                workers: 4,
                single_copy: false,
                merge: Vec::new(),
                hidden: false,
                serial: Vec::new(),
                append_aware: true,
            })));
            g.props.push(crate::plan::Prop { key: "Workers Planned".into(), value: crate::plan::PropValue::Int(4) });
            g
        };
        let app = plain_node(NodeKind::Append(AppendNode {
            children: vec![make_branch(0, "tenk1"), make_branch(1, "tenk1_1")],
            merge: Vec::new(),
            rels: Vec::new(),
            prune: None,
            removed: 0,
            partitionwise: false,
        }));
        let sort = plain_node(NodeKind::Sort(Box::new(SortNode { input: app, keys: Vec::new(), limit: None, presorted: 0 })));
        let mut init1 = subplan_def(0, 0, result_leaf());
        init1.n_params = 0;
        init1.is_initplan = true;
        let mut init2 = subplan_def(1, 1, result_leaf());
        init2.n_params = 0;
        init2.is_initplan = true;
        let plan = plan_of(sort, vec![init1, init2]);
        let text = super::render(&plan, &text_opts(), &super::ExplainSession::default()).expect("render").join("\n");
        let p_app = text.find("->  Append").expect("Append");
        let p_g1 = text.find("->  Gather").expect("first Gather");
        let p_i1 = text.find("InitPlan 1").expect("InitPlan 1");
        let p_i2 = text.find("InitPlan 2").expect("InitPlan 2");
        assert!(p_app < p_g1 && p_g1 < p_i1 && p_i1 < p_i2, "unexpected InitPlan placement:\n{text}");
        assert!(text.contains("              InitPlan 1"), "expected InitPlan 1 indented under Gather:\n{text}");
        assert!(text.contains("              InitPlan 2"), "expected InitPlan 2 indented under Gather:\n{text}");
    }

    #[test]
    fn worker_sorts_render_in_text_and_json_and_skip_in_progress() {
        use super::{ActualStats, NodeActual, ScanCounters, SortMethod, SortReport, Space, TriggerReport};
        use crate::plan::{NodeKind, SortNode};
        use pgarbor_sql::ir::ExplainFormat;

        let scan = plain_node(NodeKind::SeqScan(crate::plan::SeqScan {
            table: table_ref(10, "tenk1", "tenk1"),
            filter: None,
            with_rowid: false,
            system: Vec::new(),
            needed: Vec::new(),
            sample: None,
            tid: None,
        }));
        let sort = plain_node(NodeKind::Sort(Box::new(SortNode { input: scan, keys: Vec::new(), limit: None, presorted: 0 })));
        let plan = plan_of(sort, Vec::new());
        let rep = |method, kilobytes| SortReport { method, space: Space { disk: false, kilobytes } };
        let actual = ActualStats {
            nodes: vec![
                NodeActual {
                    rows: 2000.0,
                    loops: 1,
                    scan: ScanCounters {
                        sort: Some(rep(SortMethod::Quicksort, 128)),
                        worker_sorts: vec![
                            (0, rep(SortMethod::Quicksort, 120)),
                            (1, rep(SortMethod::InProgress, 0)),
                            (2, rep(SortMethod::Quicksort, 124)),
                        ],
                        ..ScanCounters::default()
                    },
                    ..NodeActual::default()
                },
                NodeActual { rows: 2000.0, loops: 1, ..NodeActual::default() },
            ],
            triggers: TriggerReport::default(),
            execution_ms: 1.0,
            serialization: None,
        };
        let text_opts = super::ExplainOptions { analyze: true, timing: false, costs: false, ..super::ExplainOptions::default() };
        let text = super::render_analyze(&plan, &text_opts, &super::ExplainSession::default(), &actual).expect("text").join("\n");
        assert!(text.contains("  Sort Method: quicksort  Memory: 128kB\n"), "{text}");
        assert!(text.contains("  Worker 0:  Sort Method: quicksort  Memory: 120kB\n"), "{text}");
        assert!(!text.contains("Worker 1:"), "{text}");
        assert!(text.contains("  Worker 2:  Sort Method: quicksort  Memory: 124kB\n"), "{text}");

        let json_opts = super::ExplainOptions { format: ExplainFormat::Json, ..text_opts };
        let json = super::render_analyze(&plan, &json_opts, &super::ExplainSession::default(), &actual).expect("json").join("\n");
        assert!(json.contains("\"Workers\": ["), "{json}");
        assert!(json.contains("\"Worker Number\": 0"), "{json}");
        assert!(!json.contains("\"Worker Number\": 1"), "{json}");
        assert!(json.contains("\"Worker Number\": 2"), "{json}");
    }

    #[test]
    fn bind_ctes_attaches_cte_to_owning_node_without_duplicating_at_root() {
        use crate::plan::{BindCtesNode, CteBind, CteBodyPlan, CteDef, CteScan, JoinType, NestedLoopNode, NodeKind};

        let cte_scan = |cte_id, alias: &str| {
            plain_node(NodeKind::CteScan(CteScan { cte_id, alias: alias.into(), filter: None }))
        };
        let nl = plain_node(NodeKind::NestedLoop(Box::new(NestedLoopNode {
            join_type: JoinType::Inner,
            inner_unique: false,
            outer: cte_scan(1, "z"),
            inner: cte_scan(1, "z1"),
            qual: None,
            inner_params: Vec::new(),
        })));
        let bind_z = plain_node(NodeKind::BindCtes(Box::new(BindCtesNode {
            input: nl,
            binds: vec![CteBind { cte_id: 1, params: Vec::new() }],
            ctes: vec![1],
            subplans: Vec::new(),
        })));
        let mut plan = plan_of(cte_scan(0, "x"), Vec::new());
        plan.ctes = vec![
            CteDef {
                id: 0,
                name: "x".into(),
                body: CteBodyPlan::Recursive {
                    non_recursive: result_leaf(),
                    recursive: bind_z,
                    union_all: true,
                    collations: Vec::new(),
                },
                columns: Vec::new(),
                materialize: true,
            },
            CteDef {
                id: 1,
                name: "z".into(),
                body: CteBodyPlan::Query(result_leaf()),
                columns: Vec::new(),
                materialize: true,
            },
        ];
        let text = super::render(&plan, &text_opts(), &super::ExplainSession::default()).expect("render").join("\n");
        assert_eq!(text.matches("CTE z").count(), 1, "{text}");
        let p_nl = text.find("->  Nested Loop").expect("Nested Loop");
        let p_z = text.find("CTE z").expect("CTE z");
        let p_scan_z = text.find("->  CTE Scan on z").expect("CTE Scan on z");
        assert!(p_nl < p_z && p_z < p_scan_z, "expected CTE z on Nested Loop before children:\n{text}");
        assert!(text.contains("                CTE z"), "expected CTE z indented under Nested Loop:\n{text}");
    }

    #[test]
    fn inherited_update_subplan_attaches_to_first_append_child() {
        use crate::plan::{AppendNode, ChangedMember, ModifyOp, ModifyTableNode, ModifyTarget, NodeKind, SeqScan, UpdateSpec};
        use pgarbor_catalog::model::RelKind;

        let child1 = plain_node(NodeKind::SeqScan(SeqScan {
            table: table_ref(401, "inhcld1", "i_1"),
            filter: None,
            with_rowid: true,
            system: Vec::new(),
            needed: Vec::new(),
            sample: None,
            tid: None,
        }));
        let child2 = plain_node(NodeKind::SeqScan(SeqScan {
            table: table_ref(402, "inhcld2", "i_2"),
            filter: None,
            with_rowid: true,
            system: Vec::new(),
            needed: Vec::new(),
            sample: None,
            tid: None,
        }));
        let app = plain_node(NodeKind::Append(AppendNode { children: vec![child1, child2], ..AppendNode::default() }));
        let mt = plain_node(NodeKind::ModifyTable(Box::new(ModifyTableNode {
            op: ModifyOp::Update,
            target: ModifyTarget {
                table: table_ref(400, "inhpar", "i"),
                rt: 1,
                members: vec![
                    ChangedMember { rt: 2, table: table_ref(401, "inhcld1", "i_1") },
                    ChangedMember { rt: 3, table: table_ref(402, "inhcld2", "i_2") },
                ],
                meta: target_meta(400, "inhpar", RelKind::PartitionedTable),
                checks: Vec::new(),
                wco: Vec::new(),
            },
            input: app,
            rowid_slot: Some(0),
            insert: None,
            update: Some(UpdateSpec {
                assignments: vec![(1, subplan_ref(0))],
                generated: Vec::new(),
                carried: Vec::new(),
            }),
            returning: Vec::new(),
            returning_extra_from: None,
            target_system: Vec::new(),
            returning_system: Vec::new(),
            returning_versions: false,
            returning_routed_system: false,
            returning_routed_old_system: false,
            merge: None,
        })));
        let plan = plan_of(mt, vec![subplan_def(0, 0, result_leaf())]);
        let text = super::render(&plan, &text_opts(), &super::ExplainSession::default()).expect("render").join("\n");
        let p_c1 = text.find("Seq Scan on inhcld1 i_1").expect("child1");
        let p_s1 = text.find("SubPlan 1").expect("SubPlan 1");
        let p_c2 = text.find("Seq Scan on inhcld2 i_2").expect("child2");
        assert!(p_c1 < p_s1 && p_s1 < p_c2, "expected SubPlan 1 under first Append child:\n{text}");
    }

    #[test]
    fn barrier_view_gate_hoists_only_for_view_update_not_offset_zero() {
        use crate::plan::{
            FilterNode, ModifyOp, ModifyTableNode, ModifyTarget, NodeKind, ProjectNode, SeqScan, ShownProject,
            SubqueryScan, ViewAccess,
        };
        use pgarbor_catalog::model::RelKind;

        let make_plan = |target_oid: u32, scan_oid: u32, sq_level: u32, with_view_access: bool| {
            let scan = plain_node(NodeKind::SeqScan(SeqScan {
                table: table_ref(scan_oid, "t1", "t1_1"),
                filter: None,
                with_rowid: false,
                system: Vec::new(),
                needed: Vec::new(),
                sample: None,
                tid: None,
            }));
            let mut gate = plain_node(NodeKind::Filter(Box::new(FilterNode {
                input: scan,
                predicate: subplan_ref(0),
                gate: true,
            })));
            gate.level = sq_level;
            let mut sq = ProjectNode::new(gate, Vec::new());
            sq.scan = Some(Box::new(SubqueryScan { level: 0, rt_index: 2, width: 1, merged: false, whole: false, copied: false }));
            sq.shown = Some(ShownProject::Subquery { alias: "v1".into() });
            let mut sq_node = plain_node(NodeKind::Project(Box::new(sq)));
            sq_node.level = sq_level;
            let mt = plain_node(NodeKind::ModifyTable(Box::new(ModifyTableNode {
                op: ModifyOp::Update,
                target: ModifyTarget {
                    table: table_ref(target_oid, "t1", "t1"),
                    rt: 1,
                    members: Vec::new(),
                    meta: target_meta(target_oid, "t1", RelKind::Table),
                    checks: Vec::new(),
                    wco: Vec::new(),
                },
                input: sq_node,
                rowid_slot: Some(0),
                insert: None,
                update: None,
                returning: Vec::new(),
                returning_extra_from: None,
                target_system: Vec::new(),
                returning_system: Vec::new(),
                returning_versions: false,
                returning_routed_system: false,
                returning_routed_old_system: false,
                merge: None,
            })));
            let mut init = subplan_def(0, 0, result_leaf());
            init.n_params = 0;
            init.is_initplan = true;
            let mut plan = plan_of(mt, vec![init]);
            if with_view_access {
                plan.view_access.push(ViewAccess { view: 999, select_cols: Vec::new(), check_as: None });
            }
            plan
        };

        for sq_level in [0, 1] {
            let hoisted = super::render(&make_plan(500, 500, sq_level, true), &text_opts(), &super::ExplainSession::default())
                .expect("hoisted")
                .join("\n");
            let p_upd = hoisted.find("Update on t1").expect("Update");
            let p_init = hoisted.find("  InitPlan 1").expect("hoisted InitPlan 1");
            let p_sq = hoisted.find("Subquery Scan on v1").expect("Subquery Scan");
            assert!(p_upd < p_init && p_init < p_sq, "level={sq_level}: expected InitPlan 1 hoisted onto Update:\n{hoisted}");

            let kept_in_subquery = super::render(&make_plan(500, 501, sq_level, false), &text_opts(), &super::ExplainSession::default())
                .expect("kept")
                .join("\n");
            let p_sq2 = kept_in_subquery.find("Subquery Scan on v1").expect("Subquery Scan");
            let p_init2 = kept_in_subquery.find("InitPlan 1").expect("InitPlan 1");
            assert!(p_sq2 < p_init2, "level={sq_level}: expected OFFSET 0 InitPlan 1 inside Subquery Scan:\n{kept_in_subquery}");
        }
    }

    #[test]
    fn merge_keeps_unpruned_target_partition_after_setrefs_clears_vars() {
        use crate::plan::{
            AppendNode, ChangedMember, JoinType, MergeSpec, ModifyOp, ModifyTableNode, ModifyTarget, NestedLoopNode,
            NodeKind, SeqScan,
        };
        use pgarbor_catalog::model::RelKind;

        let part1_target = plain_node(NodeKind::SeqScan(SeqScan {
            table: table_ref(201, "part_abc_1", "part_abc_1"),
            filter: None,
            with_rowid: true,
            system: Vec::new(),
            needed: Vec::new(),
            sample: None,
            tid: None,
        }));
        let target_append = plain_node(NodeKind::Append(AppendNode {
            children: vec![part1_target],
            merge: Vec::new(),
            rels: Vec::new(),
            prune: None,
            removed: 1,
            partitionwise: false,
        }));
        let part1_src = plain_node(NodeKind::SeqScan(SeqScan {
            table: table_ref(201, "part_abc_1", "pt1"),
            filter: None,
            with_rowid: true,
            system: Vec::new(),
            needed: Vec::new(),
            sample: None,
            tid: None,
        }));
        let join = plain_node(NodeKind::NestedLoop(Box::new(NestedLoopNode {
            join_type: JoinType::Inner,
            inner_unique: false,
            outer: target_append,
            inner: part1_src,
            qual: None,
            inner_params: Vec::new(),
        })));
        let target = ModifyTarget {
            table: table_ref(200, "part_abc", "part_abc"),
            rt: 1,
            members: vec![
                ChangedMember { rt: 4, table: table_ref(201, "part_abc_1", "part_abc_1") },
                ChangedMember { rt: 5, table: table_ref(202, "part_abc_2", "part_abc_2") },
            ],
            meta: target_meta(200, "part_abc", RelKind::PartitionedTable),
            checks: Vec::new(),
            wco: Vec::new(),
        };
        let mt = plain_node(NodeKind::ModifyTable(Box::new(ModifyTableNode {
            op: ModifyOp::Merge,
            target,
            input: join,
            rowid_slot: Some(0),
            insert: None,
            update: None,
            returning: Vec::new(),
            returning_extra_from: None,
            target_system: Vec::new(),
            returning_system: Vec::new(),
            returning_versions: false,
            returning_routed_system: false,
            returning_routed_old_system: false,
            merge: Some(MergeSpec {
                source_marker_slot: 1,
                target_slots: Vec::new(),
                on_condition: None,
                actions: Vec::new(),
            }),
        })));
        let text = super::render(&plan_of(mt, Vec::new()), &text_opts(), &super::ExplainSession::default())
            .expect("render")
            .join("\n");
        assert!(text.contains("Merge on part_abc_1"), "expected live partition:\n{text}");
        assert!(!text.contains("Merge on part_abc_2"), "unexpected pruned partition:\n{text}");
    }

    #[test]
    fn attach_ctes_prop_attaches_cte_to_subquery_child_and_hides_marker() {
        use crate::explain::ATTACH_CTES_PROP;
        use crate::plan::{CteBodyPlan, CteDef, NodeKind, ProjectNode, Prop, PropValue, SeqScan, ShownProject};

        let mut inner = plain_node(NodeKind::SeqScan(SeqScan {
            table: table_ref(100, "int8_tbl", "i8"),
            filter: None,
            with_rowid: false,
            system: Vec::new(),
            needed: Vec::new(),
            sample: None,
            tid: None,
        }));
        inner.props.push(Prop { key: ATTACH_CTES_PROP.into(), value: PropValue::List(vec!["0".into()]) });
        let mut sq = plain_node(NodeKind::Project(Box::new(ProjectNode {
            input: inner,
            exprs: Vec::new(),
            scan: None,
            shown: Some(ShownProject::Subquery { alias: "ss".into() }),
            keep_input: false,
        })));
        sq.vars.clear();
        let mut plan = plan_of(sq, Vec::new());
        plan.ctes = vec![CteDef {
            id: 0,
            name: "t_cte".into(),
            body: CteBodyPlan::Query(result_leaf()),
            columns: Vec::new(),
            materialize: true,
        }];
        let text = super::render(&plan, &text_opts(), &super::ExplainSession::default()).expect("render").join("\n");
        let p_ss = text.find("Subquery Scan on ss").expect("ss");
        let p_i8 = text.find("->  Seq Scan on int8_tbl i8").expect("i8");
        let p_cte = text.find("CTE t_cte").expect("CTE t_cte");
        assert!(p_ss < p_i8 && p_i8 < p_cte, "expected CTE t_cte under i8:\n{text}");
        assert!(!text.contains(ATTACH_CTES_PROP), "internal marker leaked:\n{text}");
    }

    #[test]
    fn sample_scan_non_text_formats_emit_pg18_sampling_properties() {
        use crate::plan::{NodeKind, Prop, PropValue, SeqScan};
        use pgarbor_sql::ir::{BoundExpr, ExplainFormat, ExplainOptions, SampleMethod, TableSample};
        use pgarbor_types::TypeId;

        let make_plan = |sampling: &str, with_repeat: bool| {
            let mut scan = plain_node(NodeKind::SeqScan(SeqScan {
                table: table_ref(100, "t_sample", "t_sample"),
                filter: None,
                with_rowid: false,
                system: Vec::new(),
                needed: Vec::new(),
                sample: Some(Box::new(TableSample {
                    method: SampleMethod::Bernoulli,
                    percent: BoundExpr::constant(pgarbor_types::Datum::Float4(10.0), TypeId::FLOAT4),
                    repeatable: with_repeat
                        .then(|| BoundExpr::constant(pgarbor_types::Datum::Float8(1.0), TypeId::FLOAT8)),
                })),
                tid: None,
            }));
            scan.props.push(Prop { key: "Sampling".into(), value: PropValue::Text(sampling.into()) });
            plan_of(scan, Vec::new())
        };

        let plan_rep = make_plan("bernoulli (10) REPEATABLE (1)", true);
        let plan_plain = make_plan("system ((1 + 1))", false);
        let session = super::ExplainSession::default();

        let json = super::render(&plan_rep, &ExplainOptions { format: ExplainFormat::Json, costs: false, ..ExplainOptions::default() }, &session)
            .expect("json")
            .join("\n");
        assert!(json.contains("\"Node Type\": \"Sample Scan\""), "{json}");
        assert!(json.contains("\"Sampling Method\": \"bernoulli\""), "{json}");
        assert!(json.contains("\"Sampling Parameters\": [\"10\"]"), "{json}");
        assert!(json.contains("\"Repeatable Seed\": \"1\""), "{json}");
        assert!(!json.contains("\"Sampling\":"), "{json}");

        let yaml = super::render(&plan_rep, &ExplainOptions { format: ExplainFormat::Yaml, costs: false, ..ExplainOptions::default() }, &session)
            .expect("yaml")
            .join("\n");
        assert!(yaml.contains("Sampling Method: \"bernoulli\""), "{yaml}");
        assert!(yaml.contains("Sampling Parameters: \n"), "{yaml}");
        assert!(yaml.contains("- \"10\""), "{yaml}");
        assert!(yaml.contains("Repeatable Seed: \"1\""), "{yaml}");

        let xml = super::render(&plan_plain, &ExplainOptions { format: ExplainFormat::Xml, costs: false, ..ExplainOptions::default() }, &session)
            .expect("xml")
            .join("\n");
        assert!(xml.contains("<Sampling-Method>system</Sampling-Method>"), "{xml}");
        assert!(xml.contains("<Sampling-Parameters>"), "{xml}");
        assert!(xml.contains("<Item>(1 + 1)</Item>"), "{xml}");
        assert!(!xml.contains("Repeatable-Seed"), "{xml}");
    }

    #[test]
    fn expand_sampling_prop_splits_top_level_commas_and_respects_quotes() {
        use crate::plan::PropValue;

        let props = super::expand_sampling_prop(
            r#"custom ('a, b', "c, ) d", "e""f", fn(1, 2), 'it''s, fine') REPEATABLE (42)"#,
        )
        .expect("expand");
        assert_eq!(props.len(), 3);
        assert_eq!(props[0].key, "Sampling Method");
        assert_eq!(props[0].value, PropValue::Text("custom".into()));
        assert_eq!(props[1].key, "Sampling Parameters");
        assert_eq!(
            props[1].value,
            PropValue::List(vec![
                "'a, b'".into(),
                r#""c, ) d""#.into(),
                r#""e""f""#.into(),
                "fn(1, 2)".into(),
                "'it''s, fine'".into(),
            ])
        );
        assert_eq!(props[2].key, "Repeatable Seed");
        assert_eq!(props[2].value, PropValue::Text("42".into()));

        let single = super::expand_sampling_prop("system (10)").expect("single");
        assert_eq!(single.len(), 2);
        assert_eq!(single[1].value, PropValue::List(vec!["10".into()]));

        let empty = super::expand_sampling_prop("custom ()").expect("empty");
        assert_eq!(empty[1].value, PropValue::List(vec![]));
    }
}
