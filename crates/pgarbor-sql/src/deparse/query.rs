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

#[path = "query_scope.rs"]
mod query_scope;
#[path = "query_select.rs"]
mod query_select;
#[path = "query_from.rs"]
mod query_from;
#[path = "query_clauses.rs"]
mod query_clauses;
#[path = "query_deps.rs"]
mod query_deps;
#[cfg(test)]
#[path = "query_tests.rs"]
mod tests;

pub(super) use query_scope::{collect_range_leaves, unique_name, using_name};
use query_scope::{
    current_name, direction_text, entry_alias, entry_cols, explicit_sort_op,
    level_column_names, looks_like_function, make_names_with_joins, merged_columns,
    natural_output_names, plain_setop, reads_columns, same_entries, table_syntax, ScopeNamer,
};
#[cfg(test)]
use query_scope::make_names;
use query_select::Printer;
pub use query_deps::{
    query_casts, query_dependencies, query_xml_names, statement_dependencies, view_dependencies,
};
pub(crate) use query_deps::{
    node_operators, query_named_types, records_result_type, reg_constant_dependency,
    sublink_dependencies, sublink_named_types, xml_name_list, xml_name_record,
};
use query_deps::{
    collect_cte, collect_expr, collect_from, collect_query, collect_range_entry,
    composite_attribute, expansion_owner, needs_coldefs, DepCollector,
};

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
