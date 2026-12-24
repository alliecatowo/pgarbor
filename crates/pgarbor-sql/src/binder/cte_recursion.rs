//! Where the recursive query of a `WITH RECURSIVE` item may name itself (PG `checkWellFormedRecursion`).
//! It is checked on the parsed query, before any of it is analyzed, and in the order it is written.

use std::ops::ControlFlow;

use pgarbor_common::{PgError, Result};
use sqlparser::ast::{
    Ident, JoinConstraint, JoinOperator, ObjectName, Query, Select, SetExpr, SetOperator, SetQuantifier,
    TableFactor, TableWithJoins, Visit, Visitor, With,
};

use super::Binder;
use crate::diag;

#[derive(Clone, Copy, PartialEq)]
enum Context {
    Plain,
    NonRecursiveTerm,
    Subquery,
    OuterJoin,
    Intersect,
    Except,
}

struct Walk<'a, 'b, 'e> {
    b: &'a mut Binder<'e>,
    name: &'b str,
    /// Names of inner WITH items in sight, which hide the item.
    hidden: Vec<String>,
    references: u32,
    /// Raise errors; otherwise only count the references.
    strict: bool,
}

/// The queries directly inside one expression or clause.
#[derive(Default)]
struct Subqueries {
    depth: usize,
    found: Vec<Query>,
}

impl Visitor for Subqueries {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        if self.depth == 0 {
            self.found.push(query.clone());
        }
        self.depth += 1;
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _query: &Query) -> ControlFlow<()> {
        self.depth -= 1;
        ControlFlow::Continue(())
    }
}

impl Walk<'_, '_, '_> {
    fn relation(&mut self, relation: &ObjectName, context: Context) -> Result<()> {
        let [part] = relation.0.as_slice() else { return Ok(()) };
        let Some(ident) = part.as_ident() else { return Ok(()) };
        let folded = self.b.ident(ident);
        if folded != self.name || self.hidden.contains(&folded) {
            return Ok(());
        }
        self.references += 1;
        if !self.strict {
            return Ok(());
        }
        let tail = match context {
            Context::Plain if self.references == 1 => return Ok(()),
            Context::Plain => "must not appear more than once",
            Context::NonRecursiveTerm => "must not appear within its non-recursive term",
            Context::Subquery => "must not appear within a subquery",
            Context::OuterJoin => "must not appear within an outer join",
            Context::Intersect => "must not appear within INTERSECT",
            Context::Except => "must not appear within EXCEPT",
        };
        let pos = self.b.pos_span(ident.span);
        Err(diag::invalid_recursion(format!("recursive reference to query \"{}\" {tail}", self.name), pos))
    }

    /// The sub-selects inside `node`, which is no query itself.
    fn sublinks<T: Visit>(&mut self, node: &T) -> Result<()> {
        let mut subqueries = Subqueries::default();
        let _ = node.visit(&mut subqueries);
        subqueries.found.iter().try_for_each(|q| self.query(q, Context::Subquery))
    }

    fn name_of(&mut self, ident: &Ident) -> String {
        self.b.ident(ident)
    }

    /// The items of a WITH clause, each walked in `context`; their names stay hidden.
    fn with(&mut self, with: &With, context: Context) -> Result<()> {
        if with.recursive {
            for cte in &with.cte_tables {
                let name = self.name_of(&cte.alias.name);
                self.hidden.push(name);
            }
        }
        for cte in &with.cte_tables {
            self.query(&cte.query, context)?;
            if !with.recursive {
                let name = self.name_of(&cte.alias.name);
                self.hidden.push(name);
            }
        }
        Ok(())
    }

    fn query(&mut self, query: &Query, context: Context) -> Result<()> {
        let visible = self.hidden.len();
        if let Some(with) = &query.with {
            self.with(with, context)?;
        }
        self.body(&query.body, context)?;
        if let Some(order_by) = &query.order_by {
            self.sublinks(order_by)?;
        }
        if let Some(limit) = &query.limit_clause {
            self.sublinks(limit)?;
        }
        self.hidden.truncate(visible);
        Ok(())
    }

    fn body(&mut self, body: &SetExpr, context: Context) -> Result<()> {
        match body {
            SetExpr::Select(select) => self.select(select, context),
            SetExpr::Query(query) => self.query(query, context),
            SetExpr::SetOperation { op, set_quantifier, left, right } => {
                let all = matches!(set_quantifier, SetQuantifier::All | SetQuantifier::AllByName);
                let (left_context, right_context) = match op {
                    SetOperator::Except | SetOperator::Minus => {
                        (if all { Context::Except } else { context }, Context::Except)
                    }
                    SetOperator::Intersect if all => (Context::Intersect, Context::Intersect),
                    _ => (context, context),
                };
                self.body(left, left_context)?;
                self.body(right, right_context)
            }
            SetExpr::Table(table) => match (&table.schema_name, &table.table_name) {
                (None, Some(name)) => self.relation(&ObjectName::from(vec![Ident::new(name.clone())]), context),
                _ => Ok(()),
            },
            other => self.sublinks(other),
        }
    }

    fn select(&mut self, select: &Select, context: Context) -> Result<()> {
        self.sublinks(&select.distinct)?;
        self.sublinks(&select.projection)?;
        for item in &select.from {
            self.joined(item, context)?;
        }
        self.sublinks(&select.selection)?;
        self.sublinks(&select.group_by)?;
        self.sublinks(&select.having)?;
        self.sublinks(&select.named_window)
    }

    fn joined(&mut self, item: &TableWithJoins, context: Context) -> Result<()> {
        // Joins nest to the left: a RIGHT or FULL join makes all before it its nullable side.
        let mut contexts = vec![context; item.joins.len() + 1];
        let mut constraints = Vec::with_capacity(item.joins.len());
        for (i, join) in item.joins.iter().enumerate() {
            use JoinOperator as Op;
            let (left, right, constraint) = match &join.join_operator {
                Op::Left(c) | Op::LeftOuter(c) => (false, true, Some(c)),
                Op::Right(c) | Op::RightOuter(c) => (true, false, Some(c)),
                Op::FullOuter(c) => (true, true, Some(c)),
                Op::Join(c) | Op::Inner(c) | Op::CrossJoin(c) => (false, false, Some(c)),
                _ => (false, false, None),
            };
            if left {
                contexts[..=i].fill(Context::OuterJoin);
            }
            if right {
                contexts[i + 1] = Context::OuterJoin;
            }
            constraints.push(constraint);
        }
        self.factor(&item.relation, contexts[0])?;
        for (i, join) in item.joins.iter().enumerate() {
            self.factor(&join.relation, contexts[i + 1])?;
            if let Some(JoinConstraint::On(on)) = constraints[i] {
                self.sublinks(on)?;
            }
        }
        Ok(())
    }

    fn factor(&mut self, factor: &TableFactor, context: Context) -> Result<()> {
        match factor {
            TableFactor::Table { name, args: None, .. } => self.relation(name, context),
            TableFactor::Derived { subquery, .. } => self.query(subquery, context),
            TableFactor::NestedJoin { table_with_joins, .. } => self.joined(table_with_joins, context),
            other => self.sublinks(other),
        }
    }
}

fn walk<'a, 'b, 'e>(b: &'a mut Binder<'e>, name: &'b str, strict: bool) -> Walk<'a, 'b, 'e> {
    Walk { b, name, hidden: Vec::new(), references: 0, strict }
}

/// Whether a data-modifying item names itself anywhere.
pub(super) fn reads(b: &mut Binder, query: &Query, name: &str) -> bool {
    // The relations the statement names itself; those of its sub-queries depend on their WITH clauses.
    let mut direct = DirectRelations::default();
    let _ = query.body.visit(&mut direct);
    let mut walk = walk(b, name, false);
    let _ = walk.query(query, Context::Plain);
    for cte in query.with.iter().flat_map(|w| &w.cte_tables) {
        let hidden = walk.name_of(&cte.alias.name);
        walk.hidden.push(hidden);
    }
    direct.found.iter().for_each(|r| {
        let _ = walk.relation(r, Context::Plain);
    });
    walk.references > 0
}

#[derive(Default)]
struct DirectRelations {
    depth: usize,
    found: Vec<ObjectName>,
}

impl Visitor for DirectRelations {
    type Break = ();
    fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        self.depth += 1;
        ControlFlow::Continue(())
    }
    fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        self.depth -= 1;
        ControlFlow::Continue(())
    }
    fn pre_visit_relation(&mut self, relation: &ObjectName) -> ControlFlow<()> {
        if self.depth == 0 {
            self.found.push(relation.clone());
        }
        ControlFlow::Continue(())
    }
}

/// Check the query of the item `name` of a WITH RECURSIVE clause, defined at `def_pos`. `clauses`
/// raises the errors of ORDER BY and the like. A query that does not read itself passes.
pub(super) fn check(
    b: &mut Binder,
    query: &Query,
    name: &str,
    def_pos: Option<u32>,
    clauses: impl FnOnce(&Binder, &Query) -> Result<()>,
) -> Result<()> {
    let mut count = walk(b, name, false);
    count.query(query, Context::Plain)?;
    if count.references == 0 {
        return Ok(());
    }
    let mut body = query.body.as_ref();
    while let SetExpr::Query(q) = body {
        if q.with.is_some() || q.order_by.is_some() || q.limit_clause.is_some() {
            break;
        }
        body = q.body.as_ref();
    }
    let SetExpr::SetOperation { op: SetOperator::Union, left, right, .. } = body else {
        return Err::<(), PgError>(diag::invalid_recursion(
            format!("recursive query \"{name}\" does not have the form non-recursive-term UNION [ALL] recursive-term"),
            def_pos,
        ));
    };
    let mut walk = walk(b, name, true);
    if let Some(with) = &query.with {
        walk.with(with, Context::Subquery)?;
    }
    clauses(walk.b, query)?;
    walk.body(left, Context::NonRecursiveTerm)?;
    walk.body(right, Context::Plain)
}
