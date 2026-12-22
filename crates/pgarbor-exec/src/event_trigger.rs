//! Firing event triggers around DDL (PG `commands/event_trigger.c`): `ddl_command_start` before the
//! command, `table_rewrite` before a rewrite, then `sql_drop` and `ddl_command_end` after it.
//!
//! While a command runs, `FRAME` collects what it created and dropped (`record_ddl`, called by the
//! DDL driver with the catalog before and after the statement). While an event fires, `FIRING` holds
//! that listing so `pg_event_trigger_dropped_objects()` and `pg_event_trigger_ddl_commands()` can
//! return it (`listing_rows`).

use std::cell::RefCell;

use pgarbor_catalog::ddl::event_trigger::tag_fires_event_triggers;
use pgarbor_catalog::ddl::ext_spec::{ExtDdl, ExtObjRef};
use pgarbor_catalog::ddl::spec::GrantTarget;
use pgarbor_catalog::model::{ObjClass, ObjectAddress};
use pgarbor_catalog::sysfuncs::info::{object_identity, ObjectIdentity};
use pgarbor_catalog::{CatalogEnv, DdlOutcome};
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_sql::ir::stmt::BoundStatement;
use pgarbor_types::array::Array;
use pgarbor_types::{oids, Datum};

use crate::context::ExecContext;
use crate::result::ExecResult;

/// The set-returning event trigger helpers (PG `pg_event_trigger_dropped_objects`, `pg_event_trigger_ddl_commands`).
pub(crate) const LISTING_FNS: &[&str] = pgarbor_types::func::EVENT_TRIGGER_LISTING_PROCS;

/// SQLSTATE `event_trigger_protocol_violated` (39P03), used by PG for misplaced listing calls.
const PROTOCOL_VIOLATED: SqlState = SqlState(*b"39P03");

/// One object of a listing: its address and identity, and for `ddl_command_end` its command tag.
struct Listed {
    addr: ObjectAddress,
    tag: String,
    ident: ObjectIdentity,
    /// The `original` and `normal` columns of a dropped object.
    original: bool,
    normal: bool,
    temporary: bool,
}

/// What a command or an event exposes through the listing functions.
#[derive(Default)]
struct Listing {
    /// `ddl_command_end`: the objects the command created that PG reports as commands.
    commands: Vec<Listed>,
    /// Set when `commands` cannot be listed completely for this command.
    commands_unsupported: bool,
    /// `table_rewrite`: the table about to be rewritten and PG's `AT_REWRITE_*` reason bits.
    rewrite: Option<(pgarbor_common::Oid, i32)>,
    /// `sql_drop`: the objects the command dropped, in deletion order.
    dropped: Vec<Listed>,
}

/// A command running under event triggers: its tag and the listing gathered so far.
struct Frame {
    tag: String,
    /// Whether the command itself dropped something (nested commands have their own frame).
    dropped_any: bool,
    listing: Listing,
}

thread_local! {
    /// The innermost command running under event triggers (its tag feeds `table_rewrite`).
    static FRAME: RefCell<Option<Frame>> = const { RefCell::new(None) };
    /// The event being fired, and its listing, for the listing functions.
    static FIRING: RefCell<Option<(String, Listing)>> = const { RefCell::new(None) };
}

/// The running command dropped something, so `sql_drop` fires after it.
pub(crate) fn note_drop() {
    FRAME.with(|f| {
        if let Some(frame) = f.borrow_mut().as_mut() {
            frame.dropped_any = true;
        }
    });
}

/// Roles, databases, tablespaces and event triggers themselves never fire event triggers.
fn excluded(addr: &ObjectAddress) -> bool {
    matches!(addr.class, ObjClass::Role | ObjClass::Database | ObjClass::Tablespace | ObjClass::EventTrigger)
}

/// The tag `stmt` fires event triggers under, if it does.
fn event_tag(stmt: &BoundStatement) -> Option<String> {
    use BoundStatement as S;
    let tag = match stmt {
        S::CreateTableAs(c) if c.select_into => "SELECT INTO".to_string(),
        S::CreateTableAs(_) => "CREATE TABLE AS".to_string(),
        S::Comment { addr, .. } if excluded(addr) => return None,
        S::Grant { specs, .. }
            if specs.iter().any(|s| match &s.target {
                GrantTarget::Object(a) => excluded(a),
                GrantTarget::Parameter(_) => true,
                _ => false,
            }) =>
        {
            return None
        }
        // Parameter privileges are shared by all databases, like roles.
        S::ParameterGrant(_) => return None,
        S::Ext(e) if matches!(&**e, ExtDdl::Comment { object: ExtObjRef::EventTrigger(_), .. }) => return None,
        other => other.tag(),
    };
    tag_fires_event_triggers(&tag).then_some(tag)
}

/// Objects PG reports as commands: relations, types and functions (not their columns or constraints).
fn is_command(addr: &ObjectAddress) -> bool {
    addr.sub_id == 0 && matches!(addr.class, ObjClass::Relation | ObjClass::Type | ObjClass::Proc)
}

/// Command tag of a created object by its `pg_identify_object` type word; the statement's own tag
/// when the word has no creating command of its own.
fn command_tag_for(type_word: &str, statement: &str) -> String {
    let tag = match type_word {
        "table" => "CREATE TABLE",
        "index" => "CREATE INDEX",
        "view" => "CREATE VIEW",
        "materialized view" => "CREATE MATERIALIZED VIEW",
        "sequence" => "CREATE SEQUENCE",
        "foreign table" => "CREATE FOREIGN TABLE",
        "function" => "CREATE FUNCTION",
        "procedure" => "CREATE PROCEDURE",
        "type" => "CREATE TYPE",
        "domain" => "CREATE DOMAIN",
        _ => return statement.to_string(),
    };
    tag.to_string()
}

/// Whether the created objects of a `tag` command are all the commands PG reports for it. ALTER,
/// GRANT, COMMENT and the other object kinds also report what they changed, which is not tracked;
/// a CREATE OR REPLACE creates nothing yet is still reported. DROP reports no command.
fn commands_listable(tag: &str, none_created: bool) -> bool {
    match tag {
        "CREATE TABLE" | "CREATE TABLE AS" | "SELECT INTO" | "CREATE INDEX" | "CREATE SEQUENCE"
        | "CREATE MATERIALIZED VIEW" | "CREATE TYPE" | "CREATE DOMAIN" => true,
        "CREATE VIEW" | "CREATE FUNCTION" | "CREATE PROCEDURE" => !none_created,
        _ => tag.starts_with("DROP "),
    }
}

fn dropped_object_is_temporary(before: &CatalogEnv, addr: &ObjectAddress, ident: &ObjectIdentity) -> bool {
    before.existing_temp_namespace().is_some_and(|temp| {
        ident.schema.as_deref().and_then(|name| before.explicit_namespace(name)) == Some(temp)
            || (addr.class == ObjClass::Namespace && addr.oid == temp)
            || (addr.class == ObjClass::Relation
                && before.snapshot().class_identity(addr.oid).is_some_and(|(ns, _, _)| ns == temp))
    })
}

/// The identity of `addr` as a listing reports it, and whether it is the session's temporary object.
/// PG names the session's temporary schema by its `pg_temp` alias in `schema_name`.
fn listed_identity(env: &CatalogEnv, addr: &ObjectAddress, dropped: bool) -> Result<Option<(ObjectIdentity, bool)>> {
    let Some(mut ident) = object_identity(env, addr)? else { return Ok(None) };
    // PG `EventTriggerSQLDropAddObject`: a dropped trigger, policy or column default reports the schema
    // of its table, which leads its address names.
    if dropped && matches!(addr.class, ObjClass::Trigger | ObjClass::Policy | ObjClass::AttrDefault) {
        ident.schema = ident.names.first().cloned();
    }
    let temporary = ident.schema.as_deref() == Some("pg_temp") || dropped_object_is_temporary(env, addr, &ident);
    if temporary && ident.schema.is_some() {
        ident.schema = Some("pg_temp".to_string());
    }
    Ok(Some((ident, temporary)))
}

/// Record what a DDL statement changed for the command running under event triggers. `before` is the
/// catalog the statement started from (dropped objects are described there) and `after` the one it
/// left (created objects are described there). Does nothing outside a command under event triggers.
pub(crate) fn record_ddl(before: &CatalogEnv, after: &CatalogEnv, outcome: &DdlOutcome) -> Result<()> {
    if FRAME.with(|f| f.borrow().is_none()) {
        return Ok(());
    }
    let mut dropped = Vec::new();
    for addr in &outcome.dropped {
        // Objects without a PG identity in this catalog are not listed.
        if let Some((ident, temporary)) = listed_identity(before, addr, true)? {
            let original = outcome.dropped_original.contains(addr);
            let normal = outcome.dropped_normal.contains(addr);
            dropped.push(Listed { addr: *addr, tag: String::new(), ident, original, normal, temporary });
        }
    }
    let mut created = Vec::new();
    for addr in outcome.created.iter().filter(|a| is_command(a)) {
        if let Some((ident, _)) = listed_identity(after, addr, false)? {
            created.push((*addr, ident));
        }
    }
    FRAME.with(|f| {
        let mut frame = f.borrow_mut();
        let Some(frame) = frame.as_mut() else { return };
        frame.listing.dropped.extend(dropped);
        for (addr, ident) in created {
            // The first command the statement creates carries the statement's tag (CREATE TABLE AS,
            // CREATE VIEW, ...); the objects it creates on the way carry their own creating command.
            let tag = if frame.listing.commands.is_empty() {
                frame.tag.clone()
            } else {
                command_tag_for(ident.type_word, &frame.tag)
            };
            frame.listing.commands.push(Listed { addr, tag, ident, original: false, normal: false, temporary: false });
        }
    });
    Ok(())
}

fn fire(cx: &mut ExecContext, event: &str, tag: &str, listing: Listing) -> Result<()> {
    let setting = |name: &str| cx.se.guc.get(name);
    if setting("event_triggers").is_some_and(|v| v == "off") {
        return Ok(());
    }
    let replica = setting("session_replication_role").is_some_and(|v| v == "replica");
    // The list is fixed before the first function runs, as in PG.
    let functions: Vec<_> = cx
        .se
        .env
        .snapshot()
        .event_triggers()
        .filter(|t| t.event == event)
        .filter(|t| match t.enabled {
            b'A' => true,
            b'R' => replica,
            b'O' => !replica,
            _ => false,
        })
        .filter(|t| t.tags.is_empty() || t.tags.iter().any(|x| x == tag))
        .map(|t| t.func)
        .collect();
    let outer = FIRING.with(|f| f.replace(Some((event.to_string(), listing))));
    let result = run_functions(cx, functions, event, tag);
    FIRING.with(|f| f.replace(outer));
    result
}

fn run_functions(cx: &mut ExecContext, functions: Vec<pgarbor_common::Oid>, event: &str, tag: &str) -> Result<()> {
    for oid in functions {
        let function = cx
            .se
            .env
            .snapshot()
            .function(oid)
            .cloned()
            .ok_or_else(|| PgError::internal(format!("cache lookup failed for function {oid}")))?;
        crate::plpgsql::call_event_trigger(cx, &function, event, tag)?;
    }
    Ok(())
}

/// Run `command`, firing the event triggers that apply to `stmt`.
pub(crate) fn around(
    cx: &mut ExecContext,
    stmt: &BoundStatement,
    command: impl FnOnce(&mut ExecContext) -> Result<ExecResult>,
) -> Result<ExecResult> {
    if cx.se.env.snapshot().event_triggers().next().is_none() {
        return command(cx);
    }
    let Some(tag) = event_tag(stmt) else { return command(cx) };
    fire(cx, "ddl_command_start", &tag, Listing::default())?;
    let frame = Frame { tag: tag.clone(), dropped_any: false, listing: Listing::default() };
    let outer = FRAME.with(|f| f.replace(Some(frame)));
    let result = command(cx);
    let (dropped_any, listing) = FRAME
        .with(|f| f.replace(outer))
        .map_or_else(|| (false, Listing::default()), |frame| (frame.dropped_any, frame.listing));
    let result = result?;
    let commands_unsupported = !commands_listable(&tag, listing.commands.is_empty());
    let Listing { commands, dropped, .. } = listing;
    if dropped_any {
        fire(cx, "sql_drop", &tag, Listing { dropped, ..Listing::default() })?;
    }
    fire(cx, "ddl_command_end", &tag, Listing { commands, commands_unsupported, ..Listing::default() })?;
    Ok(result)
}

/// A command is about to rewrite a table.
pub(crate) fn table_rewrite(cx: &mut ExecContext, table: pgarbor_common::Oid, reason: i32) -> Result<()> {
    match FRAME.with(|f| f.borrow().as_ref().map(|frame| frame.tag.clone())) {
        Some(tag) => fire(cx, "table_rewrite", &tag, Listing { rewrite: Some((table, reason)), ..Listing::default() }),
        None => Ok(()),
    }
}

fn opt_text(s: Option<String>) -> Datum {
    match s {
        Some(s) => Datum::Text(s),
        None => Datum::Null,
    }
}

fn text_array(items: Vec<String>) -> Datum {
    Datum::array(Array::from_vec(oids::TEXT, items.into_iter().map(Datum::Text).collect()))
}

/// One `pg_event_trigger_dropped_objects()` row (PG column order).
fn dropped_row(l: &Listed) -> Datum {
    Datum::Record(vec![
        Datum::Oid(l.addr.class.classid()),
        Datum::Oid(l.addr.oid),
        Datum::Int4(l.addr.sub_id),
        Datum::Bool(l.original),
        Datum::Bool(l.normal),
        Datum::Bool(l.temporary),
        Datum::text(l.ident.type_word),
        opt_text(l.ident.schema.clone()),
        opt_text(l.ident.name.clone()),
        Datum::Text(l.ident.identity.clone()),
        text_array(l.ident.names.clone()),
        text_array(l.ident.args.clone()),
    ])
}

/// One `pg_event_trigger_ddl_commands()` row (PG column order). The `command` column (a parse-tree
/// handle for deparsers) is not representable here and is NULL.
fn command_row(l: &Listed) -> Datum {
    Datum::Record(vec![
        Datum::Oid(l.addr.class.classid()),
        Datum::Oid(l.addr.oid),
        Datum::Int4(l.addr.sub_id),
        Datum::text(l.tag.as_str()),
        Datum::text(l.ident.type_word),
        opt_text(l.ident.schema.clone()),
        Datum::Text(l.ident.identity.clone()),
        Datum::Bool(false),
        Datum::Null,
    ])
}

/// `pg_event_trigger_table_rewrite_oid()` and `_reason()`, only inside a `table_rewrite` function.
pub(crate) fn rewrite_info(name: &str) -> Result<Datum> {
    let rewrite = FIRING.with(|f| f.borrow().as_ref().and_then(|(_, listing)| listing.rewrite));
    let Some((table, reason)) = rewrite else {
        let msg = format!("{name}() can only be called in a table_rewrite event trigger function");
        return Err(PgError::new(PROTOCOL_VIOLATED, msg));
    };
    Ok(if name == "pg_event_trigger_table_rewrite_oid" { Datum::Oid(table) } else { Datum::Int4(reason) })
}

/// Rows of a listing function called as `name`; errors outside the event that the function reads.
pub(crate) fn listing_rows(name: &str) -> Result<Vec<Datum>> {
    FIRING.with(|f| {
        let firing = f.borrow();
        if name == "pg_event_trigger_dropped_objects" {
            let Some((_, listing)) = firing.as_ref().filter(|(event, _)| event == "sql_drop") else {
                return Err(PgError::new(
                    PROTOCOL_VIOLATED,
                    format!("{name}() can only be called in a sql_drop event trigger function"),
                ));
            };
            return Ok(listing.dropped.iter().map(dropped_row).collect());
        }
        let Some((_, listing)) = firing.as_ref() else {
            return Err(PgError::new(
                PROTOCOL_VIOLATED,
                format!("{name}() can only be called in an event trigger function"),
            ));
        };
        if listing.commands_unsupported {
            return Err(PgError::unimplemented("EXE-35", format!("{name}() for this command")));
        }
        Ok(listing.commands.iter().map(command_row).collect())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn created_objects_carry_their_creating_command_tag() {
        assert_eq!(command_tag_for("index", "CREATE TABLE"), "CREATE INDEX");
        assert_eq!(command_tag_for("sequence", "CREATE TABLE"), "CREATE SEQUENCE");
        assert_eq!(command_tag_for("trigger", "CREATE TABLE"), "CREATE TABLE");
    }

    #[test]
    fn only_complete_command_listings_are_returned() {
        assert!(commands_listable("CREATE TABLE", false));
        assert!(commands_listable("DROP TABLE", true));
        assert!(!commands_listable("ALTER TABLE", true));
        assert!(!commands_listable("GRANT", true));
        assert!(!commands_listable("CREATE FUNCTION", true));
    }

    #[test]
    fn event_drop_listing_uses_actual_temp_namespace() -> Result<()> {
        use pgarbor_catalog::model::{CatalogObject, Namespace};
        use pgarbor_catalog::{CatalogSnapshot, SearchPath};
        let (env, oids) = pgarbor_catalog::testing::with_tables(&[
            ("temporary", &[("a", oids::INT4)]), ("ordinary", &[("a", oids::INT4)]),
        ])?;
        let mut data = env.snapshot().data().clone();
        for (oid, name) in [(50000, "pg_temp_3"), (50001, "pg_template")] {
            data.insert(CatalogObject::Namespace(Namespace { oid, name: name.into(), owner: 10, acl: None }));
        }
        for (table, ns) in oids.iter().zip([50000, 50001]) {
            let rel = data.relations.get_mut(table).expect("table");
            rel.namespace = ns;
        }
        let snap = CatalogSnapshot::build(env.snapshot().version(), data)?;
        let env = env.with_snapshot(snap).with_temp_namespace(50000, &SearchPath::default())?;
        for (oid, expected) in oids.into_iter().zip([true, false]) {
            let addr = ObjectAddress::relation(oid);
            let ident = object_identity(&env, &addr)?.expect("identity");
            assert_eq!(dropped_object_is_temporary(&env, &addr, &ident), expected);
            let (listed, temporary) = listed_identity(&env, &addr, true)?.expect("identity");
            assert_eq!(temporary, expected);
            let (schema, qualified) =
                if expected { ("pg_temp", "pg_temp.temporary") } else { ("pg_template", "pg_template.ordinary") };
            assert_eq!(listed.schema.as_deref(), Some(schema));
            assert_eq!(listed.identity, qualified);
            assert_eq!(listed.names.first().map(String::as_str), Some(schema));
        }
        Ok(())
    }

    #[test]
    fn listing_functions_refuse_outside_an_event() {
        assert!(listing_rows("pg_event_trigger_dropped_objects").is_err());
        assert!(listing_rows("pg_event_trigger_ddl_commands").is_err());
    }
}
