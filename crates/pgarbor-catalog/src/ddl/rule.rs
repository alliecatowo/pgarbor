//! CREATE [OR REPLACE] / ALTER .. RENAME / DROP RULE (catalog side). PG reference: `rewriteDefine.c`,
//! `rewriteRemove.c`. A user rule lives in its relation's `Relation::rules`; the `_RETURN` rule of a
//! view is the view definition itself.
use crate::errors;
use crate::model::{ObjClass, ObjectAddress, RelKind, Relation, Rule, StoredExpr};
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState, FIRST_NORMAL_OID};
use pgarbor_types::text::format::quote_identifier;

/// Name of the ON SELECT rule of a view.
pub const RETURN_RULE: &str = "_RETURN";

fn duplicate(name: &str, table: &str) -> PgError {
    PgError::new(SqlState::DUPLICATE_OBJECT, format!("rule \"{name}\" for relation \"{table}\" already exists"))
}

/// 42704 `rule "r" for relation "t" does not exist`.
pub fn missing_rule(name: &str, table: &str) -> PgError {
    PgError::new(SqlState::UNDEFINED_OBJECT, format!("rule \"{name}\" for relation \"{table}\" does not exist"))
}

/// What a rename changes that stored rule text spells out.
pub(crate) enum Renamed<'a> {
    Column { table: Oid, attnum: i16 },
    Relation { schema: &'a str, name: &'a str },
    Schema { name: &'a str },
    /// A function or type, renamed or moved.
    Object(ObjectAddress),
}

impl<'a> CatalogTxn<'a> {
    /// Rule conditions and actions are stored as text, which a rename would leave pointing at the old
    /// name (or at another object that takes it). PG follows the rename; until the text is rewritten the
    /// rename is refused.
    pub(crate) fn require_no_rule_names(&mut self, renamed: Renamed<'_>) -> Result<()> {
        let snap = self.snapshot()?;
        let needle = match renamed {
            Renamed::Column { .. } | Renamed::Object(_) => None,
            Renamed::Relation { schema, name } => {
                Some(format!("{}.{}", quote_identifier(schema)?, quote_identifier(name)?))
            }
            Renamed::Schema { name } => Some(format!("{}.", quote_identifier(name)?)),
        };
        let used = snap.user_relations().into_iter().flat_map(|r| r.rules.iter()).any(|rule| match &renamed {
            Renamed::Column { table, attnum } => rule.depends_on.contains(&ObjectAddress::column(*table, *attnum)),
            Renamed::Object(addr) => rule.depends_on.contains(addr),
            _ => needle.as_deref().is_some_and(|n| {
                rule.exec_qual.iter().chain(rule.exec_actions.iter()).any(|text| text.contains(n))
            }),
        });
        if used {
            return Err(PgError::unimplemented("SQL-28", "renaming an object that a rule refers to"));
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
}
