//! Query deparser: `BoundQuery` -> `pg_get_viewdef` text (SQL-44, sonnet).
//! Reference: `ruleutils.c` — `get_query_def`, `get_select_query_def`, `get_basic_select_query`,
//! `get_target_list`, `get_from_clause`, `get_from_clause_item`, `get_setop_query`,
//! `get_rule_orderby`, `get_rule_windowclause`, `get_with_clause`, `get_values_def`,
//! `get_name_for_var_field`, `get_variable`.
//!
//! The text is stored in the catalog as `ViewSpec.query` (`" SELECT ...;"` with the exact whitespace
//! of `pg_get_viewdef(oid, false)` and a trailing `;`) and returned verbatim by
//! `pg_get_viewdef`/`pg_views.definition`. **Re-binding** a view later parses this text again
//! (`from.rs` view expansion), so the output must also be valid SQL for our own parser.
//!
//! ## Layout (oracle, PG 18.6, non-pretty)
//! ```text
//!  SELECT t.a,
//!     (t.b || 'x'::text) AS bx,
//!     count(*) OVER () AS n,
//!     u.d
//!    FROM (scr_tmp.t
//!      JOIN scr_tmp.u ON ((t.a = u.a)))
//!   WHERE ((t.a > 1) AND (t.b ~~ 'z%'::text));
//! ```
//! * Line 1 is `" SELECT "` (leading space) followed by the first target; further targets on new lines
//!   indented 4 spaces, separated by `,` at the end of the previous line. `AS alias` is printed only when
//!   the output name differs from the column's own name (`t.a` has none, `(t.b || 'x'::text) AS bx`;
//!   a function result whose default name equals the alias still prints `AS "coalesce"` for quoted
//!   keywords).
//! * `FROM` on its own line indented 3 spaces: `"   FROM "`; further comma-separated items follow on new
//!   lines indented 4 spaces after a trailing comma (`FROM scr_tmp.t,\n    ( VALUES (1), (2)) s(x);`);
//!   explicit joins are wrapped: `(a\n     JOIN b ON (cond))`, `LEFT JOIN`, `RIGHT JOIN`, `FULL JOIN`,
//!   `CROSS JOIN`, `JOIN ... USING (id)`; sub-selects `( SELECT ... ) alias`; function scans `generate_series(1, 3) g(x)`.
//! * `WHERE`: `"  WHERE "` (2 spaces); `GROUP BY` `"  GROUP BY "`; `HAVING` `" HAVING "` (1 space);
//!   `ORDER BY` `"  ORDER BY "`; `OFFSET` `" OFFSET 1"` comes BEFORE `LIMIT` `" LIMIT 3"` (oracle prints `ORDER BY ..\n OFFSET 1\n LIMIT 3;`); `FETCH FIRST n ROWS WITH
//!   TIES`; window clause `WINDOW w AS (...)`; `DISTINCT` / `DISTINCT ON (..)` after SELECT; locking
//!   `FOR UPDATE`.
//! * Set operations: operands as `" SELECT ..."` blocks joined by `"UNION ALL"`/`"UNION"`/`"INTERSECT"`/
//!   `"EXCEPT"` lines; operand sub-queries that need parentheses (ORDER BY/LIMIT inside) are wrapped.
//! * CASE inside a view body spans lines:
//!   ```text
//!      SELECT t.a,
//!             CASE
//!                 WHEN (t.a > 1) THEN 'x'::text
//!                 ELSE 'y'::text
//!             END AS k,
//!   ```
//! * `VALUES (1, 'a'), (2, 'b')` bodies, `WITH x AS (...)` prefix (`WITH x AS (`...`)`), `WITH RECURSIVE`.
//! * Column qualification: variables print as `t.a` when `varprefix` is on — i.e. when the query has
//!   MORE than one range table entry OR it is nested inside another query (set-operation arm, sub-select);
//!   a single-table top-level query prints bare names (`SELECT b,\n    count(*) AS c ...`). A nested query
//!   qualifies its references to that table too (`ScopeNamer::outer_column`): bare, they would name the
//!   nested query's own columns when the text is bound again.
//! * Relation names are schema-qualified unless visible in the search_path of the deparsing session
//!   (`public.t` prints as `t` when `public` is in the path); aliases are printed when the alias differs from the relation name (`FROM t x`).
//! * Output aliases: names that are not valid unquoted identifiers are quoted (`AS "coalesce"`).
//!
//!
//! ## More oracle fixtures (PG 18.6, `pg_get_viewdef`, non-pretty)
//! ```text
//!  SELECT t.a,
//!     x.n
//!    FROM (scr_tmp.t
//!      LEFT JOIN ( SELECT u.a AS n
//!            FROM scr_tmp.u) x ON ((x.n = t.a))),
//!     scr_tmp.u uu
//!   WHERE (uu.d = 1)
//!   ORDER BY t.a DESC NULLS LAST
//!  OFFSET 1
//!  LIMIT 3;
//! ```
//! ```text
//!  SELECT t.a
//!    FROM (scr_tmp.t
//!      JOIN scr_tmp.u USING (a))
//!   WHERE ((t.a IN ( SELECT u_1.d
//!            FROM scr_tmp.u u_1)) AND (EXISTS ( SELECT 1
//!            FROM scr_tmp.u uu
//!           WHERE (uu.a = t.a))));
//! ```
//! (a sub-select that repeats a relation name gets PG's generated alias `u_1`; an explicit alias is kept)
//! ```text
//!  WITH q AS (
//!          SELECT 1 AS a
//!         )
//!  SELECT a
//!    FROM q;
//! ```
//! ```text
//!  SELECT s.x,
//!     ( SELECT count(*) AS count
//!            FROM scr_tmp.u) AS c,
//!     ARRAY( SELECT u.d
//!            FROM scr_tmp.u) AS ar,
//!     (ARRAY[1, 2])[1] AS e,
//!     (t.a IS DISTINCT FROM 1) AS d,
//!     (t.a = ANY (ARRAY[1, 2])) AS an,
//!         CASE t.a
//!             WHEN 1 THEN 'x'::text
//!             ELSE NULL::text
//!         END AS cs,
//!     COALESCE(t.b, 'q'::text) AS cb,
//!     NULLIF(t.a, 1) AS nl,
//!     GREATEST(t.a, 2) AS gr,
//!     (- t.a) AS neg,
//!     (t.b ~ similar_to_escape('x%'::text)) AS st,
//!     CURRENT_DATE AS cd,
//!     CURRENT_USER AS cu,
//!     count(*) OVER (PARTITION BY t.b ORDER BY t.a ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) AS w,
//!     (t.c)::text AS ct,
//!     ((t.a > 1) IS TRUE) AS tr,
//!     ARRAY[t.a, 2] AS aa
//!    FROM scr_tmp.t,
//!     ( VALUES (1), (2)) s(x);
//! ```
//! Set operations (qualified columns inside arms):
//! ```text
//!  SELECT t.a,
//!         CASE
//!             WHEN (t.a > 1) THEN 'x'::text
//!             ELSE 'y'::text
//!         END AS k,
//!     COALESCE(t.b, 'q'::text) AS "coalesce"
//!    FROM scr_tmp.t
//!   WHERE ((t.a = ANY (ARRAY[1, 2, 3])) AND (t.c IS NOT NULL))
//! UNION ALL
//!  SELECT u.d AS a,
//!     'z'::text AS k,
//!     NULL::text AS "coalesce"
//!    FROM scr_tmp.u;
//! ```
//! `deparse_viewdef` returns the full text WITH the trailing `;`. `deparse_query_inline` is the form
//! used inside parentheses by sub-links and sub-selects (no leading space, no `;`, single line
//! separators as PG's `get_query_def` with `PRETTYFLAG` off and `startIndent` 0).
use std::cell::RefCell;
use super::join_alias::{first_column, join_names, ColumnId, JoinNames};
use pgarbor_catalog::index_am;
use std::collections::{HashMap, HashSet};

use pgarbor_catalog::model::{ArgMode, ObjClass, ObjectAddress as ObjAddr, StoredCast};
use pgarbor_types::catalog_data::{builtin_proc, TABLE_AT_OID, TABLE_AT_SHAPED_OID};
use pgarbor_types::{names, oids};
use pgarbor_common::{Oid, PgError, Result};
use crate::ir::ColumnMark;
use pgarbor_types::cast::CastPlan;
use pgarbor_types::text::format::quote_identifier;

use pgarbor_types::{IoConfig, TypeEnv, TypeId};

use super::expr::{deparse_expr, sort_key, type_display_name};
use super::{ColumnNamer, DeparseCtx, DeparseOptions, RangeColumns};
use crate::binder::stored::record_casts;
use crate::ir::{CoercionForm, RangeFunction, XmlOp, GroupingItem,
    BoundCte, BoundExpr, BoundQuery, BoundSelect, BoundStatement, BoundValues, ColumnRef, CteBody, SearchCycle, DistinctSpec,
    ExprKind, FrameBound, FrameExclusion, FrameUnits, FromItem, JoinItem, JoinKind, LockStrength,
    LockWait, OpRef, OuterRef, PseudoRelation, QueryBody, RangeColumn, RangeEntry, RangeKind, SetOpBody, SetOpKind, WindowDef,
};

#[path = "dml.rs"]
mod dml;
pub use dml::{deparse_routine_body, statement_references};

/// `PRETTYINDENT_STD` (ruleutils.c): indentation step of the pretty printer.
pub(crate) const PRETTYINDENT_STD: i32 = 8;
/// `PRETTYINDENT_JOIN`: extra indent of a join keyword.
const PRETTYINDENT_JOIN: i32 = 4;
/// `PRETTYINDENT_VAR`: extra indent of a wrapped list item.
const PRETTYINDENT_VAR: i32 = 4;
/// `PRETTYINDENT_LIMIT`: indentation wraps modulo this value once a level is this deep.
const PRETTYINDENT_LIMIT: i32 = 40;
/// First OID of user-created objects; lower OIDs are pinned built-ins that are never recorded as dependencies.
const FIRST_NORMAL_OBJECT_ID: u32 = 16384;

/// Names visible at one query level (PG `deparse_namespace`): the unique refname and the column names of
/// every range-table entry. `outer` is the enclosing level, used for correlated (`levels_up > 0`) references.
/// A `transparent` level (a set-operation node, which has no range table of its own) forwards every
/// reference unchanged.
struct ScopeNamer<'a> {
    outer: Option<&'a dyn ColumnNamer>,
    /// Unique refname per range-table entry (index = `rt_index - 1`).
    names: Vec<String>,
    /// Column names per range-table entry (index = `attnum - 1`); dropped columns hold an empty string.
    cols: Vec<Vec<String>>,
    /// Qualify columns with the refname (PG `varprefix`).
    qualify: bool,
    transparent: bool,
    /// This level has a range table in PostgreSQL's query tree (decides how routine parameters print).
    has_range_table: bool,
    /// Range-table index of the `merge_action()` pseudo entry of a MERGE, else 0.
    merge_action_rt: u32,
    /// Merged `USING` columns of this level's joins.
    merged: Vec<(BoundExpr, String)>,
    joins: Vec<JoinNames>,
    /// The entries under the join being printed: inside it, its own alias and those around it do not
    /// exist.
    inside: RefCell<Vec<u32>>,
}

impl ScopeNamer<'_> {
    /// The aliased join a reference to `id` goes through, with the column's name there.
    fn through_join(&self, id: ColumnId) -> Option<(&JoinNames, &str)> {
        let inside = self.inside.borrow();
        let visible = |j: &&JoinNames| inside.is_empty() || !inside.iter().all(|leaf| j.leaves.contains(leaf));
        let join = self.joins.iter().rev().filter(|j| j.leaves.contains(&id.0)).find(visible)?;
        Some((join, join.column(id)?))
    }

    fn join_reference(&self, id: ColumnId, qualify: bool) -> Option<String> {
        let (join, name) = self.through_join(id)?;
        let name = quote_identifier(name).ok()?;
        if !qualify {
            return Some(name);
        }
        Some(format!("{}.{name}", quote_identifier(&join.refname).ok()?))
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
        let alias = quote_identifier(self.names.get(idx)?).ok()?;
        if col.attnum == 0 {
            return Some(format!("{alias}.*"));
        }
        let name = quote_identifier(&self.column_name(col)?).ok()?;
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
            Some(join) => quote_identifier(&join.refname).ok(),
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
        through.or_else(|| quote_identifier(name).ok())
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
fn current_name<'n>(env: &'n pgarbor_catalog::CatalogEnv, oid: Oid, bound: &'n str) -> &'n str {
    env.snapshot().relation(oid).map_or(bound, |r| r.name.as_str())
}

/// The refname of an entry: a relation's own name follows a rename, an alias stays.
fn entry_alias(env: &pgarbor_catalog::CatalogEnv, entry: &RangeEntry) -> String {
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
fn make_names(rt: &[RangeEntry], alias: impl Fn(&RangeEntry) -> String, enclosing: &[String]) -> Vec<String> {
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
fn entry_cols(env: &pgarbor_catalog::CatalogEnv, entry: &RangeEntry) -> Vec<String> {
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
pub(super) fn unique_name(name: &str, taken: impl Fn(&str) -> bool) -> String {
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
                .flat_map(|i| {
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
fn level_column_names(env: &pgarbor_catalog::CatalogEnv, from: &[FromItem], rt: &[RangeEntry]) -> Vec<Vec<String>> {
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
                    let above = using.above.get(i).map_or(&[][..], |a| &a[..]);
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
fn looks_like_function(e: &BoundExpr) -> bool {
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

fn same_entries(a: &[u32], b: &[u32]) -> bool {
    a.len() == b.len() && a.iter().all(|x| b.contains(x))
}

/// The name a `USING` column of `join` shows: that of the input column it merges.
pub(super) fn using_name(join: &JoinItem, name: &str, rt: &[RangeEntry], cols: &[Vec<String>]) -> String {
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

pub(super) fn collect_range_leaves(item: &FromItem, out: &mut Vec<u32>) {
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
fn merged_columns(from: &[FromItem], rt: &[RangeEntry], cols: &[Vec<String>]) -> Vec<(BoundExpr, String)> {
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

fn natural_output_names(q: &BoundQuery) -> Vec<String> {
    match &q.body {
        QueryBody::Select(s) => s.target_list.iter().filter(|t| !t.junk).map(|t| t.name.clone()).collect(),
        QueryBody::Values(v) => (1..=v.types.len()).map(|n| format!("column{n}")).collect(),
        QueryBody::SetOp(s) => natural_output_names(&s.left),
    }
}

fn plain_setop(q: &BoundQuery) -> Option<&SetOpBody> {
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
fn explicit_sort_op<'o>(env: &pgarbor_catalog::CatalogEnv, op: Option<&'o OpRef>, descending: bool) -> Option<&'o OpRef> {
    let op = op?;
    let default = env.operator_info(op.op).and_then(|i| index_am::user_sort_operator(env, i.left, descending));
    (default != Some(op.op)).then_some(op)
}

/// `ORDER BY` / `WITHIN GROUP` direction suffix (PG `get_rule_orderby`): the default operators print
/// nothing (ASC) or `DESC` (with `NULLS LAST` unless nulls first); any other operator prints `USING op`.
fn direction_text(descending: bool, nulls_first: bool, using: Option<&OpRef>) -> String {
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

#[derive(Default)]
struct PrintedAliases {
    /// Those the query wrote.
    written: Vec<String>,
    /// Those made up here.
    generated: Vec<String>,
    suffixed: Vec<String>,
}

type SharedAliases = std::rc::Rc<std::cell::RefCell<PrintedAliases>>;

/// Printer state handed to a nested `deparse_query_inline` call through [`INLINE_FRAMES`]: `DeparseCtx`
/// cannot carry the layout, the enclosing names and the CTE scopes, so `Printer::expr` publishes them
/// for the duration of one expression deparse.
#[derive(Clone)]
struct InlineFrame {
    aliases: SharedAliases,
    pretty: bool,
    level: i32,
    enclosing: Vec<String>,
    cte_stack: Vec<Vec<String>>,
    /// The OVER clause of each window of the SELECT being printed (`BoundSelect::windows` order).
    windows: Vec<String>,
    /// Its grouping keys (`GroupBy::exprs` order), the arguments of `GROUPING`.
    grouping_keys: Vec<String>,
}

thread_local! {
    static INLINE_FRAMES: std::cell::RefCell<Vec<InlineFrame>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Pops the frame pushed by `Printer::expr` when the expression deparse ends, including on error.
struct InlinePop;

impl Drop for InlinePop {
    fn drop(&mut self) {
        INLINE_FRAMES.with(|f| {
            f.borrow_mut().pop();
        });
    }
}

/// [`deparse_expr`] with the line breaks of `PRETTYFLAG_INDENT`, which PostgreSQL's catalog functions always set:
/// sub-queries and CASE start new lines.
pub fn deparse_expr_in_lines(ctx: &DeparseCtx, e: &BoundExpr) -> Result<String> {
    deparse_expr_avoiding(ctx, e, &[], 0)
}

/// [`deparse_expr_in_lines`] where the relations named `taken` are in sight as well, so a sub-query's
/// entry of the same name is told apart, starting at indent `level`.
pub(crate) fn deparse_expr_avoiding(ctx: &DeparseCtx, e: &BoundExpr, taken: &[String], level: i32) -> Result<String> {
    let mut enclosing = ctx.namer.refnames();
    enclosing.extend_from_slice(taken);
    let frame = InlineFrame { aliases: SharedAliases::default(), pretty: true, level, enclosing, cte_stack: Vec::new(), windows: Vec::new(), grouping_keys: Vec::new() };
    INLINE_FRAMES.with(|f| f.borrow_mut().push(frame));
    let _pop = InlinePop;
    deparse_expr(ctx, e)
}

/// For a table function written as syntax, the name its range entry has without an alias and the
/// column names it declares.
fn table_syntax(e: &BoundExpr) -> Option<(&'static str, Vec<String>)> {
    match &e.kind {
        ExprKind::JsonTable(table) => Some(("json_table", super::json::column_names(&table.root))),
        ExprKind::Xml(x) => match &x.op {
            XmlOp::Table { columns, .. } => Some(("xmltable", columns.iter().map(|c| c.name.clone()).collect())),
            _ => None,
        },
        _ => None,
    }
}

fn reads_columns(e: &BoundExpr) -> bool {
    let mut found = matches!(e.kind, ExprKind::Column(_));
    e.for_each_child(&mut |child| found |= reads_columns(child));
    found
}

/// The OVER clause of window `index` of the SELECT whose expression is being printed.
pub(super) fn window_over(index: usize) -> Option<String> {
    INLINE_FRAMES.with(|f| f.borrow().last().and_then(|frame| frame.windows.get(index).cloned()))
}

/// Grouping key `index` of the SELECT `up` levels out from the one whose expression is being printed.
pub(super) fn grouping_key(index: usize, up: u32) -> Option<String> {
    INLINE_FRAMES.with(|f| f.borrow().iter().rev().nth(up as usize).and_then(|frame| frame.grouping_keys.get(index).cloned()))
}

/// The indent level of the query being printed, `None` for single-line output.
pub(super) fn layout() -> Option<i32> {
    INLINE_FRAMES.with(|f| f.borrow().last().filter(|frame| frame.pretty).map(|frame| frame.level))
}

/// The line break of `appendContextKeyword`: a new line indented for `level`.
fn break_line(out: &mut String, level: i32, plus: i32) {
    while out.ends_with(' ') {
        out.pop();
    }
    out.push('\n');
    let amount = if level < PRETTYINDENT_LIMIT {
        level.max(0) + plus
    } else {
        let wrapped = PRETTYINDENT_LIMIT + (level - PRETTYINDENT_LIMIT) / (PRETTYINDENT_STD / 2);
        wrapped % PRETTYINDENT_LIMIT + plus
    };
    for _ in 0..amount.max(0) {
        out.push(' ');
    }
}

/// `CASE` in pretty output: each of its keywords starts a line, and what stands between them is
/// indented one step further. In single-line output it appends the keywords verbatim.
pub(super) struct CaseLayout {
    level: Option<i32>,
    _pop: Option<InlinePop>,
}

impl CaseLayout {
    pub(super) fn open(out: &mut String) -> CaseLayout {
        let frame = INLINE_FRAMES.with(|f| f.borrow().last().filter(|frame| frame.pretty).cloned());
        let Some(mut frame) = frame else {
            out.push_str("CASE");
            return CaseLayout { level: None, _pop: None };
        };
        let level = frame.level;
        break_line(out, level, 0);
        out.push_str("CASE");
        frame.level += PRETTYINDENT_VAR;
        INLINE_FRAMES.with(|f| f.borrow_mut().push(frame));
        CaseLayout { level: Some(level), _pop: Some(InlinePop) }
    }

    /// `WHEN` or `ELSE`.
    pub(super) fn branch(&self, out: &mut String, word: &str) {
        match self.level {
            Some(level) => break_line(out, level + PRETTYINDENT_VAR, 0),
            None => out.push(' '),
        }
        out.push_str(word);
        out.push(' ');
    }

    pub(super) fn end(self, out: &mut String) {
        match self.level {
            Some(level) => break_line(out, level, 0),
            None => out.push(' '),
        }
        out.push_str("END");
    }
}

/// Pretty-printer state for one deparse (PG `deparse_context` + the `StringInfo` buffer).
struct Printer<'e> {
    env: &'e pgarbor_catalog::CatalogEnv,
    opts: DeparseOptions,
    /// Session output settings for the constants the text prints.
    io: &'e IoConfig,
    /// `PRETTYFLAG_INDENT`: newlines and indentation (view definitions) instead of single-line output.
    pretty: bool,
    /// PG `indentLevel`.
    level: i32,
    buf: String,
    /// CTE names of every enclosing query level, innermost last (`RangeKind::Cte::levels_up`).
    cte_stack: Vec<Vec<String>>,
    cur_windows: Vec<String>,
    cur_grouping_keys: Vec<String>,
    /// Enclosing refnames of the current query level (the `enclosing` list of `query_def`).
    cur_enc: Vec<String>,
    /// The next select list belongs to a routine's `RETURN expr` (PG `Query.isReturn`).
    is_return: bool,
    /// Deparsing a routine body: output column names do not matter there (PG `colNamesVisible` false).
    routine_body: bool,
    /// The relation aliases printed so far, shared with the printers of the sub-links.
    aliases: SharedAliases,
}

impl<'e> Printer<'e> {
    fn new(
        env: &'e pgarbor_catalog::CatalogEnv,
        io: &'e IoConfig,
        opts: DeparseOptions,
        pretty: bool,
    ) -> Printer<'e> {
        Printer {
            env,
            io,
            opts,
            pretty,
            level: 0,
            buf: String::new(),
            cte_stack: Vec::new(),
            cur_windows: Vec::new(),
            cur_grouping_keys: Vec::new(),
            cur_enc: Vec::new(),
            is_return: false,
            routine_body: false,
            aliases: SharedAliases::default(),
        }
    }

    fn strip_trailing_spaces(&mut self) {
        while self.buf.ends_with(' ') {
            self.buf.pop();
        }
    }

    /// `appendContextKeyword` (ruleutils.c). Single-line mode appends `s` verbatim.
    fn keyword(&mut self, s: &str, before: i32, after: i32, plus: i32) {
        if !self.pretty {
            self.buf.push_str(s);
            return;
        }
        self.level += before;
        break_line(&mut self.buf, self.level, plus);
        self.buf.push_str(s);
        self.level += after;
        if self.level < 0 {
            self.level = 0;
        }
    }

    /// Expression text through the expression deparser (SQL-43) with this level's namer.
    fn expr(&self, scope: &dyn ColumnNamer, e: &BoundExpr) -> Result<String> {
        self.with_ctx(scope, |ctx| deparse_expr(ctx, e))
    }

    /// Run `f` with an expression-deparse context at this printer's level.
    fn with_ctx(&self, scope: &dyn ColumnNamer, f: impl FnOnce(&DeparseCtx) -> Result<String>) -> Result<String> {
        let frame = InlineFrame {
            aliases: self.aliases.clone(),
            pretty: self.pretty,
            level: self.level,
            enclosing: self.cur_enc.clone(),
            cte_stack: self.cte_stack.clone(),
            windows: self.cur_windows.clone(),
            grouping_keys: self.cur_grouping_keys.clone(),
        };
        INLINE_FRAMES.with(|f| f.borrow_mut().push(frame));
        let _pop = InlinePop;
        let ctx = DeparseCtx {
            env: self.env,
            catalog: self.env,
            namer: scope,
            opts: self.opts,
            io: self.io,
        };
        f(&ctx)
    }

    fn push_alias(&mut self, refname: &str) -> Result<()> {
        self.buf.push(' ');
        let q = quote_identifier(refname)?;
        self.buf.push_str(&q);
        Ok(())
    }

    /// `(name type, ..)`.
    fn push_coldefs(&mut self, columns: &[RangeColumn]) -> Result<()> {
        let mut parts = Vec::with_capacity(columns.len());
        for c in columns {
            let ty = names::format_type(self.env, c.ty.oid, c.ty.typmod)?;
            parts.push(format!("{} {ty}", quote_identifier(&c.name)?));
        }
        self.buf.push('(');
        self.buf.push_str(&parts.join(", "));
        self.buf.push(')');
        Ok(())
    }

    fn push_col_list(&mut self, names: &[String]) -> Result<()> {
        self.buf.push('(');
        for (i, n) in names.iter().enumerate() {
            if i > 0 {
                self.buf.push_str(", ");
            }
            let q = quote_identifier(n)?;
            self.buf.push_str(&q);
        }
        self.buf.push(')');
        Ok(())
    }

    /// `get_rule_sortgroupclause` for an expression used as a sort, group or partition key: columns print
    /// bare or qualified, function-like calls are parenthesized.
    fn sort_ref_expr(&self, scope: &ScopeNamer<'_>, e: &BoundExpr) -> Result<String> {
        if let ExprKind::Column(c) = &e.kind {
            if let Some(text) = scope.column(c) {
                return Ok(text);
            }
        }
        self.with_ctx(scope, |ctx| {
            let mut out = String::new();
            sort_key(ctx, e, &mut out)?;
            Ok(out)
        })
    }

    /// Key expression of the target-list entry `idx` (sort / group / distinct-on reference).
    fn target_ref_text(
        &self,
        sel: &BoundSelect,
        scope: &ScopeNamer<'_>,
        idx: usize,
    ) -> Result<String> {
        let tle = sel
            .target_list
            .get(idx)
            .ok_or_else(|| PgError::internal("query key refers to a missing target-list entry"))?;
        self.sort_ref_expr(scope, &tle.expr)
    }

    /// An ORDER BY or DISTINCT ON key. A bare name there means an output column first, so a column whose name
    /// a different output column has is qualified (PG `get_variable` with `varInOrderBy`).
    fn order_ref_text(
        &self,
        sel: &BoundSelect,
        scope: &ScopeNamer<'_>,
        idx: usize,
        result_names: Option<&[String]>,
    ) -> Result<String> {
        if let Some(ExprKind::Column(c)) = sel.target_list.get(idx).map(|t| &t.expr.kind) {
            let name = scope.column_name(c);
            let taken = sel.target_list.iter().filter(|t| !t.junk).enumerate().any(|(i, t)| {
                let output = result_names.and_then(|n| n.get(i)).unwrap_or(&t.name);
                name.as_ref() == Some(output) && t.expr.kind != ExprKind::Column(*c)
            });
            if let (true, Some(text)) = (taken, scope.outer_column(c)) {
                return Ok(text);
            }
        }
        self.target_ref_text(sel, scope, idx)
    }

    /// `get_query_def`: the text of one query block, starting at the current indent level. Restores the
    /// indent level on return (PG keeps it in a per-call context).
    fn query_def(
        &mut self,
        q: &BoundQuery,
        outer: Option<&dyn ColumnNamer>,
        enclosing: &[String],
        nested: bool,
        result_names: Option<&[String]>,
        col_names_visible: bool,
    ) -> Result<()> {
        let saved_level = self.level;
        let rt: &[RangeEntry] = match &q.body {
            QueryBody::Select(s) => &s.range_table[..],
            _ => &[],
        };
        let transparent = matches!(q.body, QueryBody::SetOp(_));
        let rt_size = match &q.body {
            QueryBody::Select(s) => s.range_table.len(),
            QueryBody::Values(_) => 1,
            QueryBody::SetOp(_) => 2,
        };
        let cols: Vec<Vec<String>> = match &q.body {
            QueryBody::Select(sel) => level_column_names(self.env, &sel.from, rt),
            _ => rt.iter().map(|e| entry_cols(self.env, e)).collect(),
        };
        let mut joins = match &q.body {
            QueryBody::Select(sel) => join_names(&sel.from, rt, &cols),
            _ => Vec::new(),
        };
        let names = make_names_with_joins(rt, |e| entry_alias(self.env, e), enclosing, &mut joins);
        let merged = match &q.body {
            QueryBody::Select(sel) => merged_columns(&sel.from, rt, &cols),
            _ => Vec::new(),
        };
        let scope = ScopeNamer {
            outer,
            names,
            cols,
            qualify: nested || rt_size != 1,
            transparent,
            has_range_table: rt_size > 0,
            merge_action_rt: 0,
            merged,
            joins,
            inside: RefCell::default(),
        };
        let mut child_enc: Vec<String> = enclosing.to_vec();
        child_enc.extend(scope.names.iter().cloned());
        child_enc.extend(scope.joins.iter().map(|j| j.refname.clone()));
        self.cte_stack
            .push(q.ctes.iter().map(|c| c.name.clone()).collect());
        let saved_enc = std::mem::replace(&mut self.cur_enc, child_enc.clone());
        let result = self.query_body(q, &scope, &child_enc, result_names, col_names_visible);
        self.cur_enc = saved_enc;
        self.cte_stack.pop();
        self.level = saved_level;
        result
    }

    /// PG `generate_relation_name`: the name under which the text reads relation `oid`. A WITH query of this or an
    /// enclosing level that is called the same would be read instead, so the schema is written then.
    fn relation_name(&self, oid: Oid, now: &str) -> Result<String> {
        if !self.opts.qualify_non_visible {
            return quote_identifier(now);
        }
        if self.cte_stack.iter().flatten().any(|cte| cte == now) {
            let snapshot = self.env.snapshot();
            if let Some(ns) = snapshot.class_identity(oid).and_then(|(ns, ..)| snapshot.namespace(ns)) {
                return Ok(format!("{}.{}", quote_identifier(&ns.name)?, quote_identifier(now)?));
            }
        }
        self.env.qualified_class_name(oid)
    }

    fn query_body(
        &mut self,
        q: &BoundQuery,
        scope: &ScopeNamer<'_>,
        enc: &[String],
        result_names: Option<&[String]>,
        col_names_visible: bool,
    ) -> Result<()> {
        // A WITH query sees the columns of the queries around this one, not those of this one.
        self.with_items(&q.ctes, scope.outer, enc)?;
        match &q.body {
            QueryBody::Select(sel) => {
                self.basic_select(sel, scope, enc, result_names, col_names_visible)?;
                self.tail_clauses(q, Some(sel), scope, result_names)
            }
            QueryBody::Values(v) => {
                if self.pretty {
                    self.level += PRETTYINDENT_STD;
                    self.buf.push(' ');
                }
                // PG `get_simple_values_rte`: VALUES stands alone only while its columns keep their names.
                let natural = natural_output_names(q);
                match result_names.filter(|names| names.iter().zip(&natural).any(|(a, b)| a != b)) {
                    Some(names) => self.renamed_values(v, scope, &natural, names)?,
                    None => self.values_rows(v, scope)?,
                }
                self.tail_clauses(q, None, scope, None)
            }
            QueryBody::SetOp(s) => {
                self.setop_body(s, scope, enc, result_names, col_names_visible)?;
                self.tail_clauses(q, None, scope, None)
            }
        }
    }

    /// The select over a VALUES list whose columns were given other names.
    fn renamed_values(&mut self, v: &BoundValues, scope: &ScopeNamer<'_>, natural: &[String], names: &[String]) -> Result<()> {
        self.buf.push_str("SELECT");
        for (i, own) in natural.iter().enumerate() {
            let mut target = own.clone();
            if let Some(name) = names.get(i).filter(|name| *name != own) {
                target.push_str(" AS ");
                target.push_str(&quote_identifier(name)?);
            }
            self.buf.push_str(if i == 0 { " " } else { ", " });
            if self.pretty && i > 0 && self.overflows(&target) {
                self.keyword("", -PRETTYINDENT_STD, PRETTYINDENT_STD, PRETTYINDENT_VAR);
            }
            self.buf.push_str(&target);
        }
        self.keyword(" FROM ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 2);
        self.buf.push('(');
        self.values_rows(v, scope)?;
        self.buf.push_str(") \"*VALUES*\"");
        Ok(())
    }

    /// `get_with_clause`.
    fn with_items(
        &mut self,
        ctes: &[BoundCte],
        outer: Option<&dyn ColumnNamer>,
        enc: &[String],
    ) -> Result<()> {
        if ctes.is_empty() {
            return Ok(());
        }
        if self.pretty {
            self.level += PRETTYINDENT_STD;
            self.buf.push(' ');
        }
        let recursive = ctes.iter().any(|c| c.recursive);
        let mut sep = if recursive {
            "WITH RECURSIVE "
        } else {
            "WITH "
        };
        for cte in ctes {
            self.buf.push_str(sep);
            let qname = quote_identifier(&cte.name)?;
            self.buf.push_str(&qname);
            let written = match (&cte.body, &cte.search_cycle) {
                (CteBody::Query(bq), Some(spec)) => Some(without_search_cycle(bq, spec)?),
                _ => None,
            };
            let body = match (&written, &cte.body) {
                (Some(w), _) => Some(&w.query),
                (None, CteBody::Query(bq)) => Some(bq.as_ref()),
                _ => None,
            };
            let needs_list = cte.aliases > 0 || match body {
                Some(bq) => {
                    // The binder renames `bq.output` with the alias list, so compare against the
                    // names the body itself produces.
                    let natural = natural_output_names(bq);
                    let own = &cte.columns[..cte.columns.len().min(natural.len())];
                    !own.is_empty()
                        && (own.len() != natural.len() || own.iter().zip(natural.iter()).any(|(a, b)| a.name != *b))
                }
                None => false,
            };
            if needs_list {
                let added = written.as_ref().map_or(0, |w| w.added);
                let own = if cte.aliases > 0 { cte.aliases } else { cte.columns.len().saturating_sub(added) };
                let names: Vec<String> = cte.columns.iter().take(own).map(|c| c.name.clone()).collect();
                self.push_col_list(&names)?;
            }
            self.buf.push_str(" AS ");
            match cte.materialized {
                Some(true) => self.buf.push_str("MATERIALIZED "),
                Some(false) => self.buf.push_str("NOT MATERIALIZED "),
                None => {}
            }
            self.buf.push('(');
            if self.pretty {
                self.keyword("", 0, 0, 0);
            }
            match (body, &cte.body) {
                (Some(bq), _) => self.query_def(bq, outer, enc, true, None, true)?,
                (None, CteBody::Modify(stmt)) => self.statement(stmt, outer, enc)?,
                (None, CteBody::Query(_)) => {}
            }
            if self.pretty {
                self.keyword("", 0, 0, 0);
            }
            self.buf.push(')');
            if let (Some(w), Some(spec)) = (&written, &cte.search_cycle) {
                self.search_cycle_clauses(spec, w, outer)?;
            }
            sep = ", ";
        }
        if self.pretty {
            self.level -= PRETTYINDENT_STD;
            self.keyword("", 0, 0, 0);
        } else {
            self.buf.push(' ');
        }
        Ok(())
    }

    /// The `SEARCH` and `CYCLE` clauses after a WITH item's body.
    fn search_cycle_clauses(
        &mut self,
        spec: &SearchCycle,
        written: &WrittenCte,
        outer: Option<&dyn ColumnNamer>,
    ) -> Result<()> {
        let list = |names: &[String]| -> Result<String> {
            Ok(names.iter().map(|n| quote_identifier(n)).collect::<Result<Vec<_>>>()?.join(", "))
        };
        if let Some(s) = &spec.search {
            let order = if s.breadth { "BREADTH" } else { "DEPTH" };
            self.buf.push_str(&format!(
                " SEARCH {order} FIRST BY {} SET {}",
                list(&s.columns)?,
                quote_identifier(&s.sequence)?
            ));
        }
        if let Some(c) = &spec.cycle {
            self.buf.push_str(&format!(" CYCLE {} SET {}", list(&c.columns)?, quote_identifier(&c.mark)?));
            if let Some((to, default)) = &written.mark_values {
                let booleans = matches!(to.kind, ExprKind::Const(pgarbor_types::Datum::Bool(true)))
                    && matches!(default.kind, ExprKind::Const(pgarbor_types::Datum::Bool(false)));
                if !booleans {
                    let namer = RangeColumns::default();
                    let ctx = DeparseCtx {
                        env: self.env,
                        catalog: self.env,
                        namer: outer.unwrap_or(&namer),
                        opts: self.opts,
                        io: self.io,
                    };
                    let (to, default) = (deparse_expr(&ctx, to)?, deparse_expr(&ctx, default)?);
                    self.buf.push_str(&format!(" TO {to} DEFAULT {default}"));
                }
            }
            self.buf.push_str(&format!(" USING {}", quote_identifier(&c.path)?));
        }
        Ok(())
    }

    /// `get_basic_select_query`.
    fn basic_select(
        &mut self,
        sel: &BoundSelect,
        scope: &ScopeNamer<'_>,
        enc: &[String],
        result_names: Option<&[String]>,
        col_names_visible: bool,
    ) -> Result<()> {
        let keys = sel.group_by.exprs.iter().filter_map(|&idx| sel.target_list.get(idx));
        let keys = keys.map(|key| self.expr(scope, &key.expr)).collect::<Result<Vec<String>>>()?;
        let saved_keys = std::mem::replace(&mut self.cur_grouping_keys, keys);
        let windows = sel.windows.iter().map(|def| match &def.name {
            Some(n) => quote_identifier(n),
            None => self.window_spec(def, scope),
        });
        let windows = windows.collect::<Result<Vec<String>>>()?;
        let saved = std::mem::replace(&mut self.cur_windows, windows);
        let printed = self.basic_select_body(sel, scope, enc, result_names, col_names_visible);
        self.cur_windows = saved;
        self.cur_grouping_keys = saved_keys;
        printed
    }

    fn basic_select_body(
        &mut self,
        sel: &BoundSelect,
        scope: &ScopeNamer<'_>,
        enc: &[String],
        result_names: Option<&[String]>,
        col_names_visible: bool,
    ) -> Result<()> {
        if self.pretty {
            self.level += PRETTYINDENT_STD;
            self.buf.push(' ');
        }
        let is_return = std::mem::take(&mut self.is_return);
        self.buf.push_str(if is_return { "RETURN" } else { "SELECT" });
        match &sel.distinct {
            DistinctSpec::None => {}
            DistinctSpec::All => self.buf.push_str(" DISTINCT"),
            DistinctSpec::On(idxs) => {
                self.buf.push_str(" DISTINCT ON (");
                for (i, idx) in idxs.iter().enumerate() {
                    if i > 0 {
                        self.buf.push_str(", ");
                    }
                    let t = self.order_ref_text(sel, scope, *idx, result_names)?;
                    self.buf.push_str(&t);
                }
                self.buf.push(')');
            }
        }
        if let (true, [tle]) = (is_return, sel.target_list.as_slice()) {
            // The value of `RETURN expr` has no name, so it never gets an alias.
            let (text, _) = self.target_text(scope, &tle.expr, col_names_visible)?;
            self.buf.push(' ');
            self.buf.push_str(&text);
            return Ok(());
        }
        self.target_list(sel, scope, result_names, col_names_visible)?;
        self.from_clause(" FROM ", sel, scope, enc)?;
        if let Some(w) = &sel.where_ {
            self.keyword(" WHERE ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 1);
            let t = self.expr(scope, w)?;
            self.buf.push_str(&t);
        }
        self.group_clause(sel, scope)?;
        if let Some(h) = &sel.having {
            self.keyword(" HAVING ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 0);
            let t = self.expr(scope, h)?;
            self.buf.push_str(&t);
        }
        self.window_clause(sel, scope)
    }

    /// Target-list entry text and its unqualified attribute name (PG `get_target_list` helper).
    /// PG `get_variable` with `istoplevel`: a whole row standing alone in a target or VALUES list
    /// prints as `alias.*::rowtype`, so that reading it back does not expand it into columns.
    fn toplevel_expr(&mut self, scope: &ScopeNamer<'_>, e: &BoundExpr) -> Result<String> {
        let mut text = self.expr(scope, e)?;
        if matches!(&e.kind, ExprKind::Column(c) if c.attnum == 0) {
            let ty = self.with_ctx(scope, |ctx| type_display_name(ctx, e.ty))?;
            text.push_str("::");
            text.push_str(&ty);
        }
        Ok(text)
    }

    fn target_text(
        &mut self,
        scope: &ScopeNamer<'_>,
        e: &BoundExpr,
        col_names_visible: bool,
    ) -> Result<(String, Option<String>)> {
        if let ExprKind::Column(c) = &e.kind {
            if c.attnum == 0 {
                // A whole row has no column name of its own.
                return Ok((self.toplevel_expr(scope, e)?, None));
            }
            if let Some(text) = scope.column(c) {
                return Ok((text, scope.column_name(c)));
            }
        }
        if let ExprKind::SqlValue(crate::ir::SqlValueOp::LostColumn { rt_index, levels_up, attnum, has: Some(_), .. }) = &e.kind {
            let c = ColumnRef { rt_index: *rt_index, levels_up: *levels_up, attnum: *attnum, pos: 0 };
            if let Some(text) = scope.column(&c) {
                return Ok((text, scope.column_name(&c)));
            }
        }
        if let Some(name) = scope.merged.iter().find(|(value, _)| value == e).map(|(_, name)| name.clone()) {
            return Ok((self.toplevel_expr(scope, e)?, Some(name)));
        }
        let non_var_attname = if col_names_visible {
            None
        } else {
            Some("?column?".to_string())
        };
        let text = self.expr(scope, e)?;
        Ok((text, non_var_attname))
    }

    /// `get_target_list`: the projection, one entry per line in pretty mode.
    fn target_list(
        &mut self,
        sel: &BoundSelect,
        scope: &ScopeNamer<'_>,
        result_names: Option<&[String]>,
        col_names_visible: bool,
    ) -> Result<()> {
        let mut sep = " ";
        let mut colno = 0usize;
        let mut last_multiline = false;
        for tle in sel.target_list.iter().filter(|t| !t.junk) {
            colno += 1;
            let (text, attname) = self.target_text(scope, &tle.expr, col_names_visible)?;
            let colname = match result_names.and_then(|n| n.get(colno - 1)) {
                Some(n) => n.clone(),
                None => tle.name.clone(),
            };
            let mut target = text;
            if attname.as_deref() != Some(colname.as_str()) {
                target.push_str(" AS ");
                let q = quote_identifier(&colname)?;
                target.push_str(&q);
            }
            self.buf.push_str(sep);
            sep = ", ";
            if self.pretty && target.starts_with('\n') {
                self.strip_trailing_spaces();
                self.buf.push_str(&target);
            } else {
                if self.pretty && colno > 1 && (last_multiline || self.overflows(&target)) {
                    self.keyword("", -PRETTYINDENT_STD, PRETTYINDENT_STD, PRETTYINDENT_VAR);
                }
                self.buf.push_str(&target);
            }
            last_multiline = target.contains('\n');
        }
        Ok(())
    }

    /// Appending `item` to the current line would pass the wrap column.
    fn overflows(&self, item: &str) -> bool {
        let line_start = self.buf.rfind('\n').map_or(0, |at| at + 1);
        self.buf.len() - line_start + item.len() > self.opts.wrap_column
    }

    /// `get_from_clause`.
    fn from_clause(
        &mut self,
        prefix: &str,
        sel: &BoundSelect,
        scope: &ScopeNamer<'_>,
        enc: &[String],
    ) -> Result<()> {
        if sel.from.is_empty() {
            return Ok(());
        }
        self.keyword(prefix, -PRETTYINDENT_STD, PRETTYINDENT_STD, 2);
        for (i, item) in sel.from.iter().enumerate() {
            if i == 0 {
                self.from_item(item, sel, scope, enc)?;
                continue;
            }
            self.buf.push_str(", ");
            let line = std::mem::take(&mut self.buf);
            let printed = self.from_item(item, sel, scope, enc);
            let text = std::mem::replace(&mut self.buf, line);
            printed?;
            if self.pretty && self.overflows(&text) {
                self.keyword("", -PRETTYINDENT_STD, PRETTYINDENT_STD, PRETTYINDENT_VAR);
            }
            self.buf.push_str(&text);
        }
        Ok(())
    }

    /// `get_from_clause_item`.
    fn from_item(
        &mut self,
        item: &FromItem,
        sel: &BoundSelect,
        scope: &ScopeNamer<'_>,
        enc: &[String],
    ) -> Result<()> {
        match item {
            FromItem::Range(idx) => self.range_item(*idx, sel, scope, enc),
            FromItem::Join(j) => self.join_item(j, sel, scope, enc),
        }
    }

    /// The view `query` is the expansion of: a view owns every output column of its expansion
    /// (`from::expand_view`), while no range entry of its own definition can show the same view.
    fn expanded_view(&self, query: &BoundQuery) -> Option<&'e pgarbor_catalog::model::Relation> {
        let view = expansion_owner(query)?;
        let env: &'e pgarbor_catalog::CatalogEnv = self.env;
        let relation = env.snapshot().relation(view).filter(|r| r.view.is_some() && r.kind == pgarbor_catalog::model::RelKind::View)?;
        Some(relation)
    }

    fn range_item(
        &mut self,
        idx: u32,
        sel: &BoundSelect,
        scope: &ScopeNamer<'_>,
        enc: &[String],
    ) -> Result<()> {
        let i = (idx as usize)
            .checked_sub(1)
            .ok_or_else(|| PgError::internal("FROM item refers to range table entry 0"))?;
        let entry = sel
            .range_table
            .get(i)
            .ok_or_else(|| PgError::internal("FROM item refers to a missing range table entry"))?;
        let refname = scope
            .names
            .get(i)
            .cloned()
            .ok_or_else(|| PgError::internal("FROM item has no range table name"))?;
        // Function scans, `JSON_TABLE` and `XMLTABLE` among them, are implicitly lateral; PG prints the
        // keyword only when one reads an earlier item.
        let uncorrelated_function = matches!(&entry.kind, RangeKind::Function { funcs, .. }
            if !funcs.iter().any(|f| reads_columns(&f.expr)));
        if entry.lateral && !uncorrelated_function {
            self.buf.push_str("LATERAL ");
        }
        match &entry.kind {
            RangeKind::Relation {
                oid, name, only, sample, ..
            } => {
                if *only {
                    self.buf.push_str("ONLY ");
                }
                let now = current_name(self.env, *oid, name).to_string();
                let rel = self.relation_name(*oid, &now)?;
                self.buf.push_str(&rel);
                // PG `get_rte_alias`: a relation whose columns show other names than it has now needs the
                // column alias list, which keeps those names for the references above it.
                let shown_names = scope.cols.get(i).map(|c| c.as_slice()).unwrap_or(&[]);
                let relation = self.env.snapshot().relation(*oid);
                // The list follows the relation's columns as they are now (PG `set_relation_column_names`): a
                // column shows the name the query has for it, one added since its own, made distinct from
                // those before it.
                let renamed: Option<Vec<String>> = relation.and_then(|r| {
                    let mut list: Vec<String> = Vec::new();
                    let mut differs = false;
                    for (j, column) in r.columns.iter().enumerate().filter(|(_, c)| !c.dropped) {
                        let wanted = shown_names.get(j).cloned().unwrap_or_else(|| column.name.to_string());
                        let mut shown = wanted.clone();
                        let mut n = 0u32;
                        while list.contains(&shown) {
                            n += 1;
                            shown = format!("{wanted}_{n}");
                        }
                        differs |= column.name != *shown;
                        list.push(shown);
                    }
                    differs.then_some(list)
                });
                let plain = current_name(self.env, *oid, name);
                if entry.written_alias {
                    let mut aliases = self.aliases.borrow_mut();
                    aliases.written.push(refname.clone());
                    // A written alias that had to give way to another name: `shown\u{1}written`.
                    if refname != entry.alias {
                        aliases.suffixed.push(format!("{refname}\u{1}{}", entry.alias));
                    }
                } else if refname != plain {
                    self.aliases.borrow_mut().generated.push(refname.clone());
                }
                if entry.written_alias || refname != plain || renamed.is_some() {
                    self.push_alias(&refname)?;
                }
                if let Some(cols) = &renamed {
                    self.push_col_list(cols)?;
                }
                if let Some(s) = sample {
                    let percent = self.expr(scope, &s.percent)?;
                    self.buf.push_str(&format!(" TABLESAMPLE {} ({percent})", s.method.name()));
                    if let Some(seed) = &s.repeatable {
                        let seed = self.expr(scope, seed)?;
                        self.buf.push_str(&format!(" REPEATABLE ({seed})"));
                    }
                }
            }
            RangeKind::Subquery { query } if self.expanded_view(query).is_some() => {
                // A view reference was expanded at bind time; the definition names the view.
                let view = self.expanded_view(query).ok_or_else(|| PgError::internal("view vanished"))?;
                let name = view.name.clone();
                let rel = self.relation_name(view.oid, &name)?;
                self.buf.push_str(&rel);
                if entry.written_alias || refname != name {
                    self.push_alias(&refname)?;
                }
            }
            RangeKind::Subquery { query } => {
                let outer_dyn: &dyn ColumnNamer = scope;
                self.buf.push('(');
                self.query_def(query, Some(outer_dyn), enc, true, None, true)?;
                self.buf.push(')');
                self.push_alias(&refname)?;
                // A column alias list is what renames the sub-query's own columns.
                let shown = scope.cols.get(i).map(|c| c.as_slice()).unwrap_or(&[]);
                let renamed = shown.len() == query.output.len() && shown.iter().zip(&query.output).any(|(c, o)| *c != o.name);
                if renamed {
                    let names = shown.iter().map(|c| quote_identifier(c)).collect::<Result<Vec<_>>>()?;
                    self.buf.push_str(&format!("({})", names.join(", ")));
                }
            }
            RangeKind::Function {
                funcs,
                with_ordinality,
            } => {
                if funcs.is_empty() {
                    return Err(PgError::internal("function FROM item without a function"));
                }
                let coldefs: Vec<bool> = funcs.iter().map(|f| needs_coldefs(self.env, &f.expr)).collect();
                // WITH ORDINALITY only accepts a column definition list inside ROWS FROM.
                let wrap_single = *with_ordinality && coldefs.contains(&true);
                if funcs.len() == 1 && !wrap_single {
                    let value = &funcs[0].expr;
                    let t = self.expr(scope, value)?;
                    if looks_like_function(value) {
                        self.buf.push_str(&t);
                    } else {
                        // PG `get_rule_expr_funccall`: anything else in FROM needs function syntax.
                        let ty = self.with_ctx(scope, |ctx| type_display_name(ctx, value.ty))?;
                        self.buf.push_str(&format!("CAST({t} AS {ty})"));
                    }
                } else {
                    let all_unnest = funcs.iter().all(
                        |f| matches!(&f.expr.kind, ExprKind::FuncCall(fc) if fc.name == "unnest"),
                    );
                    if all_unnest {
                        self.buf.push_str("UNNEST(");
                        let mut first = true;
                        for f in funcs {
                            if let ExprKind::FuncCall(fc) = &f.expr.kind {
                                for a in &fc.args {
                                    if !first {
                                        self.buf.push_str(", ");
                                    }
                                    first = false;
                                    let t = self.expr(scope, a)?;
                                    self.buf.push_str(&t);
                                }
                            }
                        }
                        self.buf.push(')');
                    } else {
                        self.buf.push_str("ROWS FROM(");
                        for (n, f) in funcs.iter().enumerate() {
                            if n > 0 {
                                self.buf.push_str(", ");
                            }
                            let t = self.expr(scope, &f.expr)?;
                            self.buf.push_str(&t);
                            if coldefs.get(n) == Some(&true) {
                                self.buf.push_str(" AS ");
                                self.push_coldefs(&f.columns)?;
                            }
                        }
                        self.buf.push(')');
                    }
                }
                if *with_ordinality {
                    self.buf.push_str(" WITH ORDINALITY");
                }
                if let Some((default_name, declared)) = funcs.first().and_then(|f| table_syntax(&f.expr)) {
                    // The names the alias gives: the entry's own columns, not the functions' (an alias list renames them).
                    let own = &entry.columns[..entry.columns.len().saturating_sub(usize::from(*with_ordinality))];
                    let names: Vec<String> = own.iter().filter(|c| !c.dropped && c.mark != ColumnMark::Gone).map(|c| c.name.clone()).collect();
                    // A column list can only follow an alias, whatever the alias is called.
                    if entry.written_alias || refname != default_name || declared != names {
                        self.push_alias(&refname)?;
                    }
                    if declared != names {
                        self.push_col_list(&names)?;
                    }
                    return Ok(());
                }
                self.push_alias(&refname)?;
                if funcs.len() == 1 && !wrap_single && coldefs.contains(&true) {
                    return self.push_coldefs(&entry.columns);
                }
                // The names are always listed: the function may change how it calls its columns.
                // PG does not list an attribute the composite type gained since.
                let shown = scope.cols.get(i).map(|c| c.as_slice()).unwrap_or(&[]);
                // Nor one that is dropped now, when the text is printed again for the catalog after the drop.
                let dropped_now = |position| composite_attribute(self.env, funcs, position).is_some_and(|(_, _, dropped)| dropped);
                let col_names: Vec<String> = entry
                    .columns
                    .iter()
                    .zip(shown)
                    .enumerate()
                    .filter(|(position, (c, _))| !c.dropped && !matches!(c.mark, ColumnMark::Newer | ColumnMark::Gone) && !dropped_now(*position))
                    .map(|(_, (_, name))| name.clone())
                    .collect();
                // PG `set_relation_column_names`: a function RTE always gets its complete
                // column alias list ("to protect against possible instability of the default column
                // names"), so `generate_series(1,3) i(i)` even when the column is named like the alias.
                let need_list = !col_names.is_empty();
                if need_list {
                    self.push_col_list(&col_names)?;
                }
            }
            RangeKind::Values { values } => {
                // `*VALUES*` is PG's VALUES range entry, printed closed up; a written one is a sub-query.
                self.buf.push_str(if self.pretty && entry.alias != "*VALUES*" { "( " } else { "(" });
                self.values_rows(values, scope)?;
                self.buf.push(')');
                self.push_alias(&refname)?;
                let shown = scope.cols.get(i).map(|c| c.as_slice()).unwrap_or(&[]);
                let need_list = shown.iter().enumerate().any(|(n, c)| *c != format!("column{}", n + 1));
                if need_list {
                    let names: Vec<String> = shown.to_vec();
                    self.push_col_list(&names)?;
                }
            }
            RangeKind::Cte {
                cte_index,
                levels_up,
                ..
            } => {
                // The binder counts `levels_up` in WITH frames (`find_cte`), not query levels:
                // skip the enclosing levels that have no WITH clause.
                let depth = self
                    .cte_stack
                    .iter()
                    .enumerate()
                    .rev()
                    .filter(|(_, names)| !names.is_empty())
                    .nth(*levels_up as usize)
                    .map(|(i, _)| i)
                    .ok_or_else(|| PgError::internal("CTE reference to a missing query level"))?;
                let cte_name = self.cte_stack[depth]
                    .get(*cte_index as usize)
                    .cloned()
                    .ok_or_else(|| PgError::internal("CTE reference to a missing WITH item"))?;
                let q = quote_identifier(&cte_name)?;
                self.buf.push_str(&q);
                // PG `get_column_alias_list`: a reference that renames columns keeps its list.
                let renamed = entry.columns.iter().any(|c| c.mark == ColumnMark::Aliased);
                if refname != cte_name || renamed {
                    self.push_alias(&refname)?;
                }
                if renamed {
                    let shown = scope.cols.get(i).map(|c| c.as_slice()).unwrap_or(&[]);
                    self.push_col_list(shown)?;
                }
            }
            RangeKind::Computed { .. } => return Err(PgError::internal("a stored query with a planned range entry")),
            RangeKind::Transition { name, .. } => {
                self.buf.push_str(&quote_identifier(name)?);
                if refname != *name {
                    self.push_alias(&refname)?;
                }
            }
        }
        Ok(())
    }

    fn join_item(
        &mut self,
        j: &JoinItem,
        sel: &BoundSelect,
        scope: &ScopeNamer<'_>,
        enc: &[String],
    ) -> Result<()> {
        let bare = self.opts.pretty_paren;
        let mut leaves = Vec::new();
        collect_range_leaves(&j.left, &mut leaves);
        collect_range_leaves(&j.right, &mut leaves);
        let named = scope.joins.iter().find(|n| j.alias.is_some() && same_entries(&n.leaves, &leaves));
        let outer_inside = scope.inside.replace(leaves);
        let parens = !bare || named.is_some();
        if parens {
            self.buf.push('(');
        }
        self.from_item(&j.left, sel, scope, enc)?;
        let keyword = match (j.kind, j.quals.is_some()) {
            (JoinKind::Inner, true) => " JOIN ",
            (JoinKind::Inner, false) => " CROSS JOIN ",
            (JoinKind::Left, _) => " LEFT JOIN ",
            (JoinKind::Right, _) => " RIGHT JOIN ",
            (JoinKind::Full, _) => " FULL JOIN ",
            (JoinKind::Semi | JoinKind::Anti, _) => return Err(PgError::internal("a stored query with a planned join")),
        };
        self.keyword(
            keyword,
            -PRETTYINDENT_STD,
            PRETTYINDENT_STD,
            PRETTYINDENT_JOIN,
        );
        let right_parens = bare && matches!(j.right, FromItem::Join(_));
        if right_parens {
            self.buf.push('(');
        }
        self.from_item(&j.right, sel, scope, enc)?;
        if right_parens {
            self.buf.push(')');
        }
        if !j.using.is_empty() {
            let names: Vec<String> = j
                .using
                .iter()
                .map(|(name, _)| quote_identifier(&using_name(j, name, &sel.range_table, &scope.cols)))
                .collect::<Result<_>>()?;
            self.buf.push_str(&format!(" USING ({})", names.join(", ")));
            if let Some(alias) = &j.using_alias {
                self.buf.push_str(&format!(" AS {}", quote_identifier(alias)?));
            }
        } else if let Some(q) = &j.quals {
            self.buf.push_str(" ON ");
            let t = self.expr(scope, q)?;
            if bare {
                self.buf.push_str(&t);
            } else {
                self.buf.push('(');
                self.buf.push_str(&t);
                self.buf.push(')');
            }
        } else if j.kind != JoinKind::Inner {
            self.buf.push_str(" ON TRUE");
        }
        if parens {
            self.buf.push(')');
        }
        scope.inside.replace(outer_inside);
        if let Some(named) = named {
            self.buf.push(' ');
            self.buf.push_str(&quote_identifier(&named.refname)?);
            if let Some(columns) = &named.printed {
                let quoted: Vec<String> = columns.iter().map(|c| quote_identifier(c)).collect::<Result<_>>()?;
                self.buf.push_str(&format!("({})", quoted.join(", ")));
            }
        }
        Ok(())
    }

    /// `VALUES (..), (..)` rows (PG `get_values_def`).
    fn values_rows(&mut self, v: &BoundValues, scope: &ScopeNamer<'_>) -> Result<()> {
        self.buf.push_str("VALUES ");
        for (i, row) in v.rows.iter().enumerate() {
            if i > 0 {
                self.buf.push_str(", ");
            }
            self.buf.push('(');
            for (j, cell) in row.iter().enumerate() {
                if j > 0 {
                    self.buf.push(',');
                }
                let t = self.toplevel_expr(scope, cell)?;
                self.buf.push_str(&t);
            }
            self.buf.push(')');
        }
        Ok(())
    }

    /// `get_setop_query` for a set-operation node (PG `SetOperationStmt`).
    fn setop_body(
        &mut self,
        s: &SetOpBody,
        scope: &ScopeNamer<'_>,
        enc: &[String],
        result_names: Option<&[String]>,
        col_names_visible: bool,
    ) -> Result<()> {
        let need_paren_left =
            plain_setop(&s.left).map_or(false, |l| l.op != s.op || l.all != s.all);
        let mut subindent = 0;
        if need_paren_left {
            self.buf.push('(');
            subindent = PRETTYINDENT_STD;
            self.keyword("", subindent, 0, 0);
        }
        self.setop_node(&s.left, scope, enc, result_names, col_names_visible)?;
        if need_paren_left {
            self.keyword(") ", -subindent, 0, 0);
        } else if self.pretty {
            self.keyword("", 0, 0, 0);
        } else {
            self.buf.push(' ');
        }
        self.buf.push_str(match s.op {
            SetOpKind::Union => "UNION ",
            SetOpKind::Intersect => "INTERSECT ",
            SetOpKind::Except => "EXCEPT ",
        });
        if s.all {
            self.buf.push_str("ALL ");
        }
        let need_paren_right = plain_setop(&s.right).is_some();
        let mut subindent = 0;
        if need_paren_right {
            self.buf.push('(');
            subindent = PRETTYINDENT_STD;
        }
        self.keyword("", subindent, 0, 0);
        self.setop_node(&s.right, scope, enc, result_names, false)?;
        if self.pretty {
            self.level -= subindent;
        }
        if need_paren_right {
            self.keyword(")", 0, 0, 0);
        }
        Ok(())
    }

    /// One operand of a set operation: a nested plain set operation, or a leaf query (PG RangeTblRef).
    fn setop_node(
        &mut self,
        node: &BoundQuery,
        scope: &ScopeNamer<'_>,
        enc: &[String],
        result_names: Option<&[String]>,
        col_names_visible: bool,
    ) -> Result<()> {
        if let Some(inner) = plain_setop(node) {
            return self.setop_body(inner, scope, enc, result_names, col_names_visible);
        }
        let need_paren = !node.ctes.is_empty()
            || !node.order_by.is_empty()
            || node.limit.is_some()
            || node.limit_all
            || node.offset.is_some()
            || !node.locking.is_empty()
            || matches!(node.body, QueryBody::SetOp(_));
        if need_paren {
            self.buf.push('(');
        }
        let outer_dyn: &dyn ColumnNamer = scope;
        self.query_def(
            node,
            Some(outer_dyn),
            enc,
            true,
            result_names,
            col_names_visible,
        )?;
        if need_paren {
            self.buf.push(')');
        }
        Ok(())
    }

    /// ORDER BY, OFFSET, LIMIT / FETCH and locking clauses after the query body.
    fn tail_clauses(
        &mut self,
        q: &BoundQuery,
        sel: Option<&BoundSelect>,
        scope: &ScopeNamer<'_>,
        result_names: Option<&[String]>,
    ) -> Result<()> {
        if !q.order_by.is_empty() {
            self.keyword(" ORDER BY ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 1);
            for (i, k) in q.order_by.iter().enumerate() {
                if i > 0 {
                    self.buf.push_str(", ");
                }
                let text = match sel {
                    Some(s) => self.order_ref_text(s, scope, k.target_idx, result_names)?,
                    // A VALUES list sorts by its own column, which has the name `columnN` (PG `*VALUES*` RTE).
                    None if matches!(q.body, QueryBody::Values(_)) => format!("column{}", k.target_idx + 1),
                    None => (k.target_idx + 1).to_string(),
                };
                self.buf.push_str(&text);
                self.buf.push_str(&direction_text(
                    k.descending,
                    k.nulls_first,
                    explicit_sort_op(self.env, k.using_op.as_ref(), k.descending),
                ));
            }
        }
        if let Some(off) = &q.offset {
            self.keyword(" OFFSET ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 0);
            let t = self.expr(scope, off)?;
            self.buf.push_str(&t);
        }
        if let Some(lim) = &q.limit {
            if q.limit_with_ties {
                self.keyword(" FETCH FIRST ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 0);
                let t = self.expr(scope, lim)?;
                self.buf.push('(');
                self.buf.push_str(&t);
                self.buf.push_str(") ROWS WITH TIES");
            } else {
                self.keyword(" LIMIT ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 0);
                if lim.is_null_const() {
                    self.buf.push_str("ALL");
                } else {
                    let t = self.expr(scope, lim)?;
                    self.buf.push_str(&t);
                }
            }
        } else if q.limit_all {
            self.keyword(" LIMIT ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 0);
            self.buf.push_str("ALL");
        }
        if let Some(s) = sel {
            for lc in &q.locking {
                let kw = match lc.strength {
                    LockStrength::Update => " FOR UPDATE",
                    LockStrength::NoKeyUpdate => " FOR NO KEY UPDATE",
                    LockStrength::Share => " FOR SHARE",
                    LockStrength::KeyShare => " FOR KEY SHARE",
                };
                let targets: Vec<u32> = if lc.of.is_empty() {
                    let mut all = Vec::new();
                    for (n, e) in s.range_table.iter().enumerate() {
                        if matches!(e.kind, RangeKind::Relation { .. } | RangeKind::Subquery { .. }) {
                            all.push(n as u32 + 1);
                        }
                    }
                    all
                } else {
                    lc.of.clone()
                };
                for idx in targets {
                    self.keyword(kw, -PRETTYINDENT_STD, PRETTYINDENT_STD, 0);
                    let name =
                        scope
                            .names
                            .get((idx as usize).wrapping_sub(1))
                            .ok_or_else(|| {
                                PgError::internal(
                                    "locking clause refers to a missing range table entry",
                                )
                            })?;
                    self.buf.push_str(" OF ");
                    let qn = quote_identifier(name)?;
                    self.buf.push_str(&qn);
                    match lc.wait {
                        LockWait::Block => {}
                        LockWait::NoWait => self.buf.push_str(" NOWAIT"),
                        LockWait::SkipLocked => self.buf.push_str(" SKIP LOCKED"),
                    }
                }
            }
        }
        Ok(())
    }

    /// `GROUP BY` clause (grouping sets are printed as `GROUPING SETS`).
    fn group_clause(&mut self, sel: &BoundSelect, scope: &ScopeNamer<'_>) -> Result<()> {
        let gb = &sel.group_by;
        if gb.exprs.is_empty() && gb.sets.is_none() {
            return Ok(());
        }
        self.keyword(" GROUP BY ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 1);
        if gb.distinct {
            self.buf.push_str("DISTINCT ");
        }
        match &gb.sets {
            None => {
                for (i, idx) in gb.exprs.iter().enumerate() {
                    if i > 0 {
                        self.buf.push_str(", ");
                    }
                    let t = self.target_ref_text(sel, scope, *idx)?;
                    self.buf.push_str(&t);
                }
            }
            Some(_) if gb.written.is_empty() => self.buf.push_str("()"),
            Some(_) => {
                let mut parts = Vec::with_capacity(gb.written.len());
                for item in &gb.written {
                    parts.push(self.grouping_item_text(sel, scope, item)?);
                }
                self.buf.push_str(&parts.join(", "));
            }
        }
        Ok(())
    }

    /// One item of a GROUP BY with grouping sets.
    fn grouping_item_text(&self, sel: &BoundSelect, scope: &ScopeNamer<'_>, item: &GroupingItem) -> Result<String> {
        let units = |units: &[Vec<usize>]| {
            let unit = |unit: &Vec<usize>| {
                let text = self.grouping_set_text(sel, scope, unit)?;
                Ok(if unit.len() == 1 { text } else { format!("({text})") })
            };
            units.iter().map(unit).collect::<Result<Vec<String>>>()
        };
        Ok(match item {
            GroupingItem::Keys(keys) => self.grouping_set_text(sel, scope, keys)?,
            GroupingItem::Rollup(list) => format!("ROLLUP({})", units(list)?.join(", ")),
            GroupingItem::Cube(list) => format!("CUBE({})", units(list)?.join(", ")),
            GroupingItem::Sets(sets) => {
                let mut parts = Vec::with_capacity(sets.len());
                for set in sets {
                    let text = self.grouping_item_text(sel, scope, set)?;
                    parts.push(if matches!(set, GroupingItem::Keys(_)) { format!("({text})") } else { text });
                }
                format!("GROUPING SETS ({})", parts.join(", "))
            }
        })
    }

    /// The keys of one grouping set.
    fn grouping_set_text(&self, sel: &BoundSelect, scope: &ScopeNamer<'_>, set: &[usize]) -> Result<String> {
        let mut keys = Vec::with_capacity(set.len());
        for idx in set {
            let key = sel.group_by.exprs.get(*idx);
            let key = *key.ok_or_else(|| PgError::internal("grouping set refers to a missing key"))?;
            keys.push(self.target_ref_text(sel, scope, key)?);
        }
        Ok(keys.join(", "))
    }

    /// `WINDOW name AS (...)` clause for the named window definitions.
    fn window_clause(&mut self, sel: &BoundSelect, scope: &ScopeNamer<'_>) -> Result<()> {
        let mut first = true;
        for w in &sel.windows {
            if let Some(name) = &w.name {
                if first {
                    self.keyword(" WINDOW ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 1);
                    first = false;
                } else {
                    self.buf.push_str(", ");
                }
                let qn = quote_identifier(name)?;
                self.buf.push_str(&qn);
                self.buf.push_str(" AS ");
                let spec = self.window_spec(w, scope)?;
                self.buf.push_str(&spec);
            }
        }
        Ok(())
    }

    /// `get_rule_windowspec`: `(PARTITION BY .. ORDER BY .. frame)`.
    fn window_spec(&self, w: &WindowDef, scope: &ScopeNamer<'_>) -> Result<String> {
        let mut out = String::from("(");
        let mut needspace = false;
        if let Some(copied) = &w.copies {
            out.push_str(&quote_identifier(copied)?);
            needspace = true;
        }
        if !w.partition_by.is_empty() && w.copies.is_none() {
            if needspace {
                out.push(' ');
            }
            out.push_str("PARTITION BY ");
            for (i, e) in w.partition_by.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                let t = self.sort_ref_expr(scope, e)?;
                out.push_str(&t);
            }
            needspace = true;
        }
        if !w.order_by.is_empty() && !w.copied_order {
            if needspace {
                out.push(' ');
            }
            out.push_str("ORDER BY ");
            for (i, s) in w.order_by.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                let t = self.sort_ref_expr(scope, &s.expr)?;
                out.push_str(&t);
                out.push_str(&direction_text(
                    s.descending,
                    s.nulls_first,
                    explicit_sort_op(self.env, s.using_op.as_ref(), s.descending),
                ));
            }
            needspace = true;
        }
        if !w.frame_is_default {
            if needspace {
                out.push(' ');
            }
            let frame = self.frame_text(w, scope)?;
            out.push_str(&frame);
        }
        out.push(')');
        Ok(out)
    }

    /// `get_window_frame_options` for an explicit frame, in the form it was written in.
    fn frame_text(&self, w: &WindowDef, scope: &ScopeNamer<'_>) -> Result<String> {
        let mut s = String::new();
        s.push_str(match w.units {
            FrameUnits::Rows => "ROWS ",
            FrameUnits::Range => "RANGE ",
            FrameUnits::Groups => "GROUPS ",
        });
        if w.between {
            s.push_str("BETWEEN ");
        }
        s.push_str(&self.frame_bound(&w.start, scope)?);
        if w.between {
            s.push_str("AND ");
            s.push_str(&self.frame_bound(&w.end, scope)?);
        }
        match w.exclusion {
            FrameExclusion::NoOthers => {}
            FrameExclusion::CurrentRow => s.push_str("EXCLUDE CURRENT ROW "),
            FrameExclusion::Group => s.push_str("EXCLUDE GROUP "),
            FrameExclusion::Ties => s.push_str("EXCLUDE TIES "),
        }
        while s.ends_with(' ') {
            s.pop();
        }
        Ok(s)
    }

    fn frame_bound(&self, b: &FrameBound, scope: &ScopeNamer<'_>) -> Result<String> {
        Ok(match b {
            FrameBound::UnboundedPreceding => "UNBOUNDED PRECEDING ".to_string(),
            FrameBound::CurrentRow => "CURRENT ROW ".to_string(),
            FrameBound::Preceding(e) => format!("{} PRECEDING ", self.expr(scope, e)?),
            FrameBound::Following(e) => format!("{} FOLLOWING ", self.expr(scope, e)?),
            FrameBound::UnboundedFollowing => "UNBOUNDED FOLLOWING ".to_string(),
        })
    }
}

/// `pg_get_viewdef(oid)` text of `q` (module docs). `view_columns`: the view's column names (after the
/// `CREATE VIEW v(a,b)` list) used for `AS` aliases.
pub fn deparse_viewdef(
    env: &pgarbor_catalog::CatalogEnv,
    q: &BoundQuery,
    view_columns: &[String],
    opts: DeparseOptions,
    io: &IoConfig,
) -> Result<String> {
    Ok(deparse_stored_viewdef(env, q, view_columns, opts, io)?.0)
}

/// [`deparse_viewdef`], also giving the aliases it made up (`StoredExpr::generated_aliases`). One that the
/// query writes somewhere else too is left out: there it has to stay.
pub(crate) fn deparse_stored_viewdef(
    env: &pgarbor_catalog::CatalogEnv,
    q: &BoundQuery,
    view_columns: &[String],
    opts: DeparseOptions,
    io: &IoConfig,
) -> Result<(String, Vec<String>)> {
    let mut p = Printer::new(env, io, opts, true);
    let names = if view_columns.is_empty() {
        None
    } else {
        Some(view_columns)
    };
    p.query_def(q, None, &[], false, names, true)?;
    p.buf.push(';');
    let PrintedAliases { written, mut generated, suffixed } = p.aliases.take();
    generated.retain(|a| !written.contains(a));
    generated.extend(suffixed);
    generated.sort();
    generated.dedup();
    Ok((p.buf, generated))
}

/// One action of a rule as `pg_get_ruledef` prints it (PG `get_query_def` from `make_ruledef`), with a
/// leading space and no `;`. `rule_rows` are the column names of the rule's table, which the OLD and NEW
/// references (one query level above the action) print through.
pub fn deparse_rule_action(
    env: &pgarbor_catalog::CatalogEnv,
    stmt: &BoundStatement,
    rule_rows: &[String],
    opts: DeparseOptions,
    io: &IoConfig,
) -> Result<String> {
    let outer = RangeColumns {
        scopes: vec![vec![("old".to_string(), rule_rows.to_vec()), ("new".to_string(), rule_rows.to_vec())]],
        qualify: true,
    };
    let mut p = Printer::new(env, io, opts, true);
    match stmt {
        BoundStatement::Query(q) => p.query_def(q, Some(&outer), &outer.refnames(), true, None, true)?,
        _ => p.statement(stmt, Some(&outer), &outer.refnames())?,
    }
    Ok(p.buf)
}

/// Inline form for nested queries (sub-links, derived tables, CTE bodies).
pub fn deparse_query_inline(ctx: &DeparseCtx, q: &BoundQuery) -> Result<String> {
    // Inside an expression deparse started by `Printer::expr`, reuse that printer's layout (sub-links
    // are pretty-printed at the caller's indent, PG `get_sublink_expr`, with `colNamesVisible` false).
    let frame = INLINE_FRAMES.with(|f| f.borrow().last().cloned());
    match frame {
        Some(f) => {
            let mut p = Printer::new(ctx.catalog, ctx.io, ctx.opts, f.pretty);
            p.level = f.level;
            p.cte_stack = f.cte_stack;
            p.aliases = f.aliases;
            p.query_def(q, Some(ctx.namer), &f.enclosing, true, None, false)?;
            Ok(p.buf)
        }
        None => {
            let mut p = Printer::new(ctx.catalog, ctx.io, ctx.opts, false);
            p.query_def(q, Some(ctx.namer), &ctx.namer.refnames(), true, None, true)?;
            Ok(p.buf)
        }
    }
}

/// Accumulates dependency addresses in first-occurrence order without duplicates.
struct DepCollector<'a> {
    env: &'a pgarbor_catalog::CatalogEnv,
    /// Views expanded while the query was bound. A reference to one depends on the view, not on
    /// what its definition reads.
    views: Vec<Oid>,
    out: Vec<ObjAddr>,
    seen: HashSet<ObjAddr>,
    /// The types that the expressions met name themselves (`binder::type_usage`).
    named: Vec<Oid>,
    /// Plans of the casts met, for [`query_casts`].
    casts: Vec<CastPlan>,
    /// Name lists of the XML constructs met, for [`query_xml_names`].
    xml: Vec<Vec<String>>,
    /// The relation of the expression a sub-select sits in ([`sublink_dependencies`]).
    outer_table: Option<Oid>,
    /// The references are recorded for a stored object, which cannot name a transition table.
    stored: bool,
}

impl DepCollector<'_> {
    fn add(&mut self, addr: ObjAddr) {
        if self.seen.insert(addr) {
            self.out.push(addr);
        }
    }

    fn add_type(&mut self, oid: Oid) {
        if oid >= FIRST_NORMAL_OBJECT_ID {
            self.add(ObjAddr::new(ObjClass::Type, oid));
        }
    }

    fn add_operator(&mut self, op: &OpRef) {
        if op.op >= FIRST_NORMAL_OBJECT_ID {
            self.add(ObjAddr::new(ObjClass::Operator, op.op));
        }
    }
}

/// Names of the relations / columns / functions / types a query depends on, as catalog dependency
/// addresses (for `ViewSpec.query.depends_on`). Walks the range table (`RangeKind::Relation` OIDs,
/// recursing through sub-queries, CTEs and sub-links) and expressions (`stored::collect_dependencies`
/// semantics); columns are collected per range entry from the `Column` nodes. Order: first
/// occurrence, de-duplicated.
pub fn query_dependencies(env: &pgarbor_catalog::CatalogEnv, q: &BoundQuery) -> Result<Vec<pgarbor_catalog::ObjectAddress>> {
    Ok(collect_references(env, q, &[])?.out)
}

/// [`query_dependencies`] of a view definition; `views` are the views expanded while binding it.
pub fn view_dependencies(
    env: &pgarbor_catalog::CatalogEnv,
    q: &BoundQuery,
    views: &[Oid],
) -> Result<Vec<pgarbor_catalog::ObjectAddress>> {
    Ok(collect_references(env, q, views)?.out)
}

/// The user types that `q` names; `views` are the views expanded while binding it.
pub(crate) fn query_named_types(env: &pgarbor_catalog::CatalogEnv, q: &BoundQuery, views: &[Oid]) -> Result<Vec<Oid>> {
    Ok(collect_references(env, q, views)?.named)
}

/// The view (or relation) owning every output column of `query`, unless one of its own range entries
/// shows the same one: the mark `from::expand_view` leaves on an expansion.
fn expansion_owner(query: &BoundQuery) -> Option<Oid> {
    let owner = |columns: &[crate::ir::OutputColumn]| {
        let first = columns.first()?.origin.as_ref()?.table;
        columns.iter().all(|c| c.origin.as_ref().is_some_and(|o| o.table == first)).then_some(first)
    };
    let view = owner(&query.output)?;
    if let crate::ir::QueryBody::Select(sel) = &query.body {
        let inner = sel.range_table.iter().any(|e| match &e.kind {
            RangeKind::Subquery { query } => owner(&query.output) == Some(view),
            _ => false,
        });
        if inner {
            return None;
        }
    }
    Some(view)
}

/// What a statement kept by a session depends on (PG `extract_query_dependencies`): the references of a
/// query or a data change, the relation it writes and the table behind a transition table. Nothing
/// for other statements.
pub fn statement_dependencies(env: &pgarbor_catalog::CatalogEnv, stmt: &BoundStatement) -> Result<Vec<ObjAddr>> {
    let mut d = DepCollector {
        env,
        views: Vec::new(),
        outer_table: None,
        out: Vec::new(),
        seen: HashSet::new(),
        casts: Vec::new(),
        named: Vec::new(),
        xml: Vec::new(),
        stored: false,
    };
    let written = match stmt {
        BoundStatement::Query(_) => None,
        BoundStatement::Insert(i) => Some(i.target.oid),
        BoundStatement::Update(u) => Some(u.target.oid),
        BoundStatement::Delete(x) => Some(x.target.oid),
        BoundStatement::Merge(m) => Some(m.target.oid),
        BoundStatement::CreateTableAs(c) => {
            collect_query(&c.query, &mut Vec::new(), &mut d)?;
            return Ok(d.out);
        }
        _ => return Ok(d.out),
    };
    if let Some(oid) = written {
        d.add(ObjAddr::relation(oid));
    }
    dml::collect_statement(stmt, &mut Vec::new(), &mut d)?;
    Ok(d.out)
}

/// The conversions a stored query uses (`StoredExpr::casts`).
pub fn query_casts(env: &pgarbor_catalog::CatalogEnv, q: &BoundQuery) -> Result<Vec<StoredCast>> {
    let mut out = Vec::new();
    for plan in &collect_references(env, q, &[])?.casts {
        record_casts(env, plan, &mut out);
    }
    Ok(out)
}

/// The XML name lists a stored query must record (`StoredExpr::xml_names`).
pub fn query_xml_names(env: &pgarbor_catalog::CatalogEnv, q: &BoundQuery) -> Result<Vec<Vec<String>>> {
    xml_name_record(&collect_references(env, q, &[])?.xml)
}

/// The names of an `XMLFOREST` or `XMLATTRIBUTES` list.
pub(crate) fn xml_name_list(e: &ExprKind) -> Option<&[String]> {
    let ExprKind::Xml(x) = e else { return None };
    match &x.op {
        XmlOp::Forest { names } => Some(names),
        XmlOp::Element { attributes, .. } => Some(attributes),
        _ => None,
    }
}

/// Of the XML name lists of one stored tree, those that `AS` labels would not give back. Lists that
/// print alike but name different elements cannot be told apart on re-reading.
pub(crate) fn xml_name_record(lists: &[Vec<String>]) -> Result<Vec<Vec<String>>> {
    use pgarbor_types::xml::{map_name, unmap_name};
    let mut out: Vec<Vec<String>> = Vec::new();
    for list in lists {
        let printed: Vec<String> = list.iter().map(|n| unmap_name(n)).collect();
        if lists.iter().any(|other| other != list && other.iter().map(|n| unmap_name(n)).eq(printed.iter().cloned())) {
            return Err(PgError::unimplemented(
                "p7-01",
                "one stored expression with both inferred and explicit forms of the same XML names",
            ));
        }
        if printed.iter().zip(list).any(|(p, n)| map_name(p, false, false) != *n) && !out.contains(list) {
            out.push(list.clone());
        }
    }
    Ok(out)
}

/// The object a `reg*` constant names (PG `find_expr_references_walker`).
pub(crate) fn reg_constant_dependency(env: &pgarbor_catalog::CatalogEnv, type_oid: Oid, value: Oid) -> Option<ObjAddr> {
    use pgarbor_types::oids;
    // `public` has a built-in OID but is not pinned: it can be dropped, so it is depended on.
    let public = type_oid == oids::REGNAMESPACE && value == oids::PUBLIC_NAMESPACE;
    // A built-in text search object is recorded too: that is how a re-bind tells it from a user's
    // object of the same name (`lookup_ts_config`). pg_depend still gets no row for a pinned one.
    let text_search = matches!(type_oid, oids::REGCONFIG | oids::REGDICTIONARY);
    if value < FIRST_NORMAL_OBJECT_ID && !public && !text_search {
        return None;
    }
    let class = match type_oid {
        oids::REGCLASS if env.snapshot().class(value).is_some() => ObjClass::Relation,
        oids::REGTYPE if env.type_info(value).is_some() => ObjClass::Type,
        oids::REGPROC | oids::REGPROCEDURE if env.snapshot().function(value).is_some() => ObjClass::Proc,
        oids::REGOPER | oids::REGOPERATOR if env.operator_info(value).is_some() => ObjClass::Operator,
        oids::REGCOLLATION if env.collation_info(value).is_some() => ObjClass::Collation,
        oids::REGCONFIG if env.ts_config_by_oid(value).is_some() => ObjClass::TsConfig,
        oids::REGDICTIONARY if env.ts_dict_by_oid(value).is_some() => ObjClass::TsDictionary,
        oids::REGNAMESPACE if env.snapshot().namespace(value).is_some() => ObjClass::Namespace,
        _ => return None,
    };
    Some(ObjAddr::new(class, value))
}

/// Dependencies of a sub-select inside an expression over the columns of `table` (a policy): the
/// query level around it has that relation as its only entry.
pub(crate) fn sublink_dependencies(env: &pgarbor_catalog::CatalogEnv, q: &BoundQuery, table: Option<Oid>) -> Result<Vec<ObjAddr>> {
    Ok(sublink_references(env, q, table)?.0)
}

/// The user types that the sub-select `q` of an expression names.
pub(crate) fn sublink_named_types(env: &pgarbor_catalog::CatalogEnv, q: &BoundQuery) -> Result<Vec<Oid>> {
    Ok(sublink_references(env, q, None)?.1)
}

fn sublink_references(env: &pgarbor_catalog::CatalogEnv, q: &BoundQuery, table: Option<Oid>) -> Result<(Vec<ObjAddr>, Vec<Oid>)> {
    let mut d = DepCollector {
        env,
        out: Vec::new(),
        seen: HashSet::new(),
        casts: Vec::new(),
        named: Vec::new(),
        xml: Vec::new(),
        outer_table: table,
        views: Vec::new(),
        stored: true,
    };
    collect_query(q, &mut vec![&[]], &mut d)?;
    Ok((d.out, d.named))
}

fn collect_references<'a>(
    env: &'a pgarbor_catalog::CatalogEnv,
    q: &BoundQuery,
    views: &[Oid],
) -> Result<DepCollector<'a>> {
    let mut d = DepCollector {
        env,
        views: views.to_vec(),
        outer_table: None,
        out: Vec::new(),
        seen: HashSet::new(),
        casts: Vec::new(),
        named: Vec::new(),
        stored: true,
        xml: Vec::new(),
    };
    let mut stack: Vec<&[RangeEntry]> = Vec::new();
    collect_query(q, &mut stack, &mut d)?;
    Ok(d)
}

/// Visits a query block: its own range table is visible to the expressions and sub-queries below it.
fn collect_query<'q>(
    q: &'q BoundQuery,
    stack: &mut Vec<&'q [RangeEntry]>,
    d: &mut DepCollector,
) -> Result<()> {
    let pushed = match &q.body {
        QueryBody::Select(s) => {
            stack.push(&s.range_table[..]);
            true
        }
        // A VALUES query is a level of its own (PG's `*VALUES*` query), with no range table to read.
        QueryBody::Values(_) => {
            stack.push(&[]);
            true
        }
        _ => false,
    };
    let result = collect_query_parts(q, stack, d);
    if pushed {
        stack.pop();
    }
    result
}

fn collect_query_parts<'q>(
    q: &'q BoundQuery,
    stack: &mut Vec<&'q [RangeEntry]>,
    d: &mut DepCollector,
) -> Result<()> {
    match &q.body {
        QueryBody::Select(s) => collect_select(s, stack, d)?,
        QueryBody::Values(v) => collect_values(v, stack, d)?,
        QueryBody::SetOp(s) => {
            collect_query(&s.left, stack, d)?;
            collect_query(&s.right, stack, d)?;
        }
    }
    for cte in &q.ctes {
        collect_cte(cte, stack, d)?;
    }
    for op in q.order_by.iter().filter_map(|k| k.using_op.as_ref()) {
        d.add_operator(op);
    }
    if let Some(l) = &q.limit {
        collect_expr(l, stack, d)?;
    }
    if let Some(o) = &q.offset {
        collect_expr(o, stack, d)?;
    }
    Ok(())
}

/// A recursive WITH item as written, recovered from its `SEARCH` / `CYCLE` rewrite.
struct WrittenCte {
    query: BoundQuery,
    /// Columns the clauses added after the item's own.
    added: usize,
    /// The `TO` and `DEFAULT` values of the cycle mark.
    mark_values: Option<(BoundExpr, BoundExpr)>,
}

/// Undoes `binder::cte_search::Clauses::rewrite`: each term is the sub-query of its wrapper, and the
/// recursive one loses the passed-out previous values and the cycle condition.
fn without_search_cycle(bq: &BoundQuery, spec: &SearchCycle) -> Result<WrittenCte> {
    fn shape() -> PgError {
        PgError::internal("unexpected shape of a SEARCH or CYCLE query")
    }
    fn term(wrapper: &BoundQuery) -> Result<BoundQuery> {
        let QueryBody::Select(sel) = &wrapper.body else { return Err(shape()) };
        match sel.range_table.first().map(|r| &r.kind) {
            Some(RangeKind::Subquery { query }) => Ok((**query).clone()),
            // A VALUES term is a range entry of its own kind.
            Some(RangeKind::Values { values }) => {
                let mut term = wrapper.clone();
                term.output.truncate(values.types.len());
                term.body = QueryBody::Values(values.clone());
                Ok(term)
            }
            _ => Err(shape()),
        }
    }
    let mut query = bq.clone();
    let QueryBody::SetOp(set) = &mut query.body else { return Err(shape()) };
    let added = usize::from(spec.search.is_some()) + 2 * usize::from(spec.cycle.is_some());
    let mut mark_values = None;
    if spec.cycle.is_some() {
        // The recursive wrapper ends `..., CASE .. THEN to ELSE default END AS mark, path`, where each of the
        // two is `CASE WHEN .. THEN default ELSE to END`, which gives the values their common type.
        let QueryBody::Select(sel) = &set.right.body else { return Err(shape()) };
        let mark = sel.target_list.len().checked_sub(2).and_then(|i| sel.target_list.get(i));
        let Some(ExprKind::Case(case)) = mark.map(|t| &t.expr.kind) else { return Err(shape()) };
        let (Some(arm), Some(default)) = (case.arms.first(), &case.default) else { return Err(shape()) };
        let (ExprKind::Case(to), ExprKind::Case(default)) = (&arm.result.kind, &default.kind) else { return Err(shape()) };
        let (Some(to), Some(default)) = (&to.default, default.arms.first()) else { return Err(shape()) };
        mark_values = Some(((**to).clone(), default.result.clone()));
    }
    let left = term(&set.left)?;
    let mut right = term(&set.right)?;
    let QueryBody::Select(sel) = &mut right.body else { return Err(shape()) };
    let own = sel.target_list.len().checked_sub(added).ok_or_else(shape)?;
    sel.target_list.truncate(own);
    right.output.truncate(own);
    if spec.cycle.is_some() {
        sel.where_ = match sel.where_.take() {
            Some(mut cond) if matches!(&cond.kind, ExprKind::Bool(b) if b.op == crate::ir::BoolOp::And) => {
                let ExprKind::Bool(and) = &mut cond.kind else { return Err(shape()) };
                and.args.pop();
                if and.args.len() > 1 {
                    Some(cond)
                } else {
                    and.args.pop()
                }
            }
            _ => None,
        };
    }
    set.left = Box::new(left);
    set.right = Box::new(right);
    query.output.truncate(query.output.len().saturating_sub(added));
    Ok(WrittenCte { query, added, mark_values })
}

fn collect_cte<'q>(cte: &'q BoundCte, stack: &mut Vec<&'q [RangeEntry]>, d: &mut DepCollector) -> Result<()> {
    match &cte.body {
        CteBody::Query(bq) => collect_query(bq, stack, d),
        CteBody::Modify(stmt) => dml::collect_statement(stmt, stack, d),
    }
}

/// Whether a function in FROM returns an anonymous `record`, so that its columns are only known from
/// the column definition list written after it.
fn needs_coldefs(env: &pgarbor_catalog::CatalogEnv, e: &BoundExpr) -> bool {
    let ExprKind::FuncCall(fc) = &e.kind else { return false };
    // The branch table functions take their columns from that branch's table and accept no list.
    if e.ty.oid != oids::RECORD || matches!(fc.func, TABLE_AT_OID | TABLE_AT_SHAPED_OID) {
        return false;
    }
    let outs = if fc.func < 16384 {
        builtin_proc(fc.func).map_or(0, |p| p.out_columns().len())
    } else {
        env.snapshot().function(fc.func).map_or(0, |f| {
            f.args
                .iter()
                .filter(|a| matches!(a.mode, ArgMode::Out | ArgMode::InOut | ArgMode::Table))
                .count()
        })
    };
    outs == 0
}

fn collect_range_entry<'q>(entry: &'q RangeEntry, stack: &mut Vec<&'q [RangeEntry]>, d: &mut DepCollector) -> Result<()> {
    match &entry.kind {
        RangeKind::Relation { oid, sample, .. } => {
            for e in sample.iter().flat_map(|s| s.exprs()) {
                collect_expr(e, stack, d)?;
            }
            // Pinned (pre-16384) catalog relations are never recorded, as in PG's pg_depend.
            if *oid >= FIRST_NORMAL_OBJECT_ID {
                d.add(ObjAddr::new(ObjClass::Relation, *oid));
            }
            Ok(())
        }
        RangeKind::Subquery { query } => match expansion_owner(query).filter(|v| d.views.contains(v)) {
            Some(view) => {
                d.add(ObjAddr::new(ObjClass::Relation, view));
                Ok(())
            }
            None => collect_query(query, stack, d),
        },
        RangeKind::Function { funcs, .. } => funcs.iter().try_for_each(|f| {
            // The stored text names the types of a column definition list, whether or not anything
            // reads those columns.
            if needs_coldefs(d.env, &f.expr) {
                f.columns.iter().for_each(|c| d.add_type(c.ty.oid));
                d.named.extend(f.columns.iter().map(|c| c.ty.oid).filter(|oid| *oid >= FIRST_NORMAL_OBJECT_ID));
            }
            collect_expr(&f.expr, stack, d)
        }),
        RangeKind::Values { values } => collect_values(values, stack, d),
        RangeKind::Cte { .. } => Ok(()),
        RangeKind::Transition { table, .. } if !d.stored => {
            d.add(ObjAddr::relation(table.relation));
            Ok(())
        }
        RangeKind::Computed { .. } => Err(PgError::internal("a stored query with a planned range entry")),
        // PG `find_expr_references_walker`: a stored object cannot depend on rows that go away.
        RangeKind::Transition { name, .. } => Err(PgError::new(
            pgarbor_common::SqlState(*b"42P10"),
            format!("transition table \"{name}\" cannot be referenced in a persistent object"),
        )),
    }
}

fn collect_select<'q>(
    s: &'q BoundSelect,
    stack: &mut Vec<&'q [RangeEntry]>,
    d: &mut DepCollector,
) -> Result<()> {
    for entry in &s.range_table {
        collect_range_entry(entry, stack, d)?;
    }
    for item in &s.from {
        collect_from(item, stack, d)?;
    }
    for t in &s.target_list {
        collect_expr(&t.expr, stack, d)?;
    }
    if let Some(w) = &s.where_ {
        collect_expr(w, stack, d)?;
    }
    if let Some(h) = &s.having {
        collect_expr(h, stack, d)?;
    }
    for w in &s.windows {
        for e in &w.partition_by {
            collect_expr(e, stack, d)?;
        }
        for o in &w.order_by {
            collect_expr(&o.expr, stack, d)?;
            if let Some(op) = &o.using_op {
                d.add_operator(op);
            }
        }
        for b in [&w.start, &w.end] {
            if let FrameBound::Preceding(e) | FrameBound::Following(e) = b {
                collect_expr(e, stack, d)?;
            }
        }
    }
    Ok(())
}

fn collect_from<'q>(
    item: &'q FromItem,
    stack: &mut Vec<&'q [RangeEntry]>,
    d: &mut DepCollector,
) -> Result<()> {
    match item {
        FromItem::Range(_) => Ok(()),
        FromItem::Join(j) => {
            collect_from(&j.left, stack, d)?;
            collect_from(&j.right, stack, d)?;
            if let Some(q) = &j.quals {
                collect_expr(q, stack, d)?;
            }
            Ok(())
        }
    }
}

fn collect_values<'q>(
    v: &'q BoundValues,
    stack: &mut Vec<&'q [RangeEntry]>,
    d: &mut DepCollector,
) -> Result<()> {
    for row in &v.rows {
        for cell in row {
            collect_expr(cell, stack, d)?;
        }
    }
    Ok(())
}

/// The operators an expression node itself applies by name, which stored text must find again (PG
/// `find_expr_references_walker`). The `=` behind a row comparison's `<` is not one of them.
pub(crate) fn node_operators(kind: &ExprKind) -> Vec<&OpRef> {
    match kind {
        ExprKind::Op(o) => vec![&o.op],
        ExprKind::DistinctFrom(d) => vec![&d.eq],
        ExprKind::NullIf(n) => vec![&n.eq],
        ExprKind::ScalarArrayOp(s) => vec![&s.op],
        ExprKind::RowCompare(r) => r.ops.iter().collect(),
        ExprKind::SubLink(s) => s.ops.iter().collect(),
        ExprKind::Aggref(a) => a.order_by.iter().filter_map(|s| s.using_op.as_ref()).collect(),
        _ => Vec::new(),
    }
}

/// Dependencies of one expression tree: columns of relations, user functions, aggregates, window
/// functions and operators; sub-links are entered through their sub-query.
fn collect_expr<'q>(
    e: &'q BoundExpr,
    stack: &mut Vec<&'q [RangeEntry]>,
    d: &mut DepCollector,
) -> Result<()> {
    let mut failure: Option<PgError> = None;
    e.walk(&mut |node: &'q BoundExpr| {
        if failure.is_some() {
            return false;
        }
        if !d.stored || records_result_type(&node.kind) {
            d.add_type(node.ty.oid);
        }
        // XMLTABLE's columns are not expressions of their own.
        if let ExprKind::Xml(x) = &node.kind {
            if let XmlOp::Table { columns, .. } = &x.op {
                columns.iter().for_each(|c| d.add_type(c.ty.oid));
            }
        }
        d.named.extend(crate::binder::type_usage::named_type(node));
        for op in node_operators(&node.kind) {
            d.add_operator(op);
        }
        match &node.kind {
            // Reading a field of a composite value uses that column (18.6 `find_expr_references_walker`).
            ExprKind::FieldSelect(f) => {
                if let Some(dep) = crate::binder::expr_misc::field_dependency(d.env, f.arg.ty.oid, f.field) {
                    d.add(dep);
                }
            }
            ExprKind::Column(c) => {
                add_function_row_type(c, node.ty.oid, stack, d);
                if let Err(err) = add_column_dep(c, stack, d) {
                    failure = Some(err);
                    return false;
                }
            }
            ExprKind::FuncCall(f) => {
                if f.func >= FIRST_NORMAL_OBJECT_ID {
                    d.add(ObjAddr::new(ObjClass::Proc, f.func));
                }
            }
            ExprKind::Aggref(a) => {
                if a.agg >= FIRST_NORMAL_OBJECT_ID {
                    d.add(ObjAddr::new(ObjClass::Proc, a.agg));
                }
            }
            ExprKind::WindowFunc(w) => {
                if w.func >= FIRST_NORMAL_OBJECT_ID {
                    d.add(ObjAddr::new(ObjClass::Proc, w.func));
                }
            }
            ExprKind::Cast(c) => {
                for func in c.plan.user_functions() {
                    d.add(ObjAddr::new(ObjClass::Proc, func));
                }
                d.casts.push(c.plan.clone());
            }
            ExprKind::Collate(c) => {
                if c.collation >= FIRST_NORMAL_OBJECT_ID {
                    d.add(ObjAddr::new(ObjClass::Collation, c.collation));
                }
            }
            ExprKind::SubLink(sl) => {
                if let Err(err) = collect_query(&sl.subquery, stack, d) {
                    failure = Some(err);
                    return false;
                }
            }
            // `nextval('s')` and other `regclass` literals reference the relation (PG
            // `find_expr_references_walker`: a REGCLASS Const records its relation).
            ExprKind::Const(pgarbor_types::Datum::Oid(o)) => {
                if node.ty.oid == pgarbor_types::oids::REGROLE {
                    failure = Some(crate::binder::stored::regrole_constant_error());
                    return false;
                }
                if let Some(dep) = reg_constant_dependency(d.env, node.ty.oid, *o) {
                    d.add(dep);
                }
            }
            ExprKind::Xml(_) => {
                if let Some(names) = xml_name_list(&node.kind) {
                    d.xml.push(names.to_vec());
                }
            }
            _ => {}
        }
        true
    });
    match failure {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// Whether a stored expression depends on the result type of such a node. PostgreSQL records none for a
/// variable (a whole row depends on its relation) or for what calls a function or an operator
/// (`find_expr_references_walker`); a cast is kept, since its text names the type.
pub(crate) fn records_result_type(kind: &ExprKind) -> bool {
    match kind {
        ExprKind::Column(_) | ExprKind::Op(_) | ExprKind::Aggref(_) | ExprKind::WindowFunc(_) => false,
        ExprKind::FuncCall(f) => f.is_cast_call,
        _ => true,
    }
}

/// The whole row of a `FROM` function has the type the function returns, and the stored text names it
/// (`q.*::tt`). No range table entry records that type, so record it here: renaming it, or the table it
/// is the row type of, then rewrites the text.
fn add_function_row_type(c: &ColumnRef, ty: Oid, stack: &[&[RangeEntry]], d: &mut DepCollector) {
    let entry = stack
        .len()
        .checked_sub(1 + c.levels_up as usize)
        .zip((c.rt_index as usize).checked_sub(1))
        .and_then(|(level, idx)| stack[level].get(idx));
    if c.attnum == 0 && entry.is_some_and(|e| matches!(e.kind, RangeKind::Function { .. })) {
        if ty >= FIRST_NORMAL_OBJECT_ID {
            d.add(ObjAddr::type_in_text(ty));
        }
    }
}

/// Records the relation column behind a `Column` reference (system and whole-row references add nothing;
/// the relation itself is recorded from the range table).
fn add_column_dep(c: &ColumnRef, stack: &[&[RangeEntry]], d: &mut DepCollector) -> Result<()> {
    if c.attnum < 1 {
        return Ok(());
    }
    let level = stack
        .len()
        .checked_sub(1 + c.levels_up as usize)
        .ok_or_else(|| PgError::internal("column reference to a missing query level"))?;
    let idx = (c.rt_index as usize)
        .checked_sub(1)
        .ok_or_else(|| PgError::internal("column reference to range table entry 0"))?;
    if level == 0 && idx == 0 {
        if let Some(table) = d.outer_table {
            d.add(ObjAddr::column(table, c.attnum));
        }
    }
    if let Some(entry) = stack[level].get(idx) {
        if let RangeKind::Function { funcs, .. } = &entry.kind {
            if let Some(dep) = function_attribute(d.env, funcs, c.attnum) {
                d.add(dep);
            }
        }
        // A view is bound as the sub-select it expands to; the columns read are still its own.
        let oid = match &entry.kind {
            RangeKind::Relation { oid, .. } => Some(*oid),
            RangeKind::Subquery { .. } => entry.access.view,
            _ => None,
        };
        if let Some(oid) = oid.filter(|oid| *oid >= FIRST_NORMAL_OBJECT_ID) {
            d.add(ObjAddr { class: ObjClass::Relation, oid, sub_id: i32::from(c.attnum) });
        }
    }
    Ok(())
}

/// The attribute behind column `attnum` of a `FROM` function that returns a composite type: reading it
/// uses that attribute (18.6 `process_function_rte_ref`).
fn function_attribute(env: &pgarbor_catalog::CatalogEnv, funcs: &[RangeFunction], attnum: i16) -> Option<ObjAddr> {
    let position = usize::try_from(attnum).ok()?.checked_sub(1)?;
    match composite_attribute(env, funcs, position)? {
        (relid, attnum, false) => Some(ObjAddr::column(relid, attnum)),
        _ => None,
    }
}

/// The attribute of the composite type that column `position` (from 0) of a `FROM` item's functions is:
/// its relation, its number and whether it is dropped. The columns are numbered as the attributes are,
/// dropped ones included.
fn composite_attribute(env: &pgarbor_catalog::CatalogEnv, funcs: &[RangeFunction], mut position: usize) -> Option<(Oid, i16, bool)> {
    let func = funcs.iter().find(|f| match position.checked_sub(f.columns.len()) {
        Some(rest) => {
            position = rest;
            false
        }
        None => true,
    })?;
    let composite = crate::binder::expr_misc::field_dependency(env, func.expr.ty.oid, 1)?;
    let snapshot = env.snapshot();
    let attribute = snapshot.relation(composite.oid)?.columns.get(position)?;
    Some((composite.oid, attribute.attnum, attribute.dropped))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deparse::{DeparseCtx, TableColumns};
    use crate::ir::{
        AccessNeeded, BoundCte, FuncCallExpr, OutputColumn, RangeColumn, SortKey, TargetEntry,
    };
    use pgarbor_catalog::model::RelKind;
    use pgarbor_types::catalog_data::Volatility;
    use pgarbor_types::{Datum, TypeId};

    fn rel_entry(oid: u32, name: &str, cols: &[&str]) -> RangeEntry {
        RangeEntry {
            kind: RangeKind::Relation {
                oid,
                schema: "pg_catalog".to_string(),
                name: name.to_string(),
                rel_kind: RelKind::Table,
                only: false,
                pseudo: None,
                sample: None,
            },
            alias: name.to_string(),
            columns: cols
                .iter()
                .map(|c| RangeColumn {
                    name: c.to_string(),
                    ty: TypeId::TEXT,
                    dropped: false, mark: Default::default()
                })
                .collect(),
            lateral: false,
            visible: true,
            written_alias: false,
            access: AccessNeeded::default(),
        }
    }

    fn target(expr: BoundExpr, name: &str) -> TargetEntry {
        TargetEntry {
            expr,
            name: name.to_string(),
            junk: false,
            origin: None,
        }
    }

    fn query_of(sel: BoundSelect, output: &[&str]) -> BoundQuery {
        BoundQuery {
            ctes: Vec::new(),
            body: QueryBody::Select(Box::new(sel)),
            output: output
                .iter()
                .map(|n| OutputColumn {
                    name: n.to_string(),
                    ty: TypeId::TEXT,
                    origin: None,
                })
                .collect(),
            order_by: Vec::new(),
            limit: None,
            offset: None,
            limit_with_ties: false,
            limit_all: false,
            locking: Vec::new(),
        }
    }

    #[test]
    fn unique_refnames() {
        let rt = vec![rel_entry(1259, "u", &[]), rel_entry(1259, "u", &[])];
        assert_eq!(
            make_names(&rt, |e| e.alias.clone(), &[]),
            vec!["u".to_string(), "u_1".to_string()]
        );
        assert_eq!(
            make_names(&rt[..1], |e| e.alias.clone(), &["u".to_string()]),
            vec!["u_1".to_string()]
        );
    }

    #[test]
    fn direction_defaults() {
        assert_eq!(direction_text(false, false, None), "");
        assert_eq!(direction_text(true, false, None), " DESC NULLS LAST");
        assert_eq!(direction_text(false, true, None), " NULLS FIRST");
    }

    #[test]
    fn viewdef_single_table_bare_names() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let mut sel = BoundSelect::empty();
        sel.range_table
            .push(rel_entry(1259, "pg_class", &["oid", "relname"]));
        sel.from.push(FromItem::Range(1));
        sel.target_list
            .push(target(BoundExpr::column(0, 1, 2, TypeId::TEXT), "relname"));
        let q = query_of(sel, &["relname"]);
        let text = deparse_viewdef(
            &env,
            &q,
            &["relname".to_string()],
            DeparseOptions::default(),
            &pgarbor_types::IoConfig::default(),
        )?;
        assert_eq!(text, " SELECT relname\n   FROM pg_class;");
        Ok(())
    }

    #[test]
    fn inline_query_is_single_line_and_qualified() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let mut sel = BoundSelect::empty();
        sel.range_table
            .push(rel_entry(1259, "pg_class", &["oid", "relname"]));
        sel.from.push(FromItem::Range(1));
        sel.target_list
            .push(target(BoundExpr::column(0, 1, 2, TypeId::TEXT), "relname"));
        let q = query_of(sel, &["relname"]);
        let namer = TableColumns::default();
        let ctx = DeparseCtx {
            env: &env,
            catalog: &env,
            namer: &namer,
            opts: DeparseOptions::default(),
            io: &pgarbor_types::IoConfig::default(),
        };
        assert_eq!(
            deparse_query_inline(&ctx, &q)?,
            "SELECT pg_class.relname FROM pg_class"
        );
        Ok(())
    }

    #[test]
    fn dependencies_relation_columns_and_function_once() -> Result<()> {
        let mut sel = BoundSelect::empty();
        sel.range_table.push(rel_entry(16390, "t", &["a", "b"]));
        sel.from.push(FromItem::Range(1));
        let arg = BoundExpr::column(0, 1, 2, TypeId::TEXT);
        let call = BoundExpr::new(
            ExprKind::FuncCall(Box::new(FuncCallExpr {
                func: 16400,
                name: "f".to_string(),
                args: vec![arg.clone(), arg],
                variadic: false,
                retset: false,
                volatility: Volatility::Immutable,
                strict: false,
                is_cast_call: false,
                sql_extract: false,
                sql_normalize: false,
                sql_at_time_zone: false,
                sql_at_local: false,
                identity_next: false,
                input_collation: 0,
                packed_arg: false, written_args: None,
            })),
            TypeId::TEXT,
        );
        sel.target_list.push(target(call, "f"));
        let q = query_of(sel, &["f"]);
        let (_, env) = pgarbor_catalog::testing::bootstrapped()?;
        let deps = query_dependencies(&env, &q)?;
        let rel = ObjAddr::new(ObjClass::Relation, 16390);
        let col = ObjAddr {
            class: ObjClass::Relation,
            oid: 16390,
            sub_id: 2,
        };
        let func = ObjAddr::new(ObjClass::Proc, 16400);
        assert_eq!(deps.iter().filter(|d| **d == func).count(), 1);
        assert!(deps.contains(&rel));
        assert!(deps.contains(&col));
        assert_eq!(deps.len(), 3);
        Ok(())
    }

    #[test]
    fn dependencies_regclass_constant_names_relation() -> Result<()> {
        // `nextval('s')` binds the sequence as a REGCLASS constant; the view must depend on it
        // (DROP SEQUENCE under RESTRICT is refused by a view using it).
        let (env, oids) = pgarbor_catalog::testing::with_tables(&[("named", &[("a", 23)])])?;
        let oid = oids[0];
        let mut sel = BoundSelect::empty();
        sel.range_table.push(rel_entry(16390, "t", &["a"]));
        sel.from.push(FromItem::Range(1));
        sel.target_list.push(target(BoundExpr::constant(Datum::Oid(oid), TypeId::REGCLASS), "s"));
        let q = query_of(sel, &["s"]);
        let deps = query_dependencies(&env, &q)?;
        assert!(deps.contains(&ObjAddr::new(ObjClass::Relation, oid)));
        Ok(())
    }

    #[test]
    fn viewdef_union_all_arms_are_qualified() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let mut left = BoundSelect::empty();
        left.range_table
            .push(rel_entry(1259, "pg_class", &["oid", "relname"]));
        left.from.push(FromItem::Range(1));
        left.target_list
            .push(target(BoundExpr::column(0, 1, 2, TypeId::TEXT), "relname"));
        let mut right = BoundSelect::empty();
        right
            .range_table
            .push(rel_entry(1247, "pg_type", &["oid", "typname"]));
        right.from.push(FromItem::Range(1));
        right
            .target_list
            .push(target(BoundExpr::column(0, 1, 2, TypeId::TEXT), "relname"));
        let body = QueryBody::SetOp(SetOpBody {
            op: SetOpKind::Union,
            all: true,
            left: Box::new(query_of(left, &["relname"])),
            right: Box::new(query_of(right, &["relname"])),
            types: vec![TypeId::TEXT], collations: Vec::new() });
        let q = BoundQuery {
            ctes: Vec::new(),
            body,
            output: vec![OutputColumn {
                name: "relname".to_string(),
                ty: TypeId::TEXT,
                origin: None,
            }],
            order_by: Vec::new(),
            limit: None,
            offset: None,
            limit_with_ties: false,
            limit_all: false,
            locking: Vec::new(),
        };
        let text = deparse_viewdef(
            &env,
            &q,
            &["relname".to_string()],
            DeparseOptions::default(),
            &pgarbor_types::IoConfig::default(),
        )?;
        assert_eq!(
            text,
            " SELECT pg_class.relname\n   FROM pg_class\nUNION ALL\n SELECT pg_type.typname AS relname\n   FROM pg_type;"
        );
        Ok(())
    }

    #[test]
    fn viewdef_order_offset_limit() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let mut sel = BoundSelect::empty();
        sel.range_table
            .push(rel_entry(1259, "pg_class", &["oid", "relname"]));
        sel.from.push(FromItem::Range(1));
        sel.target_list
            .push(target(BoundExpr::column(0, 1, 2, TypeId::TEXT), "relname"));
        let mut q = query_of(sel, &["relname"]);
        q.order_by.push(SortKey {
            target_idx: 0,
            descending: true,
            nulls_first: false,
            using_op: None,
        });
        q.offset = Some(BoundExpr::constant(Datum::Int4(1), TypeId::INT4));
        q.limit = Some(BoundExpr::constant(Datum::Int4(3), TypeId::INT4));
        let text = deparse_viewdef(
            &env,
            &q,
            &["relname".to_string()],
            DeparseOptions::default(),
            &pgarbor_types::IoConfig::default(),
        )?;
        assert_eq!(text, " SELECT relname\n   FROM pg_class\n  ORDER BY relname DESC NULLS LAST\n OFFSET 1\n LIMIT 3;");
        Ok(())
    }

    #[test]
    fn viewdef_with_clause_layout() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let mut body = BoundSelect::empty();
        body.target_list.push(target(
            BoundExpr::constant(Datum::Int4(1), TypeId::INT4),
            "a",
        ));
        let cte_query = query_of(body, &["a"]);
        let cte = BoundCte {
            name: "q".to_string(),
            columns: vec![OutputColumn {
                name: "a".to_string(),
                ty: TypeId::INT4,
                origin: None,
            }],
            body: CteBody::Query(std::sync::Arc::new(cte_query)),
            search_cycle: None,
            aliases: 0,
            requires: Vec::new(),
            recursive: false,
            materialized: None,
            ref_count: 1,
        };
        let mut sel = BoundSelect::empty();
        sel.range_table.push(RangeEntry {
            kind: RangeKind::Cte {
                cte_index: 0,
                levels_up: 0,
                recursive_self: false,
                collations: Vec::new(),
                frame: 0,
            },
            alias: "q".to_string(),
            columns: vec![RangeColumn {
                name: "a".to_string(),
                ty: TypeId::INT4,
                dropped: false, mark: Default::default()
            }],
            lateral: false,
            visible: true,
            written_alias: false,
            access: AccessNeeded::default(),
        });
        sel.from.push(FromItem::Range(1));
        sel.target_list
            .push(target(BoundExpr::column(0, 1, 1, TypeId::INT4), "a"));
        let mut q = query_of(sel, &["a"]);
        q.ctes.push(cte);
        let text = deparse_viewdef(&env, &q, &["a".to_string()], DeparseOptions::default(), &pgarbor_types::IoConfig::default())?;
        assert_eq!(
            text,
            " WITH q AS (\n         SELECT 1 AS a\n        )\n SELECT a\n   FROM q;"
        );
        Ok(())
    }

    /// PG `set_using_names`: the inputs of a `USING` join keep its names.
    #[test]
    fn using_join_names_its_inputs_and_others_keep_away() {
        let rt = vec![rel_entry(16400, "a", &["k", "x"]), rel_entry(16401, "b", &["k", "y"]), rel_entry(16402, "c", &["k"])];
        let join = JoinItem {
            kind: JoinKind::Inner,
            left: FromItem::Range(1),
            right: FromItem::Range(2),
            quals: None,
            using: vec![("k".to_string(), BoundExpr::new(ExprKind::Const(Datum::Null), TypeId::TEXT))],
            using_alias: None,
            alias: None,
        };
        let (env, _) = pgarbor_catalog::testing::with_tables(&[]).unwrap();
        let cols = level_column_names(&env, &[FromItem::Join(Box::new(join)), FromItem::Range(3)], &rt);
        // The merged value here is no input column, so a column outside the join keeps away from its name.
        assert_eq!(cols, vec![vec!["k", "x"], vec!["k", "y"], vec!["k_1"]]);
    }
}
