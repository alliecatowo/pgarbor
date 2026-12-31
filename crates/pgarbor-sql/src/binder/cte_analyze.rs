//! CTE dependency ordering and per-item analysis (PG `parse_cte.c`: `analyzeCTE`,
//! `checkWellFormedRecursion`, `TopologicalSort`).
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::{oids, TypeId};
use sqlparser::ast::{
    Cte, CteAsMaterialized, SetExpr, SetOperator, SetQuantifier, Statement, With,
};

use super::super::context::Binder;
use super::super::{cte_recursion, cte_search, dispatch, select, setop};
use super::{
    apply_aliases, check_recursive_clauses, column_aliases, err_at, not_impl, output_columns,
    publish, scratch_get, scratch_restore, scratch_set_num, self_ref_count, set_state, sub_query,
    Attempt, CteEntry, KEY_DEF_POS, KEY_MODIFYING, KEY_NEED,
};
use crate::diag;
use crate::ir::{BoundCte, BoundQuery, BoundStatement, CteBody, OutputColumn};

/// The WITH items `0..n` so that each comes after those it reads: the first one that can come next trades places
/// with the one that stands there. `Err` is an item in whose place none can come.
pub(super) fn dependency_order(n: usize, reads: &[(usize, usize)]) -> std::result::Result<Vec<usize>, usize> {
    let mut order: Vec<usize> = (0..n).collect();
    for at in 0..n {
        let rest = &order[at..];
        let next = rest.iter().position(|item| !reads.iter().any(|(reader, read)| reader == item && rest.contains(read)));
        let next = at + next.ok_or(order[at])?;
        order.swap(at, next);
    }
    Ok(order)
}

/// Consume the pending-sibling request if it is for the frame at index `frame`.
fn take_need(b: &mut Binder, frame: usize) -> Option<usize> {
    let raw = b.scratch.get(KEY_NEED)?.clone();
    let (f, e) = raw.split_once(':')?;
    if f.parse::<usize>().ok()? != frame {
        return None;
    }
    let needed = e.parse::<usize>().ok()?;
    b.scratch.remove(KEY_NEED);
    Some(needed)
}

pub(super) fn analyze_all(
    b: &mut Binder,
    with: &With,
    top_level: bool,
    names: &[String],
    frame: usize,
) -> std::result::Result<Vec<BoundCte>, Attempt> {
    let mut out = Vec::with_capacity(with.cte_tables.len());
    for i in 0..with.cte_tables.len() {
        match analyze_one(b, with, top_level, names, i) {
            Ok(bound) => out.push(bound),
            Err(e) => {
                return Err(match take_need(b, frame) {
                    Some(needed) => Attempt::Need { current: i, needed },
                    None => Attempt::Fail(e),
                });
            }
        }
    }
    Ok(out)
}

struct CteItem<'a> {
    cte: &'a Cte,
    i: usize,
    name: &'a str,
    def_pos: Option<u32>,
    materialized: Option<bool>,
}

struct RecursiveUnion<'a> {
    quantifier: &'a SetQuantifier,
    left: &'a SetExpr,
    right: &'a SetExpr,
    clauses: Option<cte_search::Clauses>,
}

fn analyze_one(b: &mut Binder, with: &With, top_level: bool, names: &[String], i: usize) -> Result<BoundCte> {
    let cte = &with.cte_tables[i];
    let name = names[i].clone();
    let def_pos = b.pos_span(cte.alias.name.span);
    let materialized = cte.materialized.as_ref().map(|m| matches!(m, CteAsMaterialized::Materialized));
    let recursive_with = with.recursive;
    let item = CteItem { cte, i, name: &name, def_pos, materialized };
    let mut bound = match cte.query.body.as_ref() {
        SetExpr::Insert(st) | SetExpr::Update(st) | SetExpr::Delete(st) | SetExpr::Merge(st) => {
            // The PG dependency walker visits the target RangeVar too. The DML
            // binder resolves that name directly in the catalog.
            if recursive_with && cte_recursion::reads(b, &cte.query, &name) {
                return Err(recursive_modification(&name, def_pos));
            }
            analyze_dml(b, &item, top_level, recursive_with, st)
        }
        _ => {
            if recursive_with {
                cte_recursion::check(b, &cte.query, &name, def_pos, check_recursive_clauses)?;
            }
            analyze_query(b, &item, recursive_with)
        }
    }?;
    bound.aliases = cte.alias.columns.len();
    Ok(bound)
}

pub(super) fn recursive_modification(name: &str, pos: Option<u32>) -> PgError {
    diag::invalid_recursion(
        format!("recursive query \"{name}\" must not contain data-modifying statements"),
        pos,
    )
}

/// Data-modifying item (PG `analyzeCTE`, `DeleteStmt`/`InsertStmt`/`UpdateStmt` bodies).
fn analyze_dml(
    b: &mut Binder,
    item: &CteItem<'_>,
    top_level: bool,
    recursive_with: bool,
    st: &Statement,
) -> Result<BoundCte> {
    let CteItem { cte, i, name, def_pos, materialized } = *item;
    if !top_level {
        let msg = "WITH clause containing a data-modifying statement must be at the top level".to_string();
        return Err(err_at(SqlState::FEATURE_NOT_SUPPORTED, msg, def_pos));
    }
    let aliases = column_aliases(b, cte);
    let saved = scratch_get(b, KEY_MODIFYING);
    if recursive_with {
        set_state(b, i, true, false, Vec::new())?;
        let frame = b.cte_frames.len() - 1;
        b.scratch.insert(KEY_MODIFYING, format!("{frame}:{i}:{}", def_pos.unwrap_or(0)));
    }
    let bound = dispatch::bind_inner_statement(b, st, false);
    scratch_restore(b, KEY_MODIFYING, saved);
    let bound = bound?;
    let (bound, requires) = super::super::rule_rewrite::rewrite_nested(b, bound)?;
    let mut columns = match &bound {
        BoundStatement::Insert(x) => output_columns(&x.returning),
        BoundStatement::Update(x) => output_columns(&x.returning),
        BoundStatement::Delete(x) => output_columns(&x.returning),
        BoundStatement::Merge(x) => output_columns(&x.returning),
        _ => return Err(PgError::internal("cte: data-modifying WITH item did not bind to INSERT/UPDATE/DELETE")),
    };
    let no_returning = columns.is_empty();
    apply_aliases(&mut columns, &aliases, name, def_pos)?;
    let entry = CteEntry {
        name: name.to_string(),
        columns: columns.clone(),
        collations: Vec::new(),
        index: i as u32,
        recursive: false,
        in_progress: false,
        no_returning,
        ref_count: 0,
        record_fields: Vec::new(),
        body: None,
    };
    publish(b, i, entry)?;
    Ok(BoundCte {
        name: name.to_string(),
        columns,
        body: CteBody::Modify(Box::new(bound)),
        recursive: false,
        materialized,
        ref_count: 0,
        search_cycle: None,
        aliases: 0,
        requires,
    })
}

/// Publish a query item with its bound body.
fn finish_query(b: &mut Binder, i: usize, name: &str, bq: BoundQuery, recursive: bool, materialized: Option<bool>) -> Result<BoundCte> {
    let columns = bq.output.clone();
    let shared = std::sync::Arc::new(bq);
    let entry = CteEntry {
        name: name.to_string(),
        columns: columns.clone(),
        collations: super::super::order::output_collations(b, &shared),
        index: i as u32,
        recursive,
        in_progress: false,
        no_returning: false,
        ref_count: 0,
        record_fields: super::super::record_fields::of_outputs(b, &shared),
        body: Some(shared.clone()),
    };
    publish(b, i, entry)?;
    Ok(BoundCte {
        name: name.to_string(),
        columns,
        body: CteBody::Query(shared),
        recursive,
        materialized,
        ref_count: 0,
        search_cycle: None,
        aliases: 0,
        requires: Vec::new(),
    })
}

/// Query-bodied item (PG `analyzeCTE`, `SelectStmt` bodies).
fn analyze_query(b: &mut Binder, item: &CteItem<'_>, recursive_with: bool) -> Result<BoundCte> {
    let CteItem { cte, i, name, def_pos, materialized } = *item;
    let aliases = column_aliases(b, cte);
    let clauses = cte_search::Clauses::of(cte, b.table_layout.as_ref())?;
    if let (Some(c), true) = (&clauses, recursive_with)
        && !matches!(cte.query.body.as_ref(), SetExpr::SetOperation { op: SetOperator::Union, .. }) {
            return Err(err_at(SqlState::SYNTAX_ERROR, "WITH query is not recursive".to_string(), c.position()));
        }
    if !recursive_with {
        // PG analyzes the body first: a self reference that is not recursive is 42P01 before the clause is refused.
        let mut bq = select::bind_subselect(b, &cte.query, &[])?;
        if let Some(c) = &clauses {
            return Err(err_at(SqlState::SYNTAX_ERROR, "WITH query is not recursive".to_string(), c.position()));
        }
        apply_aliases(&mut bq.output, &aliases, name, def_pos)?;
        return finish_query(b, i, name, bq, false, materialized);
    }
    match cte.query.body.as_ref() {
        SetExpr::SetOperation { op: SetOperator::Union, set_quantifier, left, right } => analyze_recursive_union(
            b,
            item,
            &aliases,
            RecursiveUnion { quantifier: set_quantifier, left, right, clauses },
        ),
        _ => analyze_form(b, item, &aliases),
    }
}

/// RECURSIVE item whose top level is not `UNION`: any self reference is the 42P19 form error.
fn analyze_form(b: &mut Binder, item: &CteItem<'_>, aliases: &[String]) -> Result<BoundCte> {
    let CteItem { cte, i, name, def_pos, materialized } = *item;
    let saved = scratch_get(b, KEY_DEF_POS);
    scratch_set_num(b, KEY_DEF_POS, def_pos.map(|p| p as usize));
    set_state(b, i, true, true, Vec::new())?;
    let mut bq = select::bind_subselect(b, &cte.query, &[])?;
    scratch_restore(b, KEY_DEF_POS, saved);
    apply_aliases(&mut bq.output, aliases, name, def_pos)?;
    finish_query(b, i, name, bq, false, materialized)
}

/// RECURSIVE `non_recursive UNION [ALL] recursive` item (PG `checkWellFormedRecursion` +
/// `analyzeCTE` + `determineRecursiveColTypes`). An item whose recursive term never references it
/// is analyzed as an ordinary UNION.
fn analyze_recursive_union(
    b: &mut Binder,
    item: &CteItem<'_>,
    aliases: &[String],
    union: RecursiveUnion<'_>,
) -> Result<BoundCte> {
    let CteItem { cte, i, name, def_pos, materialized } = *item;
    let RecursiveUnion { quantifier, left, right, clauses } = union;
    let all = match quantifier {
        SetQuantifier::All => true,
        SetQuantifier::None | SetQuantifier::Distinct => false,
        _ => return Err(not_impl("UNION BY NAME", def_pos)),
    };
    // Notices raised by both terms are dropped again if the item turns out not to be recursive.
    let notices_mark = b.notices.len();
    // Non-recursive term: a reference to the item here is the 42P19 error from `find_cte`.
    let lq = sub_query(&cte.query, left);
    set_state(b, i, true, false, Vec::new())?;
    let mut nr = select::bind_subselect(b, &lq, &[])?;
    apply_aliases(&mut nr.output, aliases, name, def_pos)?;

    // SEARCH / CYCLE add columns to both terms; the self reference then carries them.
    let (mut lq, mut right) = (lq, right.clone());
    let mut orig_col_count = None;
    if let Some(c) = &clauses {
        orig_col_count = Some(nr.output.len());
        let columns: Vec<String> = nr.output.iter().map(|o| o.name.clone()).collect();
        let (l, r) = c.rewrite(b, name, &columns, &lq, &right)?;
        (lq, right) = (l, r);
        b.notices.truncate(notices_mark);
        set_state(b, i, true, false, Vec::new())?;
        nr = select::bind_subselect(b, &lq, &[])?;
    }
    let right = &right;

    // Recursive term: the self reference takes the columns of the non-recursive term.
    let rec_notices_mark = b.notices.len();
    let saved = scratch_get(b, KEY_DEF_POS);
    scratch_set_num(b, KEY_DEF_POS, def_pos.map(|p| p as usize));
    let rq = sub_query(&cte.query, right);
    let saved_hidden = orig_col_count.map(|len| cte_search::push_hidden_star(b, b.cte_frames.len() - 1, i as u32, len));
    let rec_res = (|| -> Result<(BoundQuery, u32)> {
        set_state(b, i, true, true, nr.output.clone())?;
        let mut rt = select::bind_subselect(b, &rq, &[])?;
        if drop_unstable_shapes(&mut nr.output, &rt.output) {
            // The self reference was bound with shapes that later rows need not have.
            b.notices.truncate(rec_notices_mark);
            set_state(b, i, true, true, nr.output.clone())?;
            rt = select::bind_subselect(b, &rq, &[])?;
        }
        Ok((rt, self_ref_count(b, i)?))
    })();
    if let Some(prev) = saved_hidden {
        cte_search::restore_hidden_star(b, prev);
    }
    scratch_restore(b, KEY_DEF_POS, saved);
    let (rt, selfrefs) = rec_res?;

    if selfrefs == 0 {
        if let Some(c) = &clauses {
            return Err(err_at(SqlState::SYNTAX_ERROR, "WITH query is not recursive".to_string(), c.position()));
        }
        // Not self-referencing after all: bind the whole body as an ordinary query.
        b.notices.truncate(notices_mark);
        set_state(b, i, true, false, Vec::new())?;
        let mut bq = select::bind_subselect(b, &cte.query, &[])?;
        apply_aliases(&mut bq.output, aliases, name, def_pos)?;
        return finish_query(b, i, name, bq, false, materialized);
    }

    check_recursive_clauses(b, &cte.query)?;
    let bq = setop::bind_recursive_union(b, name, nr, rt, (lq.body.as_ref(), right), all)?;
    let mut bound = finish_query(b, i, name, bq, true, materialized)?;
    bound.search_cycle = clauses.as_ref().map(|c| Box::new(c.bound()));
    Ok(bound)
}

/// A record column of a recursive item keeps the shape of the non-recursive term only if the
/// recursive term produces that very shape. Otherwise rows of several shapes share the column, and
/// the recursive term can copy them into other columns, so every record column loses its shape.
/// Returns whether that happened, which the self reference must then see.
fn drop_unstable_shapes(columns: &mut [OutputColumn], recursive: &[OutputColumn]) -> bool {
    let shaped = |ty: TypeId| matches!(ty.oid, oids::RECORD | oids::RECORD_ARRAY) && ty.typmod >= 0;
    let unstable = columns.iter().zip(recursive).any(|(col, rec)| shaped(col.ty) && rec.ty != col.ty);
    if unstable {
        for col in columns.iter_mut().filter(|col| shaped(col.ty)) {
            col.ty = TypeId::of(col.ty.oid);
        }
    }
    unstable
}
