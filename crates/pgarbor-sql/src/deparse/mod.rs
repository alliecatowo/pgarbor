//! Canonical SQL text for bound expressions and queries, byte-exact with PostgreSQL's `ruleutils.c`
//! (`pg_get_expr`, `pg_get_constraintdef`, `pg_get_viewdef`, EXPLAIN expression display).
//!
//! The catalog stores expressions as CANONICAL TEXT (catalog contract invariant 5): column defaults,
//! CHECK bodies, index expressions/predicates, generation expressions, view queries. This module
//! produces that text from the bound IR (SQL-43/44) and is also used by `pgarbor-plan`'s EXPLAIN for
//! quals, targets and sort keys (SQL-43 `ColumnNamer` indirection).
//!
//! ## Naming columns: [`ColumnNamer`]
//! `BoundExpr` columns are `Column{levels_up, rt_index, attnum}` (bind time) or `InputRef(n)` /
//! `OuterRef{..}` (plan time). The deparser never looks at a range table itself; the caller supplies a
//! [`ColumnNamer`] that renders each reference as text (`a`, `t.a`, `"Weird Col"`). Provided namers:
//! [`TableColumns`] (single table, unqualified names: DDL expressions) and [`RangeColumns`]
//! (`pgarbor_sql` range tables: view bodies, bind-time EXPLAIN). The planner provides its own.
//!
//! ## Options
//! `DeparseOptions` mirror the ruleutils flags the tests exercise.
use pgarbor_common::Result;
use pgarbor_types::{IoConfig, TypeEnv};

use crate::ir::{ColumnRef, OuterRef};

mod assign;
pub mod expr;
pub(crate) mod join_alias;
mod sql_syntax;
mod json;
mod xml;
pub mod query;

/// Renders variable references. Return `None` for a reference the namer cannot resolve (the
/// deparser then fails with XX000 `could not deparse variable`).
// CONTRACT
pub trait ColumnNamer {
    /// Text for a bind-time column reference (quoted per `quote_identifier` rules, qualified or not as
    /// the namer decides).
    fn column(&self, col: &ColumnRef) -> Option<String>;
    /// Text for a reference made inside a query nested in this level, where `col.levels_up` counts from
    /// this level. PostgreSQL always qualifies these: the bare name could be a column of the nested query
    /// (amendment pgarbor-sql-10-outer-column-names).
    fn outer_column(&self, col: &ColumnRef) -> Option<String> {
        let _ = col;
        None
    }
    /// The unqualified, unquoted column name [`ColumnNamer::outer_column`] ends in, which an output column
    /// takes when it has no alias.
    fn column_name(&self, col: &ColumnRef) -> Option<String> {
        let _ = col;
        None
    }
    /// The relation names of this level and the ones around it, which a nested query may not reuse.
    fn refnames(&self) -> Vec<String> {
        Vec::new()
    }
    /// The quoted name this level or one around it prints for the aliased join `alias`.
    fn join_refname(&self, _alias: &str) -> Option<String> {
        None
    }
    /// The size of the largest merged column of this level and those around it: nothing larger can be one.
    fn merged_size(&self) -> usize {
        0
    }
    /// The quoted name of the merged `USING` column of a join that reads as `e`.
    fn merged_column(&self, _e: &crate::ir::BoundExpr) -> Option<String> {
        None
    }
    /// Text for a plan-time input slot (`a`, `t.a`, or `INNER_VAR.col`-style for join outputs).
    fn input_ref(&self, index: u32) -> Option<String>;
    /// The text of a window function call, for callers that know the window names (EXPLAIN).
    fn window_call(&self, _call: &crate::ir::BoundExpr) -> Option<String> {
        None
    }
    /// The text of grouping key `index`, an argument of `GROUPING`, for callers that know the keys (EXPLAIN).
    fn grouping_key(&self, _index: usize) -> Option<String> {
        None
    }
    /// Text for a correlated parameter, e.g. `t.a` of the outer plan (EXPLAIN prints the outer column).
    fn outer_ref(&self, outer: &OuterRef) -> Option<String>;
    /// Text for a plan-time sub-plan reference, e.g. `(SubPlan 1)` / `(InitPlan 2).col1`.
    fn subplan(&self, plan_id: u32) -> Option<String> {
        let _ = plan_id;
        None
    }
    /// PG EXPLAIN display number (1-based, sharing the sequence with materialized CTEs) for `plan_id`.
    fn subplan_number(&self, plan_id: u32) -> u32 {
        plan_id + 1
    }
    /// Whether `plan_id` is an InitPlan (PG `splan->parParam == NIL`), including indirect correlations.
    fn subplan_is_initplan(&self, _plan_id: u32) -> Option<bool> {
        None
    }
    /// Inlined test expression for an `ANY`/`ALL` sub-plan (with `Param(0)` standing for `(plan).col1`).
    fn subplan_test(&self, _plan_id: u32) -> Option<&crate::ir::BoundExpr> {
        None
    }
    /// Whether a `RECORD`-typed field select sits on a dummy `Result` whose subquery was eliminated
    /// (PG `ruleutils.c` prints `fN` because the subquery plan is gone).
    fn dummy_record_fields(&self) -> bool {
        false
    }
    /// Text for parameter `n` of the routine whose body is printed; `qualified` when PostgreSQL would
    /// prefix the parameter with the routine's name. `None` prints `$n` (amendment
    /// pgarbor-sql-routine-statements).
    fn param(&self, n: u32, qualified: bool) -> Option<String> {
        let _ = (n, qualified);
        None
    }
}

/// Deparse flags.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeparseOptions {
    /// `PRETTY_PAREN`: omit redundant parentheses (`a + b` instead of `(a + b)`). pg_get_expr(.., false)
    /// default is NOT pretty: full parenthesization.
    pub pretty_paren: bool,
    /// Print `schema.` on functions/relations/types that are not visible in the search_path (always
    /// done by ruleutils; tests may disable for stability).
    pub qualify_non_visible: bool,
    /// EXPLAIN display mode: plan-time nodes allowed (`InputRef`), parameters as `$1`, no trailing
    /// `;`, `VERBOSE` column qualification decided by the namer.
    pub explain: bool,
    /// Column at which a pretty-printed view wraps its target and FROM lists (`pg_get_viewdef(oid, int)`).
    /// 0 puts every item on its own line.
    pub wrap_column: usize,
}

impl Default for DeparseOptions {
    fn default() -> DeparseOptions {
        DeparseOptions { pretty_paren: false, qualify_non_visible: true, explain: false, wrap_column: 0 }
    }
}

/// Everything the deparser needs.
pub struct DeparseCtx<'a> {
    pub env: &'a dyn TypeEnv,
    /// Catalog access for object names (relations, functions, types) and search_path visibility.
    pub catalog: &'a pgarbor_catalog::CatalogEnv,
    pub namer: &'a dyn ColumnNamer,
    pub opts: DeparseOptions,
    /// Session output settings (DateStyle, IntervalStyle, TimeZone, ...) that constants are printed with.
    pub io: &'a IoConfig,
}

impl DeparseCtx<'_> {
    pub(super) fn quote_ident(&self, s: &str) -> Result<String> {
        pgarbor_types::text::format::quote_identifier_with(s, self.io.quote_all_identifiers)
    }
}

/// PG `get_variable`: system columns print by their names.
pub(crate) fn system_column_name(attnum: i16) -> Option<&'static str> {
    match attnum {
        -1 => Some("ctid"),
        -2 => Some("xmin"),
        -3 => Some("cmin"),
        -4 => Some("xmax"),
        -5 => Some("cmax"),
        -6 => Some("tableoid"),
        _ => None,
    }
}

/// Namer for expressions over ONE table whose columns are known by position: `Column{attnum}` ->
/// `names[attnum-1]` quoted when needed, unqualified. `levels_up > 0` or `rt_index != 1` -> `None`.
// CONTRACT
#[derive(Clone, Debug, Default)]
pub struct TableColumns {
    pub names: Vec<String>,
    /// The table's name, for its whole row (`t.*`).
    pub table: String,
    /// Mirrors `IoConfig::quote_all_identifiers`.
    pub quote_all: bool,
}

impl ColumnNamer for TableColumns {
    fn column(&self, col: &ColumnRef) -> Option<String> {
        if col.levels_up != 0 || col.rt_index != 1 {
            return None;
        }
        if col.attnum < 0 {
            return system_column_name(col.attnum).map(str::to_string);
        }
        if col.attnum == 0 {
            return pgarbor_types::text::format::quote_identifier_with(&self.table, self.quote_all)
                .ok()
                .map(|table| format!("{table}.*"));
        }
        self.names
            .get(col.attnum as usize - 1)
            .and_then(|n| pgarbor_types::text::format::quote_identifier_with(n, self.quote_all).ok())
    }
    fn input_ref(&self, _index: u32) -> Option<String> {
        None
    }
    fn outer_ref(&self, _outer: &OuterRef) -> Option<String> {
        None
    }
}

/// Namer over bind-time range tables (innermost scope last in `scopes`): renders `alias.col` when
/// `qualify` is true else `col`. Used by `query::deparse_viewdef` and bind-time diagnostics.
// CONTRACT
#[derive(Clone, Debug, Default)]
pub struct RangeColumns {
    /// `scopes[len-1-levels_up]` is the range table of that level: (alias, column names by attnum).
    pub scopes: Vec<Vec<(String, Vec<String>)>>,
    pub qualify: bool,
    /// Mirrors `IoConfig::quote_all_identifiers`.
    pub quote_all: bool,
}

impl RangeColumns {
    /// The alias of the range table entry `col` is in, and the unquoted name of its column.
    fn entry(&self, col: &ColumnRef) -> Option<(&str, &str)> {
        let level = self.scopes.len().checked_sub(1 + col.levels_up as usize)?;
        let rt = self.scopes.get(level)?;
        let (alias, cols) = rt.get((col.rt_index as usize).checked_sub(1)?)?;
        let name = match system_column_name(col.attnum) {
            Some(system) => system,
            None => cols.get(usize::try_from(col.attnum).ok()?.checked_sub(1)?)?.as_str(),
        };
        Some((alias.as_str(), name))
    }

    /// `alias.*`: a whole row is qualified whatever `qualify` says (`old.*` in a rule).
    fn whole_row(&self, col: &ColumnRef) -> Option<String> {
        let level = self.scopes.len().checked_sub(1 + col.levels_up as usize)?;
        let (alias, _) = self.scopes.get(level)?.get((col.rt_index as usize).checked_sub(1)?)?;
        Some(format!("{}.*", pgarbor_types::text::format::quote_identifier_with(alias, self.quote_all).ok()?))
    }
}

impl ColumnNamer for RangeColumns {
    fn column(&self, col: &ColumnRef) -> Option<String> {
        if self.qualify || col.attnum == 0 {
            return self.outer_column(col);
        }
        pgarbor_types::text::format::quote_identifier_with(self.entry(col)?.1, self.quote_all).ok()
    }
    fn outer_column(&self, col: &ColumnRef) -> Option<String> {
        use pgarbor_types::text::format::quote_identifier_with;
        if col.attnum == 0 {
            return self.whole_row(col);
        }
        let (alias, name) = self.entry(col)?;
        Some(format!("{}.{}", quote_identifier_with(alias, self.quote_all).ok()?, quote_identifier_with(name, self.quote_all).ok()?))
    }
    fn column_name(&self, col: &ColumnRef) -> Option<String> {
        self.entry(col).map(|(_, name)| name.to_string())
    }
    fn refnames(&self) -> Vec<String> {
        self.scopes.iter().flatten().map(|(alias, _)| alias.clone()).collect()
    }
    fn input_ref(&self, _index: u32) -> Option<String> {
        None
    }
    fn outer_ref(&self, _outer: &OuterRef) -> Option<String> {
        None
    }
}
