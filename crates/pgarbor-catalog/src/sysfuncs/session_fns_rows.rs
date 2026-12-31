//! Record builders for session-identity and engine-state functions extracted from `session_fns`.
use super::*;

pub(super) fn setting_record(s: SettingRow) -> Datum {
    Datum::record(vec![
        Datum::Text(s.name),
        opt_text(s.setting),
        opt_text(s.unit),
        Datum::Text(s.category),
        Datum::Text(s.short_desc),
        opt_text(s.extra_desc),
        Datum::Text(s.context),
        Datum::Text(s.vartype),
        Datum::Text(s.source),
        opt_text(s.min_val),
        opt_text(s.max_val),
        s.enumvals.map_or(Datum::Null, text_array),
        opt_text(s.boot_val),
        opt_text(s.reset_val),
        opt_text(s.sourcefile),
        opt_i32(s.sourceline),
        Datum::Bool(s.pending_restart),
    ])
}

fn opt_interval(v: Option<i64>) -> Datum {
    v.map_or(Datum::Null, |micros| Datum::Interval(Interval { months: 0, days: 0, micros }))
}

pub(super) fn wal_sender_records(ctx: &CatalogCallCtx) -> Result<Vec<Datum>> {
    let senders = ctx.session.stat_replication()?;
    if senders.is_empty() {
        return Ok(Vec::new());
    }
    let read_all = has_read_all_stats(ctx.env.snapshot(), ctx.env.database(), ctx.env.current_user())?;
    Ok(senders.into_iter().map(|s| wal_sender_record(s, read_all)).collect())
}

fn wal_sender_record(s: StatReplicationRow, read_all: bool) -> Datum {
    if !read_all {
        let mut fields = vec![Datum::Int4(s.pid)];
        fields.resize(12, Datum::Null);
        return Datum::record(fields);
    }
    Datum::record(vec![
        Datum::Int4(s.pid),
        Datum::Text(s.state),
        opt_i64(s.sent_lsn.map(|v| v as i64)),
        opt_i64(s.write_lsn.map(|v| v as i64)),
        opt_i64(s.flush_lsn.map(|v| v as i64)),
        opt_i64(s.replay_lsn.map(|v| v as i64)),
        opt_interval(s.write_lag),
        opt_interval(s.flush_lag),
        opt_interval(s.replay_lag),
        Datum::Int4(s.sync_priority),
        Datum::Text(s.sync_state),
        opt_ts(s.reply_time),
    ])
}

pub(super) fn replication_slot_record(s: ReplicationSlotRow) -> Datum {
    Datum::record(vec![
        Datum::Text(s.slot_name), opt_text(s.plugin), Datum::Text(s.slot_type), opt_oid(s.datoid),
        Datum::Bool(s.temporary), Datum::Bool(s.active), opt_i32(s.active_pid), opt_xid(s.xmin), opt_xid(s.catalog_xmin),
        opt_i64(s.restart_lsn.map(|v| v as i64)), opt_i64(s.confirmed_flush_lsn.map(|v| v as i64)),
        Datum::Text(s.wal_status), opt_i64(s.safe_wal_size), Datum::Bool(s.two_phase),
        opt_i64(s.two_phase_at.map(|v| v as i64)), opt_ts(s.inactive_since), Datum::Bool(s.conflicting),
        opt_text(s.invalidation_reason), Datum::Bool(s.failover), Datum::Bool(s.synced),
    ])
}

/// Built-in WAL resource managers matching PG 18.7 `src/include/access/rmgrlist.h`.
const WAL_RESOURCE_MANAGERS: &[&str] = &[
    "XLOG", "Transaction", "Storage", "CLOG", "Database", "Tablespace", "MultiXact", "RelMap",
    "Standby", "Heap2", "Heap", "Btree", "Hash", "Gin", "Gist", "Sequence", "SPGist", "BRIN",
    "CommitTs", "ReplicationOrigin", "Generic", "LogicalMessage",
];

pub(super) fn wal_resource_manager_records() -> Vec<Datum> {
    WAL_RESOURCE_MANAGERS.iter().enumerate()
        .map(|(id, name)| Datum::record(vec![Datum::Int4(id as i32), Datum::text(*name), Datum::Bool(true)]))
        .collect()
}

/// Wait events backing `pg_wait_events`: `(type text, name text, description text)`.
const WAIT_EVENTS: &str = include_str!("../vrel/wait_events.tsv");

pub(super) fn wait_event_records() -> Vec<Datum> {
    WAIT_EVENTS.lines().filter_map(|l| {
        let mut p = l.splitn(3, '\t');
        Some(Datum::record(vec![Datum::text(p.next()?), Datum::text(p.next()?), Datum::text(p.next()?)]))
    }).collect()
}

pub(super) fn lock_record(l: &LockRow) -> Datum {
    Datum::record(vec![
        Datum::Text(l.locktype.clone()),
        opt_oid(l.database),
        opt_oid(l.relation),
        opt_i32(l.page),
        opt_i16(l.tuple),
        opt_text(l.virtualxid.clone()),
        opt_xid(l.transactionid),
        opt_oid(l.classid),
        opt_oid(l.objid),
        opt_i16(l.objsubid),
        opt_text(l.virtualtransaction.clone()),
        opt_i32(l.pid),
        Datum::Text(l.mode.clone()),
        Datum::Bool(l.granted),
        Datum::Bool(l.fastpath),
        opt_ts(l.waitstart),
    ])
}

pub(super) fn zone_record(name: Option<&str>, z: &tz::ZoneListing) -> Datum {
    let mut fields: Vec<Datum> = name.map(Datum::text).into_iter().collect();
    fields.extend([Datum::text(&z.abbrev), utc_offset(z), Datum::Bool(z.is_dst)]);
    Datum::record(fields)
}

/// `pgarbor_branches()` OUT columns: name, parent, created, fork_point, size_bytes, is_default.
pub(super) fn branch_record(b: BranchRow) -> Datum {
    Datum::record(vec![
        Datum::text(b.name),
        b.parent.map_or(Datum::Null, Datum::text),
        Datum::TimestampTz(b.created),
        b.fork_point.map_or(Datum::Null, Datum::Int8),
        Datum::Int8(b.size_bytes),
        Datum::Bool(b.is_default),
    ])
}

pub(super) fn cursor_record(c: CursorRow) -> Datum {
    Datum::record(vec![
        Datum::Text(c.name),
        Datum::Text(c.statement),
        Datum::Bool(c.is_holdable),
        Datum::Bool(c.is_binary),
        Datum::Bool(c.is_scrollable),
        Datum::TimestampTz(c.creation_time),
    ])
}

pub(super) fn prepared_record(p: PreparedStatementRow) -> Datum {
    let parameter_types = regtype_array(&p.parameter_types);
    let result_types = match &p.result_types {
        Some(v) => regtype_array(v),
        None => Datum::Null,
    };
    Datum::record(vec![
        Datum::Text(p.name),
        Datum::Text(p.statement),
        Datum::TimestampTz(p.prepare_time),
        parameter_types,
        result_types,
        Datum::Bool(p.from_sql),
        Datum::Int8(p.generic_plans),
        Datum::Int8(p.custom_plans),
    ])
}

/// One `pg_stat_get_activity` value, chosen by the proc's OUT column name, so each record follows
/// the generated proc signature. Columns PGArbor has no source for are NULL (`client_addr`: no inet
/// Datum yet; GSSAPI details).
fn activity_column(row: &ActivityRow, name: &str) -> Datum {
    match name {
        "pid" => Datum::Int4(row.pid),
        "datid" => Datum::Oid(row.datid),
        "usesysid" => Datum::Oid(row.usesysid),
        "application_name" => Datum::Text(row.application_name.clone()),
        "state" => opt_text(row.state.clone()),
        "query" => Datum::Text(row.query.clone()),
        "wait_event_type" => opt_text(row.wait_event_type.clone()),
        "wait_event" => opt_text(row.wait_event.clone()),
        "xact_start" => opt_ts(row.xact_start),
        "query_start" => opt_ts(row.query_start),
        "backend_start" => opt_ts(row.backend_start),
        "state_change" => opt_ts(row.state_change),
        "client_hostname" => opt_text(row.client_hostname.clone()),
        "client_port" => opt_i32(row.client_port),
        "backend_xid" => opt_xid(row.backend_xid),
        "backend_xmin" => opt_xid(row.backend_xmin),
        "backend_type" => Datum::Text(row.backend_type.clone()),
        "gss_auth" | "gss_enc" | "gss_delegation" => Datum::Bool(false),
        "leader_pid" => opt_i32(row.leader_pid),
        "query_id" => opt_i64(row.query_id),
        _ => Datum::Null,
    }
}

pub(super) fn activity_records(ctx: &CatalogCallCtx, proc: &BuiltinProc, pid_filter: Option<i32>) -> Result<Vec<Datum>> {
    let columns = proc.out_columns();
    let mut out = Vec::new();
    let mut activity = ctx.session.activity()?;
    activity.retain(|row| pid_filter.is_none_or(|pid| pid == row.pid));
    let owners = activity.iter().map(|row| row.usesysid);
    let visible = may_read_stats(ctx.env.snapshot(), ctx.env.database(), ctx.env.current_user(), owners)?;
    for (row, visible) in activity.iter().zip(visible) {
        let column = |name: &str| -> Result<Datum> {
            Ok(match name {
                "query" if !visible => Datum::text(HIDDEN_QUERY),
                name if !visible && PRIVATE_ACTIVITY.contains(&name) => Datum::Null,
                name if name.starts_with("ssl") => crate::vrel::runtime::ssl_column(row, name)?,
                name => activity_column(row, name),
            })
        };
        out.push(Datum::Record(columns.iter().map(|&(name, _)| column(name)).collect::<Result<_>>()?));
    }
    Ok(out)
}

/// `pg_available_extensions()` (3 columns) when `versions` is false, `pg_available_extension_versions()`
/// (8 columns) when true, over the bundled extensions.
pub(super) fn extension_records(versions: bool) -> Vec<Datum> {
    let mut out = Vec::new();
    for control in CONTROLS {
        if !versions {
            out.push(Datum::record(vec![
                Datum::text(control.name),
                Datum::text(control.default_version()),
                Datum::text(control.comment),
            ]));
            continue;
        }
        for version in control.versions {
            out.push(Datum::record(vec![
                Datum::text(control.name),
                Datum::text(*version),
                Datum::Bool(true),
                Datum::Bool(control.trusted),
                Datum::Bool(control.relocatable),
                control.schema.map_or(Datum::Null, Datum::text),
                control.requires_datum(),
                Datum::text(control.comment),
            ]));
        }
    }
    out
}
