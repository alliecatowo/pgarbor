//! Event triggers: PG `commands/event_trigger.c` (CREATE / ALTER / DROP) and the command-tag
//! properties of `tcop/cmdtaglist.h` that decide which statements can fire them.

use super::ext_operator::func_signature;
use super::ext_spec::{AlterExt, QName};
use crate::errors;
use crate::model::ext::{EventTrigger, ExtObject};
use crate::model::{ObjClass, ObjectAddress};
use crate::txn::CatalogTxn;
use crate::DropBehavior;
use pgarbor_common::{Oid, PgError, Result, SqlState};

const VERB_OBJECTS: &[&str] = &[
    "ACCESS METHOD", "AGGREGATE", "CAST", "COLLATION", "CONSTRAINT", "CONVERSION", "DOMAIN", "EXTENSION",
    "FOREIGN DATA WRAPPER", "FOREIGN TABLE", "FUNCTION", "INDEX", "LANGUAGE", "MATERIALIZED VIEW", "OPERATOR",
    "OPERATOR CLASS", "OPERATOR FAMILY", "POLICY", "PROCEDURE", "PUBLICATION", "ROUTINE", "RULE", "SCHEMA",
    "SEQUENCE", "SERVER", "STATISTICS", "SUBSCRIPTION", "TABLE", "TEXT SEARCH CONFIGURATION",
    "TEXT SEARCH DICTIONARY", "TEXT SEARCH PARSER", "TEXT SEARCH TEMPLATE", "TRANSFORM", "TRIGGER", "TYPE",
    "USER MAPPING", "VIEW",
];

/// Tags outside the CREATE/ALTER/DROP families that event triggers support.
const OTHER_SUPPORTED: &[&str] = &[
    "ALTER DEFAULT PRIVILEGES", "ALTER LARGE OBJECT", "COMMENT", "CREATE TABLE AS", "DROP OWNED", "GRANT",
    "IMPORT FOREIGN SCHEMA", "LOGIN", "REFRESH MATERIALIZED VIEW", "REINDEX", "REVOKE", "SECURITY LABEL",
    "SELECT INTO",
];

/// Known command tags that event triggers do not support.
const UNSUPPORTED: &[&str] = &[
    "ALTER DATABASE", "ALTER EVENT TRIGGER", "ALTER ROLE", "ALTER SYSTEM", "ALTER TABLESPACE", "ANALYZE",
    "BEGIN", "CALL", "CHECKPOINT", "CLOSE", "CLOSE CURSOR", "CLOSE CURSOR ALL", "CLUSTER", "COMMIT",
    "COMMIT PREPARED", "COPY", "COPY FROM", "CREATE DATABASE", "CREATE EVENT TRIGGER", "CREATE ROLE",
    "CREATE TABLESPACE", "DEALLOCATE", "DEALLOCATE ALL", "DECLARE CURSOR", "DELETE", "DISCARD", "DISCARD ALL",
    "DISCARD PLANS", "DISCARD SEQUENCES", "DISCARD TEMP", "DO", "DROP DATABASE", "DROP EVENT TRIGGER",
    "DROP ROLE", "DROP TABLESPACE", "EXECUTE", "EXPLAIN", "FETCH", "GRANT ROLE", "INSERT", "LISTEN", "LOAD",
    "LOCK TABLE", "MERGE", "MOVE", "NOTIFY", "PREPARE", "PREPARE TRANSACTION", "REASSIGN OWNED", "RELEASE",
    "RESET", "REVOKE ROLE", "ROLLBACK", "ROLLBACK PREPARED", "SAVEPOINT", "SELECT", "SELECT FOR KEY SHARE",
    "SELECT FOR NO KEY UPDATE", "SELECT FOR SHARE", "SELECT FOR UPDATE", "SET", "SET CONSTRAINTS", "SHOW",
    "START TRANSACTION", "TRUNCATE TABLE", "UNLISTEN", "UPDATE", "VACUUM",
];

/// Tags `table_rewrite` triggers may filter on.
const REWRITE_TAGS: &[&str] = &["ALTER MATERIALIZED VIEW", "ALTER TABLE", "ALTER TYPE"];

/// PG `command_tag_event_trigger_ok`.
pub fn tag_fires_event_triggers(tag: &str) -> bool {
    OTHER_SUPPORTED.contains(&tag)
        || ["CREATE ", "ALTER ", "DROP "]
            .iter()
            .any(|verb| tag.strip_prefix(verb).is_some_and(|object| VERB_OBJECTS.contains(&object)))
}

/// The upper-cased tag list of `WHEN TAG IN (...)`, validated for `event`.
fn check_tags(event: &str, values: &[String]) -> Result<Vec<String>> {
    let mut tags = Vec::with_capacity(values.len());
    for value in values {
        let tag = value.to_ascii_uppercase();
        let supported = tag_fires_event_triggers(&tag);
        if !supported && !UNSUPPORTED.contains(&tag.as_str()) {
            return Err(PgError::new(
                SqlState::SYNTAX_ERROR,
                format!("filter value \"{value}\" not recognized for filter variable \"tag\""),
            ));
        }
        let ok = if event == "table_rewrite" { REWRITE_TAGS.contains(&tag.as_str()) } else { supported };
        if !ok {
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!("event triggers are not supported for {value}"),
            ));
        }
        tags.push(tag);
    }
    Ok(tags)
}

fn does_not_exist(name: &str) -> PgError {
    PgError::new(SqlState::UNDEFINED_OBJECT, format!("event trigger \"{name}\" does not exist"))
}

fn already_exists(name: &str) -> PgError {
    PgError::new(SqlState::DUPLICATE_OBJECT, format!("event trigger \"{name}\" already exists"))
}

impl CatalogTxn<'_> {
    fn event_trigger_by_name(&mut self, name: &str) -> Result<Option<EventTrigger>> {
        Ok(self.snapshot()?.event_triggers().find(|t| t.name == name).cloned())
    }

    /// CREATE EVENT TRIGGER (`CreateEventTrigger`).
    pub fn create_event_trigger(
        &mut self,
        name: &str,
        event: &str,
        filters: &[(String, Vec<String>)],
        function: &QName,
    ) -> Result<()> {
        if !self.current_is_superuser_ext()? {
            return Err(PgError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                format!("permission denied to create event trigger \"{name}\""),
            )
            .with_hint("Must be superuser to create an event trigger."));
        }
        if !matches!(event, "ddl_command_start" | "ddl_command_end" | "sql_drop" | "login" | "table_rewrite") {
            return Err(PgError::new(SqlState::SYNTAX_ERROR, format!("unrecognized event name \"{event}\"")));
        }
        let mut values: Option<&[String]> = None;
        for (variable, list) in filters {
            if variable != "tag" {
                return Err(PgError::new(SqlState::SYNTAX_ERROR, format!("unrecognized filter variable \"{variable}\"")));
            }
            if values.replace(list).is_some() {
                return Err(PgError::new(
                    SqlState::SYNTAX_ERROR,
                    format!("filter variable \"{variable}\" specified more than once"),
                ));
            }
        }
        let tags = match values {
            Some(_) if event == "login" => {
                return Err(PgError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    "tag filtering is not supported for login event triggers",
                ));
            }
            Some(values) => check_tags(event, values)?,
            None => Vec::new(),
        };
        if self.event_trigger_by_name(name)?.is_some() {
            return Err(already_exists(name));
        }
        let env = self.env()?;
        let func = env
            .function_candidates(function.schema.as_deref(), &function.name)?
            .into_iter()
            .find(|c| c.arg_types.is_empty() && c.kind != pgarbor_types::catalog_data::ProcKind::Procedure)
            .map(|c| c.oid)
            .ok_or_else(|| errors::function_does_not_exist(&func_signature(&env, function, &[])))?;
        if super::ext_operator::func_rettype(&env, func) != pgarbor_types::oids::EVENT_TRIGGER {
            return Err(PgError::new(
                SqlState::INVALID_OBJECT_DEFINITION,
                format!("function {} must return type event_trigger", function.display()),
            ));
        }
        if event == "login" {
            return Err(PgError::unimplemented("CAT-EXT-03", "login event triggers"));
        }
        let oid = self.new_oid()?;
        let owner = self.current_user();
        let trigger = EventTrigger { oid, name: name.into(), event: event.into(), owner, func, enabled: b'O', tags };
        self.put_ext(ExtObject::EventTrigger(trigger))
    }

    /// The address of event trigger `name` (42704 when missing).
    pub fn event_trigger_address(&mut self, name: &str) -> Result<ObjectAddress> {
        let trigger = self.event_trigger_by_name(name)?.ok_or_else(|| does_not_exist(name))?;
        Ok(ObjectAddress::new(ObjClass::EventTrigger, trigger.oid))
    }

    /// ALTER EVENT TRIGGER: ENABLE / DISABLE (`enabled`), RENAME TO or OWNER TO (`action`).
    pub fn alter_event_trigger(&mut self, name: &str, enabled: Option<u8>, action: Option<&AlterExt>) -> Result<()> {
        let mut trigger = self.event_trigger_by_name(name)?.ok_or_else(|| does_not_exist(name))?;
        if !self.current_is_superuser_ext()? && trigger.owner != self.current_user() {
            return Err(errors::must_be_owner("event trigger", name));
        }
        if let Some(mode) = enabled {
            trigger.enabled = mode;
        }
        match action {
            Some(AlterExt::Rename(new_name)) => {
                if self.event_trigger_by_name(new_name)?.is_some() {
                    return Err(already_exists(new_name));
                }
                trigger.name = new_name.clone();
            }
            Some(AlterExt::Owner(owner)) => self.set_event_trigger_owner(&mut trigger, *owner)?,
            Some(AlterExt::SetSchema(_)) => return Err(PgError::internal("event triggers have no schema")),
            None => {}
        }
        self.put_ext(ExtObject::EventTrigger(trigger))
    }

    pub(super) fn set_event_trigger_owner(&mut self, trigger: &mut EventTrigger, owner: Oid) -> Result<()> {
        if trigger.owner != owner && !self.is_superuser(owner)? {
            return Err(PgError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                format!("permission denied to change owner of event trigger \"{}\"", trigger.name),
            )
            .with_hint("The owner of an event trigger must be a superuser."));
        }
        trigger.owner = owner;
        Ok(())
    }

    /// DROP EVENT TRIGGER.
    pub fn drop_event_triggers(&mut self, if_exists: bool, names: &[String], cascade: bool) -> Result<()> {
        let mut targets = Vec::new();
        for name in names {
            match self.event_trigger_by_name(name)? {
                Some(trigger) => {
                    if !self.current_is_superuser_ext()? && trigger.owner != self.current_user() {
                        return Err(errors::must_be_owner("event trigger", name));
                    }
                    targets.push(ObjectAddress::new(ObjClass::EventTrigger, trigger.oid));
                }
                None if if_exists => {
                    self.notice(PgError::notice(format!("event trigger \"{name}\" does not exist, skipping")));
                }
                None => return Err(does_not_exist(name)),
            }
        }
        if targets.is_empty() {
            return Ok(());
        }
        self.drop_objects(&targets, if cascade { DropBehavior::Cascade } else { DropBehavior::Restrict })
    }
}
