//! Shared binder state and helper types. Fully implemented, frozen (v1).
use std::collections::{HashMap, VecDeque};

use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{stack, Oid, PgError, Result};
use pgarbor_types::context::{IoConfig, IoCtx};
use pgarbor_types::names as type_names;
use pgarbor_types::{TypeEnv, TypeId};
use sqlparser::ast::{Ident, ObjectName, Spanned};
use sqlparser::tokenizer::Span;

use crate::diag::ExprClause;
use crate::ir::BoundStatement;
use crate::names::{ident_name, QualName};
use crate::source::SourceMap;

use super::cte::CteFrame;
use super::params::ParamTable;
use super::scope::QueryScope;

/// Session facts the binder needs that are not in the catalog snapshot.
// CONTRACT
#[derive(Clone, Debug)]
pub struct BindSession {
    /// Name of the connected database (`current_database()`); a 3-part name must match it
    /// (otherwise 0A000 `cross-database references are not implemented: db.s.t`).
    pub database: String,
}

/// Everything `bind` needs besides the statement.
// CONTRACT
pub struct BindContext<'a> {
    /// Catalog snapshot + resolved `search_path` + current/session user (current at statement start).
    pub env: &'a CatalogEnv,
    pub session: BindSession,
    /// Session `DateStyle` etc.: literal conversion (`'01/02/2020'::date`) depends on it.
    pub io_config: IoConfig,
    /// Transaction start time (TimestampTz microseconds since 2000-01-01 UTC) for the special
    /// literals `'now'`, `'today'`, `'tomorrow'`, `'yesterday'` converted at bind time.
    pub statement_timestamp: i64,
    /// Parameter types declared by the client in Parse (`Parse` message `paramTypes`). Entry `i`
    /// is the type of `$i+1`; OID 0 (or `unknown`) = infer. May be shorter than the number of
    /// parameters the statement uses. `PREPARE name (t1, t2)` fills this too.
    pub declared_params: Vec<TypeId>,
    /// Session `transform_null_equals`: `expr = NULL` (a bare NULL literal on either side of `=`)
    /// binds as `expr IS NULL`. Sites without a session pass `false`.
    pub transform_null_equals: bool,
}

/// Result of binding one statement.
// CONTRACT
#[derive(Clone, Debug)]
pub struct BindOutput {
    pub statement: BoundStatement,
    /// Final type of `$1..$n` (n = highest parameter number referenced or declared). Describe uses
    /// them for ParameterDescription. Unresolved parameters are an error (42P18), never `unknown`.
    pub param_types: Vec<TypeId>,
    /// NOTICE-severity diagnostics raised during binding (identifier truncation, ...), in order.
    pub notices: Vec<PgError>,
    /// Every view the statement reads, nested ones included. Views are expanded here and have no
    /// scan of their own, so the session takes their ACCESS SHARE locks from this list.
    pub views: Vec<Oid>,
    /// The statement reads or writes a table with row-level security, so it was bound for this role and this
    /// `row_security` setting (PG `Query::hasRowSecurity`).
    pub depends_on_role: bool,
}

/// An already-bound argument together with the source position of the AST node it came from, so
/// that unknown-literal conversion and coercion failures point at the right token
/// (`select 1 + 'x'` -> `invalid input syntax for type integer: "x"` at the literal, position 12).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct BoundArg {
    pub expr: BoundExpr,
    pub pos: Option<u32>,
}

use crate::ir::BoundExpr;

impl BoundArg {
    pub fn new(expr: BoundExpr, pos: Option<u32>) -> BoundArg {
        BoundArg { expr, pos }
    }
    /// The argument's type.
    pub fn ty(&self) -> TypeId {
        self.expr.ty
    }
    /// `unknown`-typed literal / NULL / parameter that still awaits its type.
    pub fn is_unknown(&self) -> bool {
        self.expr.ty.oid == pgarbor_types::oids::UNKNOWN
    }
}

/// Which expression positions allow which constructs (PG `ParseExprKind` + the pstate flags).
/// Constructors below name the usual contexts.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExprCtx {
    /// Used in `aggregate functions are not allowed in X` style errors.
    pub clause: ExprClause,
    pub aggs_ok: bool,
    pub windows_ok: bool,
    /// Set-returning functions in the target list (only SELECT list / ORDER BY? no: SELECT list).
    pub srf_ok: bool,
    pub sublinks_ok: bool,
    /// Column references allowed (false for `DEFAULT` expressions, `LIMIT`, `VALUES` in INSERT-less
    /// contexts: 42703 `cannot use column reference in DEFAULT expression` etc.).
    pub columns_ok: bool,
}

impl ExprCtx {
    const fn base(clause: ExprClause) -> ExprCtx {
        ExprCtx { clause, aggs_ok: false, windows_ok: false, srf_ok: false, sublinks_ok: true, columns_ok: true }
    }
    /// SELECT list (aggregates, windows, SRFs allowed).
    pub const fn select_list() -> ExprCtx {
        ExprCtx { aggs_ok: true, windows_ok: true, srf_ok: true, ..ExprCtx::base(ExprClause::Other("SELECT list")) }
    }
    /// `WHERE`.
    pub const fn where_() -> ExprCtx {
        ExprCtx::base(ExprClause::Where)
    }
    /// `HAVING` (aggregates allowed, windows not).
    pub const fn having() -> ExprCtx {
        ExprCtx { aggs_ok: true, ..ExprCtx::base(ExprClause::Having) }
    }
    /// `GROUP BY` (a set-returning grouping expression is expanded below the grouping).
    pub const fn group_by() -> ExprCtx {
        ExprCtx { srf_ok: true, ..ExprCtx::base(ExprClause::GroupBy) }
    }
    /// `ORDER BY` / `DISTINCT ON` of a query (aggregates and windows allowed like the target list).
    pub const fn order_by() -> ExprCtx {
        ExprCtx { aggs_ok: true, windows_ok: true, srf_ok: true, ..ExprCtx::base(ExprClause::Other("ORDER BY")) }
    }
    /// `JOIN ... ON`.
    pub const fn join_on() -> ExprCtx {
        ExprCtx::base(ExprClause::JoinOn)
    }
    /// `RETURNING` (aggregates/windows not allowed in RETURNING; SRFs not allowed either).
    pub const fn returning() -> ExprCtx {
        ExprCtx::base(ExprClause::Other("RETURNING"))
    }
    /// `LIMIT` / `OFFSET` / `FETCH`: no columns, no sublinks of the same level.
    pub const fn limit() -> ExprCtx {
        ExprCtx { columns_ok: false, ..ExprCtx::base(ExprClause::Limit) }
    }
    /// VALUES list cells.
    pub const fn values() -> ExprCtx {
        ExprCtx { srf_ok: false, ..ExprCtx::base(ExprClause::Values) }
    }
    /// The only row of a single-row INSERT ... VALUES: PG `EXPR_KIND_VALUES_SINGLE` plans it as a
    /// target list, so set-returning functions are allowed (the multi-row form stays `values()`).
    pub const fn values_single() -> ExprCtx {
        ExprCtx { srf_ok: true, ..ExprCtx::base(ExprClause::Values) }
    }
    /// Column `DEFAULT` expression (no columns, no sublinks, no aggregates).
    pub const fn column_default() -> ExprCtx {
        ExprCtx { columns_ok: false, sublinks_ok: false, ..ExprCtx::base(ExprClause::ColumnDefault) }
    }
    /// `CHECK` constraint / domain check (columns of the table allowed, no sublinks).
    pub const fn check() -> ExprCtx {
        ExprCtx { sublinks_ok: false, ..ExprCtx::base(ExprClause::CheckConstraint) }
    }
    /// Index expression / predicate.
    pub const fn index_expr() -> ExprCtx {
        ExprCtx { sublinks_ok: false, ..ExprCtx::base(ExprClause::IndexExpression) }
    }
    /// Expression of CREATE STATISTICS.
    pub const fn statistics_expr() -> ExprCtx {
        ExprCtx { sublinks_ok: false, ..ExprCtx::base(ExprClause::StatisticsExpression) }
    }
    /// `GENERATED ALWAYS AS (expr) STORED`.
    pub const fn generated() -> ExprCtx {
        ExprCtx { sublinks_ok: false, ..ExprCtx::base(ExprClause::GeneratedColumn) }
    }
    /// Arguments of `EXECUTE name(args)` / `CALL` (no columns).
    pub const fn execute_args() -> ExprCtx {
        ExprCtx { columns_ok: false, ..ExprCtx::base(ExprClause::ExecuteParameter) }
    }
    /// A function in the FROM clause: arguments may reference earlier LATERAL items only.
    pub const fn function_in_from() -> ExprCtx {
        ExprCtx::base(ExprClause::FunctionInFrom)
    }
    /// `UPDATE .. SET col = expr`.
    pub const fn update_set() -> ExprCtx {
        ExprCtx::base(ExprClause::ReturningInUpdate)
    }
    /// Window `PARTITION BY` / `ORDER BY` / frame offsets.
    pub const fn window_def(clause: ExprClause) -> ExprCtx {
        // Keys of a window are target entries, so they may be sets; frame offsets may not.
        let srf_ok = matches!(clause, ExprClause::PartitionBy | ExprClause::WindowOrderBy);
        ExprCtx { aggs_ok: true, srf_ok, ..ExprCtx::base(clause) }
    }
    /// The context of an aggregate's argument: no nested aggregates. A window call still binds here,
    /// so that the aggregate can reject it with its own grouping error.
    pub const fn inside_aggregate(self) -> ExprCtx {
        ExprCtx { aggs_ok: false, ..self }
    }
}

/// Per-statement mutable binder state, threaded as `&mut Binder` through every bind function.
pub struct Binder<'a> {
    pub ctx: &'a BindContext<'a>,
    pub env: &'a CatalogEnv,
    pub src: &'a SourceMap,
    /// Source of the stored view definition being bound, when it differs from `src`.
    pub stored_src: Option<std::sync::Arc<SourceMap>>,
    /// NOTICEs collected for [`BindOutput::notices`].
    pub notices: Vec<PgError>,
    /// `$n` types (declared + inferred).
    pub params: ParamTable,
    /// Set while binding a rule or view: relation privileges and row security are those of this role.
    pub check_as: Option<pgarbor_common::Oid>,
    /// Query scopes being bound, outermost first; `scopes.last()` is the innermost (`levels_up == 0`).
    pub scopes: Vec<QueryScope>,
    /// (Scope index, namespace index) pairs hidden solely by a non-LATERAL derived table.
    pub(super) lateral_hint_items: Vec<(usize, usize)>,
    /// `(scope level, namespace index)` of the left side of a RIGHT or FULL join while its LATERAL
    /// right side is bound.
    pub(super) lateral_join_blocked: Vec<(usize, usize)>,
    /// WITH-clause name frames, outermost first (lookup goes innermost -> outermost).
    pub cte_frames: Vec<CteFrame>,
    /// Stack PG would have used at this point of the `bind_expr` / `bind_query` recursion, in bytes
    /// (guard: 54001 above `stack::PG_STACK_BYTES`). A view's query starts from 0, as in PG, where
    /// the rewriter puts an analyzed query in place of the view.
    pub depth: u32,
    /// > 0 while binding the arguments of an aggregate (nested aggregate detection).
    pub agg_depth: u32,
    /// Position of the last set-returning call bound so far (PG `p_last_srf`).
    pub last_srf_pos: Option<u32>,
    /// `(CteFrame::scope, name)` of every WITH item referenced so far, in binding order.
    pub cte_uses: Vec<(usize, String)>,
    /// Length of `cte_uses` before the arguments of the aggregate call being bound.
    pub agg_cte_mark: usize,
    /// `(owning scope index, position)` of every aggregate bound for an enclosing query level.
    pub outer_agg_pos: Vec<(usize, Option<u32>)>,
    /// Free-form per-statement cache: stored-expression rebinding results, view expansion guard
    /// (`views being expanded`, detects 42P17 infinite recursion).
    pub expanding_views: Vec<Oid>,
    /// The tables whose policies are being bound, outermost first.
    pub expanding_policies: Vec<Oid>,
    /// Position of the first window call seen inside aggregate arguments.
    pub agg_window_pos: Option<u32>,
    /// Binding a definition that is stored as text (a SQL-standard routine body): views stay range entries
    /// of their own and the rewriting that happens at execution (view DML, row security, arbiter index
    /// lookup) is left out, so the definition prints as it was written.
    pub storing_definition: bool,
    /// Set while reading a definition that may have been stored before nested queries qualified their
    /// references to the outermost level. A bare name in a nested query, or in ORDER BY where an output column
    /// has the same name, is then a column of the outermost level; `Some(true)` once one was found.
    pub bare_outer: Option<bool>,
    /// Binding a view query that is only stored: VIRTUAL generated columns stay column references, so
    /// the text names them. Reading the view binds the text again and expands them.
    pub keep_virtual_columns: bool,
    /// See [`BindOutput::views`].
    pub views: Vec<Oid>,
    /// See [`BindOutput::depends_on_role`].
    pub(super) depends_on_role: std::cell::Cell<bool>,
    /// Relations named in FROM without `ONLY`: their inheritance children are read too.
    pub inherited: Vec<Oid>,
    /// The views a DML statement was retargeted through, outermost first, when rules on them or on the
    /// view it stopped at still have to fire (`rule_rewrite::bind_levels`).
    pub ruled_views: Vec<Oid>,
    /// A view that DML statements take as written, without automatic updating: the further bindings
    /// that give the rules of each view their OLD and NEW rows.
    pub plain_view: Option<Oid>,
    /// While the target of a MERGE is opened: the kinds of change its WHEN clauses make.
    pub merge_kinds: Option<Vec<super::target_table::DmlKind>>,
    /// Dependencies observed while binding DDL expressions (`ObjectAddress` list is built by
    /// `stored`); keyed by object kind + oid, insertion ordered.
    pub deps: Vec<pgarbor_catalog::ObjectAddress>,
    /// Scratch map for modules that need to remember a per-statement fact by name.
    pub scratch: HashMap<&'static str, String>,
    /// The first `$n` bound in this statement: number and position.
    pub first_param_ref: Option<(u32, Option<u32>)>,
    /// Identity option lists of the statement (`identity_opts`), consumed front to back by each
    /// identity column the binder processes.
    pub identity_groups: VecDeque<crate::identity_opts::IdentityGroup>,
    /// `ON DELETE SET NULL|SET DEFAULT` groups of the statement (`fk_set_opts`), consumed by each foreign key
    /// the binder processes with that action.
    pub fk_set_groups: Vec<crate::fk_set_opts::FkSetGroup>,
    /// Trailing `WITH [NO] DATA` / `WITH [CASCADED|LOCAL] CHECK OPTION` of a CREATE [MATERIALIZED] VIEW
    /// (`view_trailer_opts`), read by `ddl_view::bind_create_view`.
    pub view_trailer: Option<crate::view_trailer_opts::ViewTrailer>,
    /// Operator class options of the index keys of a CREATE INDEX (`parser::IndexOpclassOpts`), read by
    /// `ddl_index` when it binds the keys.
    pub index_opclass_opts: Vec<crate::parser::IndexOpclassOpts>,
    /// `OVERRIDING {SYSTEM|USER} VALUE` of the top-level INSERT (`parser::extract_insert_overriding`), taken by
    /// `insert::bind_insert_in_scope`.
    pub overriding: Option<crate::ir::stmt::Overriding>,
    /// The clause of the `INSERT`s that are CTE bodies (`parser::extract_cte_overriding`).
    pub cte_overriding: crate::parser::CteOverriding,
    /// `OVERRIDING` and `DEFAULT VALUES` of each MERGE `INSERT` action (`parser::merge_insert_overriding`), and how
    /// many of them the MERGE being bound has taken so far.
    pub merge_overriding: crate::parser::MergeInsertForms,
    pub merge_insert_seq: usize,
    /// Clauses and positions of a CREATE TABLE / ALTER TABLE that the AST does not carry (`table_layout`).
    pub table_layout: Option<crate::table_layout::TableLayout>,
    /// Schema elements of a `CREATE SCHEMA` (`schema_elements`), taken by `ddl_objects::bind_create_schema`.
    pub schema_elements: Vec<crate::parser::RawStatement>,
    /// What EXPLAIN explains is the query of a `DECLARE CURSOR`; taken by `utility::bind_explain`.
    pub explained_cursor: Option<crate::ir::stmt::CursorPlan>,
}

/// Stack PG uses for one level of a query, measured as `max_stack_depth` / the depth it accepts
/// (18.6 on 64-bit; expressions: `expr::frame_bytes`).
pub const QUERY_FRAME: u32 = 560;
/// Likewise for one operand of a set operation.
pub const SET_OPERATION_FRAME: u32 = 272;

impl<'a> Binder<'a> {
    /// New state for one statement.
    pub fn new(ctx: &'a BindContext<'a>, src: &'a SourceMap) -> Binder<'a> {
        Binder {
            check_as: None,
            ctx,
            env: ctx.env,
            src,
            notices: Vec::new(),
            params: ParamTable::new(&ctx.declared_params),
            scopes: Vec::new(),
            lateral_hint_items: Vec::new(),
            lateral_join_blocked: Vec::new(),
            cte_frames: Vec::new(),
            depth: 0,
            agg_depth: 0,
            last_srf_pos: None,
            cte_uses: Vec::new(),
            agg_cte_mark: 0,
            outer_agg_pos: Vec::new(),
            expanding_views: Vec::new(),
            expanding_policies: Vec::new(),
            agg_window_pos: None,
            stored_src: None,
            storing_definition: false,
            bare_outer: None,
            keep_virtual_columns: false,
            views: Vec::new(),
            depends_on_role: std::cell::Cell::new(false),
            inherited: Vec::new(),
            ruled_views: Vec::new(),
            plain_view: None,
            merge_kinds: None,
            deps: Vec::new(),
            scratch: HashMap::new(),
            first_param_ref: None,
            identity_groups: VecDeque::new(),
            fk_set_groups: Vec::new(),
            view_trailer: None,
            index_opclass_opts: Vec::new(),
            overriding: None,
            cte_overriding: Vec::new(),
            merge_overriding: Vec::new(),
            merge_insert_seq: 0,
            table_layout: None,
            schema_elements: Vec::new(),
            explained_cursor: None,
        }
    }

    /// Position (1-based char offset) of the start of an AST node (`None` for empty spans).
    pub fn pos<S: Spanned>(&self, node: &S) -> Option<u32> {
        self.src.pos_of_span(node.span())
    }
    /// Position of a raw span.
    pub fn pos_span(&self, span: Span) -> Option<u32> {
        self.src.pos_of_span(span)
    }
    /// Look up the typed syntax rewrite marker attached to the placeholder token at `span`.
    pub(crate) fn syntax_marker(&self, span: Span) -> Option<&crate::table_layout::SyntaxMarker> {
        self.table_layout.as_ref()?.syntax_marker(span)
    }
    /// Run `f` with `markers` installed as the active syntax-marker table, restoring the previous
    /// `table_layout` unconditionally before returning.
    pub fn with_extra_markers<T>(
        &mut self,
        markers: Vec<crate::table_layout::SyntaxMarkerEntry>,
        f: impl FnOnce(&mut Binder<'a>) -> Result<T>,
    ) -> Result<T> {
        let layout = (!markers.is_empty()).then(|| crate::table_layout::TableLayout {
            syntax_markers: markers,
            ..Default::default()
        });
        let outer = std::mem::replace(&mut self.table_layout, layout);
        let out = f(self);
        self.table_layout = outer;
        out
    }
    /// Record a NOTICE.
    pub fn notice(&mut self, n: PgError) {
        self.notices.push(n);
    }
    /// Folded + truncated identifier (pushes the truncation NOTICE).
    pub fn ident(&mut self, id: &Ident) -> String {
        ident_name(id, self.env.database_text().encoding, &mut self.notices)
    }
    /// Qualified name conversion (`names::qual_name_with_layout`), notices collected.
    pub fn qual(&mut self, name: &ObjectName) -> Result<QualName> {
        crate::names::qual_name_with_layout(
            name,
            self.src,
            self.env.database_text().encoding,
            self.table_layout.as_ref(),
            &mut self.notices,
        )
    }
    /// Type input/output context with the statement timestamp.
    pub fn io_ctx(&self) -> IoCtx<'a> {
        IoCtx::new(self.env as &dyn TypeEnv, &self.ctx.io_config).with_now(self.ctx.statement_timestamp)
    }
    /// `format_type_be`-style name of a type for error messages.
    pub fn type_name(&self, ty: TypeId) -> String {
        type_names::display_name(self.env, ty.oid)
    }
    /// `format_type` with typmod (`character varying(10)`).
    pub fn type_name_typmod(&self, ty: TypeId) -> String {
        type_names::format_type(self.env, ty.oid, ty.typmod).unwrap_or_else(|_| self.type_name(ty))
    }
    /// The innermost query scope. Binder bug (XX000) when no scope is open.
    pub fn scope(&self) -> Result<&QueryScope> {
        self.scopes.last().ok_or_else(|| PgError::internal("binder: no open query scope"))
    }
    /// Mutable innermost scope.
    pub fn scope_mut(&mut self) -> Result<&mut QueryScope> {
        self.scopes.last_mut().ok_or_else(|| PgError::internal("binder: no open query scope"))
    }
    /// Enter a nested bind call for which PG would use a stack frame of `bytes`; 54001 when too deep.
    pub fn enter(&mut self, bytes: u32) -> Result<()> {
        self.depth = self.depth.saturating_add(bytes);
        if self.depth > stack::PG_STACK_BYTES {
            return Err(stack::depth_error());
        }
        stack::check()
    }
    /// Leave a nested bind call entered with the same `bytes`.
    pub fn leave(&mut self, bytes: u32) {
        self.depth = self.depth.saturating_sub(bytes);
    }
    /// Run `f` with relation privileges and row security of role `role` (PG `checkAsUser`), `None` for the
    /// current user.
    pub fn with_check_as<T>(&mut self, role: Option<Oid>, f: impl FnOnce(&mut Binder<'a>) -> Result<T>) -> Result<T> {
        let outer = std::mem::replace(&mut self.check_as, role);
        let result = f(self);
        self.check_as = outer;
        result
    }
    /// Bind text the catalog stores (a view, a policy, a default, ...) with `f`. PG substitutes the tree
    /// it analyzed when the object was created, so such text sees no name of the statement that uses
    /// it: no WITH query, no alias or column of an enclosing query, no variable of the calling routine.
    pub fn in_stored_text<T>(&mut self, f: impl FnOnce(&mut Binder<'a>) -> Result<T>) -> Result<T> {
        let _variables = super::plhook::suspend();
        let scopes = std::mem::take(&mut self.scopes);
        let lateral_hint_items = std::mem::take(&mut self.lateral_hint_items);
        let lateral_join_blocked = std::mem::take(&mut self.lateral_join_blocked);
        let cte_frames = std::mem::take(&mut self.cte_frames);
        let agg_depth = std::mem::take(&mut self.agg_depth);
        // These name scopes and positions of the statement.
        let outer_agg_pos = std::mem::take(&mut self.outer_agg_pos);
        let agg_window_pos = self.agg_window_pos.take();
        let result = f(self);
        self.scopes = scopes;
        self.lateral_hint_items = lateral_hint_items;
        self.lateral_join_blocked = lateral_join_blocked;
        self.cte_frames = cte_frames;
        self.agg_depth = agg_depth;
        self.outer_agg_pos = outer_agg_pos;
        self.agg_window_pos = agg_window_pos;
        result
    }
}
