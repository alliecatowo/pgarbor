//! CREATE [OR REPLACE] / ALTER .. RENAME / DROP RULE (catalog side). PG reference: `rewriteDefine.c`,
//! `rewriteRemove.c`. A user rule lives in its relation's `Relation::rules`; the `_RETURN` rule of a
//! view is the view definition itself.
use crate::ddl::spec::ExprRewriter;
use crate::env::CatalogEnv;
use crate::errors;
use crate::model::{CatalogObject, ObjClass, ObjectAddress, RelKind, Relation, Rule, StoredExpr};
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState, FIRST_NORMAL_OID};

/// Name of the ON SELECT rule of a view.
pub const RETURN_RULE: &str = "_RETURN";

fn duplicate(name: &str, table: &str) -> PgError {
    PgError::new(SqlState::DUPLICATE_OBJECT, format!("rule \"{name}\" for relation \"{table}\" already exists"))
}

/// 42704 `rule "r" for relation "t" does not exist`.
pub fn missing_rule(name: &str, table: &str) -> PgError {
    PgError::new(SqlState::UNDEFINED_OBJECT, format!("rule \"{name}\" for relation \"{table}\" does not exist"))
}

/// Whether stored `text` may name an object called `name`, quoted or not.
fn mentions(text: &str, name: &str) -> bool {
    text.contains(name) || text.contains(&name.replace('"', "\"\""))
}

impl<'a> CatalogTxn<'a> {
    /// Rules, policies and SQL-standard routine bodies are stored as whole statements. After a function, type
    /// or schema named `old_name` was renamed or moved, has `rewriter` bind each with `old` (the catalog before the
    /// change) and print it again with the current one, so the text keeps following the same objects.
    pub(crate) fn rewrite_statement_texts(
        &mut self,
        old: &CatalogEnv,
        old_name: &str,
        rewriter: &dyn ExprRewriter,
    ) -> Result<()> {
        let new = self.env()?;
        let mut updates = Vec::new();
        for f in self.data.functions.values() {
            let Some(body) = f.sql_body.as_ref().filter(|body| mentions(&body.sql, old_name)) else { continue };
            let text = rewriter.rewrite_routine_body(f, body, old, &new)?;
            if text != *body {
                let mut changed = f.clone();
                changed.sql_body = Some(text);
                updates.push(CatalogObject::Function(changed));
            }
        }
        for rel in self.data.relations.values().filter(|r| !r.rules.is_empty() || !r.policies.is_empty()) {
            let mut changed = rel.clone();
            for policy in &mut changed.policies {
                for expr in [&mut policy.using, &mut policy.with_check].into_iter().flatten() {
                    if mentions(&expr.sql, old_name) {
                        *expr = rewriter.rewrite_query(rel.oid, expr, old, &new)?;
                    }
                }
            }
            for rule in &mut changed.rules {
                if rule.exec_qual.iter().chain(&rule.exec_actions).any(|text| mentions(text, old_name)) {
                    *rule = rewriter.rewrite_rule(rel.oid, rule, old, &new)?;
                }
            }
            if changed.rules != rel.rules || changed.policies != rel.policies {
                updates.push(CatalogObject::Relation(changed));
            }
        }
        for object in updates {
            self.put(object)?;
        }
        Ok(())
    }

    /// PG `DefineQueryRewrite` / `RangeVarCallbackForRenameRule` target checks: a table or view that the
    /// current user owns.
    pub fn rule_relation(&mut self, table: Oid) -> Result<Relation> {
        let snap = self.snapshot()?;
        let rel = snap.relation(table).cloned().ok_or_else(|| errors::cache_lookup_failed("relation", table))?;
        if rel.kind == RelKind::MatView {
            return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("relation \"{}\" cannot have rules", rel.name))
                .with_detail("This operation is not supported for materialized views."));
        }
        if !matches!(rel.kind, RelKind::Table | RelKind::PartitionedTable | RelKind::View) {
            return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("relation \"{}\" cannot have rules", rel.name)));
        }
        if table < FIRST_NORMAL_OID {
            return Err(PgError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                format!("permission denied: \"{}\" is a system catalog", rel.name),
            ));
        }
        self.require_owner(&ObjectAddress::relation(table))?;
        Ok(rel)
    }

    /// CREATE [OR REPLACE] RULE. `rule.oid` is assigned here; a replaced rule keeps its OID.
    pub fn create_rule(&mut self, table: Oid, mut rule: Rule, or_replace: bool) -> Result<()> {
        let rel = self.rule_relation(table)?;
        // The name belongs to a view's SELECT rule, which other code leaves to the view's definition.
        if rule.name == RETURN_RULE {
            return Err(PgError::new(
                SqlState::INVALID_OBJECT_DEFINITION,
                format!("non-view rule for \"{}\" must not be named \"{RETURN_RULE}\"", rel.name),
            ));
        }
        match rel.rules.iter().find(|r| r.name == rule.name) {
            Some(_) if !or_replace => return Err(duplicate(&rule.name, &rel.name)),
            Some(old) => {
                rule.oid = old.oid;
                rule.enabled = old.enabled;
            }
            None => rule.oid = self.new_oid()?,
        }
        self.update_relation(table, move |r| {
            match r.rules.iter_mut().find(|x| x.oid == rule.oid) {
                Some(old) => *old = rule,
                None => r.rules.push(rule),
            }
            Ok(())
        })
    }

    /// `CREATE OR REPLACE RULE "_RETURN" ON SELECT`: replaces the view's query. The binder checked that
    /// the new query produces the view's columns.
    pub fn replace_return_rule(&mut self, table: Oid, query: StoredExpr, or_replace: bool) -> Result<()> {
        let rel = self.rule_relation(table)?;
        if !or_replace {
            return Err(duplicate(RETURN_RULE, &rel.name));
        }
        self.update_relation(table, move |r| {
            if let Some(v) = r.view.as_mut() {
                v.query = query;
            }
            Ok(())
        })
    }

    /// ALTER RULE ... ON ... RENAME TO.
    pub fn rename_rule(&mut self, table: Oid, name: &str, new_name: &str) -> Result<()> {
        let rel = self.rule_relation(table)?;
        let is_return = |n: &str| rel.kind == RelKind::View && n == RETURN_RULE;
        if !is_return(name) && !rel.rules.iter().any(|r| r.name == name) {
            return Err(missing_rule(name, &rel.name));
        }
        if is_return(new_name) || rel.rules.iter().any(|r| r.name == new_name) {
            return Err(duplicate(new_name, &rel.name));
        }
        if is_return(name) {
            return Err(PgError::new(SqlState::INVALID_OBJECT_DEFINITION, "renaming an ON SELECT rule is not allowed"));
        }
        if new_name == RETURN_RULE {
            return Err(PgError::new(
                SqlState::INVALID_OBJECT_DEFINITION,
                format!("non-view rule for \"{}\" must not be named \"{RETURN_RULE}\"", rel.name),
            ));
        }
        let (name, new_name) = (name.to_string(), new_name.to_string());
        self.update_relation(table, move |r| {
            if let Some(x) = r.rules.iter_mut().find(|x| x.name == name) {
                x.name = new_name;
            }
            Ok(())
        })
    }

    /// DROP RULE [IF EXISTS] name ON table.
    pub fn drop_rule(&mut self, table: Oid, name: &str, missing_ok: bool) -> Result<()> {
        let snap = self.snapshot()?;
        let rel = snap.relation(table).cloned().ok_or_else(|| errors::cache_lookup_failed("relation", table))?;
        let is_return = rel.kind == RelKind::View && name == RETURN_RULE;
        let oid = rel.rules.iter().find(|r| r.name == name).map(|r| r.oid);
        if oid.is_none() && !is_return {
            if missing_ok {
                self.notice(PgError::notice(format!(
                    "rule \"{name}\" for relation \"{}\" does not exist, skipping",
                    rel.name
                )));
                return Ok(());
            }
            return Err(missing_rule(name, &rel.name));
        }
        if self.require_owner(&ObjectAddress::relation(table)).is_err() {
            return Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("must be owner of relation {}", rel.name)));
        }
        if is_return {
            return Err(PgError::new(
                SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
                format!("cannot drop rule _RETURN on view {0} because view {0} requires it", rel.name),
            )
            .with_hint(format!("You can drop view {} instead.", rel.name)));
        }
        self.update_relation(table, move |r| {
            r.rules.retain(|x| Some(x.oid) != oid);
            Ok(())
        })?;
        if let Some(oid) = oid {
            self.record_dropped(ObjectAddress::new(ObjClass::Rewrite, oid));
        }
        Ok(())
    }

    /// ALTER TABLE .. ENABLE | DISABLE [REPLICA | ALWAYS] RULE name (PG `EnableDisableRule`): sets the rule's
    /// `ev_enabled` to `mode` (`'O'`, `'D'`, `'R'` or `'A'`). Nothing changes when it already has that value.
    pub fn set_rule_enabled(&mut self, table: Oid, name: &str, mode: u8) -> Result<()> {
        let snap = self.snapshot()?;
        let rel = snap.relation(table).cloned().ok_or_else(|| errors::cache_lookup_failed("relation", table))?;
        if rel.kind == RelKind::View {
            let action = match mode {
                b'D' => "DISABLE RULE",
                b'A' => "ENABLE ALWAYS RULE",
                b'R' => "ENABLE REPLICA RULE",
                _ => "ENABLE RULE",
            };
            return Err(PgError::new(
                SqlState::WRONG_OBJECT_TYPE,
                format!("ALTER action {action} cannot be performed on relation \"{}\"", rel.name),
            )
            .with_detail("This operation is not supported for views."));
        }
        let rel = self.rule_relation(table)?;
        match rel.rules.iter().find(|r| r.name == name) {
            None => return Err(missing_rule(name, &rel.name)),
            Some(r) if r.enabled == mode => return Ok(()),
            Some(_) => {}
        }
        let name = name.to_string();
        self.update_relation(table, move |r| {
            if let Some(x) = r.rules.iter_mut().find(|x| x.name == name) {
                x.enabled = mode;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ddl::spec::{ColumnSpec, ViewSpec};
    use pgarbor_types::TypeId;

    #[test]
    fn set_rule_enabled_rejects_views_with_wrong_object_type() -> Result<()> {
        let (mut kv, env) = crate::testing::bootstrapped()?;
        let mut view_oid = 0;
        let (_, _env) = crate::testing::run(&mut kv, &env, |t| {
            let v = ViewSpec {
                namespace: 2200, name: "v".into(), owner: 10, columns: vec![ColumnSpec::new("a", TypeId::INT4)],
                query: StoredExpr { sql: "SELECT 1 AS a".into(), ..Default::default() }, or_replace: false,
                materialized: false, access_method: None, populated: true, check_option: None,
                if_not_exists: false, options: Vec::new(), tablespace: None,
            };
            view_oid = t.create_view(&v)?.expect("view");
            Ok(())
        })?;
        let (_, _env) = crate::testing::run(&mut kv, &_env, |t| {
            for (mode, action) in [(b'D', "DISABLE RULE"), (b'O', "ENABLE RULE"), (b'A', "ENABLE ALWAYS RULE"), (b'R', "ENABLE REPLICA RULE")] {
                let err = t.set_rule_enabled(view_oid, RETURN_RULE, mode).unwrap_err();
                assert_eq!(err.sqlstate, SqlState::WRONG_OBJECT_TYPE);
                assert_eq!(err.message, format!("ALTER action {action} cannot be performed on relation \"v\""));
                assert_eq!(err.detail.as_deref(), Some("This operation is not supported for views."));
            }
            Ok(())
        })?;
        // System views must report 42809 WRONG_OBJECT_TYPE before IsSystemRelation (42501).
        let sys_view_oid = _env.resolve_relation(Some("pg_catalog"), "pg_views")?.oid;
        crate::testing::run(&mut kv, &_env, |t| {
            let err = t.set_rule_enabled(sys_view_oid, RETURN_RULE, b'D').unwrap_err();
            assert_eq!(err.sqlstate, SqlState::WRONG_OBJECT_TYPE);
            assert_eq!(err.message, "ALTER action DISABLE RULE cannot be performed on relation \"pg_views\"");
            assert_eq!(err.detail.as_deref(), Some("This operation is not supported for views."));
            Ok(())
        })?;
        Ok(())
    }
}
