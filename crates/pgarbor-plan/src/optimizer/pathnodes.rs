//! Ported from PostgreSQL's `src/include/nodes/pathnodes.h` under the PostgreSQL License (THIRD_PARTY_NOTICES.md).
//!
//! What the planner knows of a FROM clause while it looks for the cheapest way to answer it.
//!
//! Members of a partitioned table or of an inheritance tree, and joins of such members, have a [`RelOptInfo`] of their own,
//! like in PostgreSQL. Where PostgreSQL translates every condition, equivalence member and set of relations into the terms
//! of a member, these keep the terms of the table that the query names, for each member rel. [`ChildRel`] leads from there
//! to the member, for what looks at the rows of the member itself: its statistics, its indexes and the plan nodes.
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use pgarbor_catalog::partition::KeyItem;
use pgarbor_common::{Oid, Result};
use pgarbor_sql::ir::BoundExpr;

use super::initsplan::{Problem, Special, UniqueBy};
use super::relids::Relids;
use crate::index::Pick;
use crate::inherit::{Member, Translation, Whole};
use crate::join_cost::Span;
use crate::logical::{LogicalPlan, LogicalScan};
use crate::partprune::{PartitionBounds, Side};
use crate::plan::{PlanNode, SortKeySpec};
use crate::scan_cost::Cost;

/// Place in [`PlannerInfo::rels`].
pub(crate) type RelId = usize;

/// `JoinType` of nodes.h, with those that only the planner uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum JoinType {
    Inner,
    Left,
    Full,
    Right,
    Semi,
    Anti,
    /// One row of the inner side for each that has a partner.
    RightSemi,
    /// The inner rows without a partner.
    RightAnti,
    /// The outer side is made unique first, or the inner one.
    UniqueOuter,
    UniqueInner,
}

impl JoinType {
    /// `IS_OUTER_JOIN`.
    pub fn is_outer_join(self) -> bool {
        matches!(self, JoinType::Left | JoinType::Full | JoinType::Right | JoinType::Anti | JoinType::RightAnti)
    }

    /// `JOIN_INNER` once a side is unique.
    pub fn plain(self) -> JoinType {
        match self {
            JoinType::UniqueOuter | JoinType::UniqueInner => JoinType::Inner,
            other => other,
        }
    }

    /// The join that the executor does.
    pub fn executed(self) -> crate::plan::JoinType {
        match self {
            JoinType::Inner | JoinType::UniqueOuter | JoinType::UniqueInner => crate::plan::JoinType::Inner,
            JoinType::Left => crate::plan::JoinType::Left,
            JoinType::Full => crate::plan::JoinType::Full,
            JoinType::Right => crate::plan::JoinType::Right,
            JoinType::Semi => crate::plan::JoinType::Semi,
            JoinType::Anti => crate::plan::JoinType::Anti,
            JoinType::RightSemi => crate::plan::JoinType::RightSemi,
            JoinType::RightAnti => crate::plan::JoinType::RightAnti,
        }
    }
}

/// `PathKey`: rows are sorted by the values of a class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PathKey {
    pub class: usize,
    pub family: Oid,
    pub descending: bool,
    pub nulls_first: bool,
}

type BucketSizeKey = (usize, bool, u64, u64, Option<RelId>);
type ScanSelCacheKey = (usize, bool, JoinType, Option<(RelId, RelId)>);

/// `RelOptKind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RelOptKind {
    Base,
    Join,
    OtherMember,
    OtherJoin,
}

/// A member of an append relation, or a join of members: what leads to it from the terms of its topmost parents.
#[derive(Clone, Debug, Default)]
pub(crate) struct ChildRel {
    /// One after the other, from the tables that the query names down to the members (PG `AppendRelInfo`).
    pub translations: Vec<Rc<Translation>>,
    /// The scan of the member that stands for each range entry, and the rows it gives.
    pub members: BTreeMap<u32, (Rc<LogicalScan>, f64)>,
}

impl ChildRel {
    /// `adjust_appendrel_attrs`.
    pub fn adjust(&self, e: BoundExpr) -> Result<BoundExpr> {
        self.translations.iter().try_fold(e, |e, t| t.apply(e))
    }

    /// The join of `self` and `other`, of which one or both are members.
    pub fn with(&self, other: &ChildRel) -> ChildRel {
        let mut out = self.clone();
        out.translations.extend(other.translations.iter().cloned());
        out.members.extend(other.members.iter().map(|(k, v)| (*k, v.clone())));
        out
    }
}

/// `PartitionSchemeData`: tables with the same one have their rows in the same partition when their keys are equal.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PartitionScheme {
    /// `l`, `r` or `h`, as the catalog has it.
    pub strategy: u8,
    pub keys: Vec<PartitionKey>,
}

/// One key of a [`PartitionScheme`]: `partopfamily`, `partopcintype`, and the item with its `partcollation`.
#[derive(Clone, Debug)]
pub(crate) struct PartitionKey {
    pub item: KeyItem,
    pub family: Oid,
    pub input_type: Oid,
}

impl PartialEq for PartitionKey {
    fn eq(&self, other: &PartitionKey) -> bool {
        (self.family, self.input_type, self.item.collation) == (other.family, other.input_type, other.item.collation)
    }
}

/// `RelOptInfo`: the rows of a range entry or of joined ones, and the ways to get them.
#[derive(Debug)]
pub(crate) struct RelOptInfo {
    pub reloptkind: RelOptKind,
    /// The members, in the terms of the topmost parents (PG `top_parent_relids` for a member rel).
    pub relids: Relids,
    pub rows: f64,
    /// A path that is dearer but quicker with its first rows is kept; and also one that depends on outer rows.
    pub consider_startup: bool,
    pub consider_param_startup: bool,
    /// The rows can be made in a parallel worker.
    pub consider_parallel: bool,
    /// Of `reltarget`: bytes of a row, and what computing the values costs that the inputs do not have.
    pub width: f64,
    pub target_cost: f64,
    pub pathlist: Vec<Rc<Path>>,
    pub partial_pathlist: Vec<Rc<Path>>,
    pub cheapest_startup_path: Option<Rc<Path>>,
    pub cheapest_total_path: Option<Rc<Path>>,
    pub cheapest_unique_path: Option<Option<Rc<Path>>>,
    pub cheapest_parameterized_paths: Vec<Rc<Path>>,
    pub direct_lateral_relids: Relids,
    pub lateral_relids: Relids,
    /// The range entry of a base rel or member rel, and the pages and rows of its table.
    pub relid: u32,
    pub pages: f64,
    pub tuples: f64,
    /// The storage parameter `parallel_workers`.
    pub rel_parallel_workers: Option<u32>,
    /// Conditions that need more members.
    pub joininfo: Vec<usize>,
    pub has_eclass_joins: bool,
    /// Set for a member of an append relation, and for a join of such members.
    pub child: Option<Rc<ChildRel>>,
    /// The members of an append relation, in the order in which they are read.
    pub append: Option<Rc<AppendInfo>>,
    pub live_children: Vec<RelId>,
    pub member: Option<Rc<MemberRel>>,
    pub consider_partitionwise_join: bool,
    pub part_scheme: Option<Rc<PartitionScheme>>,
    /// `None` until it is known (PG -1); 0 when the rel is not joined by partitions.
    pub nparts: Option<usize>,
    pub boundinfo: Option<Rc<PartitionBounds>>,
    pub partbounds_merged: bool,
    pub part_rels: Vec<Option<RelId>>,
    /// The keys that the rows of each of `part_rels` can have, to match them with those of another rel.
    pub part_side: Option<Rc<Side>>,
    /// Expressions of each partition key, and those that an outer join can make NULL.
    pub partexprs: Vec<Vec<BoundExpr>>,
    pub nullable_partexprs: Vec<Vec<BoundExpr>>,
    /// PG `reltarget->exprs` column order: `needed_order` for base rels, `outer ++ inner` on first `build_join_rel`.
    pub target_order: Vec<(u32, i16)>,
}

/// What an `Append` over a base rel has to know (PG `append_rel_list`).
#[derive(Debug)]
pub(crate) struct AppendInfo {
    /// The table with its scan, and the columns its rows have.
    pub whole: Whole,
    pub tree: Vec<Member>,
    /// The conditions on the table, by which its partitions are pruned at run time.
    pub quals: Vec<BoundExpr>,
}

/// A member of an append relation (PG `AppendRelInfo`).
#[derive(Clone, Debug)]
pub(crate) struct MemberRel {
    pub member: Rc<Member>,
    /// The table that the query names.
    pub root: Rc<AppendInfo>,
    /// Every rel above it, the topmost one first, and what leads from its columns to those of the member.
    pub parents: Vec<(RelId, Rc<Translation>)>,
}

impl RelOptInfo {
    /// `IS_DUMMY_REL`.
    pub fn is_dummy(&self) -> bool {
        self.pathlist.first().is_some_and(|p| p.is_dummy())
    }

    /// `IS_SIMPLE_REL`.
    pub fn is_simple(&self) -> bool {
        matches!(self.reloptkind, RelOptKind::Base | RelOptKind::OtherMember)
    }

    /// `IS_OTHER_REL`.
    pub fn is_other(&self) -> bool {
        matches!(self.reloptkind, RelOptKind::OtherMember | RelOptKind::OtherJoin)
    }

    /// `IS_JOIN_REL`.
    pub fn is_join(&self) -> bool {
        matches!(self.reloptkind, RelOptKind::Join | RelOptKind::OtherJoin)
    }

    /// `IS_PARTITIONED_REL`.
    pub fn is_partitioned(&self) -> bool {
        self.part_scheme.is_some() && self.boundinfo.is_some() && self.nparts.is_some_and(|n| n > 0) && !self.part_rels.is_empty() && !self.is_dummy()
    }
}

/// `Path`: one way to get the rows of a rel.
#[derive(Clone, Debug)]
pub(crate) struct Path {
    pub node: PathNode,
    pub parent: RelId,
    /// Those of the parent.
    pub relids: Relids,
    /// Members whose current row it depends on (`PATH_REQ_OUTER`), and the conditions with them that it checks
    /// (`ppi_clauses`).
    pub required_outer: Relids,
    pub ppi_clauses: Vec<usize>,
    pub parallel_aware: bool,
    pub parallel_safe: bool,
    pub parallel_workers: u32,
    pub rows: f64,
    pub width: f64,
    pub disabled_nodes: u32,
    pub cost: Cost,
    /// `cost_rescan`.
    pub rescan: Cost,
    pub pathkeys: Vec<PathKey>,
}

/// The node of a [`Path`], with what only it has.
#[derive(Clone, Debug)]
pub(crate) enum PathNode {
    /// `Path` of a `SeqScan`, `IndexPath`, `BitmapHeapPath`, `TidPath`, `TidRangePath`.
    Scan(ScanPath),
    /// A range entry that is read in one way only, planned already.
    Planned(Box<PlanNode>),
    /// `SubqueryScanPath`, and a tree of members that is read in another order.
    Subquery(Rc<crate::paths::Path>),
    /// An `AppendPath` without inputs: there are no rows.
    Dummy,
    Append(AppendPath),
    MergeAppend(MergeAppendPath),
    Material(Rc<Path>),
    Memoize(MemoizePath),
    Unique(UniquePath),
    Gather(GatherPath),
    GatherMerge(GatherPath),
    Sort(SortPath),
    IncrementalSort(SortPath),
    NestLoop(JoinPath),
    MergeJoin(MergePath),
    HashJoin(HashPath),
}

/// How a table is read.
#[derive(Clone, Debug)]
pub(crate) struct ScanPath {
    pub of: Scanned,
    /// What [`crate::index::choices`] was asked with, and its answer.
    pub names: Rc<Vec<SortKeySpec>>,
    pub loops: Option<f64>,
    pub pick: Pick,
    /// An index finds the partners of an outer row by all conditions with it.
    pub searches: bool,
}

/// The table of a [`ScanPath`] with the conditions that are checked, those with outer rows too.
#[derive(Clone, Debug)]
pub(crate) enum Scanned {
    Table(Rc<LogicalPlan>),
    Member(Rc<Member>),
}

#[derive(Clone, Debug)]
pub(crate) struct AppendPath {
    pub subpaths: Vec<Rc<Path>>,
    /// Those from here on are shared by all participants, each of the others is run by one.
    pub first_partial_path: usize,
    pub limit_tuples: f64,
}

#[derive(Clone, Debug)]
pub(crate) struct MergeAppendPath {
    pub subpaths: Vec<Rc<Path>>,
    pub limit_tuples: f64,
}

#[derive(Clone, Debug)]
pub(crate) struct MemoizePath {
    pub subpath: Rc<Path>,
    pub param_exprs: Vec<BoundExpr>,
    pub binary_mode: bool,
}

/// `UniquePathMethod`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UniqueMethod {
    Noop,
    Hash,
    Sort,
}

#[derive(Clone, Debug)]
pub(crate) struct UniquePath {
    pub subpath: Rc<Path>,
    pub umethod: UniqueMethod,
    pub by: UniqueBy,
}

#[derive(Clone, Debug)]
pub(crate) struct GatherPath {
    pub subpath: Rc<Path>,
    pub num_workers: u32,
    pub single_copy: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct SortPath {
    pub subpath: Rc<Path>,
    /// Of an incremental sort: the keys by which the input is sorted already.
    pub presorted: usize,
}

/// `JoinPath`.
#[derive(Clone, Debug)]
pub(crate) struct JoinPath {
    pub jointype: JoinType,
    pub inner_unique: bool,
    pub outer: Rc<Path>,
    pub inner: Rc<Path>,
    pub joinrestrictinfo: Vec<usize>,
}

#[derive(Clone, Debug)]
pub(crate) struct MergePath {
    pub join: JoinPath,
    pub mergeclauses: Vec<usize>,
    pub outersortkeys: Vec<PathKey>,
    pub innersortkeys: Vec<PathKey>,
    pub outer_presorted_keys: usize,
    pub skip_mark_restore: bool,
    pub materialize_inner: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct HashPath {
    pub join: JoinPath,
    pub hashclauses: Vec<usize>,
}

impl Path {
    pub fn is_dummy(&self) -> bool {
        matches!(self.node, PathNode::Dummy)
    }

    /// The join of a join path.
    pub fn join(&self) -> Option<&JoinPath> {
        match &self.node {
            PathNode::NestLoop(j) => Some(j),
            PathNode::MergeJoin(m) => Some(&m.join),
            PathNode::HashJoin(h) => Some(&h.join),
            _ => None,
        }
    }

    /// `ExecMaterializesOutput`.
    pub fn materializes_output(&self) -> bool {
        match &self.node {
            PathNode::Material(_) | PathNode::Sort(_) | PathNode::Dummy => true,
            PathNode::Planned(node) => crate::join_cost::keeps_rows(node),
            PathNode::Unique(u) => u.umethod == UniqueMethod::Noop && u.subpath.materializes_output(),
            _ => false,
        }
    }

    /// `ExecSupportsMarkRestore`.
    pub fn supports_mark_restore(&self) -> bool {
        match &self.node {
            PathNode::Scan(s) => matches!(s.pick, Pick::Index(..)),
            PathNode::Material(_) | PathNode::Sort(_) => true,
            PathNode::Planned(node) => crate::join::goes_back(node),
            PathNode::Append(a) if a.subpaths.len() == 1 => a.subpaths[0].supports_mark_restore(),
            PathNode::MergeAppend(a) if a.subpaths.len() == 1 => a.subpaths[0].supports_mark_restore(),
            _ => false,
        }
    }
}

/// `SemiAntiJoinFactors`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SemiAntiJoinFactors {
    pub outer_match_frac: f64,
    pub match_count: f64,
}

/// `JoinPathExtraData`: what all ways to join two rels have in common.
pub(crate) struct JoinPathExtraData<'e> {
    pub restrictlist: &'e [usize],
    pub mergeclause_list: Vec<usize>,
    pub inner_unique: bool,
    pub sjinfo: &'e Special,
    /// Its place in the list of the outer joins and semijoins.
    pub special: Option<usize>,
    pub semifactors: Option<SemiAntiJoinFactors>,
    pub param_source_rels: Relids,
}

/// `JoinCostWorkspace`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct JoinCostWorkspace {
    pub disabled_nodes: u32,
    pub startup_cost: f64,
    pub total_cost: f64,
    pub run_cost: f64,
    pub inner_run_cost: f64,
    pub inner_rescan_run_cost: f64,
    pub outer_rows: f64,
    pub inner_rows: f64,
    pub outer_skip_rows: f64,
    pub inner_skip_rows: f64,
    pub numbuckets: f64,
    pub numbatches: f64,
}

/// `PlannerInfo`, for the FROM clause of one query level.
pub(crate) struct PlannerInfo {
    /// Range entries, conditions, outer joins and equivalence classes (`simple_rte_array`, `join_info_list`, `eq_classes`).
    pub p: Problem,
    pub from: Rc<LogicalPlan>,
    pub rels: Vec<RelOptInfo>,
    /// By the members of each rel that is not a member itself (`simple_rel_array`, `join_rel_hash`).
    pub join_rel_hash: HashMap<Relids, RelId>,
    pub join_rel_level: Vec<Vec<RelId>>,
    pub initial_rels: Vec<RelId>,
    pub all_query_rels: Relids,
    /// The order the rows are wanted in; or grouped by, if any sequence of the keys and any direction will do.
    pub query_pathkeys: Vec<PathKey>,
    pub any_sequence: bool,
    pub tuple_fraction: f64,
    pub limit_tuples: f64,
    /// `glob->parallelModeOK`.
    pub parallel_mode_ok: bool,
    /// Rows of joined members for one set of outer rows (`ppi_rows`).
    pub param_rows: HashMap<(RelId, Relids), f64>,
    /// `unique_for_rels`, `non_unique_for_rels`.
    pub unique_for_rels: HashMap<(Option<RelId>, Relids, Relids), bool>,
    /// `MergeScanSelCache`, by condition, way round, kind of join and member.
    pub scansel_cache: HashMap<ScanSelCacheKey, [Span; 2]>,
    /// `left_bucketsize`, `right_bucketsize`.
    pub bucketsize: HashMap<BucketSizeKey, f64>,
}

impl PlannerInfo {
    pub fn new(p: Problem, from: Rc<LogicalPlan>, goal: &crate::paths::Goal) -> PlannerInfo {
        PlannerInfo {
            all_query_rels: p.base.or(p.outer),
            p,
            from,
            rels: Vec::new(),
            join_rel_hash: HashMap::new(),
            join_rel_level: Vec::new(),
            initial_rels: Vec::new(),
            query_pathkeys: Vec::new(),
            any_sequence: goal.any_sequence,
            tuple_fraction: goal.fraction,
            limit_tuples: goal.kept.unwrap_or(-1.0),
            parallel_mode_ok: false,
            param_rows: HashMap::new(),
            unique_for_rels: HashMap::new(),
            scansel_cache: HashMap::new(),
            bucketsize: HashMap::new(),
        }
    }

    pub fn rel(&self, id: RelId) -> &RelOptInfo {
        &self.rels[id]
    }
}
