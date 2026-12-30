//! INSERT / UPDATE / DELETE / MERGE printing (ruleutils.c `get_insert_query_def`, `get_update_query_def`,
//! `get_delete_query_def`, `get_merge_query_def`), SQL-standard routine bodies (`print_function_sqlbody`)
//! and the dependencies of both. A child module of [`super`](super): it shares its printer.
//!
//! ## Routine bodies
//! [`deparse_routine_body`] prints the stored form of `RETURN expr` and `BEGIN ATOMIC ... END`. A reference
//! to parameter `n` is written `$n` where PostgreSQL prints the bare parameter name and `$0n` where it
//! prints `routine.name` (some enclosing query level has a range table). Both read back as parameter `n`,
//! and `pgarbor_catalog::routine_body::display` puts the names in when the definition is shown, so the
//! stored text does not change when the routine is renamed.
use super::*;
#[path = "dml_deps.rs"]
mod dml_deps;
pub(super) use dml_deps::collect_statement;
use dml_deps::{indirect_target, multiassign, target_column, uncoerced_source, IndirectStep};
use pgarbor_catalog::model::StoredCast;
use crate::deparse::join_alias::join_names;
use crate::ir::{
    ArbiterSpec, Assignment, BoundCte, BoundDelete, BoundInsert, BoundMerge, BoundOnConflict, BoundStatement,
    BoundUpdate, ConflictAction, InsertSource, MergeActionKind, MergeMatchKind, Overriding, TargetEntry,
    TargetStep, TargetTable, WrittenTarget,
};

/// The outermost level of a routine body: parameters only.
struct RoutineNamer;

impl ColumnNamer for RoutineNamer {
    fn column(&self, _col: &ColumnRef) -> Option<String> {
        None
    }
    fn input_ref(&self, _index: u32) -> Option<String> {
        None
    }
    fn outer_ref(&self, _outer: &OuterRef) -> Option<String> {
        None
    }
    fn param(&self, n: u32, qualified: bool) -> Option<String> {
        Some(if qualified { format!("$0{n}") } else { format!("${n}") })
    }
}

/// Stored text of a SQL-standard routine body (module docs). `atomic` is false for `RETURN expr`.
/// `stmts` pairs every statement with whether it was written as `RETURN expr`.
pub fn deparse_routine_body(
    env: &pgarbor_catalog::CatalogEnv,
    io: &pgarbor_types::IoConfig,
    atomic: bool,
    stmts: &[(BoundStatement, bool)],
) -> Result<String> {
    let opts = DeparseOptions::default();
    if !atomic {
        let [(stmt, _)] = stmts else {
            return Err(PgError::internal("RETURN body without exactly one statement"));
        };
        let mut p = Printer::new(env, io, opts, false);
        p.is_return = true;
        p.routine_body = true;
        p.statement(stmt, Some(&RoutineNamer), &[])?;
        return Ok(p.buf);
    }
    let mut p = Printer::new(env, io, opts, true);
    p.routine_body = true;
    p.buf.push_str("BEGIN ATOMIC\n");
    for (stmt, is_return) in stmts {
        p.level = 1;
        p.is_return = *is_return;
        p.statement(stmt, Some(&RoutineNamer), &[])?;
        p.buf.push_str(";\n");
    }
    p.buf.push_str("END");
    Ok(p.buf)
}

/// Catalog dependencies (first-occurrence order) and casts used by a query or DML statement of a new routine
pub type StmtRefs = (Vec<pgarbor_catalog::ObjectAddress>, Vec<StoredCast>, Vec<Vec<String>>);

/// body. The user needs USAGE on the types it names.
pub fn statement_references(
    env: &pgarbor_catalog::CatalogEnv,
    stmt: &BoundStatement,
) -> Result<StmtRefs> {
    let mut d = DepCollector { env, views: Vec::new(), out: Vec::new(), seen: HashSet::new(), casts: Vec::new(), named: Vec::new(), xml: Vec::new(), outer_table: None, stored: true };
    collect_statement(stmt, &mut Vec::new(), &mut d)?;
    // The body is about to be stored, so its types are used by the user who writes it.
    d.named.iter().try_for_each(|oid| env.require_type_usage(*oid, env))?;
    let mut casts = Vec::new();
    for plan in &d.casts {
        record_casts(env, plan, &mut casts);
    }
    Ok((d.out, casts, d.xml))
}

fn not_a_query(stmt: &BoundStatement) -> PgError {
    PgError::internal(format!("cannot print a {} statement as part of a definition", stmt.tag()))
}

struct DmlScope<'a> {
    range_table: &'a [RangeEntry],
    from: &'a [FromItem],
    ctes: &'a [BoundCte],
    outer: Option<&'a dyn ColumnNamer>,
    enclosing: &'a [String],
    merge_action_rt: u32,
}

impl<'e> Printer<'e> {
    /// `get_query_def` for any query-like statement, starting at the current indent level.
    pub(super) fn statement(
        &mut self,
        stmt: &BoundStatement,
        outer: Option<&dyn ColumnNamer>,
        enclosing: &[String],
    ) -> Result<()> {
        match stmt {
            BoundStatement::Query(q) => self.query_def(q, outer, enclosing, true, None, false),
            BoundStatement::Insert(i) => self.dml(
                DmlScope { range_table: &i.range_table, from: &[], ctes: &i.ctes, outer, enclosing, merge_action_rt: 0 },
                |p, scope, enc| p.insert_def(i, scope, enc),
            ),
            BoundStatement::Update(u) => self.dml(
                DmlScope { range_table: &u.range_table, from: &u.from, ctes: &u.ctes, outer, enclosing, merge_action_rt: 0 },
                |p, scope, enc| p.update_def(u, scope, enc),
            ),
            BoundStatement::Delete(d) => self.dml(
                DmlScope { range_table: &d.range_table, from: &d.using, ctes: &d.ctes, outer, enclosing, merge_action_rt: 0 },
                |p, scope, enc| p.delete_def(d, scope, enc),
            ),
            BoundStatement::Merge(m) => self.dml(
                DmlScope { range_table: &m.range_table, from: std::slice::from_ref(&m.source), ctes: &m.ctes, outer, enclosing, merge_action_rt: m.action_rt },
                |p, scope, enc| p.merge_def(m, scope, enc),
            ),
            BoundStatement::Notify { channel, payload } => {
                // `get_utility_query_def`
                self.keyword("", 0, PRETTYINDENT_STD, 1);
                self.buf.push_str("NOTIFY ");
                self.buf.push_str(&self.quote_ident(channel)?);
                if let Some(payload) = payload {
                    self.buf.push_str(", ");
                    crate::deparse::expr::simple_quote_literal(&mut self.buf, payload);
                }
                Ok(())
            }
            other => Err(not_a_query(other)),
        }
    }

    /// The common frame of a DML statement: its names, its WITH clause and the indent of its first line.
    fn dml(
        &mut self,
        ctx: DmlScope<'_>,
        body: impl FnOnce(&mut Self, &ScopeNamer<'_>, &[String]) -> Result<()>,
    ) -> Result<()> {
        let DmlScope { range_table, from, ctes, outer, enclosing, merge_action_rt } = ctx;
        let saved_level = self.level;
        let cols: Vec<Vec<String>> = range_table.iter().map(|e| entry_cols(self.env, e)).collect();
        let mut joins = join_names(from, range_table, &cols);
        let names = make_names_with_joins(range_table, |e| entry_alias(self.env, e), enclosing, &mut joins);
        let scope = ScopeNamer {
            outer,
            names,
            cols,
            qualify: true,
            quote_all: self.io.quote_all_identifiers,
            transparent: false,
            has_range_table: true,
            merge_action_rt,
            merged: Vec::new(),
            joins,
            inside: Default::default(),
        };
        let mut child_enc: Vec<String> = enclosing.to_vec();
        child_enc.extend(scope.names.iter().cloned());
        self.cte_stack.push(ctes.iter().map(|c| c.name.clone()).collect());
        let saved_enc = std::mem::replace(&mut self.cur_enc, child_enc.clone());
        let result = self.with_items(ctes, Some(&scope), &child_enc).and_then(|()| {
            if self.pretty {
                self.level += PRETTYINDENT_STD;
                self.buf.push(' ');
            }
            body(self, &scope, &child_enc)
        });
        self.cur_enc = saved_enc;
        self.cte_stack.pop();
        self.level = saved_level;
        result
    }

    /// The target relation of a DML statement, with its alias when one is needed (PG `get_rte_alias`).
    fn dml_target(&mut self, range_table: &[RangeEntry], rt: u32, scope: &ScopeNamer<'_>) -> Result<()> {
        let i = (rt as usize).checked_sub(1).ok_or_else(|| PgError::internal("DML target is range table entry 0"))?;
        let (Some(entry), Some(refname)) = (range_table.get(i), scope.names.get(i)) else {
            return Err(PgError::internal("DML target is missing from the range table"));
        };
        let RangeKind::Relation { oid, name, only, .. } = &entry.kind else {
            return Err(PgError::internal("DML target is not a relation"));
        };
        if *only {
            self.buf.push_str("ONLY ");
        }
        let now = current_name(self.env, *oid, name).to_string();
        let rel = self.relation_name(*oid, &now)?;
        self.buf.push_str(&rel);
        if *refname != now {
            self.buf.push_str(" AS");
            self.push_alias(refname)?;
        }
        Ok(())
    }

    fn insert_def(&mut self, ins: &BoundInsert, scope: &ScopeNamer<'_>, enc: &[String]) -> Result<()> {
        self.buf.push_str("INSERT INTO ");
        self.dml_target(&ins.range_table, 1, scope)?;
        self.buf.push(' ');
        if let Some(written) = &ins.written {
            self.push_written_targets(&ins.target, &written.targets, scope)?;
            self.buf.push(' ');
        } else if !ins.columns.is_empty() {
            self.push_target_columns(&ins.target, &ins.columns)?;
            self.buf.push(' ');
        }
        self.push_overriding(ins.overriding);
        match &ins.source {
            InsertSource::DefaultValues => self.buf.push_str("DEFAULT VALUES"),
            InsertSource::Values(folded) => match ins.written.as_ref().map_or(folded, |w| &w.rows).as_slice() {
                [row] => {
                    self.keyword("VALUES (", -PRETTYINDENT_STD, PRETTYINDENT_STD, 2);
                    self.expr_list(row, scope)?;
                    self.buf.push(')');
                }
                rows => {
                    let width = rows.first().map_or(0, Vec::len);
                    let values = BoundValues { rows: rows.to_vec(), types: vec![TypeId::UNKNOWN; width] };
                    self.values_rows(&values, scope)?;
                }
            },
            InsertSource::Query(q) => self.query_def(uncoerced_source(q, ins.source_coercion), Some(scope), enc, true, None, false)?,
        }
        if let Some(oc) = &ins.on_conflict {
            self.on_conflict(&ins.target, oc, scope)?;
        }
        self.returning(&ins.range_table, [ins.old_rt, ins.new_rt], &ins.returning, scope)
    }

    fn update_def(&mut self, u: &BoundUpdate, scope: &ScopeNamer<'_>, enc: &[String]) -> Result<()> {
        self.buf.push_str("UPDATE ");
        self.dml_target(&u.range_table, u.target_rt, scope)?;
        self.buf.push_str(" SET ");
        self.assignments(&u.target, &u.assignments, scope)?;
        self.dml_from(" FROM ", &u.range_table, &u.from, scope, enc)?;
        self.where_clause(u.where_.as_ref(), scope)?;
        self.returning(&u.range_table, [u.old_rt, u.new_rt], &u.returning, scope)
    }

    fn delete_def(&mut self, d: &BoundDelete, scope: &ScopeNamer<'_>, enc: &[String]) -> Result<()> {
        self.buf.push_str("DELETE FROM ");
        self.dml_target(&d.range_table, d.target_rt, scope)?;
        self.dml_from(" USING ", &d.range_table, &d.using, scope, enc)?;
        self.where_clause(d.where_.as_ref(), scope)?;
        self.returning(&d.range_table, [d.old_rt, d.new_rt], &d.returning, scope)
    }

    fn merge_def(&mut self, m: &BoundMerge, scope: &ScopeNamer<'_>, enc: &[String]) -> Result<()> {
        self.buf.push_str("MERGE INTO ");
        self.dml_target(&m.range_table, m.target_rt, scope)?;
        self.dml_from(" USING ", &m.range_table, std::slice::from_ref(&m.source), scope, enc)?;
        self.keyword(" ON ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 2);
        let on = self.expr(scope, &m.join_condition)?;
        self.buf.push_str(&on);
        let by_source = m.whens.iter().any(|w| w.match_kind == MergeMatchKind::NotMatchedBySource);
        for when in &m.whens {
            self.keyword(" WHEN ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 2);
            self.buf.push_str(match when.match_kind {
                MergeMatchKind::Matched => "MATCHED",
                MergeMatchKind::NotMatchedBySource => "NOT MATCHED BY SOURCE",
                MergeMatchKind::NotMatchedByTarget if by_source => "NOT MATCHED BY TARGET",
                MergeMatchKind::NotMatchedByTarget => "NOT MATCHED",
            });
            if let Some(cond) = &when.condition {
                self.keyword(" AND ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 3);
                let t = self.expr(scope, cond)?;
                self.buf.push_str(&t);
            }
            self.keyword(" THEN ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 3);
            match &when.action {
                MergeActionKind::Update { assignments } => {
                    self.buf.push_str("UPDATE SET ");
                    self.assignments(&m.target, assignments, scope)?;
                }
                MergeActionKind::Delete => self.buf.push_str("DELETE"),
                MergeActionKind::DoNothing => self.buf.push_str("DO NOTHING"),
                MergeActionKind::Insert { columns, values, overriding } => {
                    self.buf.push_str("INSERT");
                    let (names, values) = self.folded_insert(&m.target, columns, values, scope)?;
                    if !names.is_empty() {
                        self.buf.push_str(&format!(" ({})", names.join(", ")));
                    }
                    if overriding.is_some() {
                        self.buf.push(' ');
                        self.push_overriding(*overriding);
                        self.strip_trailing_spaces();
                    }
                    if values.is_empty() {
                        self.buf.push_str(" DEFAULT VALUES");
                    } else {
                        self.keyword(" VALUES (", -PRETTYINDENT_STD, PRETTYINDENT_STD, 4);
                        self.expr_list(&values, scope)?;
                        self.buf.push(')');
                    }
                }
            }
        }
        self.returning(&m.range_table, [m.old_rt, m.new_rt], &m.returning, scope)
    }

    /// The column list and values of a MERGE INSERT, whose values are folded by column: a part of a
    /// column that is assigned is a list entry of its own, as written.
    fn folded_insert(
        &mut self,
        target: &TargetTable,
        columns: &[i16],
        values: &[BoundExpr],
        scope: &ScopeNamer<'_>,
    ) -> Result<(Vec<String>, Vec<BoundExpr>)> {
        let (mut names, mut leaves) = (Vec::new(), Vec::new());
        for (attnum, value) in columns.iter().zip(values) {
            let column = target_column(self.env, target, *attnum)?;
            match indirect_target(value) {
                Some(items) => {
                    for (steps, leaf) in items {
                        names.push(self.indirected(&self.quote_ident(&column)?, &steps, scope)?);
                        leaves.push(leaf.clone());
                    }
                }
                None => {
                    names.push(self.quote_ident(&column)?);
                    leaves.push(value.clone());
                }
            }
        }
        Ok((names, leaves))
    }

    fn push_target_columns(&mut self, target: &TargetTable, attnums: &[i16]) -> Result<()> {
        let names = attnums.iter().map(|a| target_column(self.env, target, *a)).collect::<Result<Vec<String>>>()?;
        self.push_col_list(&names)
    }

    /// PG `processIndirection`: each column name followed by its field and subscript selectors.
    fn push_written_targets(&mut self, target: &TargetTable, entries: &[WrittenTarget], scope: &ScopeNamer<'_>) -> Result<()> {
        let mut names = Vec::with_capacity(entries.len());
        for entry in entries {
            let mut name = self.quote_ident(&target_column(self.env, target, entry.attnum)?)?;
            for step in &entry.path {
                match step {
                    TargetStep::Field(field) => {
                        name.push('.');
                        name.push_str(&self.quote_ident(field)?);
                    }
                    TargetStep::Subscript { items, is_slice } => {
                        for item in items {
                            name.push('[');
                            if let Some(lower) = &item.lower {
                                name.push_str(&self.expr(scope, lower)?);
                            }
                            if *is_slice {
                                name.push(':');
                                if let Some(upper) = &item.upper {
                                    name.push_str(&self.expr(scope, upper)?);
                                }
                            }
                            name.push(']');
                        }
                    }
                }
            }
            names.push(name);
        }
        self.buf.push('(');
        self.buf.push_str(&names.join(", "));
        self.buf.push(')');
        Ok(())
    }

    fn push_overriding(&mut self, overriding: Option<Overriding>) {
        match overriding {
            Some(Overriding::System) => self.buf.push_str("OVERRIDING SYSTEM VALUE "),
            Some(Overriding::User) => self.buf.push_str("OVERRIDING USER VALUE "),
            None => {}
        }
    }

    fn expr_list(&mut self, list: &[BoundExpr], scope: &ScopeNamer<'_>) -> Result<()> {
        for (i, e) in list.iter().enumerate() {
            if i > 0 {
                self.buf.push_str(", ");
            }
            let t = self.toplevel_expr(scope, e)?;
            self.buf.push_str(&t);
        }
        Ok(())
    }

    fn where_clause(&mut self, qual: Option<&BoundExpr>, scope: &ScopeNamer<'_>) -> Result<()> {
        if let Some(w) = qual {
            self.keyword(" WHERE ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 1);
            let t = self.expr(scope, w)?;
            self.buf.push_str(&t);
        }
        Ok(())
    }

    /// `get_from_clause` over a DML range table.
    fn dml_from(
        &mut self,
        prefix: &str,
        range_table: &[RangeEntry],
        items: &[FromItem],
        scope: &ScopeNamer<'_>,
        enc: &[String],
    ) -> Result<()> {
        let sel = BoundSelect { range_table: range_table.to_vec(), from: items.to_vec(), ..BoundSelect::empty() };
        self.emit_from_clause(prefix, &sel, scope, enc)
    }

    fn returning(
        &mut self,
        range_table: &[RangeEntry],
        [old_rt, new_rt]: [u32; 2],
        list: &[TargetEntry],
        scope: &ScopeNamer<'_>,
    ) -> Result<()> {
        if list.is_empty() {
            return Ok(());
        }
        self.keyword(" RETURNING", -PRETTYINDENT_STD, PRETTYINDENT_STD, 1);
        // `get_returning_clause`: declare the row versions that go by other than their default names.
        let mut declared = false;
        for (rt, keyword, default) in [(old_rt, "OLD", "old"), (new_rt, "NEW", "new")] {
            let Some(refname) = (rt as usize).checked_sub(1).and_then(|i| scope.names.get(i)) else { continue };
            if refname == default {
                continue;
            }
            self.buf.push_str(if declared { ", " } else { " WITH (" });
            self.buf.push_str(keyword);
            self.buf.push_str(" AS");
            self.push_alias(refname)?;
            declared = true;
        }
        if declared {
            self.buf.push(')');
        }
        let sel = BoundSelect { range_table: range_table.to_vec(), target_list: list.to_vec(), ..BoundSelect::empty() };
        // A RETURNING column that is no plain column is named, as PG prints it (`AS "?column?"`).
        self.target_list(&sel, scope, None, !self.routine_body)
    }

    /// `get_update_query_targetlist_def`: `(a, b) = (e1, e2)` prints as separate assignments, a multi-column
    /// sub-select keeps its column list.
    fn assignments(&mut self, target: &TargetTable, list: &[Assignment], scope: &ScopeNamer<'_>) -> Result<()> {
        let mut first = true;
        for a in list {
            let names = a.targets.iter().map(|t| self.quote_ident(&target_column(self.env, target, t.attnum)?)).collect::<Result<Vec<String>>>()?;
            let single = std::slice::from_ref(&a.value);
            let values: &[BoundExpr] = match &a.value.kind {
                ExprKind::Row(r) if names.len() > 1 && r.args.len() == names.len() => &r.args,
                _ => single,
            };
            if let Some((source, order)) = multiassign(&names, values) {
                if !first {
                    self.buf.push_str(", ");
                }
                first = false;
                let mut targets = Vec::with_capacity(order.len());
                for (name, steps) in order {
                    targets.push(self.indirected(name, &steps, scope)?);
                }
                let t = self.expr(scope, source)?;
                self.buf.push_str(&format!("({}) = {t}", targets.join(", ")));
                continue;
            }
            if names.len() > 1 && values.len() == 1 {
                if !first {
                    self.buf.push_str(", ");
                }
                first = false;
                let t = self.expr(scope, &a.value)?;
                self.buf.push_str(&format!("({}) = {t}", names.join(", ")));
                continue;
            }
            for (name, value) in names.iter().zip(values) {
                if !first {
                    self.buf.push_str(", ");
                }
                first = false;
                // A field or element of the column is assigned: PG prints `col.field[i] = value`.
                if let Some(items) = indirect_target(value) {
                    for (idx, (steps, leaf)) in items.iter().enumerate() {
                        if idx > 0 {
                            self.buf.push_str(", ");
                        }
                        let target = self.indirected(name, steps, scope)?;
                        let t = self.expr(scope, leaf)?;
                        self.buf.push_str(&format!("{target} = {t}"));
                    }
                    continue;
                }
                let t = self.expr(scope, value)?;
                self.buf.push_str(&format!("{name} = {t}"));
            }
        }
        Ok(())
    }

    /// A column with the field and element path below it, as `col.field[i]`.
    fn indirected(&mut self, name: &str, steps: &[IndirectStep<'_>], scope: &ScopeNamer<'_>) -> Result<String> {
        let mut target = name.to_string();
        for step in steps {
            match step {
                IndirectStep::Field(field) => {
                    target.push('.');
                    target.push_str(&self.quote_ident(field)?);
                }
                IndirectStep::Subscript(items, is_slice) => {
                    for item in items.iter() {
                        target.push('[');
                        if let Some(lo) = &item.lower {
                            target.push_str(&self.expr(scope, lo)?);
                        }
                        if *is_slice {
                            target.push(':');
                            if let Some(hi) = &item.upper {
                                target.push_str(&self.expr(scope, hi)?);
                            }
                        }
                        target.push(']');
                    }
                }
            }
        }
        Ok(target)
    }

    fn on_conflict(&mut self, target: &TargetTable, oc: &BoundOnConflict, scope: &ScopeNamer<'_>) -> Result<()> {
        self.buf.push_str(" ON CONFLICT");
        match &oc.arbiter.spec {
            ArbiterSpec::Any => {}
            ArbiterSpec::Constraint { name, .. } => {
                let q = self.quote_ident(name)?;
                self.buf.push_str(&format!(" ON CONSTRAINT {q}"));
            }
            ArbiterSpec::Inferred { elements, predicate, quals } => {
                // The inference elements are always about the target, so PG prints them unqualified.
                let bare = ScopeNamer {
                    outer: scope.outer,
                    names: scope.names.clone(),
                    cols: scope.cols.clone(),
                    qualify: false,
                    quote_all: scope.quote_all,
                    transparent: false,
                    has_range_table: true,
                    merge_action_rt: 0,
            merged: Vec::new(),
                    joins: Vec::new(),
                    inside: Default::default(),
                };
                self.buf.push('(');
                for (i, element) in elements.iter().enumerate() {
                    if i > 0 {
                        self.buf.push_str(", ");
                    }
                    let t = self.toplevel_expr(&bare, element)?;
                    self.buf.push_str(&t);
                    for qual in quals.iter().filter(|q| q.element == i) {
                        if qual.collation != 0 {
                            let name = self.env.format_collation(qual.collation);
                            let name = name.ok_or_else(|| PgError::internal("collation not found"))?;
                            self.buf.push_str(&format!(" COLLATE {name}"));
                        }
                        if qual.opclass != 0 {
                            pgarbor_catalog::deparse::append_opclass(self.env, qual.opclass, 0, 403, &mut self.buf)?;
                        }
                    }
                }
                self.buf.push(')');
                self.where_clause(predicate.as_ref(), &bare)?;
            }
        }
        match &oc.action {
            ConflictAction::DoNothing => self.buf.push_str(" DO NOTHING"),
            ConflictAction::DoUpdate { assignments, where_ } => {
                self.buf.push_str(" DO UPDATE SET ");
                self.assignments(target, assignments, scope)?;
                self.where_clause(where_.as_ref(), scope)?;
            }
        }
        Ok(())
    }
}
