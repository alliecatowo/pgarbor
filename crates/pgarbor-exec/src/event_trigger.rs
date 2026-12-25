//! Firing event triggers around DDL (PG `commands/event_trigger.c`): `ddl_command_start` before the
//! command, `table_rewrite` before a rewrite, then `sql_drop` and `ddl_command_end` after it.
//!
//! While a command runs, `FRAME` collects what it created, wrote and dropped (`record_ddl`, called by
//! the DDL driver). When it is done, `event_commands` tells from the statement and its changes which
//! commands it amounts to. While an event fires, `FIRING` holds both listings so that
//! `pg_event_trigger_dropped_objects()` and `pg_event_trigger_ddl_commands()` can return them
//! (`listing_rows`).

use std::cell::{Cell, RefCell};

use pgarbor_catalog::ddl::event_trigger::tag_fires_event_triggers;
use pgarbor_catalog::ddl::ext_spec::{ExtDdl, ExtObjRef};
use pgarbor_catalog::ddl::spec::GrantTarget;
use pgarbor_catalog::model::{ObjClass, ObjectAddress, RelKind};
use pgarbor_catalog::sysfuncs::info::{object_identity, ObjectIdentity};
use pgarbor_catalog::{CatalogEnv, DdlOutcome};
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_sql::ir::stmt::BoundStatement;
use pgarbor_types::array::Array;
use pgarbor_types::{oids, Datum, TypeEnv};

use pgarbor_catalog::builtin::system_rels::relid;

use crate::context::ExecContext;
use crate::event_commands::{self, Changes, Command};
use crate::result::ExecResult;

/// The set-returning event trigger helpers (PG `pg_event_trigger_dropped_objects`, `pg_event_trigger_ddl_commands`).
pub(crate) const LISTING_FNS: &[&str] = pgarbor_types::func::EVENT_TRIGGER_LISTING_PROCS;

/// SQLSTATE `event_trigger_protocol_violated` (39P03), used by PG for misplaced listing calls.
const PROTOCOL_VIOLATED: SqlState = SqlState(*b"39P03");

/// One dropped object of a listing: its address and identity.
struct Listed {
    addr: ObjectAddress,
    ident: ObjectIdentity,
    /// The `original` and `normal` columns of a dropped object.
    original: bool,
    normal: bool,
    temporary: bool,
}

/// What a command or an event exposes through the listing functions.
struct Listing {
    /// The rows of `pg_event_trigger_ddl_commands()`; `None` if they are not known for this command.
    commands: Option<Vec<Datum>>,
    /// `table_rewrite`: the table about to be rewritten and PG's `AT_REWRITE_*` reason bits.
    rewrite: Option<(pgarbor_common::Oid, i32)>,
    /// `sql_drop`: the objects the command dropped, in deletion order.
    dropped: Vec<Listed>,
}

impl Default for Listing {
    fn default() -> Listing {
        Listing { commands: Some(Vec::new()), rewrite: None, dropped: Vec::new() }
    }
}

/// A command running under event triggers: its tag and what it did so far.
#[derive(Default)]
struct Frame {
    tag: String,
    /// Whether the command itself dropped something (nested commands have their own frame).
    dropped_any: bool,
    dropped: Vec<Listed>,
    changes: Changes,
    /// The commands of the parts that ran as statements of their own; `None` once one is not known.
    parts: Option<Vec<Command>>,
    /// An ALTER TABLE, which may rewrite tables while it runs, and the catalog it started from.
    alter: Option<(BoundStatement, CatalogEnv)>,
    /// The statement that runs next is a part of this command and fires no event triggers itself.
    in_part: bool,
}

thread_local! {
    /// The innermost command running under event triggers (its tag feeds `table_rewrite`).
    static FRAME: RefCell<Option<Frame>> = const { RefCell::new(None) };
    /// The event being fired, and its listing, for the listing functions.
    static FIRING: RefCell<Option<(String, Listing)>> = const { RefCell::new(None) };
    /// The script of an extension is running (PG `creating_extension`).
    static IN_EXTENSION: Cell<bool> = const { Cell::new(false) };
}

/// Run a statement of an extension's script.
pub(crate) fn in_extension<T>(run: impl FnOnce() -> T) -> T {
    let outer = IN_EXTENSION.with(|flag| flag.replace(true));
    let result = run();
    IN_EXTENSION.with(|flag| flag.set(outer));
    result
}

/// Run a statement as a part of the running command (an element of CREATE SCHEMA): it fires no event
/// triggers, and its commands are listed with those of the whole.
pub(crate) fn as_part<T>(run: impl FnOnce() -> T) -> T {
    let mark = |on: bool| {
        FRAME.with(|f| f.borrow_mut().as_mut().map(|frame| std::mem::replace(&mut frame.in_part, on)))
    };
    let outer = mark(true);
    let result = run();
    if let Some(outer) = outer {
        mark(outer);
    }
    result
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
    // PG names only whole objects here; `pg_identify_object` also names a column after its relation.
    if addr.sub_id != 0 {
        ident.name = None;
    }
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

fn return_rule(before: &CatalogEnv, addr: &ObjectAddress) -> Option<ObjectAddress> {
    let is_view = addr.class == ObjClass::Relation
        && addr.sub_id == 0
        && before.snapshot().relation(addr.oid).is_some_and(|r| matches!(r.kind, RelKind::View | RelKind::MatView));
    is_view.then(|| ObjectAddress::new(ObjClass::Rewrite, addr.oid))
}

/// Where the row types of `view` begin in `dropped` (its end if they are not there).
fn view_types_start(dropped: &[Listed], before: &CatalogEnv, view: pgarbor_common::Oid) -> usize {
    let row_type = before.snapshot().relation(view).map(|r| r.rowtype);
    let is_row_type = |l: &Listed| {
        l.addr.class == ObjClass::Type
            && before.type_info(l.addr.oid).is_some_and(|t| Some(t.oid) == row_type || Some(t.elem) == row_type)
    };
    dropped.iter().position(is_row_type).unwrap_or(dropped.len())
}

/// PG's composite type is the `pg_type` entry, which its relation depends on: the type is the object
/// a command names, and the listing reports it first.
fn lead_with_composite_types(before: &CatalogEnv, dropped: &mut [Listed]) {
    for i in 0..dropped.len() {
        let Some(rel) = dropped.get(i).filter(|l| l.addr.class == ObjClass::Relation && l.addr.sub_id == 0) else { continue };
        let rowtype = before
            .snapshot()
            .relation(rel.addr.oid)
            .filter(|r| r.kind == RelKind::CompositeType)
            .map(|r| r.rowtype);
        let Some(j) = dropped.iter().position(|l| l.addr.class == ObjClass::Type && Some(l.addr.oid) == rowtype) else {
            continue;
        };
        if j < i {
            let original = dropped.get(i).is_some_and(|l| l.original) || dropped.get(j).is_some_and(|l| l.original);
            let normal = dropped.get(i).is_some_and(|l| l.normal) || dropped.get(j).is_some_and(|l| l.normal);
            if let Some(l) = dropped.get_mut(i) {
                (l.original, l.normal) = (false, false);
            }
            if let Some(l) = dropped.get_mut(j) {
                (l.original, l.normal) = (original, normal);
            }
            dropped.swap(i, j);
        }
    }
}

/// Record what a DDL statement changed for the command running under event triggers. `before` is the
/// catalog the statement started from, where dropped objects are described. Does nothing outside a
/// command under event triggers.
pub(crate) fn record_ddl(before: &CatalogEnv, outcome: &DdlOutcome) -> Result<()> {
    if FRAME.with(|f| f.borrow().is_none()) {
        return Ok(());
    }
    let toast_of = |addr: &ObjectAddress| {
        (addr.class == ObjClass::Relation && addr.sub_id == 0)
            .then(|| before.snapshot().relation(addr.oid).and_then(|r| r.toast.clone()))
            .flatten()
    };
    let mut deferred_toast = std::collections::HashSet::new();
    for addr in &outcome.dropped {
        if let Some(toast) = toast_of(addr) {
            deferred_toast.insert(toast.table);
            deferred_toast.insert(toast.index);
        }
    }
    let mut dropped = Vec::new();
    for addr in &outcome.dropped {
        // TOAST tables and indexes owned by a dropped relation are emitted at that relation's slot
        // below, after its row types and `_RETURN` rule in PG's output order.
        if addr.class == ObjClass::Relation && addr.sub_id == 0 && deferred_toast.contains(&addr.oid) {
            continue;
        }
        // Objects without a PG identity in this catalog are not listed.
        if let Some((ident, temporary)) = listed_identity(before, addr, true)? {
            let original = outcome.dropped_original.contains(addr);
            let normal = outcome.dropped_normal.contains(addr);
            let at = view_types_start(&dropped, before, addr.oid);
            // A view's `_RETURN` rule goes with it: it is no object of its own in this catalog, and
            // shares the view's OID. PG removes it ahead of the view's row types.
            if let Some(rule) = return_rule(before, addr) {
                if let Some((ident, temporary)) = listed_identity(before, &rule, true)? {
                    dropped.insert(at, Listed { addr: rule, ident, original: false, normal, temporary });
                }
            }
            // PG `performDeletion`: output order is relation, rowtype, array_type, [_RETURN rule],
            // toast table, toast index. `dropped` is reversed on read, so insert toast before `at`.
            if let Some(toast) = toast_of(addr) {
                for oid in [toast.table, toast.index] {
                    let taddr = ObjectAddress::relation(oid);
                    if let Some((ident, temporary)) = listed_identity(before, &taddr, true)? {
                        dropped.insert(at, Listed { addr: taddr, ident, original: false, normal: false, temporary });
                    }
                }
            }
            dropped.push(Listed { addr: *addr, ident, original, normal, temporary });
        }
    }
    lead_with_composite_types(before, &mut dropped);
    FRAME.with(|f| {
        let mut frame = f.borrow_mut();
        let Some(frame) = frame.as_mut() else { return };
        frame.dropped.extend(dropped);
        frame.changes.created.extend(&outcome.created);
        frame.changes.written.extend(&outcome.written);
        frame.changes.revoked.extend(&outcome.revoked);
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

/// Run the `login` event triggers of the database, for a session that has just connected (PG
/// `EventTriggerOnLogin`).
pub fn fire_login(cx: &mut ExecContext) -> Result<()> {
    fire(cx, "login", "LOGIN", Listing::default())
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
    let is_part = FRAME.with(|f| f.borrow().as_ref().is_some_and(|frame| frame.in_part));
    if !is_part {
        fire(cx, "ddl_command_start", &tag, Listing::default())?;
    }
    let before = cx.se.env.clone();
    let alter = matches!(stmt, BoundStatement::AlterTable(_)).then(|| (stmt.clone(), before.clone()));
    let frame = Frame { tag: tag.clone(), parts: Some(Vec::new()), alter, ..Frame::default() };
    let outer = FRAME.with(|f| f.replace(Some(frame)));
    let result = command(cx);
    let frame = FRAME.with(|f| f.replace(outer)).unwrap_or_default();
    let result = result?;
    let commands = event_commands::of_statement(stmt, &tag, &frame.changes, &before, &cx.se.env)?;
    let commands = commands.zip(frame.parts).map(|(mut own, parts)| {
        own.extend(parts);
        own
    });
    if is_part {
        FRAME.with(|f| {
            if let Some(whole) = f.borrow_mut().as_mut() {
                whole.dropped_any |= frame.dropped_any;
                whole.dropped.extend(frame.dropped);
                whole.parts = whole.parts.take().zip(commands).map(|(mut all, more)| {
                    all.extend(more);
                    all
                });
            }
        });
        return Ok(result);
    }
    let rows = |env: &CatalogEnv| commands.as_deref().map(|c| command_rows(env, c)).transpose();
    if frame.dropped_any {
        let commands = rows(&cx.se.env)?;
        fire(cx, "sql_drop", &tag, Listing { dropped: frame.dropped, commands, ..Listing::default() })?;
    }
    let commands = rows(&cx.se.env)?;
    fire(cx, "ddl_command_end", &tag, Listing { commands, ..Listing::default() })?;
    Ok(result)
}

/// A command is about to rewrite a table.
pub(crate) fn table_rewrite(cx: &mut ExecContext, table: pgarbor_common::Oid, reason: i32) -> Result<()> {
    let after = cx.se.env.clone();
    let running = FRAME.with(|f| -> Result<Option<(String, Option<Vec<Command>>)>> {
        let frame = f.borrow();
        let Some(frame) = frame.as_ref() else { return Ok(None) };
        let commands = match &frame.alter {
            Some((stmt @ BoundStatement::AlterTable(alter), before)) => {
                event_commands::of_statement(stmt, &frame.tag, &frame.changes, before, &after)?
                    .map(|commands| event_commands::before_rewrite(commands, alter))
            }
            _ => None,
        };
        Ok(Some((frame.tag.clone(), commands)))
    })?;
    let Some((tag, commands)) = running else { return Ok(()) };
    let commands = commands.map(|c| command_rows(&after, &c)).transpose()?;
    fire(cx, "table_rewrite", &tag, Listing { rewrite: Some((table, reason)), commands, ..Listing::default() })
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
    Datum::record(vec![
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

/// The `pg_event_trigger_ddl_commands()` rows of `commands` (PG column order). Objects are described as
/// they are in `env`; one that is gone by then is left out. The `command` column (a parse-tree handle
/// for C functions, which has no text form in PG either) is NULL.
fn command_rows(env: &CatalogEnv, commands: &[Command]) -> Result<Vec<Datum>> {
    let in_extension = Datum::Bool(IN_EXTENSION.with(Cell::get));
    let mut rows = Vec::with_capacity(commands.len());
    for command in commands {
        let mut row = match command {
            Command::Object { addr, tag } => {
                let Some((ident, _)) = listed_identity(env, addr, false)? else { continue };
                vec![
                    Datum::Oid(addr.class.classid()),
                    Datum::Oid(addr.oid),
                    Datum::Int4(addr.sub_id),
                    Datum::text(tag.as_str()),
                    Datum::text(ident.type_word),
                    opt_text(ident.schema),
                    Datum::Text(ident.identity),
                ]
            }
            Command::LargeObject { oid, tag } => vec![
                Datum::Oid(relid::PG_LARGEOBJECT),
                Datum::Oid(*oid),
                Datum::Int4(0),
                Datum::text(tag.as_str()),
                Datum::text("large object"),
                Datum::Null,
                Datum::Text(oid.to_string()),
            ],
            Command::Privileges { revoke, objects } => {
                nameless(if *revoke { "REVOKE" } else { "GRANT" }, objects)
            }
            Command::DefaultPrivileges { objects } => nameless("ALTER DEFAULT PRIVILEGES", objects),
        };
        row.extend([in_extension.clone(), Datum::Null]);
        rows.push(Datum::record(row));
    }
    Ok(rows)
}

/// The leading columns of a command that names no object.
fn nameless(tag: &str, objects: &str) -> Vec<Datum> {
    vec![Datum::Null, Datum::Null, Datum::Null, Datum::text(tag), Datum::text(objects), Datum::Null, Datum::Null]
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
            // PG prepends each object as it removes it, so the listing runs against the removal order.
            return Ok(listing.dropped.iter().rev().map(dropped_row).collect());
        }
        let Some((_, listing)) = firing.as_ref() else {
            return Err(PgError::new(
                PROTOCOL_VIOLATED,
                format!("{name}() can only be called in an event trigger function"),
            ));
        };
        listing.commands.clone().ok_or_else(|| PgError::unimplemented("EXE-35", format!("{name}() for this command")))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
