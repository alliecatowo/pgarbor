//! PGArbor planner: bound IR -> logical plan -> optimized physical plan, plus EXPLAIN.
//!
//! CONTRACT: everything marked `// CONTRACT` is frozen at `contracts-v1`; see
//! `contracts/crates/pgarbor-plan.md`.
//!
//! ## Pipeline (`planner::plan_statement`)
//! ```text
//! BoundStatement --build/build_dml--> LogicalPlan --simplify/pushdown/subplan--> LogicalPlan
//!   --planner (index, join, agg, sort, window, setop, cte)--> PlanNode tree (bind-time exprs)
//!   --explain::annotate (only for EXPLAIN)--> --setrefs::finalize--> executable Plan
//! ```
//! ## Module map
//! | area | modules |
//! |---|---|
//! | data | [`plan`] (physical plan, the exec contract), [`logical`], [`context`] |
//! | logical build | [`build`], [`build_dml`], [`cte`] |
//! | rewrites | [`simplify`], [`pushdown`], [`subplan`] |
//! | physical choices | [`planner`], [`index`], [`join`], [`agg`], [`window`], [`sort_limit`], [`setop`], [`cost`], [`wanted`] |
//! | finalization | [`setrefs`] |
//! | EXPLAIN | [`explain`], [`explain_fmt`] |
#![allow(clippy::too_many_arguments)]

pub mod agg;
mod append;
mod same_value;
mod planner_support;
pub mod bitmap;
mod bitmap_paths;
mod carried;
pub mod build;
pub mod build_dml;
pub mod build_merge;
pub mod context;
pub mod cost;
pub mod cte;
pub mod explain;
mod explain_names;
pub mod explain_fmt;
mod explain_rows;
mod explain_scan;
mod func_rows;
mod foreign;
pub mod index;
pub mod inherit;
mod gating;
mod initplans;
pub mod inline;
mod range_support;
pub mod join;
mod join_removal;
mod optimizer;
pub mod logical;
mod minmax;
mod narrow;
mod ordered_append;
pub mod parallel;
pub mod plan;
pub(crate) mod paths;
pub mod planner;
mod join_cost;
mod join_size;
mod qual_order;
mod relstats;
mod scan_cost;
mod placeholder;
mod pull_up;
mod semijoin;
mod partition_agg;
mod semijoin_dml;
mod values_any;
mod partitionwise;
mod self_join;
pub mod partprune;
mod proof;
mod regex_prefix;
mod prune;
pub mod pushdown;
mod one_row;
mod row_marks;
pub mod setop;
pub mod setrefs;
mod srf_cost;
pub mod simplify;
pub mod sort_limit;
pub mod subplan;
pub mod system_index;
mod tid;
mod unscanned;
mod upper;
pub mod wanted;
pub mod window;

pub use context::{PlanContext, PlanOptions};
pub use plan::{ColumnDesc, Plan, PlanKind, PlanNode};
pub use prune::{prune_at_start, support_call};
pub use carried::{carried_query, CARRIED_PREFIX};
pub use planner::{PG_COLUMN_COMPRESSION, PG_COLUMN_SIZE, PG_COLUMN_TOAST_CHUNK_ID, STORED_FORMS_ATTNUM};

use pgarbor_common::Result;
use pgarbor_sql::ir::BoundStatement;

/// Plan a bound statement (ARCHITECTURE §10): `SELECT`/`VALUES`/`INSERT`/`UPDATE`/`DELETE`/
/// `CREATE TABLE AS`. Utility statements are the executor's: passing one is an internal error
/// (XX000 `statement is not plannable`). See [`planner::plan_statement`].
pub fn plan(stmt: &BoundStatement, ctx: &PlanContext) -> Result<Plan> {
    planner::plan_statement(stmt, ctx)
}

/// Render a plan as EXPLAIN output lines (text format) or the requested format's lines.
/// See [`explain::explain_plan`].
pub fn explain_plan(
    plan: &Plan,
    options: &pgarbor_sql::ir::ExplainOptions,
    session: &explain_fmt::ExplainSession,
) -> Result<Vec<String>> {
    explain::explain_plan(plan, options, session)
}
