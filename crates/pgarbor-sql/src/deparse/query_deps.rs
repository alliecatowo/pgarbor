//! Query dependency collection, cast/XML metadata extraction, and catalog reference helpers extracted from `query.rs`.
use super::*;

/// Accumulates dependency addresses in first-occurrence order without duplicates.
pub(super) struct DepCollector<'a> {
    pub(super) env: &'a pgarbor_catalog::CatalogEnv,
    /// Views expanded while the query was bound. A reference to one depends on the view, not on
    /// what its definition reads.
    pub(super) views: Vec<Oid>,
    pub(super) out: Vec<ObjAddr>,
    pub(super) seen: HashSet<ObjAddr>,
    /// The types that the expressions met name themselves (`binder::type_usage`).
    pub(super) named: Vec<Oid>,
    /// Plans of the casts met, for [`query_casts`].
    pub(super) casts: Vec<CastPlan>,
    /// Name lists of the XML constructs met, for [`query_xml_names`].
    pub(super) xml: Vec<Vec<String>>,
    /// The relation of the expression a sub-select sits in ([`sublink_dependencies`]).
    pub(super) outer_table: Option<Oid>,
    /// The references are recorded for a stored object, which cannot name a transition table.
    pub(super) stored: bool,
}

impl DepCollector<'_> {
    pub(super) fn add(&mut self, addr: ObjAddr) {
        if self.seen.insert(addr) {
            self.out.push(addr);
        }
    }

    pub(super) fn add_type(&mut self, oid: Oid) {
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
pub(super) fn expansion_owner(query: &BoundQuery) -> Option<Oid> {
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
pub(super) fn collect_query<'q>(
    q: &'q BoundQuery,
    stack: &mut Vec<&'q [RangeEntry]>,
    d: &mut DepCollector,
) -> Result<()> {
    let pushed = match &q.body {
        QueryBody::Select(s) => {
            stack.push(s.range_table.as_slice());
            true
        }
        // A VALUES query is a level of its own (PG's `*VALUES*` query), with no range table to read.
        QueryBody::Values(_) => {
            stack.push(&[]);
            true
        }
        QueryBody::SetOp(_) => false,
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

pub(super) fn collect_cte<'q>(cte: &'q BoundCte, stack: &mut Vec<&'q [RangeEntry]>, d: &mut DepCollector) -> Result<()> {
    match &cte.body {
        CteBody::Query(bq) => collect_query(bq, stack, d),
        CteBody::Modify(stmt) => dml::collect_statement(stmt, stack, d),
    }
}

/// Whether a function in FROM returns an anonymous `record`, so that its columns are only known from
/// the column definition list written after it.
pub(super) fn needs_coldefs(env: &pgarbor_catalog::CatalogEnv, e: &BoundExpr) -> bool {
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

pub(super) fn collect_range_entry<'q>(entry: &'q RangeEntry, stack: &mut Vec<&'q [RangeEntry]>, d: &mut DepCollector) -> Result<()> {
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

pub(super) fn collect_from<'q>(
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
pub(super) fn collect_expr<'q>(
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
        if let ExprKind::Xml(x) = &node.kind
            && let XmlOp::Table { columns, .. } = &x.op {
                columns.iter().for_each(|c| d.add_type(c.ty.oid));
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
    if c.attnum == 0 && entry.is_some_and(|e| matches!(e.kind, RangeKind::Function { .. }))
        && ty >= FIRST_NORMAL_OBJECT_ID {
            d.add(ObjAddr::type_in_text(ty));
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
    if level == 0 && idx == 0
        && let Some(table) = d.outer_table {
            d.add(ObjAddr::column(table, c.attnum));
        }
    if let Some(entry) = stack[level].get(idx) {
        if let RangeKind::Function { funcs, .. } = &entry.kind
            && let Some(dep) = function_attribute(d.env, funcs, c.attnum) {
                d.add(dep);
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
pub(super) fn composite_attribute(env: &pgarbor_catalog::CatalogEnv, funcs: &[RangeFunction], mut position: usize) -> Option<(Oid, i16, bool)> {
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
