//! Ported from PostgreSQL's `src/backend/optimizer/plan/initsplan.c` under the PostgreSQL License (THIRD_PARTY_NOTICES.md).
//!
//! What a FROM clause and its conditions ask for, before any way to answer it is looked at.
//!
//! The tree of joins as it was written becomes three lists: the range entries, the outer joins and semijoins with the
//! members each needs on its sides, and the conditions with the members each needs to be evaluated. Any order of joins
//! that respects these gives the same rows.
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use pgarbor_common::{PgError, Result};
use pgarbor_sql::ir::{BoolOp, BoundExpr, ExprKind, NullTest};
use pgarbor_sql::predicate::strip_relabel;
use pgarbor_types::TypeId;

use super::equivclass::{Classes, Operators};
use super::pathnodes::{ChildRel, RelId};
use super::placeholder::Computed;
use super::relids::{NullSets, Relids, ABOVE};
use crate::context::PlannerState;
use crate::join::sort_key;
use crate::logical::{LogicalNode, LogicalPlan, LogicalScan};
use crate::plan::JoinType;
use crate::pushdown::{is_strict_for_rels, is_volatile};

/// How the rows of two inputs are put together in the order in which the statement names them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Inner,
    Left,
    Full,
    Semi,
    Anti,
}

impl Kind {
    /// PG `IS_OUTER_JOIN`: conditions above it are not conditions of it.
    pub fn is_outer(self) -> bool {
        matches!(self, Kind::Left | Kind::Full | Kind::Anti)
    }
}

/// The joins as they were written.
#[derive(Debug)]
pub(crate) enum Tree {
    Entry(u32),
    /// `id` is the member number of an outer join, 0 for one that makes no column NULL.
    Join { kind: Kind, left: Box<Tree>, right: Box<Tree>, quals: Vec<BoundExpr>, id: u32, list: Option<(u32, usize)> },
    Where { input: Box<Tree>, quals: Vec<BoundExpr> },
}

impl Tree {
    /// The FROM list whose comma is the join at the top.
    fn from_list(&self) -> Option<u32> {
        match self {
            Tree::Entry(_) => None,
            Tree::Where { input, .. } => input.from_list(),
            Tree::Join { list, .. } => list.map(|(of, _)| of),
        }
    }
}

/// A range entry of the FROM clause.
#[derive(Debug)]
pub(crate) struct Entry {
    pub plan: LogicalPlan,
    /// Conditions on this entry alone.
    pub quals: Vec<usize>,
    /// Conditions on this and other entries.
    pub joins: Vec<usize>,
    /// Outer joins that can make its columns NULL.
    pub nulled_by: Relids,
    /// Columns of other entries that its rows are computed from.
    pub reads: Vec<BoundExpr>,
    pub reads_directly: Relids,
    /// The same, and what these read in turn.
    pub reads_all: Relids,
    pub read_by: Relids,
    pub rows: f64,
    /// Its plan, if it is not a table with a choice of ways to read it.
    pub node: Option<crate::plan::PlanNode>,
    /// The other ways to read it, each in an order that this plan does not have.
    pub others: Vec<std::rc::Rc<crate::paths::Path>>,
    /// Those that workers share.
    pub partial: Vec<std::rc::Rc<crate::paths::Path>>,
    /// A table with members, whose scans the paths here put together.
    pub inherits: bool,
}

impl Entry {
    pub fn scan(&self) -> Option<&LogicalScan> {
        match &self.plan.node {
            LogicalNode::Scan(scan) => Some(scan),
            _ => None,
        }
    }
}

/// An outer join, a semijoin or an antijoin (PG `SpecialJoinInfo`).
#[derive(Clone, Debug)]
pub(crate) struct Special {
    pub kind: Kind,
    /// 0 for semijoins and for antijoins that come from `NOT EXISTS`.
    pub id: u32,
    /// What has to be joined on either side before.
    pub min_left: Relids,
    /// The entries of the left side that the condition reads. `min_left` is the whole side where it reads none.
    pub read_left: Relids,
    pub min_right: Relids,
    /// What the statement has on either side.
    pub left: Relids,
    pub right: Relids,
    /// Joins this one changes places with (`(A leftjoin B) leftjoin C = A leftjoin (B leftjoin C)`): those above
    /// that have it on their left or right, and those below on its left or right.
    pub above_left: Relids,
    pub above_right: Relids,
    pub below_left: Relids,
    pub below_right: Relids,
    /// Its condition fails for a left row that is all NULL.
    pub strict: bool,
    /// For a semijoin whose right rows can be made unique first: the expressions, and the equality of each.
    pub unique: Option<UniqueBy>,
}

#[derive(Clone, Debug)]
pub(crate) struct UniqueBy {
    pub exprs: Vec<BoundExpr>,
    pub ops: Vec<pgarbor_common::Oid>,
    pub sorts: bool,
    pub hashes: bool,
    /// Expressions that are equal to others, or to a constant, in every row.
    pub same: Vec<BoundExpr>,
}

/// A condition (PG `RestrictInfo`).
#[derive(Clone, Debug)]
pub(crate) struct Clause {
    pub expr: BoundExpr,
    /// Members it names.
    pub relids: Relids,
    /// Members that must be joined before it is evaluated.
    pub required: Relids,
    /// Outer joins that must not have been done yet.
    pub incompatible: Relids,
    /// The side of its outer join that keeps rows without a partner.
    pub outer: Relids,
    /// It filters rows, instead of deciding which rows of an outer join are partners.
    pub filters: bool,
    /// Versions of one condition for different orders of outer joins: the first, and the others.
    pub has_clone: bool,
    pub is_clone: bool,
    /// It names no column.
    pub constant: bool,
    pub security: u32,
    /// Members named by the operands of a binary operator.
    pub left: Relids,
    pub right: Relids,
    /// An operator between two disjoint sets of members.
    pub joins: bool,
    /// Btree families in which the operator is the equality. Empty if a merge join cannot use it.
    pub families: Rc<Vec<pgarbor_common::Oid>>,
    pub hashes: bool,
    pub left_class: Option<usize>,
    pub right_class: Option<usize>,
    /// The class it was made for, if that asks for just one of its equalities.
    pub made_for: Option<usize>,
    /// The same for all versions of a condition.
    pub serial: usize,
    /// Its selectivity, if something else than an estimate says so.
    pub selectivity: Option<f64>,
}

impl Clause {
    /// PG `RINFO_IS_PUSHED_DOWN`.
    pub fn filters_in(&self, join: Relids) -> bool {
        self.filters || !self.required.within(join)
    }

    pub fn operands(&self) -> Option<(&BoundExpr, &BoundExpr)> {
        match &self.expr.kind {
            ExprKind::Op(o) => match o.args.as_slice() {
                [a, b] => Some((a, b)),
                _ => None,
            },
            _ => None,
        }
    }

    /// `operand` under the collation that the condition compares it by, which an explicit `COLLATE` on the other side
    /// may make another than its own.
    pub fn compared(&self, operand: &BoundExpr) -> BoundExpr {
        match &self.expr.kind {
            ExprKind::Op(o) => sort_key(operand, o.op.collation),
            _ => operand.clone(),
        }
    }

    /// Whether one operand belongs to `outer` and the other to `inner`; then whether the left one is the outer one
    /// (PG `clause_sides_match_join`).
    pub fn sides(&self, outer: Relids, inner: Relids) -> Option<bool> {
        if self.left.within(outer) && self.right.within(inner) {
            Some(true)
        } else if self.left.within(inner) && self.right.within(outer) {
            Some(false)
        } else {
            None
        }
    }
}

/// A node of the join tree with the members below it (PG `JoinTreeItem`).
struct Item {
    parent: Option<usize>,
    domain: usize,
    scope: Relids,
    inner: Relids,
    left: Relids,
    right: Relids,
    keeps: Relids,
    kind: Option<(Kind, u32)>,
    quals: Vec<BoundExpr>,
    /// Conditions that name entries outside of the place where they were written.
    moved_up: Vec<BoundExpr>,
    special: Option<Special>,
    postponed: Vec<BoundExpr>,
}

/// Where a condition is evaluated, as far as its place in the join tree decides.
struct Place<'p> {
    item: usize,
    special: Option<&'p Special>,
    scope: Relids,
    join: Option<Relids>,
    keeps: Relids,
    incompatible: Relids,
    equivalence: bool,
    has_clone: bool,
    is_clone: bool,
    may_postpone: bool,
}

/// Lists of entries that are joined with each other before anything else, by the collapse limits.
#[derive(Clone, Debug)]
pub(crate) enum Group {
    Entry(u32),
    Of(Vec<Group>),
}

#[derive(Debug)]
pub(crate) struct Problem {
    pub level: u32,
    pub entries: Vec<Option<Entry>>,
    pub nulls: NullSets,
    /// All range entries, and all outer joins.
    pub base: Relids,
    pub outer: Relids,
    pub specials: Vec<Special>,
    /// Outer joins below a condition that reads what they make NULL: no join that has them on its right side goes below
    /// such a condition, which would then take rows that the join has to keep.
    pub fixed: Relids,
    pub clauses: Vec<Clause>,
    /// Parts of the FROM clause whose rows are not made NULL by a join within: where a constant is the same for all.
    pub domains: Vec<Relids>,
    pub classes: Classes,
    pub ops: Operators,
    pub computed: Vec<Computed>,
    /// The entries below each outer join, with its member number.
    pub join_scopes: Vec<(Relids, u32)>,
    /// How each entry reads at the last place looked at that can name it.
    pub seen: Visible,
    /// Where each column is read.
    pub needed: HashMap<(u32, i16), Relids>,
    /// These columns, the first one named first.
    pub needed_order: Vec<(u32, i16)>,
    /// The security level of the conditions of the statement.
    pub security: u32,
    pub last_serial: usize,
    /// Conditions of outer joins that wait for the equivalence classes: those with the kept side on the left, on the
    /// right, and those of full joins.
    pub waiting: [Vec<(usize, Special)>; 3],
    pub limits: (usize, usize),
    /// The share of each join condition once the entries have their rows, so that the search estimates it once (PG
    /// `RestrictInfo.norm_selec` and `outer_selec`). `None` before that.
    pub shares: Option<RefCell<HashMap<ShareKey, f64>>>,
    /// Set while a member of an append relation, or a join of members, is looked at: estimates then go by the values of the
    /// members instead of those of the tables that the query names.
    pub view: Option<(RelId, Rc<ChildRel>)>,
}

/// A condition, for a semijoin or antijoin the relations on its right and their rows, and the member rel it is looked at in.
pub(crate) type ShareKey = (usize, Option<(Relids, u64)>, Option<RelId>);

/// Columns of each entry as they are at some place: made NULL by which joins.
pub(crate) type Visible = HashMap<u32, Relids>;

impl Problem {
    /// The scan of range entry `id`, or of the member that stands for it in the rel that is looked at.
    pub fn scan_of(&self, id: u32) -> Option<&LogicalScan> {
        match self.view.as_ref().and_then(|(_, child)| child.members.get(&id)) {
            Some((scan, _)) => Some(scan.as_ref()),
            None => self.entry(id).and_then(Entry::scan),
        }
    }

    /// The rows of range entry `id`, or of the member that stands for it.
    pub fn rows_of(&self, id: u32) -> Option<f64> {
        match self.view.as_ref().and_then(|(_, child)| child.members.get(&id)) {
            Some((_, rows)) => Some(*rows),
            None => self.entry(id).map(|e| e.rows),
        }
    }

    /// `e`, without what may have made its columns NULL, in the terms of the rel that is looked at.
    pub fn in_view(&self, e: &BoundExpr) -> Result<BoundExpr> {
        let e = self.plain(e)?;
        match &self.view {
            Some((_, child)) => child.adjust(e),
            None => Ok(e),
        }
    }

    pub fn entry(&self, id: u32) -> Option<&Entry> {
        self.entries.get(id as usize).and_then(Option::as_ref)
    }

    pub fn entry_mut(&mut self, id: u32) -> Option<&mut Entry> {
        self.entries.get_mut(id as usize).and_then(Option::as_mut)
    }

    /// Whether clause `id` holds a sub-select that cannot be pushed into a parameterized scan of `inner`.
    /// InitPlans and SubPlans whose args and test expression only reference outer rels are invariant
    /// across all rows of `inner` (PG allows them in `get_baserel_parampathinfo` and `Memoize` keys).
    pub fn unmovable_plan(&self, id: usize, inner: Relids) -> bool {
        self.clauses[id].expr.any(&mut |e| match &e.kind {
            ExprKind::SubLink(_) => true,
            ExprKind::SubPlan(sp) => {
                sp.args.iter().any(|a| self.relids(a).meets(inner))
                    || sp.test.as_deref().is_some_and(|t| self.relids(t).meets(inner))
            }
            _ => false,
        })
    }

    pub fn computed(&self, entry: u32, attnum: i16) -> Option<&Computed> {
        self.computed.iter().find(|c| c.entry == entry && c.attnum == attnum)
    }

    /// Members `e` names (PG `pull_varnos`).
    pub fn relids(&self, e: &BoundExpr) -> Relids {
        let mut columns = Vec::new();
        e.collect_columns(0, &mut columns);
        columns.iter().fold(Relids::EMPTY, |all, c| {
            let entry = NullSets::entry(c.rt_index);
            let own = self.computed(entry, c.attnum).map_or_else(|| Relids::one(entry), |c| c.at);
            all.or(own).or(self.nulls.joins(c.rt_index))
        })
    }

    /// `e` as it reads where the entries are made NULL as `visible` says.
    pub fn place(&mut self, e: BoundExpr, visible: &Visible) -> Result<BoundExpr> {
        let nulls = &mut self.nulls;
        e.transform(&mut |mut e: BoundExpr| {
            if let ExprKind::Column(c) = &mut e.kind {
                if c.levels_up == 0 {
                    c.rt_index = nulls.index(c.rt_index, visible.get(&c.rt_index).copied().unwrap_or_default());
                }
            }
            Ok(e)
        })
    }

    /// `e` as the rest of the planner knows it.
    pub fn plain(&self, e: &BoundExpr) -> Result<BoundExpr> {
        e.clone().transform(&mut |mut e: BoundExpr| {
            if let ExprKind::Column(c) = &mut e.kind {
                if c.levels_up == 0 {
                    c.rt_index = NullSets::entry(c.rt_index);
                }
            }
            Ok(e)
        })
    }

    /// `e` with the joins `with` added to, or those of `without` taken from, what may have made the columns of `of` NULL.
    pub fn renull(&mut self, e: BoundExpr, of: Option<Relids>, with: Relids, without: Relids) -> Result<BoundExpr> {
        let computed: Vec<(u32, i16, Relids)> = self.computed.iter().map(|c| (c.entry, c.attnum, c.at)).collect();
        let nulls = &mut self.nulls;
        e.transform(&mut |mut e: BoundExpr| {
            if let ExprKind::Column(c) = &mut e.kind {
                let entry = NullSets::entry(c.rt_index);
                let at = computed.iter().find(|x| x.0 == entry && x.1 == c.attnum).map_or_else(|| Relids::one(entry), |x| x.2);
                if c.levels_up == 0 && of.is_none_or(|of| at.within(of)) {
                    let joins = nulls.joins(c.rt_index).or(with).minus(without);
                    c.rt_index = nulls.index(entry, joins);
                }
            }
            Ok(e)
        })
    }

    /// Entries whose columns cannot all be NULL when `quals` hold.
    fn not_all_null(&self, quals: &[BoundExpr]) -> Result<Relids> {
        let mut out = Relids::EMPTY;
        for q in quals {
            let mut columns = Vec::new();
            q.collect_columns(0, &mut columns);
            let mut inside = false;
            for c in columns {
                let entry = NullSets::entry(c.rt_index);
                let computed = self.computed(entry, c.attnum);
                inside |= computed.is_some();
                // A value of a sub-query over one entry is NULL when the columns of that are.
                let of = computed.map_or(Some(entry), |c| c.within.single());
                if let Some(of) = of.filter(|of| !out.has(*of)) {
                    if is_strict_for_rels(q, &[c.rt_index])? {
                        out = out.with(of);
                    }
                }
            }
            if inside {
                let q = self.spread(q, &|_| false)?;
                let mut columns = Vec::new();
                q.collect_columns(0, &mut columns);
                for c in columns {
                    if !out.has(c.rt_index) && is_strict_for_rels(&q, &[c.rt_index])? {
                        out = out.with(c.rt_index);
                    }
                }
            }
        }
        Ok(out)
    }

    /// The columns of `e` are read at `at` (PG `add_vars_to_targetlist`).
    pub fn note_needed(&mut self, e: &BoundExpr, at: Relids) {
        let mut columns = Vec::new();
        e.collect_columns(0, &mut columns);
        for c in columns {
            let entry = NullSets::entry(c.rt_index);
            if let Some(computed) = self.computed.iter_mut().find(|x| x.entry == entry && x.attnum == c.attnum) {
                computed.needed = computed.needed.or(at);
                continue;
            }
            let column = (entry, c.attnum);
            let all = self.needed.entry(column).or_insert_with(|| {
                self.needed_order.push(column);
                Relids::EMPTY
            });
            *all = all.or(at);
        }
    }

    // -----------------------------------------------------------------------------------------
    // From the tree to the lists
    // -----------------------------------------------------------------------------------------

    /// Take the join tree apart (PG `deconstruct_jointree`). Returns what is to be joined with what.
    pub fn deconstruct(&mut self, st: &PlannerState, tree: Tree) -> Result<Vec<Group>> {
        self.domains = vec![Relids::EMPTY];
        let mut items = Vec::new();
        let groups = self.collect(tree, 0, &mut items)?;
        for i in 0..items.len() {
            self.distribute(st, &mut items, i)?;
        }
        for i in 0..items.len() {
            if !items[i].postponed.is_empty() {
                self.distribute_postponed(st, &mut items, i)?;
            }
        }
        self.reconsider_waiting(st)?;
        Ok(groups)
    }

    fn collect(&mut self, tree: Tree, domain: usize, items: &mut Vec<Item>) -> Result<Vec<Group>> {
        pgarbor_common::stack::check()?;
        let blank = Item {
            parent: None,
            domain,
            scope: Relids::EMPTY,
            inner: Relids::EMPTY,
            left: Relids::EMPTY,
            right: Relids::EMPTY,
            keeps: Relids::EMPTY,
            kind: None,
            quals: Vec::new(),
            moved_up: Vec::new(),
            special: None,
            postponed: Vec::new(),
        };
        match tree {
            Tree::Entry(id) => {
                self.domains[domain] = self.domains[domain].with(id);
                items.push(Item { scope: Relids::one(id), ..blank });
                Ok(vec![Group::Entry(id)])
            }
            Tree::Where { input, quals } => {
                let groups = self.collect(*input, domain, items)?;
                let below = items.len() - 1;
                items[below].parent = Some(items.len());
                let (scope, inner) = (items[below].scope, items[below].inner);
                items.push(Item { scope, inner, quals, ..blank });
                Ok(groups)
            }
            Tree::Join { kind, left, right, quals, id, list } => {
                let new_domain = |p: &mut Problem| {
                    p.domains.push(Relids::EMPTY);
                    p.domains.len() - 1
                };
                let own = if matches!(kind, Kind::Inner | Kind::Semi) { domain } else { new_domain(self) };
                let left_domain = match kind {
                    Kind::Full => new_domain(self),
                    _ => domain,
                };
                let extends_list = list.is_some_and(|(of, _)| left.from_list() == Some(of));
                let mut groups = self.collect(*left, left_domain, items)?;
                let l = items.len() - 1;
                let right_domain = match kind {
                    Kind::Full => new_domain(self),
                    _ => own,
                };
                let right_groups = self.collect(*right, right_domain, items)?;
                let r = items.len() - 1;
                if own != domain {
                    let mut below = self.domains[right_domain];
                    if kind == Kind::Full {
                        below = below.or(self.domains[left_domain]);
                        self.domains[own] = below;
                    }
                    self.domains[domain] = self.domains[domain].or(below);
                }
                let (left, right) = (items[l].scope, items[r].scope);
                let mut scope = left.or(right);
                if id != 0 {
                    scope = scope.with(id);
                    self.domains[domain] = self.domains[domain].with(id);
                    self.outer = self.outer.with(id);
                    let nulled = if kind == Kind::Full { left.or(right) } else { right };
                    for e in nulled.iter() {
                        if let Some(e) = self.entry_mut(e) {
                            e.nulled_by = e.nulled_by.with(id);
                        }
                    }
                }
                let inner = if kind == Kind::Inner { left.or(right) } else { items[l].inner.or(items[r].inner) };
                let keeps = match kind {
                    Kind::Inner | Kind::Semi => Relids::EMPTY,
                    Kind::Left | Kind::Anti => left,
                    Kind::Full => scope,
                };
                items[l].parent = Some(items.len());
                items[r].parent = Some(items.len());
                items.push(Item { domain: own, scope, inner, left, right, keeps, kind: Some((kind, id)), quals, ..blank });
                let most = self.limits.1;
                if kind == Kind::Full {
                    return Ok(vec![Group::Of(vec![Group::Of(groups), Group::Of(right_groups)])]);
                }
                if let Some((_, after)) = list {
                    // PG `deconstruct_recurse` for a `FromExpr`: a part with several members is merged while the
                    // list, with the items still to come, stays within `from_collapse_limit`.
                    let mut all = Vec::new();
                    let add = |all: &mut Vec<Group>, mut part: Vec<Group>, left_over: usize| {
                        if part.len() <= 1 || all.len() + part.len() + left_over <= self.limits.0 {
                            all.append(&mut part);
                        } else {
                            all.push(Group::Of(part));
                        }
                    };
                    if extends_list {
                        all = groups;
                    } else {
                        add(&mut all, groups, after + 1);
                    }
                    add(&mut all, right_groups, after);
                    return Ok(all);
                }
                if groups.len() + right_groups.len() <= most {
                    groups.extend(right_groups);
                    return Ok(groups);
                }
                let part = |mut g: Vec<Group>| if g.len() == 1 { g.remove(0) } else { Group::Of(g) };
                Ok(vec![part(groups), part(right_groups)])
            }
        }
    }

    fn distribute(&mut self, st: &PlannerState, items: &mut [Item], i: usize) -> Result<()> {
        let item = &mut items[i];
        let mut quals = std::mem::take(&mut item.moved_up);
        quals.append(&mut item.quals);
        let (scope, keeps) = (item.scope, item.keeps);
        let mut special = None;
        let mut join = None;
        let mut may_postpone = false;
        if let Some((kind, id)) = item.kind.filter(|(kind, _)| *kind != Kind::Inner) {
            let (left, right, inner) = (item.left, item.right, item.inner);
            let found = self.special(st, (left, right), inner, kind, id, &quals)?;
            if kind != Kind::Semi {
                join = Some(found.min_left.or(found.min_right));
            }
            if kind == Kind::Left && found.strict {
                may_postpone = true;
                join = join.map(|j| j.or(found.below_left).or(found.below_right));
            }
            special = Some(found);
        }
        if items[i].kind.is_none() {
            let named = quals.iter().fold(Relids::EMPTY, |all, q| all.or(self.relids(q)));
            for below in self.specials.iter().filter(|s| s.id != 0 && scope.has(s.id) && named.meets(s.right)) {
                self.fixed = self.fixed.with(below.id);
            }
        }
        for q in quals {
            let place = Place {
                item: i,
                special: special.as_ref(),
                scope,
                join,
                keeps,
                incompatible: Relids::EMPTY,
                equivalence: true,
                has_clone: false,
                is_clone: false,
                may_postpone,
            };
            self.add_condition(st, items, q, &place)?;
        }
        if let Some(special) = special {
            items[i].special = Some(special.clone());
            self.specials.push(special);
        }
        Ok(())
    }

    /// The conditions of a left join that may change places with others: one version of each for every order (PG
    /// `deconstruct_distribute_oj_quals`).
    fn distribute_postponed(&mut self, st: &PlannerState, items: &mut [Item], i: usize) -> Result<()> {
        let quals = std::mem::take(&mut items[i].postponed);
        let Some(id) = items[i].special.as_ref().map(|s| s.id) else { return Ok(()) };
        // Joins further up have been added to it since.
        let Some(own) = self.specials.iter().find(|s| s.id == id).cloned() else { return Ok(()) };
        let scope = own.left.or(own.right).with(own.id);
        let join = own.min_left.or(own.min_right);
        let base = |special, scope, join| Place {
            item: i,
            special,
            scope,
            join: Some(join),
            keeps: own.left,
            incompatible: Relids::EMPTY,
            equivalence: true,
            has_clone: false,
            is_clone: false,
            may_postpone: false,
        };
        let (above, below) = (own.above_right, own.below_left);
        if above.is_empty() && below.is_empty() {
            for q in quals {
                self.add_condition(st, items, q, &base(Some(&own), scope, join))?;
            }
            return Ok(());
        }
        let mut quals = quals;
        if !below.is_empty() {
            quals = self.renull_all(quals, None, Relids::EMPTY, below)?;
        }
        let mut incompatible = below.or(above).with(own.id);
        let mut done = Relids::EMPTY;
        let serial = self.last_serial;
        for other in 0..items.len() {
            let Some(sj) = items[other].special.clone() else { continue };
            let (is_below, is_above) = (below.has(sj.id), above.has(sj.id));
            if !is_below && !is_above && sj.id != own.id {
                continue;
            }
            self.last_serial = serial;
            if is_above {
                quals = self.renull_all(quals, Some(own.left), Relids::one(sj.id), Relids::EMPTY)?;
                incompatible = incompatible.without(sj.id);
            }
            let (mut here, mut needs) = (scope.or(done), join.or(done));
            if is_above {
                here = here.with(sj.id);
                needs = needs.with(sj.id).without(own.id);
            }
            let first = done.is_empty();
            for q in &quals {
                let place = Place {
                    item: other,
                    incompatible,
                    equivalence: first,
                    has_clone: first,
                    is_clone: !first,
                    ..base(Some(&own), here, needs)
                };
                self.add_condition(st, items, q.clone(), &place)?;
            }
            if is_below {
                quals = self.renull_all(quals, Some(sj.right), Relids::one(sj.id), Relids::EMPTY)?;
                incompatible = incompatible.without(sj.id);
            }
            done = done.with(sj.id);
        }
        Ok(())
    }

    fn renull_all(&mut self, quals: Vec<BoundExpr>, of: Option<Relids>, with: Relids, without: Relids) -> Result<Vec<BoundExpr>> {
        quals.into_iter().map(|q| self.renull(q, of, with, without)).collect()
    }

    /// What an outer join or semijoin needs on its sides (PG `make_outerjoininfo`).
    fn special(&mut self, st: &PlannerState, sides: (Relids, Relids), inner: Relids, kind: Kind, id: u32, quals: &[BoundExpr]) -> Result<Special> {
        let (left, right) = sides;
        let mut out = Special {
            kind,
            id,
            min_left: left,
            read_left: Relids::EMPTY,
            min_right: right,
            left,
            right,
            above_left: Relids::EMPTY,
            above_right: Relids::EMPTY,
            below_left: Relids::EMPTY,
            below_right: Relids::EMPTY,
            strict: false,
            unique: None,
        };
        if kind == Kind::Semi {
            out.unique = self.unique_by(st, right, quals)?;
        }
        if kind == Kind::Full {
            return Ok(out);
        }
        let named = quals.iter().fold(Relids::EMPTY, |all, q| all.or(self.relids(q)));
        let strict = self.not_all_null(quals)?;
        out.strict = strict.meets(left);
        let mut min_left = named.and(left);
        out.read_left = min_left;
        let mut min_right = named.or(inner).and(right);
        let (mut below_left, mut below_right) = (Relids::EMPTY, Relids::EMPTY);
        let half = matches!(kind, Kind::Semi | Kind::Anti);
        for other in &self.specials {
            let whole = other.left.or(other.right);
            let whole = if other.id != 0 { whole.with(other.id) } else { whole };
            if other.kind == Kind::Full {
                if left.meets(other.left.or(other.right)) {
                    min_left = min_left.or(whole);
                }
                if right.meets(other.left.or(other.right)) {
                    min_right = min_right.or(whole);
                }
                continue;
            }
            // An expression computed above the other join does not move below it.
            let stuck = other.id != 0 && self.reads_computed_with(quals, other.id);
            if left.meets(other.right) {
                if named.meets(other.right) && (stuck || half || !strict.meets(other.min_right)) {
                    min_left = min_left.or(whole);
                } else if kind == Kind::Left && other.kind == Kind::Left && strict.meets(other.min_right) && !named.meets(other.left) {
                    min_left = min_left.without(other.id);
                    below_left = below_left.with(other.id);
                }
            }
            if right.meets(other.right) {
                let other_half = matches!(other.kind, Kind::Semi | Kind::Anti);
                let stuck = stuck || self.fixed.has(other.id);
                if named.meets(other.right) || !named.meets(other.min_left) || stuck || half || other_half || !other.strict {
                    min_right = min_right.or(whole);
                } else if kind == Kind::Left && other.kind == Kind::Left {
                    min_right = min_right.without(other.id);
                    below_right = below_right.with(other.id);
                }
            }
        }
        for c in &self.computed {
            if c.within.within(right) {
                min_right = min_right.or(c.at);
            }
        }
        out.min_left = if min_left.is_empty() { left } else { min_left };
        out.min_right = if min_right.is_empty() { right } else { min_right };
        out.below_left = below_left.minus(out.min_left);
        out.below_right = below_right.minus(out.min_right);
        for other in &mut self.specials {
            if other.id == 0 {
                continue;
            }
            if out.below_left.has(other.id) {
                other.above_left = other.above_left.with(id);
            } else if out.below_right.has(other.id) {
                other.above_right = other.above_right.with(id);
            }
        }
        Ok(out)
    }

    /// Whether `quals` name an expression that is computed with the join `id` done.
    fn reads_computed_with(&self, quals: &[BoundExpr], id: u32) -> bool {
        let mut columns = Vec::new();
        quals.iter().for_each(|q| q.collect_columns(0, &mut columns));
        columns.iter().any(|c| self.computed(NullSets::entry(c.rt_index), c.attnum).is_some_and(|c| c.at.has(id)))
    }

    /// The expressions of the right side of a semijoin that its condition compares with the left side, if that is all the
    /// condition does (PG `compute_semijoin_info`).
    fn unique_by(&mut self, st: &PlannerState, right: Relids, quals: &[BoundExpr]) -> Result<Option<UniqueBy>> {
        let mut out = UniqueBy { exprs: Vec::new(), ops: Vec::new(), sorts: true, hashes: true, same: Vec::new() };
        for q in quals {
            let all = self.relids(q);
            if !all.meets(right) || all.within(right) {
                if is_volatile(q) {
                    return Ok(None);
                }
                continue;
            }
            let ExprKind::Op(o) = &q.kind else { return Ok(None) };
            let [a, b] = o.args.as_slice() else { return Ok(None) };
            let (left_ids, right_ids) = (self.relids(a), self.relids(b));
            let (op, e) = if !right_ids.is_empty() && right_ids.within(right) && !left_ids.meets(right) {
                (o.op.op, b)
            } else if !left_ids.is_empty() && left_ids.within(right) && !right_ids.meets(right) {
                match self.ops.facts(st, o.op.op).map(|f| f.commutator).filter(|c| *c != 0) {
                    Some(op) => (op, a),
                    None => return Ok(None),
                }
            } else {
                return Ok(None);
            };
            let facts = self.ops.facts(st, op);
            out.sorts &= facts.as_ref().is_some_and(|f| !f.families.is_empty());
            out.hashes &= facts.as_ref().is_some_and(|f| f.hashes);
            if !(out.sorts || out.hashes) || is_volatile(e) {
                return Ok(None);
            }
            out.ops.push(op);
            // Rows are made unique as the condition tells them apart.
            // A comparison without a collation, or with conflicting ones, is left to fail where it runs.
            let collated = st.ctx.env.collation_info(o.op.collation).is_some();
            let agree = !collated || crate::join::collations_agree(st, e.collation, o.op.collation);
            out.exprs.push(if agree { e.clone() } else { sort_key(e, o.op.collation) });
        }
        Ok((!out.exprs.is_empty()).then_some(out))
    }

    // -----------------------------------------------------------------------------------------
    // Conditions
    // -----------------------------------------------------------------------------------------

    /// A condition whose fate is not decided yet.
    pub fn condition(&mut self, st: &PlannerState, expr: BoundExpr, required: Relids) -> Clause {
        self.last_serial += 1;
        let relids = self.relids(&expr);
        let mut clause = Clause {
            relids,
            required: if required.is_empty() { relids } else { required },
            incompatible: Relids::EMPTY,
            outer: Relids::EMPTY,
            filters: true,
            has_clone: false,
            is_clone: false,
            constant: false,
            security: self.security,
            left: Relids::EMPTY,
            right: Relids::EMPTY,
            joins: false,
            families: Rc::default(),
            hashes: false,
            left_class: None,
            right_class: None,
            made_for: None,
            serial: self.last_serial,
            selectivity: None,
            expr,
        };
        if let Some((a, b)) = clause.operands() {
            let (left, right) = (self.relids(a), self.relids(b));
            clause.joins = !left.is_empty() && !right.is_empty() && !left.meets(right);
            (clause.left, clause.right) = (left, right);
            if let ExprKind::Op(o) = &clause.expr.kind {
                // PG `check_hashjoinable`: what a sub-plan runs is not looked into.
                let volatile = clause.expr.is_volatile_around_sublinks();
                if let Some(facts) = self.ops.facts(st, o.op.op).filter(|_| !volatile) {
                    clause.families = facts.families.clone();
                    clause.hashes = facts.hashes && clause.joins;
                }
            }
        }
        clause
    }

    fn add_condition(&mut self, st: &PlannerState, items: &mut [Item], expr: BoundExpr, place: &Place<'_>) -> Result<()> {
        let named = self.relids(&expr);
        if !named.within(place.scope) {
            let mut up = items[place.item].parent;
            while let Some(i) = up {
                if named.within(items[i].scope) {
                    items[i].moved_up.push(expr);
                    return Ok(());
                }
                up = items[i].parent;
            }
            return Err(PgError::internal("failed to postpone qual containing lateral reference"));
        }
        if place.join.is_some_and(|j| !named.within(j)) {
            return Err(PgError::internal("JOIN qualification cannot refer to other relations"));
        }
        let domain = items[place.item].domain;
        let mut required = named;
        let mut constant = false;
        if named.is_empty() {
            if let Some(join) = place.join {
                required = join;
            } else if is_volatile(&expr) {
                required = place.scope;
            } else {
                required = if domain == 0 { self.domains[0] } else { self.domain_least(place.scope) };
                constant = true;
            }
        }
        let of_outer = required.meets(place.keeps);
        if of_outer {
            if place.may_postpone {
                items[place.item].postponed.push(expr);
                return Ok(());
            }
            required = place.join.unwrap_or(required);
        } else if self.is_known_null(&expr) {
            return Ok(());
        }
        let mut clause = self.condition(st, expr, required);
        clause.filters = !of_outer;
        clause.constant = constant;
        clause.incompatible = place.incompatible;
        clause.outer = place.keeps;
        // A qual from above a Semi/Anti join whose required relids meet the join's RHS (e.g. via
        // a PHV spanning the Semi/Anti join, PG `join:11608`) must not be pushed down into that RHS.
        if place.special.is_none_or(|sp| !matches!(sp.kind, Kind::Semi | Kind::Anti)) {
            for s in &self.specials {
                if matches!(s.kind, Kind::Semi | Kind::Anti)
                    && s.min_left.within(place.scope)
                    && s.min_right.within(place.scope)
                    && required.meets(s.min_right)
                {
                    clause.outer = clause.outer.or(s.right);
                }
            }
        }
        clause.has_clone = place.has_clone;
        clause.is_clone = place.is_clone;
        if required.len() > 1 {
            let at = if place.is_clone { required.and(self.base) } else { required };
            let expr = clause.expr.clone();
            self.note_needed(&expr, at);
        }
        // A condition that reads nothing of this level gates the join as it stands: a class of two such values would
        // have no relation left to compare them at.
        if clause.families.is_empty() || named.is_empty() {
            return self.assign(clause);
        }
        if !of_outer {
            if place.equivalence && !clause.outer.meets(required) {
                match self.equate(st, clause, domain)? {
                    None => return Ok(()),
                    Some(left) => clause = left,
                }
            }
            if !clause.families.is_empty() {
                self.find_classes(st, &mut clause);
            }
            return self.assign(clause);
        }
        if clause.joins {
            self.find_classes(st, &mut clause);
            let (left, right) = (clause.left, clause.right);
            if let Some(special) = place.special {
                let side = if left.within(place.keeps) && !right.meets(place.keeps) {
                    Some(0)
                } else if right.within(place.keeps) && !left.meets(place.keeps) {
                    Some(1)
                } else if special.kind == Kind::Full {
                    Some(2)
                } else {
                    None
                };
                if let Some(side) = side {
                    self.clauses.push(clause);
                    self.waiting[side].push((self.clauses.len() - 1, special.clone()));
                    return Ok(());
                }
            }
        }
        self.assign(clause)
    }

    /// Whether `x IS NULL` holds since an antijoin keeps only the rows without a partner (PG
    /// `check_redundant_nullability_qual`).
    fn is_known_null(&self, e: &BoundExpr) -> bool {
        let Some(rt_index) = forced_null(e) else { return false };
        let joins = self.nulls.joins(rt_index);
        self.specials.iter().any(|s| s.kind == Kind::Anti && s.id != 0 && joins.has(s.id))
    }

    /// Whether the join of `outer` and `inner` into `joined` is where an antijoin that was written as a left join is made.
    pub fn from_left_join(&self, joined: Relids, outer: Relids, inner: Relids) -> bool {
        self.specials.iter().any(|s| s.kind == Kind::Anti && s.id != 0 && joined.has(s.id) && !outer.has(s.id) && !inner.has(s.id))
    }

    /// Give a condition to the entries it needs (PG `distribute_restrictinfo_to_rels`).
    pub fn assign(&mut self, clause: Clause) -> Result<()> {
        self.clauses.push(clause);
        let id = self.clauses.len() - 1;
        self.assign_known(id)
    }

    pub fn assign_known(&mut self, id: usize) -> Result<()> {
        match self.is_decided(id) {
            Some(true) => return Ok(()),
            Some(false) => {
                self.clauses[id].expr = BoundExpr::bool_const(false);
                self.clauses[id].security = 0;
            }
            None => {}
        }
        let required = self.clauses[id].required;
        if let Some(entry) = required.single() {
            match self.entry_mut(entry) {
                Some(e) => e.quals.push(id),
                None => return Err(PgError::internal("a condition on an unknown range entry")),
            }
            return Ok(());
        }
        for entry in required.and(self.base).iter() {
            if let Some(e) = self.entry_mut(entry) {
                e.joins.push(id);
            }
        }
        Ok(())
    }

    /// What a test for NULL of a column that cannot be NULL is in every row (PG `restriction_is_always_true` and
    /// `restriction_is_always_false`).
    fn is_decided(&self, id: usize) -> Option<bool> {
        let clause = &self.clauses[id];
        if clause.has_clone || clause.is_clone {
            return None;
        }
        let of = |e: &BoundExpr| match &e.kind {
            ExprKind::NullTest(t) if !t.row_semantics && self.never_null(&t.arg) => Some(!t.is_null),
            _ => None,
        };
        match &clause.expr.kind {
            ExprKind::Bool(b) if b.op == BoolOp::Or => {
                if b.args.iter().any(|a| of(a) == Some(true)) {
                    Some(true)
                } else if b.args.iter().all(|a| of(a) == Some(false)) {
                    Some(false)
                } else {
                    None
                }
            }
            _ => of(&clause.expr),
        }
    }

    pub(crate) fn never_null(&self, e: &BoundExpr) -> bool {
        let ExprKind::Column(c) = &e.kind else { return false };
        if c.levels_up != 0 || !self.nulls.joins(c.rt_index).is_empty() {
            return false;
        }
        self.classes.not_null.contains(&(NullSets::entry(c.rt_index), c.attnum))
    }

    /// The expression `x IS NOT NULL` for `x = x`.
    pub fn not_null(e: BoundExpr) -> BoundExpr {
        BoundExpr::new(ExprKind::NullTest(Box::new(NullTest { arg: e, is_null: false, row_semantics: false })), TypeId::BOOL)
    }

    /// Which entries have to be joined first because others read their columns (PG `create_lateral_join_info`).
    pub fn note_lateral(&mut self) {
        let ids: Vec<u32> = self.base.iter().collect();
        for &id in &ids {
            let Some(e) = self.entry(id) else { continue };
            let reads = e.reads.iter().fold(Relids::EMPTY, |all, r| all.or(self.relids(r)));
            let reads = reads.and(self.base);
            if let Some(e) = self.entry_mut(id) {
                (e.reads_directly, e.reads_all, e.read_by) = (reads, reads, Relids::EMPTY);
            }
        }
        let computed: Vec<(Relids, Relids)> = self.computed.iter().filter(|c| !c.reads.is_empty()).map(|c| (c.at, c.reads.and(self.base))).collect();
        for (at, reads) in computed {
            let alone = at.single();
            for id in at.and(self.base).iter() {
                if let Some(e) = self.entry_mut(id) {
                    e.reads_all = e.reads_all.or(reads);
                    if alone.is_some() {
                        e.reads_directly = e.reads_directly.or(reads);
                    }
                }
            }
        }
        for &id in &ids {
            let Some(reads) = self.entry(id).map(|e| e.reads_all).filter(|r| !r.is_empty()) else { continue };
            for other in &ids {
                if let Some(e) = self.entry_mut(*other).filter(|e| e.reads_all.has(id)) {
                    e.reads_all = e.reads_all.or(reads);
                }
            }
        }
        for &id in &ids {
            let Some(reads) = self.entry(id).map(|e| e.reads_all) else { continue };
            for other in reads.iter() {
                if let Some(e) = self.entry_mut(other) {
                    e.read_by = e.read_by.with(id);
                }
            }
        }
    }
}

/// The range index of the column that `e` says is NULL (PG `find_forced_null_var`).
pub(crate) fn forced_null(e: &BoundExpr) -> Option<u32> {
    let arg = match &e.kind {
        ExprKind::NullTest(t) if t.is_null && !t.row_semantics => &t.arg,
        ExprKind::BooleanTest(t) if t.test == pgarbor_sql::ir::BoolTestKind::IsUnknown => &t.arg,
        _ => return None,
    };
    match &arg.kind {
        ExprKind::Column(c) if c.levels_up == 0 => Some(c.rt_index),
        _ => None,
    }
}

/// The parts of a planned FROM clause that the join planner knows how to take apart: joins and conditions over scans.
pub(crate) fn is_known(lp: &LogicalPlan, level: u32, seen: &mut Vec<u32>) -> bool {
    match &lp.node {
        LogicalNode::Join(j) => {
            // The right rows of a semijoin are gone above it.
            lp.level == level && is_known(&j.left, level, seen) && is_known(&j.right, level, seen)
        }
        // A gate stays above the joins: the search plans what is below it.
        LogicalNode::Filter(f) => lp.level == level && !f.quals.iter().all(crate::gating::is_gate) && is_known(&f.input, level, seen),
        LogicalNode::Project(p) => crate::build::marked_scan(lp).is_some() && is_known(&p.input, level, seen),
        LogicalNode::Scan(scan) => {
            let rt = scan.rt_index;
            let known = rt != 0 && !seen.contains(&rt);
            seen.push(rt);
            known && lp.level == level
        }
        _ => false,
    }
}

/// `true` where `join` returns only rows of its left side.
pub(crate) fn kind_of(join: JoinType) -> (Kind, bool) {
    match join {
        JoinType::Inner => (Kind::Inner, false),
        JoinType::Left => (Kind::Left, false),
        JoinType::Right => (Kind::Left, true),
        JoinType::Full => (Kind::Full, false),
        JoinType::Semi => (Kind::Semi, false),
        JoinType::Anti => (Kind::Anti, false),
        JoinType::RightSemi => (Kind::Semi, true),
        JoinType::RightAnti => (Kind::Anti, true),
    }
}

/// The part of the target lists that reads members above all joins.
pub(crate) fn above() -> Relids {
    Relids::one(ABOVE)
}

/// Whether `e` is a column, maybe under another name for its type.
pub(crate) fn is_column(e: &BoundExpr) -> bool {
    matches!(strip_relabel(e).kind, ExprKind::Column(_))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_sql::ir::{SubLinkKind, SubPlanRef};

    fn clause(expr: BoundExpr) -> Clause {
        Clause {
            expr,
            relids: Relids::EMPTY,
            required: Relids::EMPTY,
            incompatible: Relids::EMPTY,
            outer: Relids::EMPTY,
            filters: false,
            has_clone: false,
            is_clone: false,
            constant: false,
            security: 0,
            left: Relids::EMPTY,
            right: Relids::EMPTY,
            joins: false,
            families: Rc::new(Vec::new()),
            hashes: false,
            left_class: None,
            right_class: None,
            made_for: None,
            serial: 0,
            selectivity: None,
        }
    }

    fn subplan_expr(args: Vec<BoundExpr>, test: Option<BoundExpr>) -> BoundExpr {
        BoundExpr::new(
            ExprKind::SubPlan(Box::new(SubPlanRef {
                plan_id: 0,
                kind: SubLinkKind::Exists,
                test: test.map(Box::new),
                ops: Vec::new(),
                eq_ops: Vec::new(),
                use_hash: false,
                unknown_eq_false: false,
                args,
            })),
            TypeId::BOOL,
        )
    }

    fn empty_problem(clauses: Vec<Clause>) -> Problem {
        Problem {
            level: 0,
            entries: Vec::new(),
            nulls: NullSets::new(),
            base: Relids::EMPTY,
            outer: Relids::EMPTY,
            specials: Vec::new(),
            fixed: Relids::EMPTY,
            clauses,
            domains: Vec::new(),
            classes: Classes::default(),
            ops: Operators::default(),
            computed: Vec::new(),
            join_scopes: Vec::new(),
            seen: HashMap::new(),
            needed: HashMap::new(),
            needed_order: Vec::new(),
            security: 0,
            last_serial: 0,
            waiting: [Vec::new(), Vec::new(), Vec::new()],
            limits: (8, 8),
            shares: None,
            view: None,
        }
    }

    #[test]
    fn unmovable_plan_allows_outer_only_subplan_args() {
        let outer_col = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let inner_col = BoundExpr::column(0, 2, 1, TypeId::INT4);
        let inner = Relids::one(2);
        let problem = empty_problem(vec![
            clause(subplan_expr(vec![outer_col.clone()], None)),
            clause(subplan_expr(vec![inner_col.clone()], None)),
            clause(subplan_expr(vec![outer_col], Some(inner_col))),
        ]);
        assert!(!problem.unmovable_plan(0, inner));
        assert!(problem.unmovable_plan(1, inner));
        assert!(problem.unmovable_plan(2, inner));
    }
}
