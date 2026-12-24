//! Ways to produce the rows of a set of joined members, and which of them are kept (PG `pathnode.c`, `pathkeys.c`).
use std::rc::Rc;

use pgarbor_catalog::index_am;
use pgarbor_common::{Oid, Result};
use pgarbor_sql::ir::BoundExpr;

use super::problem::{Problem, UniqueBy};
use super::relids::Relids;
use crate::context::PlannerState;
use crate::index::Pick;
use crate::join_cost::Input;
use crate::plan::{PlanNode, SortKeySpec};
use crate::scan_cost::Cost;

/// Rows are sorted by the values of a class (PG `PathKey`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Key {
    pub class: usize,
    pub family: Oid,
    pub descending: bool,
    pub nulls_first: bool,
}

/// How a join puts rows together: an outer row with each inner row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Match {
    Inner,
    Left,
    Right,
    Full,
    Semi,
    Anti,
    /// The outer side is made unique first, or the inner one.
    UniqueOuter,
    UniqueInner,
}

impl Match {
    pub fn is_outer(self) -> bool {
        matches!(self, Match::Left | Match::Right | Match::Full | Match::Anti)
    }

    /// PG `JOIN_INNER` once a side is unique.
    pub fn plain(self) -> Match {
        match self {
            Match::UniqueOuter | Match::UniqueInner => Match::Inner,
            other => other,
        }
    }
}

/// How a table is read.
#[derive(Debug)]
pub(crate) struct Scanned {
    pub entry: u32,
    pub quals: Vec<BoundExpr>,
    pub names: Vec<SortKeySpec>,
    pub loops: Option<f64>,
    pub pick: Pick,
}

/// The two inputs of a join, with the conditions it checks.
#[derive(Debug)]
pub(crate) struct Joined {
    pub how: Match,
    pub outer: Rc<Path>,
    pub inner: Rc<Path>,
    pub relids: Relids,
    pub clauses: Vec<usize>,
    /// Conditions the inner side checks already.
    pub done: Vec<usize>,
    pub unique: bool,
}

#[derive(Debug)]
pub(crate) enum What {
    Table(Scanned),
    Plan(Box<PlanNode>),
    /// A sub-select or a tree of tables, read in another way than the cheapest one.
    Upper(Rc<crate::paths::Path>),
    /// There are no rows.
    Nothing,
    Kept(Rc<Path>),
    Remembered { input: Rc<Path>, by: Vec<BoundExpr>, binary: bool },
    /// The rows are unique as they are, or made unique by hashing, or by sorting.
    Unique { input: Rc<Path>, by: UniqueBy, how: Unique },
    Nested(Joined),
    Merged { join: Joined, keys: Vec<usize>, by: Vec<Key>, sorts: [Option<Vec<Key>>; 2], kept: bool },
    Hashed { join: Joined, keys: Vec<usize> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unique {
    Already,
    Hashed,
    Sorted,
}

#[derive(Debug)]
pub(crate) struct Path {
    pub what: What,
    pub relids: Relids,
    pub rows: f64,
    pub cost: Cost,
    pub again: Cost,
    pub disabled: u32,
    pub width: f64,
    pub keys: Vec<Key>,
    /// Members whose current row it depends on (PG `PATH_REQ_OUTER`), and the conditions it checks with them.
    pub needs: Relids,
    pub checks: Vec<usize>,
    /// An index answers all of these.
    pub searches: bool,
    /// Its node keeps the rows, and can go back to an earlier one.
    pub keeps_rows: bool,
    pub goes_back: bool,
}

impl Path {
    pub fn input(&self) -> Input {
        Input { cost: self.cost, again: self.again, rows: self.rows, width: self.width }
    }
}

/// The rows some members have when they are joined (PG `RelOptInfo`).
#[derive(Debug)]
pub(crate) struct Rel {
    pub relids: Relids,
    pub rows: f64,
    pub width: f64,
    pub paths: Vec<Rc<Path>>,
    /// The best ones: of all, and to get the first row, of those that need no outer row; and one for each set of rows
    /// needed.
    pub cheapest: Option<Rc<Path>>,
    pub quickest: Option<Rc<Path>>,
    pub by_needs: Vec<Rc<Path>>,
    pub unique: Option<Option<Rc<Path>>>,
    /// Conditions that need more members.
    pub joins: Vec<usize>,
    pub class_joins: bool,
    pub reads: Relids,
    pub reads_directly: Relids,
    /// What it costs to compute for one row what the rows of the inputs do not have.
    pub computes: f64,
    /// A way that is quicker with its first row is kept; and also if it depends on outer rows.
    pub first_rows: bool,
    pub first_rows_by_needs: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Equal,
    First,
    Second,
    Different,
}

/// How two lists of keys relate (PG `compare_pathkeys`).
fn keys_verdict(a: &[Key], b: &[Key]) -> Verdict {
    let both = a.len().min(b.len());
    match (a[..both] == b[..both], a.len().cmp(&b.len())) {
        (false, _) => Verdict::Different,
        (true, std::cmp::Ordering::Equal) => Verdict::Equal,
        (true, std::cmp::Ordering::Greater) => Verdict::First,
        (true, std::cmp::Ordering::Less) => Verdict::Second,
    }
}

/// Which set is the smaller one (PG `bms_subset_compare`, with `First` if `a` is within `b`).
fn needs_verdict(a: Relids, b: Relids) -> Verdict {
    match (a.within(b), b.within(a)) {
        (true, true) => Verdict::Equal,
        (true, false) => Verdict::First,
        (false, true) => Verdict::Second,
        (false, false) => Verdict::Different,
    }
}

/// PG `compare_path_costs`.
pub(crate) fn compare_costs(a: &Path, b: &Path, by_startup: bool) -> std::cmp::Ordering {
    let key = |p: &Path| if by_startup { (p.cost.startup, p.cost.total) } else { (p.cost.total, p.cost.startup) };
    let (x, y) = (key(a), key(b));
    a.disabled.cmp(&b.disabled).then(x.0.total_cmp(&y.0)).then(x.1.total_cmp(&y.1))
}

impl Rel {
    pub fn new(relids: Relids, rows: f64, width: f64) -> Rel {
        Rel {
            relids,
            rows,
            width,
            paths: Vec::new(),
            cheapest: None,
            quickest: None,
            by_needs: Vec::new(),
            unique: None,
            joins: Vec::new(),
            class_joins: false,
            reads: Relids::EMPTY,
            reads_directly: Relids::EMPTY,
            computes: 0.0,
            first_rows: false,
            first_rows_by_needs: false,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.paths.first().is_some_and(|p| matches!(p.what, What::Nothing))
    }

    /// PG `compare_path_costs_fuzzily`.
    fn fuzzy(&self, a: &Path, b: &Path, fuzz: f64) -> Verdict {
        if a.disabled != b.disabled {
            return if a.disabled < b.disabled { Verdict::First } else { Verdict::Second };
        }
        let quick = |p: &Path| if p.needs.is_empty() { self.first_rows } else { self.first_rows_by_needs };
        if a.cost.total > b.cost.total * fuzz {
            let sooner = quick(a) && b.cost.startup > a.cost.startup * fuzz;
            return if sooner { Verdict::Different } else { Verdict::Second };
        }
        if b.cost.total > a.cost.total * fuzz {
            let sooner = quick(b) && a.cost.startup > b.cost.startup * fuzz;
            return if sooner { Verdict::Different } else { Verdict::First };
        }
        if a.cost.startup > b.cost.startup * fuzz {
            return Verdict::Second;
        }
        if b.cost.startup > a.cost.startup * fuzz { Verdict::First } else { Verdict::Equal }
    }

    /// Keep `new` if no way is better in every respect, and drop those it beats (PG `add_path`).
    pub fn add(&mut self, mut new: Path) {
        new.cost.total += self.computes * new.rows;
        new.again.total += self.computes * new.rows;
        let keys = |p: &Path| if p.needs.is_empty() { p.keys.clone() } else { Vec::new() };
        let new_keys = keys(&new);
        let (mut at, mut i) = (0, 0);
        while let Some(old) = self.paths.get(i).cloned() {
            let (mut drop_old, mut drop_new) = (false, false);
            let costs = self.fuzzy(&new, &old, 1.01);
            if costs != Verdict::Different {
                let order = keys_verdict(&new_keys, &keys(&old));
                if order != Verdict::Different {
                    let needs = needs_verdict(new.needs, old.needs);
                    let less = matches!(needs, Verdict::Equal | Verdict::First);
                    let more = matches!(needs, Verdict::Equal | Verdict::Second);
                    match costs {
                        Verdict::Equal => match order {
                            Verdict::First => drop_old = less && new.rows <= old.rows,
                            Verdict::Second => drop_new = more && new.rows >= old.rows,
                            _ => match needs {
                                Verdict::Equal => {
                                    if new.rows != old.rows {
                                        drop_old = new.rows < old.rows;
                                    } else {
                                        drop_old = self.fuzzy(&new, &old, 1.000_000_000_1) == Verdict::First;
                                    }
                                    drop_new = !drop_old;
                                }
                                Verdict::First => drop_old = new.rows <= old.rows,
                                Verdict::Second => drop_new = new.rows >= old.rows,
                                Verdict::Different => {}
                            },
                        },
                        Verdict::First => drop_old = order != Verdict::Second && less && new.rows <= old.rows,
                        Verdict::Second => drop_new = order != Verdict::First && more && new.rows >= old.rows,
                        Verdict::Different => {}
                    }
                }
            }
            if drop_old {
                self.paths.remove(i);
            } else {
                if new.disabled > old.disabled || (new.disabled == old.disabled && new.cost.total >= old.cost.total) {
                    at = i + 1;
                }
                i += 1;
            }
            if drop_new {
                return;
            }
        }
        self.paths.insert(at.min(self.paths.len()), Rc::new(new));
    }

    /// PG `set_cheapest`.
    pub fn settle(&mut self) {
        let better = |new: &Path, old: &Path, by_startup: bool| {
            let costs = compare_costs(new, old, by_startup);
            costs.is_lt() || (costs.is_eq() && keys_verdict(&new.keys, &old.keys) == Verdict::First)
        };
        let (mut total, mut startup): (Option<Rc<Path>>, Option<Rc<Path>>) = (None, None);
        let mut least_needs: Option<Rc<Path>> = None;
        let mut by_needs = Vec::new();
        for p in &self.paths {
            if !p.needs.is_empty() {
                by_needs.push(p.clone());
                if total.is_some() {
                    continue;
                }
                let better = least_needs.as_ref().is_none_or(|old| match needs_verdict(p.needs, old.needs) {
                    Verdict::Equal => compare_costs(p, old, false).is_lt(),
                    Verdict::First => true,
                    _ => false,
                });
                if better {
                    least_needs = Some(p.clone());
                }
                continue;
            }
            if total.as_ref().is_none_or(|old| better(p, old, false)) {
                total = Some(p.clone());
            }
            if startup.as_ref().is_none_or(|old| better(p, old, true)) {
                startup = Some(p.clone());
            }
        }
        if let Some(total) = &total {
            by_needs.insert(0, total.clone());
        }
        self.cheapest = total.or(least_needs);
        self.quickest = startup;
        self.by_needs = by_needs;
    }

    /// The best way that gives at least the order `keys` and needs no outer row (PG `get_cheapest_path_for_pathkeys`).
    pub fn sorted_by(&self, keys: &[Key], by_startup: bool) -> Option<Rc<Path>> {
        let mut best: Option<&Rc<Path>> = None;
        for p in &self.paths {
            if best.is_some_and(|b| compare_costs(b, p, by_startup).is_le()) {
                continue;
            }
            if p.keys.starts_with(keys) && p.needs.is_empty() {
                best = Some(p);
            }
        }
        best.cloned()
    }
}

/// The family of the default btree order of a type, and the operand type of its operators.
fn default_order(st: &PlannerState, ty: Oid) -> Option<(Oid, Oid)> {
    let env = st.ctx.env;
    let class = index_am::default_opclass(env, ty, pgarbor_catalog::model::IndexMethod::Btree)?;
    Some((index_am::opclass_family(env, class)?, env.opclass_info(class)?.input_type))
}

impl Problem {
    /// The key for rows sorted by `spec`. Without `create`, only if its expression is equal to something.
    pub fn key(&mut self, st: &PlannerState, spec: &SortKeySpec, create: bool) -> Result<Option<Key>> {
        const LESS: i16 = 1;
        let env = st.ctx.env;
        let of = match &spec.using_op {
            None => default_order(st, spec.expr.ty.oid),
            Some(op) => {
                let strategy = if spec.descending { 5 } else { LESS };
                let family = env.families_of(op.op, 403, strategy).first().copied();
                family.zip(env.operator_info(op.op).map(|o| o.left))
            }
        };
        let Some((family, ty)) = of else { return Ok(None) };
        let Some(families) = self.ops.equality(env, family, ty, ty).and_then(|op| self.ops.facts(st, op)).map(|f| f.families.clone()) else {
            return Ok(None);
        };
        if families.is_empty() {
            return Ok(None);
        }
        // The expression says what the executor sorts by.
        let collation = super::make::collation_of(&spec.expr);
        let class = match self.find_class(&spec.expr, ty, &families, collation) {
            Some(class) => class,
            None if create => self.class_of(&spec.expr, ty, &families, collation),
            None => return Ok(None),
        };
        Ok(Some(Key { class, family, descending: spec.descending, nulls_first: spec.nulls_first }))
    }

    /// Whether rows sorted by `before` are sorted by `key` as well (PG `pathkey_is_redundant`).
    pub fn is_redundant(&self, key: &Key, before: &[Key]) -> bool {
        self.classes.get(key.class).has_const || before.iter().any(|k| k.class == key.class)
    }

    /// The keys of an order that is there anyway, as far as anything knows their expressions.
    pub fn known_keys(&mut self, st: &PlannerState, order: &[SortKeySpec]) -> Result<Vec<Key>> {
        let mut out = Vec::with_capacity(order.len());
        for spec in order {
            let Some(key) = self.key(st, spec, false)? else { break };
            if !self.is_redundant(&key, &out) {
                out.push(key);
            }
        }
        Ok(out)
    }
}
