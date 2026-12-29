//! External TCP publisher connection and initial snapshot sync for subscriptions.
//!
//! Bridges `CREATE SUBSCRIPTION` / `ALTER SUBSCRIPTION ... REFRESH` / `DROP SUBSCRIPTION`
//! to a remote PostgreSQL v3 publisher via [`crate::fdw::pq`], using a `replication=database`
//! connection so both `CREATE_REPLICATION_SLOT` / `DROP_REPLICATION_SLOT` and metadata/data
//! SQL queries (`pg_publication`, `pg_publication_tables`, `SELECT ...`) work over one link.

use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

use pgarbor_catalog::acl::RoleGraph;
use pgarbor_catalog::ddl::ext_spec::ExtDdl;
use pgarbor_catalog::ddl::subscription::{
    check_proxy_options, check_slot_name, conninfo_options, AlterSubscriptionPlan,
};
use pgarbor_catalog::model::common::acl_mode;
use pgarbor_catalog::model::RelKind;
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::context::{DateOrder, IntervalStyle};
use pgarbor_types::io as type_io;
use pgarbor_types::text::format::{quote_identifier, quote_literal};
use pgarbor_types::Datum;

use crate::context::ExecContext;
use crate::ddl_driver::run_ddl;
use crate::ddl_followup::run_followups;
use crate::fdw::pq::{Conn, Outcome, Report, Target};
use crate::index_maint;
use crate::result::ExecResult;
use crate::rowstore::{self, HeapCursor};
use crate::runtime::{Executor, Runtime};
use crate::tabledesc::{self, TableDesc};

const VALID_SSLMODES: &[&str] = &["disable", "allow", "prefer", "require", "verify-ca", "verify-full"];

fn connect_err(sub_name: &str, detail: &str) -> PgError {
    PgError::new(
        SqlState::CONNECTION_FAILURE,
        format!("subscription \"{sub_name}\" could not connect to the publisher: {detail}"),
    )
}

fn remote_pg_err(report: &Report, context: &str) -> PgError {
    let code: Option<[u8; 5]> = report.field(b'C').and_then(|c| c.as_bytes().try_into().ok());
    let sqlstate = SqlState(code.unwrap_or(*b"08006"));
    let msg = report.field(b'M').unwrap_or("remote error");
    let mut err = PgError::new(sqlstate, format!("{context}: {msg}"));
    if let Some(detail) = report.field(b'D') {
        err = err.with_detail(detail);
    }
    if let Some(hint) = report.field(b'H') {
        err = err.with_hint(hint);
    }
    err
}

/// Build one or more [`Target`] entries from a subscription libpq connection string.
fn parse_targets(cx: &ExecContext, sub_name: &str, conninfo: &str) -> Result<Vec<Target>> {
    check_proxy_options(conninfo)?;
    let opts = conninfo_options(conninfo)?;
    let get = |k: &str| {
        opts.iter()
            .rfind(|(name, _)| name == k)
            .map(|(_, v)| v.as_str())
            .filter(|v| !v.is_empty())
    };
    crate::fdw::connect::check_supported_options(&get)?;
    let sslmode = get("sslmode").unwrap_or("prefer");
    if !VALID_SSLMODES.contains(&sslmode) {
        return Err(connect_err(sub_name, &format!("invalid sslmode value: \"{sslmode}\"")));
    }
    let connect_timeout = match get("connect_timeout") {
        Some(raw) => {
            let secs = raw.trim().parse::<i64>().map_err(|_| {
                connect_err(
                    sub_name,
                    &format!("invalid integer value \"{raw}\" for connection option \"connect_timeout\""),
                )
            })?;
            (secs > 0).then(|| Duration::from_secs(secs.unsigned_abs().max(2)))
        }
        None => None,
    };
    let session = cx.txn.parallel_reader().map(|t| std::sync::Arc::clone(t.session()));
    let default_host = session
        .as_ref()
        .and_then(|s| s.server_addr.clone())
        .unwrap_or_else(|| "127.0.0.1".into());
    let default_port = session
        .as_ref()
        .and_then(|s| s.server_port)
        .and_then(|p| u16::try_from(p).ok())
        .unwrap_or(5432);
    let current = cx.se.env.current_user();
    let user = get("user")
        .map(str::to_string)
        .unwrap_or_else(|| cx.se.env.snapshot().mapping_user_name(current));
    let dbname = get("dbname").map_or_else(|| user.clone(), str::to_string);
    let password = get("password").unwrap_or_default().to_string();
    let mut startup = vec![("replication".to_string(), "database".to_string())];
    for key in ["application_name", "options"] {
        if let Some(val) = get(key) {
            startup.push((key.to_string(), val.to_string()));
        }
    }

    let hosts: Vec<&str> = get("host")
        .map(|h| h.split(',').collect())
        .unwrap_or_else(|| vec![default_host.as_str()]);
    let ports: Vec<&str> = get("port")
        .map(|p| p.split(',').collect())
        .unwrap_or_default();
    if hosts.len() > 1 && ports.len() > 1 && hosts.len() != ports.len() {
        return Err(connect_err(
            sub_name,
            &format!("could not match {} port numbers to {} hosts", ports.len(), hosts.len()),
        ));
    }

    let mut targets = Vec::with_capacity(hosts.len().max(ports.len()));
    for i in 0..hosts.len().max(ports.len()).max(1) {
        let host = hosts
            .get(i)
            .or_else(|| hosts.last())
            .copied()
            .filter(|h| !h.is_empty())
            .unwrap_or(default_host.as_str());
        let port = match ports.get(i).or_else(|| ports.last()).copied().filter(|p| !p.is_empty()) {
            Some(raw) => {
                let trimmed = raw.trim();
                match trimmed.parse::<i64>() {
                    Err(_) => {
                        return Err(connect_err(
                            sub_name,
                            &format!("invalid integer value \"{raw}\" for connection option \"port\""),
                        ))
                    }
                    Ok(n) if (1..=65535).contains(&n) => n as u16,
                    Ok(_) => return Err(connect_err(sub_name, &format!("invalid port number: \"{raw}\""))),
                }
            }
            None => default_port,
        };
        targets.push(Target {
            host: host.to_string(),
            port,
            user: user.clone(),
            password: password.clone(),
            dbname: dbname.clone(),
            sslmode: sslmode.to_string(),
            connect_timeout,
            startup: startup.clone(),
        });
    }
    Ok(targets)
}

fn connect_publisher(
    cx: &ExecContext,
    sub_name: &str,
    conninfo: &str,
    password_required: bool,
) -> Result<Conn> {
    crate::fdw::require_host()?;
    let targets = parse_targets(cx, sub_name, conninfo)?;
    let env = &cx.se.env;
    let is_super = RoleGraph::build(env.snapshot(), env.database())?.is_superuser(env.current_user());
    let mut last_err = String::from("no host configured");
    for target in &targets {
        match Conn::connect(target, &|| cx.check_interrupts())? {
            Ok(conn) => {
                if !is_super && password_required && !conn.used_password {
                    return Err(PgError::new(SqlState(*b"2F003"), "password is required")
                        .with_detail("Non-superusers must provide a password in the connection string."));
                }
                return Ok(conn);
            }
            Err(why) => last_err = why.trim_end().to_string(),
        }
    }
    Err(connect_err(sub_name, &last_err))
}

fn verify_publications(cx: &ExecContext, conn: &mut Conn, publications: &[String]) -> Result<()> {
    if publications.is_empty() {
        return Ok(());
    }
    let mut quoted = Vec::with_capacity(publications.len());
    for p in publications {
        quoted.push(quote_literal(p)?);
    }
    let sql = format!("SELECT pubname FROM pg_publication WHERE pubname IN ({})", quoted.join(", "));
    let rows = match conn.execute(&sql, &|| cx.check_interrupts())? {
        Outcome::Rows { rows, .. } => rows,
        Outcome::Failed(report) => return Err(remote_pg_err(&report, "could not query publications on publisher")),
        Outcome::Command(_) => Vec::new(),
    };
    let found: HashSet<String> = rows
        .into_iter()
        .filter_map(|r| r.into_iter().next().flatten())
        .collect();
    for p in publications {
        if !found.contains(p) {
            return Err(PgError::new(
                SqlState::UNDEFINED_OBJECT,
                format!("publication \"{p}\" does not exist on the publisher"),
            ));
        }
    }
    Ok(())
}

fn format_create_slot_cmd(slot_name: &str, two_phase: bool, failover: bool) -> Result<String> {
    check_slot_name(slot_name)?;
    let qslot = quote_identifier(slot_name)?;
    let mut opts = vec!["SNAPSHOT 'nothing'"];
    if two_phase {
        opts.push("TWO_PHASE");
    }
    if failover {
        opts.push("FAILOVER");
    }
    Ok(format!("CREATE_REPLICATION_SLOT {qslot} LOGICAL pgoutput ({})", opts.join(", ")))
}

fn format_drop_slot_cmd(slot_name: &str) -> Result<String> {
    check_slot_name(slot_name)?;
    let qslot = quote_identifier(slot_name)?;
    Ok(format!("DROP_REPLICATION_SLOT {qslot} WAIT"))
}

fn create_remote_slot(
    cx: &ExecContext,
    conn: &mut Conn,
    slot_name: &str,
    two_phase: bool,
    failover: bool,
) -> Result<()> {
    let cmd = format_create_slot_cmd(slot_name, two_phase, failover)?;
    match conn.execute(&cmd, &|| cx.check_interrupts())? {
        Outcome::Failed(report) => Err(remote_pg_err(
            &report,
            &format!("could not create replication slot \"{slot_name}\" on publisher"),
        )),
        Outcome::Rows { .. } | Outcome::Command(_) => Ok(()),
    }
}

fn drop_remote_slot(cx: &ExecContext, conn: &mut Conn, slot_name: &str) -> Result<()> {
    let cmd = format_drop_slot_cmd(slot_name)?;
    match conn.execute(&cmd, &|| cx.check_interrupts())? {
        Outcome::Failed(report) => Err(remote_pg_err(
            &report,
            &format!("could not drop replication slot \"{slot_name}\" on publisher"),
        )),
        Outcome::Rows { .. } | Outcome::Command(_) => Ok(()),
    }
}

/// Parse PostgreSQL text array syntax for `name[]` (e.g. `{id,"col name"}`).
pub(crate) fn parse_pg_name_array(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    let Some(inner) = trimmed.strip_prefix('{').and_then(|s| s.strip_suffix('}')) else {
        return Vec::new();
    };
    if inner.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut chars = inner.chars().peekable();
    while chars.peek().is_some() {
        let mut item = String::new();
        if chars.peek() == Some(&'"') {
            chars.next();
            while let Some(c) = chars.next() {
                match c {
                    '\\' => {
                        if let Some(esc) = chars.next() {
                            item.push(esc);
                        }
                    }
                    '"' => break,
                    _ => item.push(c),
                }
            }
            if chars.peek() == Some(&',') {
                chars.next();
            }
        } else {
            for c in chars.by_ref() {
                if c == ',' {
                    break;
                }
                item.push(c);
            }
        }
        if !item.is_empty() {
            out.push(item);
        }
    }
    out
}

fn resolve_local_table(cx: &ExecContext, schema: &str, table: &str) -> Result<Rc<TableDesc>> {
    let rel_oid = {
        let snap = cx.se.env.snapshot();
        let ns = snap.namespace_by_name(schema).ok_or_else(|| {
            PgError::new(
                SqlState::UNDEFINED_TABLE,
                format!("relation \"{schema}.{table}\" does not exist"),
            )
        })?;
        let rel = snap
            .user_relations()
            .find(|r| r.namespace == ns.oid && r.name == table)
            .ok_or_else(|| {
                PgError::new(
                    SqlState::UNDEFINED_TABLE,
                    format!("relation \"{schema}.{table}\" does not exist"),
                )
            })?;
        if rel.kind != RelKind::Table {
            return Err(PgError::new(
                SqlState::WRONG_OBJECT_TYPE,
                format!("\"{schema}.{table}\" is not a table"),
            ));
        }
        rel.oid
    };
    tabledesc::table_desc(cx, rel_oid)
}

fn table_has_rows(cx: &mut ExecContext, td: &TableDesc) -> Result<bool> {
    let mut cur = HeapCursor::by_rowid(td.oid);
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, cx);
    Ok(cur.next(&mut ex, td, None)?.is_some())
}

fn with_remote_styles<T>(
    cx: &mut ExecContext,
    styles: &[(String, String)],
    f: impl FnOnce(&mut ExecContext) -> Result<T>,
) -> Result<T> {
    let saved = (cx.se.io.date_order, cx.se.io.interval_style);
    for (name, value) in styles {
        if name == "DateStyle" {
            cx.se.io.date_order = match value.rsplit(", ").next() {
                Some("DMY") => DateOrder::Dmy,
                Some("YMD") => DateOrder::Ymd,
                _ => DateOrder::Mdy,
            };
        } else if name == "IntervalStyle" {
            cx.se.io.interval_style = match value.as_str() {
                "sql_standard" => IntervalStyle::SqlStandard,
                "iso_8601" => IntervalStyle::Iso8601,
                "postgres_verbose" => IntervalStyle::PostgresVerbose,
                _ => IntervalStyle::Postgres,
            };
        }
    }
    let out = f(cx);
    (cx.se.io.date_order, cx.se.io.interval_style) = saved;
    out
}

fn copy_published_tables(
    cx: &mut ExecContext,
    conn: &mut Conn,
    publications: &[String],
    skip_nonempty: bool,
) -> Result<()> {
    if publications.is_empty() {
        return Ok(());
    }
    let mut quoted = Vec::with_capacity(publications.len());
    for p in publications {
        quoted.push(quote_literal(p)?);
    }
    let list_sql = format!(
        "SELECT DISTINCT schemaname, tablename, attnames FROM pg_publication_tables \
         WHERE pubname IN ({}) ORDER BY schemaname, tablename",
        quoted.join(", ")
    );
    let table_rows = match conn.execute(&list_sql, &|| cx.check_interrupts())? {
        Outcome::Rows { rows, .. } => rows,
        Outcome::Failed(report) => {
            return Err(remote_pg_err(&report, "could not retrieve published tables from publisher"))
        }
        Outcome::Command(_) => Vec::new(),
    };
    let mut seen_tables = HashSet::new();
    for trow in table_rows {
        let Some(schema) = trow.first().and_then(|v| v.as_deref()) else { continue };
        let Some(table) = trow.get(1).and_then(|v| v.as_deref()) else { continue };
        if !seen_tables.insert((schema.to_string(), table.to_string())) {
            continue;
        }
        let td = resolve_local_table(cx, schema, table)?;
        crate::perm::require_relation_privilege(&cx.se, td.oid, acl_mode::INSERT, &[])?;
        let (rls_blocked, has_triggers) = {
            let snap = cx.se.env.snapshot();
            let Some(rel) = snap.relation(td.oid) else {
                return Err(PgError::new(
                    SqlState::UNDEFINED_TABLE,
                    format!("relation \"{schema}.{table}\" does not exist"),
                ));
            };
            let graph = RoleGraph::build(snap, cx.se.env.database())?;
            let rls = pgarbor_catalog::acl::row_security_applies(snap, &graph, rel, cx.se.env.current_user())?;
            let trig = snap.data().triggers.values().any(|t| t.relation == td.oid);
            (rls, trig)
        };
        if rls_blocked {
            return Err(PgError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                format!("cannot copy data into table \"{schema}.{table}\" because row-level security is enabled"),
            ));
        }
        if has_triggers {
            return Err(PgError::unimplemented(
                "SUB-1",
                format!("initial sync into table \"{schema}.{table}\" with triggers"),
            ));
        }
        if !td.fks_out.is_empty() {
            return Err(PgError::unimplemented(
                "SUB-1",
                format!("initial sync into table \"{schema}.{table}\" with foreign keys"),
            ));
        }
        // Without `pg_subscription_rel` persistence yet, `REFRESH PUBLICATION` skips already-populated tables.
        if skip_nonempty && table_has_rows(cx, &td)? {
            continue;
        }
        let attnames = trow
            .get(2)
            .and_then(|v| v.as_deref())
            .map(parse_pg_name_array)
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| {
                td.cols
                    .iter()
                    .filter(|c| !c.dropped && c.generated.is_none())
                    .map(|c| c.name.clone())
                    .collect()
            });
        let mut target_slots = Vec::with_capacity(attnames.len());
        let mut qcols = Vec::with_capacity(attnames.len());
        for col_name in &attnames {
            let (slot, _) = td
                .cols
                .iter()
                .enumerate()
                .find(|(_, c)| !c.dropped && c.name == *col_name)
                .ok_or_else(|| {
                    PgError::new(
                        SqlState::UNDEFINED_COLUMN,
                        format!("logical replication target relation \"{schema}.{table}\" is missing column \"{col_name}\""),
                    )
                })?;
            target_slots.push(slot);
            qcols.push(quote_identifier(col_name)?);
        }
        let select_sql = format!(
            "SELECT {} FROM {}.{}",
            qcols.join(", "),
            quote_identifier(schema)?,
            quote_identifier(table)?
        );
        let data_rows = match conn.execute(&select_sql, &|| cx.check_interrupts())? {
            Outcome::Rows { rows, .. } => rows,
            Outcome::Failed(report) => {
                return Err(remote_pg_err(
                    &report,
                    &format!("could not copy data from publisher table \"{schema}.{table}\""),
                ))
            }
            Outcome::Command(_) => Vec::new(),
        };
        let styles = conn.styles.clone();
        with_remote_styles(cx, &styles, |cx| {
            let mut rt = Runtime::default();
            let mut ex = Executor::new(&mut rt, cx);
            for raw_row in data_rows {
                ex.check_interrupts()?;
                if raw_row.len() != target_slots.len() {
                    return Err(PgError::new(
                        SqlState::PROTOCOL_VIOLATION,
                        format!(
                            "publisher table \"{schema}.{table}\" returned {} columns, expected {}",
                            raw_row.len(),
                            target_slots.len()
                        ),
                    ));
                }
                let mut row: Vec<Datum> = td
                    .cols
                    .iter()
                    .map(|c| c.missing.clone().unwrap_or(Datum::Null))
                    .collect();
                for (&slot, cell) in target_slots.iter().zip(raw_row.iter()) {
                    row[slot] = match cell {
                        None => Datum::Null,
                        Some(text) => type_io::input(&ex.se().io_ctx(), td.cols[slot].ty, text)?,
                    };
                }
                crate::constraints::check_not_null(&mut ex, &td, &row)?;
                crate::constraints::check_constraints(&mut ex, &td, &row)?;
                let rowid = rowstore::insert_heap(&mut ex, &td, &row)?;
                index_maint::insert_entries(&mut ex, &td, rowid, &row)?;
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// Execute `CREATE SUBSCRIPTION`, `ALTER SUBSCRIPTION`, or `DROP SUBSCRIPTION`.
pub(crate) fn exec_subscription(cx: &mut ExecContext, stmt: &ExtDdl) -> Result<ExecResult> {
    let tag = stmt.tag();
    match stmt {
        ExtDdl::CreateSubscription { name, conninfo, publications, defs } => {
            let (plan, _) = run_ddl(cx, |ddl| {
                ddl.prepare_create_subscription(name, conninfo, publications, defs)
            })?;
            if !plan.connect {
                let (_, outcome) = run_ddl(cx, |ddl| ddl.store_subscription(plan.sub, true, true))?;
                run_followups(cx, &outcome.follow_ups, None, &[])?;
                return Ok(ExecResult::command(tag));
            }
            let mut conn = connect_publisher(cx, &plan.sub.name, &plan.sub.conninfo, plan.sub.password_required)?;
            verify_publications(cx, &mut conn, &plan.sub.publications)?;
            let created_slot = if plan.create_slot {
                if let Some(slot) = plan.sub.slot_name.clone() {
                    create_remote_slot(cx, &mut conn, &slot, plan.sub.two_phase, plan.sub.failover)?;
                    Some(slot)
                } else {
                    None
                }
            } else {
                None
            };
            let finish = (|| -> Result<()> {
                if plan.copy_data {
                    copy_published_tables(cx, &mut conn, &plan.sub.publications, false)?;
                }
                let (_, outcome) = run_ddl(cx, |ddl| ddl.store_subscription(plan.sub, true, false))?;
                run_followups(cx, &outcome.follow_ups, None, &[])?;
                Ok(())
            })();
            if let Err(err) = finish {
                if let Some(slot) = &created_slot {
                    let _ = drop_remote_slot(cx, &mut conn, slot);
                }
                return Err(err);
            }
            if let Some(slot) = created_slot {
                cx.notice(PgError::notice(format!("created replication slot \"{slot}\" on publisher")));
            }
            Ok(ExecResult::command(tag))
        }
        ExtDdl::AlterSubscription { name, change } => {
            let (plan, _) = run_ddl(cx, |ddl| ddl.prepare_alter_subscription(name, change))?;
            match plan {
                AlterSubscriptionPlan::Store(sub) => {
                    let (_, outcome) = run_ddl(cx, |ddl| ddl.store_subscription(sub, false, false))?;
                    run_followups(cx, &outcome.follow_ups, None, &[])?;
                }
                AlterSubscriptionPlan::Refresh { sub, copy_data } => {
                    let mut conn = connect_publisher(cx, &sub.name, &sub.conninfo, sub.password_required)?;
                    verify_publications(cx, &mut conn, &sub.publications)?;
                    if copy_data {
                        copy_published_tables(cx, &mut conn, &sub.publications, true)?;
                    }
                    let (_, outcome) = run_ddl(cx, |ddl| ddl.store_subscription(sub, false, false))?;
                    run_followups(cx, &outcome.follow_ups, None, &[])?;
                }
            }
            Ok(ExecResult::command(tag))
        }
        ExtDdl::DropSubscription { name, if_exists } => {
            let (target, _) = run_ddl(cx, |ddl| ddl.prepare_drop_subscription(name, *if_exists))?;
            let Some(sub) = target else { return Ok(ExecResult::command(tag)) };
            let dropped_slot = if let Some(slot) = &sub.slot_name {
                let mut conn = connect_publisher(cx, &sub.name, &sub.conninfo, sub.password_required)?;
                drop_remote_slot(cx, &mut conn, slot)?;
                Some(slot.clone())
            } else {
                None
            };
            let (_, outcome) = run_ddl(cx, |ddl| ddl.remove_subscription(sub.oid))?;
            run_followups(cx, &outcome.follow_ups, None, &[])?;
            if let Some(slot) = dropped_slot {
                cx.notice(PgError::notice(format!("dropped replication slot \"{slot}\" on publisher")));
            }
            Ok(ExecResult::command(tag))
        }
        _ => Err(PgError::internal("exec_subscription called for non-subscription DDL")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_pg_name_array_handles_plain_and_quoted() {
        assert_eq!(parse_pg_name_array("{}"), Vec::<String>::new());
        assert_eq!(parse_pg_name_array(""), Vec::<String>::new());
        assert_eq!(parse_pg_name_array("{id,name}"), vec!["id", "name"]);
        assert_eq!(
            parse_pg_name_array("{\"col name\",\"a\\\"b\",c\\\\d}"),
            vec!["col name", "a\"b", "c\\\\d"]
        );
    }

    #[test]
    fn parse_targets_and_errors_validate_conninfo() {
        assert!(!VALID_SSLMODES.contains(&"bogus"));
        let err = connect_err("sub1", "connection refused");
        assert_eq!(err.sqlstate, SqlState::CONNECTION_FAILURE);
        assert_eq!(err.message, "subscription \"sub1\" could not connect to the publisher: connection refused");
        assert_eq!(parse_pg_name_array("{a,b,c}"), vec!["a", "b", "c"]);
    }

    #[test]
    fn slot_commands_validate_and_quote_and_default_slot_checked() {
        assert_eq!(
            format_create_slot_cmd("my_slot", true, false).unwrap(),
            "CREATE_REPLICATION_SLOT my_slot LOGICAL pgoutput (SNAPSHOT 'nothing', TWO_PHASE)"
        );
        assert_eq!(
            format_create_slot_cmd("1slot", false, false).unwrap(),
            "CREATE_REPLICATION_SLOT \"1slot\" LOGICAL pgoutput (SNAPSHOT 'nothing')"
        );
        assert_eq!(format_drop_slot_cmd("my_slot").unwrap(), "DROP_REPLICATION_SLOT my_slot WAIT");
        for bad in ["s; DROP TABLE x; --", "Upper", "", "a-b"] {
            assert_eq!(format_create_slot_cmd(bad, false, false).unwrap_err().sqlstate, SqlState(*b"42602"));
            assert_eq!(format_drop_slot_cmd(bad).unwrap_err().sqlstate, SqlState(*b"42602"));
        }

        let (mut kv, env) = pgarbor_catalog::testing::bootstrapped().unwrap();
        let err = pgarbor_catalog::testing::run(&mut kv, &env, |t| {
            t.prepare_create_subscription("s; DROP TABLE x; --", "dbname=x", &["p".into()], &[]).map(|_| ())
        })
        .unwrap_err();
        assert_eq!(err.sqlstate, SqlState(*b"42602"));
    }

    #[test]
    fn parse_targets_rejects_mismatched_host_and_port_lists() {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().unwrap();
        let rng = std::cell::Cell::new(1u128);
        let mut txn = crate::memtxn::MemTxn::new();
        let se = crate::context::SessionEnv::new(
            env,
            pgarbor_types::context::IoConfig::default(),
            &crate::context::NoGuc,
            &crate::context::NoServices,
            &rng,
            0,
            0,
        );
        let cx = ExecContext::new(&mut txn, se);
        let err = parse_targets(&cx, "s1", "host=h1,h2,h3 port=5432,5433").err().expect("mismatch error");
        assert_eq!(err.sqlstate, SqlState::CONNECTION_FAILURE);
        assert!(err.message.contains("could not match 2 port numbers to 3 hosts"), "got: {}", err.message);
        assert_eq!(parse_targets(&cx, "s1", "host=h1,h2 port=5432").unwrap().len(), 2);
        assert_eq!(parse_targets(&cx, "s1", "host=h1 port=5432,5433").unwrap().len(), 2);
        assert_eq!(parse_targets(&cx, "s1", "host=h1,h2 port=5432,5433").unwrap().len(), 2);
    }

    #[test]
    fn subscription_race_proxy_and_uri_at_in_query() {
        let opts = conninfo_options("postgresql://example.com/db?application_name=a@b").unwrap();
        assert_eq!(opts.iter().find(|(k, _)| k == "host").map(|(_, v)| v.as_str()), Some("example.com"));
        assert_eq!(opts.iter().find(|(k, _)| k == "dbname").map(|(_, v)| v.as_str()), Some("db"));
        assert_eq!(opts.iter().find(|(k, _)| k == "application_name").map(|(_, v)| v.as_str()), Some("a@b"));
        assert!(opts.iter().all(|(k, _)| k != "user"));

        let (mut kv, env) = pgarbor_catalog::testing::bootstrapped().unwrap();
        let defs = [pgarbor_catalog::ddl::ext_spec::DefItem {
            name: "connect".into(),
            value: Some(pgarbor_catalog::ddl::ext_spec::DefVal::Str("false".into())),
            pos: None,
            arg_pos: None,
        }];
        let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| {
            let plan = t.prepare_create_subscription("sub_a", "dbname=x", &["p".into()], &defs)?;
            let dup = plan.sub.clone();
            t.store_subscription(plan.sub.clone(), false, false).unwrap_err();
            t.store_subscription(plan.sub, true, false)?;
            assert_eq!(t.store_subscription(dup, true, false).unwrap_err().sqlstate, SqlState::DUPLICATE_OBJECT);
            let bad = pgarbor_catalog::ddl::ext_spec::AlterSubscription::Connection("dbname=x sslkeylogfile=./log".into());
            assert_eq!(t.prepare_alter_subscription("sub_a", &bad).err().expect("proxy denied").sqlstate, SqlState::INSUFFICIENT_PRIVILEGE);
            Ok(())
        })
        .unwrap();
        let _ = env;
    }
}
