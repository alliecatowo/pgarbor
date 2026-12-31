//! Rewriting stored expressions, views, policies, rules, and routine bodies after catalog DDL.
use super::super::spec::{ExprRewriter, NameChange};
use crate::model::*;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, Result};

impl<'a> CatalogTxn<'a> {
    /// Views, policies, rules and SQL-standard routine bodies hold whole queries. After a relation or column
    /// was renamed or moved, print again those that `affected` picks (given the relation or routine they
    /// belong to and what they depend on). Their text still binds in `old`, the catalog before the change.
    pub(in crate::ddl) fn rewrite_dependent_queries(
        &mut self,
        old: &crate::env::CatalogEnv,
        affected: &dyn Fn(Oid, &[ObjectAddress]) -> bool,
        rewriter: &dyn ExprRewriter,
    ) -> Result<()> {
        let new = self.env()?;
        let mut updated: Vec<CatalogObject> = Vec::new();
        for r in self.data.relations.values().filter(|r| r.view.is_some() || !r.policies.is_empty() || !r.rules.is_empty()) {
            let mut n = r.clone();
            let policies = n.policies.iter_mut().flat_map(|p| [&mut p.using, &mut p.with_check]).flatten();
            for e in n.view.iter_mut().map(|v| &mut v.query).chain(policies) {
                if affected(r.oid, &e.depends_on) {
                    *e = rewriter.rewrite_query(r.oid, e, old, &new)?;
                }
            }
            for rule in n.rules.iter_mut().filter(|rule| affected(r.oid, &rule.depends_on)) {
                *rule = rewriter.rewrite_rule(r.oid, rule, old, &new)?;
            }
            if n != *r {
                updated.push(CatalogObject::Relation(n));
            }
        }
        for f in self.data.functions.values() {
            let Some(body) = f.sql_body.as_ref().filter(|body| affected(f.oid, &body.depends_on)) else { continue };
            let sql_body = Some(rewriter.rewrite_routine_body(f, body, old, &new)?);
            if sql_body != f.sql_body {
                updated.push(CatalogObject::Function(Function { sql_body, ..f.clone() }));
            }
        }
        for o in updated {
            self.put(o)?;
        }
        Ok(())
    }

    /// After `table` or its children gained or lost a column: print the queries over them again, so that
    /// a column alias list in their text covers the columns there are now (PG prints it on every read).
    pub fn reprint_queries_over(
        &mut self,
        old: &crate::env::CatalogEnv,
        table: Oid,
        rewriter: &dyn ExprRewriter,
    ) -> Result<()> {
        let tables = self.snapshot()?.inheritance_tree(table);
        let over = |_, on: &[ObjectAddress]| on.iter().any(|d| d.class == ObjClass::Relation && tables.contains(&d.oid));
        self.rewrite_dependent_queries(old, &over, rewriter)
    }

    /// Re-deparse every stored expression that depends on one of `targets` (any sub-id) through
    /// `rewriter`, against the catalog AFTER the change was applied. Policies, rules and routine bodies are
    /// printed again by [`CatalogTxn::rewrite_dependent_queries`] or [`CatalogTxn::rewrite_statement_texts`]
    /// instead, and so are views after a relation was renamed or moved.
    pub(crate) fn rewrite_dependents(
        &mut self,
        targets: &[ObjectAddress],
        change: &NameChange,
        rewriter: &dyn ExprRewriter,
    ) -> Result<()> {
        let env = self.env()?;
        let views = !matches!(change, NameChange::Relation { .. } | NameChange::RelationSchema { .. });
        let hits = |e: &StoredExpr| {
            e.depends_on.iter().any(|d| targets.iter().any(|t| d.class == t.class && d.oid == t.oid))
        };
        let rw = |e: &StoredExpr| -> Result<Option<StoredExpr>> {
            if hits(e) {
                rewriter.rewrite(e, change, &env).map(Some)
            } else {
                Ok(None)
            }
        };
        let mut updated: Vec<CatalogObject> = Vec::new();

        for r in self.data.relations.values() {
            let mut nr: Option<Relation> = None;
            for (i, c) in r.columns.iter().enumerate() {
                if let Some(d) = &c.default
                    && let Some(ne) = rw(&d.expr)? {
                        let target = nr.get_or_insert_with(|| r.clone());
                        if let Some(cd) = target.columns[i].default.as_mut() {
                            cd.expr = ne;
                        }
                    }
            }
            if let Some(v) = r.view.as_ref().filter(|_| views)
                && let Some(ne) = rw(&v.query)? {
                    let target = nr.get_or_insert_with(|| r.clone());
                    if let Some(vv) = target.view.as_mut() {
                        vv.query = ne;
                    }
                }
            if let Some(pk) = &r.partition_key {
                for (i, e) in pk.exprs.iter().enumerate() {
                    if let Some(ne) = rw(e)? {
                        let target = nr.get_or_insert_with(|| r.clone());
                        if let Some(p) = target.partition_key.as_mut() {
                            p.exprs[i] = ne;
                        }
                    }
                }
            }
            if let Some(n) = nr {
                updated.push(CatalogObject::Relation(n));
            }
        }

        for c in self.data.constraints.values() {
            if let Some(ch) = &c.check
                && let Some(ne) = rw(ch)? {
                    let mut n = c.clone();
                    n.check = Some(ne);
                    updated.push(CatalogObject::Constraint(n));
                }
        }

        for ix in self.data.indexes.values() {
            let mut ni: Option<Index> = None;
            for (i, k) in ix.keys.iter().enumerate() {
                if let Some(e) = &k.expr
                    && let Some(ne) = rw(e)? {
                        let target = ni.get_or_insert_with(|| ix.clone());
                        target.keys[i].expr = Some(ne);
                    }
            }
            if let Some(p) = &ix.predicate
                && let Some(ne) = rw(p)? {
                    let target = ni.get_or_insert_with(|| ix.clone());
                    target.predicate = Some(ne);
                }
            if let Some(n) = ni {
                updated.push(CatalogObject::Index(n));
            }
        }

        for t in self.data.types.values() {
            if let TypeDef::Domain { default: Some(d), .. } = &t.def
                && let Some(ne) = rw(d)? {
                    let mut n = t.clone();
                    if let TypeDef::Domain { default, .. } = &mut n.def {
                        *default = Some(ne);
                    }
                    updated.push(CatalogObject::Type(n));
                }
        }

        for f in self.data.functions.values() {
            let mut nf: Option<Function> = None;
            for (i, a) in f.args.iter().enumerate() {
                if let Some(d) = &a.default
                    && let Some(ne) = rw(d)? {
                        let target = nf.get_or_insert_with(|| f.clone());
                        target.args[i].default = Some(ne);
                    }
            }
            if let Some(n) = nf {
                updated.push(CatalogObject::Function(n));
            }
        }

        for o in updated {
            self.put(o)?;
        }
        self.rewrite_trigger_conditions(&hits, change, rewriter, &env)
    }
}
