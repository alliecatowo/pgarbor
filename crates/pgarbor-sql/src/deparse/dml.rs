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
use pgarbor_types::Datum;
use super::*;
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
/// body. The user needs USAGE on the types it names.
pub fn statement_references(
    env: &pgarbor_catalog::CatalogEnv,
    stmt: &BoundStatement,
) -> Result<(Vec<pgarbor_catalog::ObjectAddress>, Vec<StoredCast>, Vec<Vec<String>>)> {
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
            BoundStatement::Insert(i) => {
                self.dml(&i.range_table, &[], &i.ctes, outer, enclosing, 0, |p, scope, enc| p.insert_def(i, scope, enc))
            }
            BoundStatement::Update(u) => {
                self.dml(&u.range_table, &u.from, &u.ctes, outer, enclosing, 0, |p, scope, enc| p.update_def(u, scope, enc))
            }
            BoundStatement::Delete(d) => {
                self.dml(&d.range_table, &d.using, &d.ctes, outer, enclosing, 0, |p, scope, enc| p.delete_def(d, scope, enc))
            }
            BoundStatement::Merge(m) => self
                .dml(&m.range_table, std::slice::from_ref(&m.source), &m.ctes, outer, enclosing, m.action_rt, |p, scope, enc| p.merge_def(m, scope, enc)),
            BoundStatement::Notify { channel, payload } => {
                // `get_utility_query_def`
                self.keyword("", 0, PRETTYINDENT_STD, 1);
                self.buf.push_str("NOTIFY ");
                self.buf.push_str(&quote_identifier(channel)?);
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
        range_table: &[RangeEntry],
        from: &[FromItem],
        ctes: &[BoundCte],
        outer: Option<&dyn ColumnNamer>,
        enclosing: &[String],
        merge_action_rt: u32,
        body: impl FnOnce(&mut Self, &ScopeNamer<'_>, &[String]) -> Result<()>,
    ) -> Result<()> {
        let saved_level = self.level;
        let cols: Vec<Vec<String>> = range_table.iter().map(|e| entry_cols(self.env, e)).collect();
        let mut joins = join_names(from, range_table, &cols);
        let names = make_names_with_joins(range_table, |e| entry_alias(self.env, e), enclosing, &mut joins);
        let scope = ScopeNamer {
            outer,
            names,
            cols,
            qualify: true,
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
    fn dml_target(&mut self, range_table: &[RangeEntry], rt: u32, scope: &ScopeNamer<'_>, as_word: bool) -> Result<()> {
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
        let rel = if self.opts.qualify_non_visible { self.env.qualified_class_name(*oid)? } else { quote_identifier(&now)? };
        self.buf.push_str(&rel);
        if *refname != now {
            if as_word {
                self.buf.push_str(" AS");
            }
            self.push_alias(refname)?;
        }
        Ok(())
    }

    fn insert_def(&mut self, ins: &BoundInsert, scope: &ScopeNamer<'_>, enc: &[String]) -> Result<()> {
        self.buf.push_str("INSERT INTO ");
        self.dml_target(&ins.range_table, 1, scope, true)?;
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
        self.dml_target(&u.range_table, u.target_rt, scope, false)?;
        self.buf.push_str(" SET ");
        self.assignments(&u.target, &u.assignments, scope)?;
        self.dml_from(" FROM ", &u.range_table, &u.from, scope, enc)?;
        self.where_clause(u.where_.as_ref(), scope)?;
        self.returning(&u.range_table, [u.old_rt, u.new_rt], &u.returning, scope)
    }

    fn delete_def(&mut self, d: &BoundDelete, scope: &ScopeNamer<'_>, enc: &[String]) -> Result<()> {
        self.buf.push_str("DELETE FROM ");
        self.dml_target(&d.range_table, d.target_rt, scope, false)?;
        self.dml_from(" USING ", &d.range_table, &d.using, scope, enc)?;
        self.where_clause(d.where_.as_ref(), scope)?;
        self.returning(&d.range_table, [d.old_rt, d.new_rt], &d.returning, scope)
    }

    fn merge_def(&mut self, m: &BoundMerge, scope: &ScopeNamer<'_>, enc: &[String]) -> Result<()> {
        self.buf.push_str("MERGE INTO ");
        self.dml_target(&m.range_table, m.target_rt, scope, false)?;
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
                        names.push(self.indirected(&quote_identifier(&column)?, &steps, scope)?);
                        leaves.push(leaf.clone());
                    }
                }
                None => {
                    names.push(quote_identifier(&column)?);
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
            let mut name = quote_identifier(&target_column(self.env, target, entry.attnum)?)?;
            for step in &entry.path {
                match step {
                    TargetStep::Field(field) => {
                        name.push('.');
                        name.push_str(&quote_identifier(field)?);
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
        self.from_clause(prefix, &sel, scope, enc)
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
            let names = a.targets.iter().map(|t| Ok(quote_identifier(&target_column(self.env, target, t.attnum)?)?)).collect::<Result<Vec<String>>>()?;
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
                    target.push_str(&quote_identifier(field)?);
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
                let q = quote_identifier(name)?;
                self.buf.push_str(&format!(" ON CONSTRAINT {q}"));
            }
            ArbiterSpec::Inferred { elements, predicate, quals } => {
                // The inference elements are always about the target, so PG prints them unqualified.
                let bare = ScopeNamer {
                    outer: scope.outer,
                    names: scope.names.clone(),
                    cols: scope.cols.clone(),
                    qualify: false,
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

/// The query of `INSERT ... query` as written: without the projection that the binder puts around it to
/// convert its columns (`binder::insert::coercing_projection`).
/// One step of an UPDATE target's indirection (`.field` or `[subscripts]`).
enum IndirectStep<'a> {
    Field(&'a str),
    Subscript(&'a [crate::ir::SubscriptItem], bool),
}

/// One assignment of an UPDATE target column: its indirection steps and the value assigned.
type Assigned<'a> = (Vec<IndirectStep<'a>>, &'a BoundExpr);

/// Strips the implicit casts and domain coercions that wrap an assignment chain or its column.
fn strip_coercions(mut e: &BoundExpr) -> &BoundExpr {
    while let ExprKind::CoerceToDomain(_) | ExprKind::Cast(_) = &e.kind {
        e = match &e.kind {
            ExprKind::CoerceToDomain(c) => &c.arg,
            ExprKind::Cast(c) => &c.arg,
            _ => break,
        };
    }
    e
}

/// The assignments that one UPDATE target column receives, in source order, as `(indirection, value)`
/// (PG prints each `col.path = value` on its own). Several assignments to one column nest: each one's
/// container is the column's value as the earlier ones left it, so the chain is flattened down to the
/// column. A nested link (`a[1].f = v`) carries the rest of its path in its value. `None` for any other
/// shape, including a coerced nested value that is not an assignment.
fn indirect_target(value: &BoundExpr) -> Option<Vec<Assigned<'_>>> {
    let mut items = Vec::new();
    flatten_links(strip_coercions(value), &mut items)?;
    Some(items)
}

/// The targets of a multiple-column item in the order of the sub-SELECT's columns, and that sub-SELECT:
/// `values` are the new column values, each a field of it or an assignment of such fields.
type Multiassign<'a> = (&'a BoundExpr, Vec<(&'a str, Vec<IndirectStep<'a>>)>);

fn multiassign<'a>(names: &'a [String], values: &'a [BoundExpr]) -> Option<Multiassign<'a>> {
    fn field(e: &BoundExpr) -> Option<(&BoundExpr, i16)> {
        let ExprKind::FieldSelect(sel) = &strip_coercions(e).kind else { return None };
        matches!(sel.arg.kind, ExprKind::SubLink(_)).then_some((&sel.arg, sel.field))
    }
    let mut found = Vec::new();
    let mut source = None;
    for (name, value) in names.iter().zip(values) {
        let items = match field(value) {
            Some(_) => vec![(Vec::new(), value)],
            None => indirect_target(value)?,
        };
        for (steps, leaf) in items {
            let (arg, number) = field(leaf)?;
            source = Some(arg);
            found.push((number, name.as_str(), steps));
        }
    }
    found.sort_by_key(|f| f.0);
    Some((source?, found.into_iter().map(|(_, name, steps)| (name, steps)).collect()))
}

fn flatten_links<'a>(link: &'a BoundExpr, items: &mut Vec<Assigned<'a>>) -> Option<()> {
    let (container, step, mut nested, mut next) = link_parts(link)?;
    // The container is the column itself, or the value left by an earlier assignment to it.
    let base = strip_coercions(container);
    if link_parts(base).is_some() {
        flatten_links(base, items)?;
    } else if !matches!(base.kind, ExprKind::Column(_) | ExprKind::Const(Datum::Null)) {
        return None;
    }
    let mut steps = vec![step];
    while nested {
        let inner = strip_coercions(next);
        let (_, s, n, value) = link_parts(inner)?;
        steps.push(s);
        nested = n;
        next = value;
    }
    items.push((steps, next));
    Some(())
}

/// The container, step, `nested` flag and value of a `FieldAssign` or `SubscriptAssign`.
fn link_parts(e: &BoundExpr) -> Option<(&BoundExpr, IndirectStep<'_>, bool, &BoundExpr)> {
    match &e.kind {
        ExprKind::FieldAssign(f) => Some((&f.container, IndirectStep::Field(&f.field_name), f.nested, &f.value)),
        ExprKind::SubscriptAssign(s) => {
            Some((&s.container, IndirectStep::Subscript(&s.subscripts, s.is_slice), s.nested, &s.value))
        }
        _ => None,
    }
}

fn uncoerced_source(q: &BoundQuery, source_coercion: bool) -> &BoundQuery {
    if source_coercion {
        if let QueryBody::Select(sel) = &q.body {
            if let [RangeEntry { kind: RangeKind::Subquery { query }, .. }] = sel.range_table.as_slice() {
                return query;
            }
        }
    }
    q
}

fn target_column(env: &pgarbor_catalog::CatalogEnv, target: &TargetTable, attnum: i16) -> Result<String> {
    // As it is named now, which can be after a rename (see [`current_name`]).
    let now = env.snapshot().relation(target.oid).and_then(|r| r.columns.iter().find(|c| c.attnum == attnum));
    now.map(|c| &c.name)
        .or_else(|| target.columns.iter().find(|c| c.attnum == attnum).map(|c| &c.name))
        .cloned()
        .ok_or_else(|| PgError::internal("target column is missing"))
}

// ---------------------------------------------------------------------------------------------
// Dependencies
// ---------------------------------------------------------------------------------------------

pub(super) fn collect_statement<'q>(
    stmt: &'q BoundStatement,
    stack: &mut Vec<&'q [RangeEntry]>,
    d: &mut DepCollector,
) -> Result<()> {
    let (range_table, ctes): (&'q [RangeEntry], &'q [BoundCte]) = match stmt {
        BoundStatement::Query(q) => return collect_query(q, stack, d),
        BoundStatement::Insert(i) => (&i.range_table, &i.ctes),
        BoundStatement::Update(u) => (&u.range_table, &u.ctes),
        BoundStatement::Delete(x) => (&x.range_table, &x.ctes),
        BoundStatement::Merge(m) => (&m.range_table, &m.ctes),
        BoundStatement::Notify { .. } => return Ok(()),
        other => return Err(not_a_query(other)),
    };
    stack.push(range_table);
    let result = collect_dml(stmt, range_table, ctes, stack, d);
    stack.pop();
    result
}

fn collect_dml<'q>(
    stmt: &'q BoundStatement,
    range_table: &'q [RangeEntry],
    ctes: &'q [BoundCte],
    stack: &mut Vec<&'q [RangeEntry]>,
    d: &mut DepCollector,
) -> Result<()> {
    for entry in range_table {
        collect_range_entry(entry, stack, d)?;
    }
    for cte in ctes {
        collect_cte(cte, stack, d)?;
    }
    let returning = match stmt {
        BoundStatement::Insert(i) => {
            add_target_columns(&i.target, i.columns.iter().copied(), d);
            match &i.source {
                InsertSource::Values(rows) => {
                    for e in rows.iter().flatten() {
                        collect_expr(e, stack, d)?;
                    }
                }
                InsertSource::Query(q) => collect_query(q, stack, d)?,
                InsertSource::DefaultValues => {}
            }
            if let Some(oc) = &i.on_conflict {
                match &oc.arbiter.spec {
                    ArbiterSpec::Any => {},
                    ArbiterSpec::Constraint { oid, .. } => d.add(ObjAddr::new(ObjClass::Constraint, *oid)),
                    ArbiterSpec::Inferred { elements, predicate, quals } => {
                        for e in elements.iter().chain(predicate) {
                            collect_expr(e, stack, d)?;
                        }
                        // The COLLATE and operator class written on an element are stored with the action too.
                        for q in quals {
                            if q.collation != 0 {
                                d.add(ObjAddr::new(ObjClass::Collation, q.collation));
                            }
                            if q.opclass != 0 {
                                d.add(ObjAddr::new(ObjClass::OpClass, q.opclass));
                            }
                        }
                    }
                }
                if let ConflictAction::DoUpdate { assignments, where_ } = &oc.action {
                    collect_assignments(&i.target, assignments, stack, d)?;
                    if let Some(w) = where_ {
                        collect_expr(w, stack, d)?;
                    }
                }
            }
            &i.returning
        }
        BoundStatement::Update(u) => {
            collect_assignments(&u.target, &u.assignments, stack, d)?;
            for item in &u.from {
                collect_from(item, stack, d)?;
            }
            if let Some(w) = &u.where_ {
                collect_expr(w, stack, d)?;
            }
            &u.returning
        }
        BoundStatement::Delete(x) => {
            for item in &x.using {
                collect_from(item, stack, d)?;
            }
            if let Some(w) = &x.where_ {
                collect_expr(w, stack, d)?;
            }
            &x.returning
        }
        BoundStatement::Merge(m) => {
            collect_from(&m.source, stack, d)?;
            collect_expr(&m.join_condition, stack, d)?;
            for when in &m.whens {
                if let Some(c) = &when.condition {
                    collect_expr(c, stack, d)?;
                }
                match &when.action {
                    MergeActionKind::Update { assignments } => collect_assignments(&m.target, assignments, stack, d)?,
                    MergeActionKind::Insert { columns, values, .. } => {
                        add_target_columns(&m.target, columns.iter().copied(), d);
                        for v in values {
                            collect_expr(v, stack, d)?;
                        }
                    }
                    MergeActionKind::Delete | MergeActionKind::DoNothing => {}
                }
            }
            &m.returning
        }
        other => return Err(not_a_query(other)),
    };
    for t in returning {
        collect_expr(&t.expr, stack, d)?;
    }
    Ok(())
}

fn collect_assignments<'q>(
    target: &TargetTable,
    list: &'q [Assignment],
    stack: &mut Vec<&'q [RangeEntry]>,
    d: &mut DepCollector,
) -> Result<()> {
    for a in list {
        add_target_columns(target, a.targets.iter().map(|t| t.attnum), d);
        collect_expr(&a.value, stack, d)?;
    }
    Ok(())
}

/// Columns written by a DML statement (PG: `find_expr_references_walker` over the target list of a
/// non-SELECT query).
fn add_target_columns(target: &TargetTable, attnums: impl Iterator<Item = i16>, d: &mut DepCollector) {
    if target.oid >= FIRST_NORMAL_OBJECT_ID {
        for attnum in attnums {
            d.add(ObjAddr { class: ObjClass::Relation, oid: target.oid, sub_id: i32::from(attnum) });
        }
    }
}
