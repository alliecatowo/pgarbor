//! Session/engine-backed relations: `pg_settings`, `pg_stat_activity`, `pg_locks`,
//! `pg_prepared_statements`, `pg_cursors`, `pg_stat_ssl`, `pg_stat_gssapi`. Lease CAT-38. All data
//! comes from `ctx.session` (`SessionInfo`); the catalog adds only role/database name resolution.
//! PG sources: `utils/misc/guc_funcs.c` (`show_all_settings`), `utils/adt/pgstatfuncs.c`
//! (`pg_stat_get_activity`), `storage/lmgr/lockfuncs.c` (`pg_lock_status`), `commands/prepare.c`
//! (`pg_prepared_statement`), `utils/mmgr/portalmem.c` (`pg_cursor`), system_views.sql.
//!
//! - **pg_settings**: one row per `SettingRow` of `session.settings()?` in that order (names
//!   sorted): `name, setting, unit, category, short_desc, extra_desc, context, vartype, source,
//!   min_val, max_val, enumvals` (`text[]` or NULL), `boot_val, reset_val, sourcefile, sourceline`
//!   (`Int4`), `pending_restart`. All `text`. Fast path: eq on `name` (col 0).
//! - **pg_stat_activity**: one row per `ActivityRow` of `session.activity()?`: `datid, datname, pid,
//!   leader_pid, usesysid, usename, application_name, client_addr` (always NULL: `inet` has no Datum,
//!   amendment pgarbor-types-03), `client_hostname, client_port, backend_start, xact_start,
//!   query_start, state_change` (`TimestampTz`), `wait_event_type, wait_event, state, backend_xid`
//!   (`Oid`, i.e. xid; the u64 is truncated to u32 like PG's 32-bit xid view), `backend_xmin,
//!   query_id` (`Int8`), `query, backend_type`. PG also lists background workers
//!   (`walwriter`, ...); PGArbor has none: client sessions only.
//! - **pg_locks**: one row per `LockRow` of `session.locks()?`: `locktype, database, relation, page,
//!   tuple, virtualxid, transactionid` (xid -> `Oid`), `classid, objid, objsubid, virtualtransaction,
//!   pid, mode, granted, fastpath, waitstart`.
//! - **pg_prepared_statements**: `session.prepared_statements()?`: `name, statement, prepare_time,
//!   parameter_types` (`regtype[]` = `oid[]` Array with elem 2206 `regtype`... use elem OID of
//!   `regtype`, 2206), `result_types` (same, NULL when `None`), `from_sql, generic_plans,
//!   custom_plans`.
//! - **pg_cursors**: `session.cursors()?`: `name, statement, is_holdable, is_binary, is_scrollable,
//!   creation_time`.
//! - **pg_stat_ssl**: visible client backends, with negotiated TLS metadata from the wire.
//! - **pg_stat_gssapi**: GSS is unavailable.
use super::rowbuild::{d, RowBuilder};
use super::{define_vrel, VirtualRelation};
use crate::builtin::relid;
use crate::sysfuncs::session_fns::{host_inet, timezone_clock, utc_offset};
use pgarbor_common::{Oid, Result};
use pgarbor_types::array::Array;
use pgarbor_types::datetime::tz;
use pgarbor_types::datum::Interval;
use pgarbor_types::{oids, Datum};

/// `regtype[]` (element OID 2206). Empty input gives the empty array, not NULL.
fn regtype_array(v: &[Oid]) -> Datum {
    Datum::Array(Box::new(Array::from_vec(oids::REGTYPE, v.iter().map(|o| Datum::Oid(*o)).collect())))
}

/// An OID column where 0 means "not set" (PG prints NULL for InvalidOid in these columns).
fn nonzero_oid(v: Oid) -> Datum {
    if v == 0 {
        Datum::Null
    } else {
        Datum::Oid(v)
    }
}

/// `smallint` nullable.
fn opt_int2(v: Option<i16>) -> Datum {
    v.map(d::int2).unwrap_or(Datum::Null)
}

/// xid as the 32-bit `Oid` column (truncating like PG's `TransactionIdGetDatum` view).
fn opt_xid(v: Option<u64>) -> Datum {
    d::opt_oid(v.map(|x| x as Oid))
}

/// Optional microsecond lag as an `interval` Datum.
fn opt_interval(v: Option<i64>) -> Datum {
    v.map_or(Datum::Null, |micros| Datum::Interval(Interval { months: 0, days: 0, micros }))
}

define_vrel!(
    /// Producer for `pg_settings`.
    pub PgSettings => relid::PG_SETTINGS; scan(self, ctx, req) {
        let schema = self.schema()?;
        // Fast path: `name = 'x'` (column 0). The executor re-applies the WHERE clause.
        let only_name: Option<&str> = match req.eq_on(0) {
            Some(Datum::Text(n)) => Some(n.as_str()),
            _ => None,
        };
        let settings = ctx.session.settings()?;
        let mut rows = Vec::with_capacity(settings.len());
        for s in settings.iter().filter(|s| only_name.is_none_or(|n| s.name == n)) {
            let mut b = RowBuilder::new(schema);
            b.set("name", d::text(&s.name))
                .set("setting", d::opt_text(s.setting.as_deref()))
                .set("unit", d::opt_text(s.unit.as_deref()))
                .set("category", d::text(&s.category))
                .set("short_desc", d::text(&s.short_desc))
                .set("extra_desc", d::opt_text(s.extra_desc.as_deref()))
                .set("context", d::text(&s.context))
                .set("vartype", d::text(&s.vartype))
                .set("source", d::text(&s.source))
                .set("min_val", d::opt_text(s.min_val.as_deref()))
                .set("max_val", d::opt_text(s.max_val.as_deref()))
                .set(
                    "enumvals",
                    match &s.enumvals {
                        Some(v) => d::text_array(v),
                        None => Datum::Null,
                    },
                )
                .set("boot_val", d::opt_text(s.boot_val.as_deref()))
                .set("reset_val", d::opt_text(s.reset_val.as_deref()))
                .set("sourcefile", d::opt_text(s.sourcefile.as_deref()))
                .set("sourceline", d::opt_int4(s.sourceline))
                .set("pending_restart", d::bool_(s.pending_restart));
            rows.push(b.finish()?);
        }
        Ok(rows)
});

/// The columns of another role's session that PG `pg_stat_get_activity` shows only to a role with the
/// owner's privileges or those of `pg_read_all_stats`; `query` says so, the rest is NULL.
pub(crate) const PRIVATE_ACTIVITY: &[&str] = &[
    "state", "wait_event_type", "wait_event", "xact_start", "query_start", "backend_start", "state_change",
    "client_addr", "client_hostname", "client_port", "backend_type", "ssl",
    "sslversion", "sslcipher", "sslbits", "ssl_client_dn", "ssl_client_serial", "ssl_issuer_dn", "gss_auth", "gss_enc",
    "gss_delegation", "leader_pid", "query_id",
];
pub(crate) const HIDDEN_QUERY: &str = "<insufficient privilege>";

/// PG `HAS_PGSTAT_PERMISSIONS`, for each of `owners`.
pub(crate) fn may_read_stats(snap: &crate::snapshot::CatalogSnapshot, database: Oid, me: Oid, owners: impl Iterator<Item = Oid>) -> Result<Vec<bool>> {
    let graph = crate::acl::RoleGraph::build(snap, database)?;
    let all = graph.has_privs_of_role(me, PG_READ_ALL_STATS)?;
    owners.map(|owner| Ok(all || graph.has_privs_of_role(me, owner)?)).collect()
}

/// Whether `me` has privileges of `pg_read_all_stats` (PG `has_privs_of_role(GetUserId(), ROLE_PG_READ_ALL_STATS)`).
pub(crate) fn has_read_all_stats(snap: &crate::snapshot::CatalogSnapshot, database: Oid, me: Oid) -> Result<bool> {
    crate::acl::RoleGraph::build(snap, database)?.has_privs_of_role(me, PG_READ_ALL_STATS)
}

define_vrel!(
    /// Producer for `pg_stat_activity`.
    pub PgStatActivity => relid::PG_STAT_ACTIVITY; scan(self, ctx, req) {
        let _ = req;
        let schema = self.schema()?;
        let snap = ctx.env.snapshot();
        let activity = ctx.session.activity()?;
        let mut rows = Vec::with_capacity(activity.len());
        let visible = may_read_stats(snap, ctx.env.database(), ctx.env.current_user(), activity.iter().map(|a| a.usesysid))?;
        for (a, visible) in activity.iter().zip(visible) {
            // A database name is resolved from the catalog when it still exists, else the session's copy
            // serves. A role dropped while its session is connected has no name (PG joins `pg_authid`).
            let datname: Option<&str> = if a.datid == 0 {
                None
            } else {
                Some(snap.database(a.datid).map(|db| db.name.as_str()).unwrap_or(a.datname.as_str()))
            };
            let usename: Option<&str> = snap.role_name(a.usesysid);
            let mut b = RowBuilder::new(schema);
            b.set("datid", nonzero_oid(a.datid))
                .set("datname", d::opt_text(datname))
                .set("pid", d::int4(a.pid))
                .set("leader_pid", d::opt_int4(a.leader_pid))
                .set("usesysid", nonzero_oid(a.usesysid))
                .set("usename", d::opt_text(usename))
                .set("application_name", d::text(&a.application_name))
                // `inet` has no Datum yet (amendment pgarbor-types-03).
                .set("client_addr", Datum::Null)
                .set("client_hostname", d::opt_text(a.client_hostname.as_deref()))
                .set("client_port", d::opt_int4(a.client_port))
                .set("backend_start", d::opt_tstz(a.backend_start))
                .set("xact_start", d::opt_tstz(a.xact_start))
                .set("query_start", d::opt_tstz(a.query_start))
                .set("state_change", d::opt_tstz(a.state_change))
                .set("wait_event_type", d::opt_text(a.wait_event_type.as_deref()))
                .set("wait_event", d::opt_text(a.wait_event.as_deref()))
                .set("state", d::opt_text(a.state.as_deref()))
                .set("backend_xid", opt_xid(a.backend_xid))
                .set("backend_xmin", opt_xid(a.backend_xmin))
                .set("query_id", d::opt_int8(a.query_id))
                .set("query", d::text(&a.query))
                .set("backend_type", d::text(&a.backend_type));
            if !visible {
                // The view has no columns for TLS and GSSAPI.
                for name in PRIVATE_ACTIVITY.iter().filter(|name| !name.starts_with("ssl") && !name.starts_with("gss")) {
                    b.set(name, Datum::Null);
                }
                b.set("query", d::text(HIDDEN_QUERY));
            }
            rows.push(b.finish()?);
        }
        Ok(rows)
});

define_vrel!(
    /// Producer for `pg_locks`.
    pub PgLocks => relid::PG_LOCKS; scan(self, ctx, req) {
        let _ = req;
        let schema = self.schema()?;
        let locks = ctx.session.locks()?;
        let mut rows = Vec::with_capacity(locks.len());
        for l in &locks {
            let mut b = RowBuilder::new(schema);
            b.set("locktype", d::text(&l.locktype))
                .set("database", d::opt_oid(l.database))
                .set("relation", d::opt_oid(l.relation))
                .set("page", d::opt_int4(l.page))
                .set("tuple", opt_int2(l.tuple))
                .set("virtualxid", d::opt_text(l.virtualxid.as_deref()))
                .set("transactionid", opt_xid(l.transactionid))
                .set("classid", d::opt_oid(l.classid))
                .set("objid", d::opt_oid(l.objid))
                .set("objsubid", opt_int2(l.objsubid))
                .set("virtualtransaction", d::opt_text(l.virtualtransaction.as_deref()))
                .set("pid", d::opt_int4(l.pid))
                .set("mode", d::text(&l.mode))
                .set("granted", d::bool_(l.granted))
                .set("fastpath", d::bool_(l.fastpath))
                .set("waitstart", d::opt_tstz(l.waitstart));
            rows.push(b.finish()?);
        }
        Ok(rows)
});

define_vrel!(
    /// Producer for `pg_prepared_xacts`.
    pub PgPreparedXacts => relid::PG_PREPARED_XACTS; scan(self, ctx, _req) {
        let schema = self.schema()?;
        let snap = ctx.env.snapshot();
        let mut rows = Vec::new();
        for p in ctx.session.prepared_xacts()? {
            let mut b = RowBuilder::new(schema);
            b.set("transaction", opt_xid(Some(p.transaction)))
                .set("gid", d::text(&p.gid))
                .set("prepared", d::opt_tstz(Some(p.prepared)))
                .set("owner", snap.role_name(p.owner).map_or(Datum::Null, d::text))
                .set("database", snap.database(p.database).map_or(Datum::Null, |db| d::text(db.name.as_str())));
            rows.push(b.finish()?);
        }
        Ok(rows)
});

define_vrel!(
    /// Producer for `pg_prepared_statements`.
    pub PgPreparedStatements => relid::PG_PREPARED_STATEMENTS; scan(self, ctx, req) {
        let _ = req;
        let schema = self.schema()?;
        let prepared = ctx.session.prepared_statements()?;
        let mut rows = Vec::with_capacity(prepared.len());
        for p in &prepared {
            let mut b = RowBuilder::new(schema);
            b.set("name", d::text(&p.name))
                .set("statement", d::text(&p.statement))
                .set("prepare_time", d::opt_tstz(Some(p.prepare_time)))
                .set("parameter_types", regtype_array(&p.parameter_types))
                .set(
                    "result_types",
                    match &p.result_types {
                        Some(v) => regtype_array(v),
                        None => Datum::Null,
                    },
                )
                .set("from_sql", d::bool_(p.from_sql))
                .set("generic_plans", d::int8(p.generic_plans))
                .set("custom_plans", d::int8(p.custom_plans));
            rows.push(b.finish()?);
        }
        Ok(rows)
});

define_vrel!(
    /// Producer for `pg_cursors`.
    pub PgCursors => relid::PG_CURSORS; scan(self, ctx, req) {
        let _ = req;
        let schema = self.schema()?;
        let cursors = ctx.session.cursors()?;
        let mut rows = Vec::with_capacity(cursors.len());
        for c in &cursors {
            let mut b = RowBuilder::new(schema);
            b.set("name", d::text(&c.name))
                .set("statement", d::text(&c.statement))
                .set("is_holdable", d::bool_(c.is_holdable))
                .set("is_binary", d::bool_(c.is_binary))
                .set("is_scrollable", d::bool_(c.is_scrollable))
                .set("creation_time", d::opt_tstz(Some(c.creation_time)));
            rows.push(b.finish()?);
        }
        Ok(rows)
});

define_vrel!(
    /// Producer for `pg_backend_memory_contexts`.
    pub PgBackendMemoryContexts => relid::PG_BACKEND_MEMORY_CONTEXTS; scan(self, ctx, req) {
        let _ = req;
        let schema = self.schema()?;
        let contexts = ctx.session.memory_contexts()?;
        let mut rows = Vec::with_capacity(contexts.len());
        let mut path: Vec<i32> = Vec::new();
        for (i, c) in contexts.iter().enumerate() {
            let depth = c.level.max(1) as usize;
            let parent_len = depth.saturating_sub(1).min(path.len());
            path.truncate(parent_len);
            path.push(i32::try_from(i + 1).unwrap_or(i32::MAX));
            let size = |v: u64| d::int8(i64::try_from(v).unwrap_or(i64::MAX));
            let mut b = RowBuilder::new(schema);
            b.set("name", d::text(c.name))
                .set("ident", c.ident.as_deref().map_or(Datum::Null, d::text))
                .set("type", d::text(c.kind))
                .set("level", d::int4(path.len() as i32))
                .set("path", Datum::array(pgarbor_types::Array::from_vec(pgarbor_types::oids::INT4, path.iter().copied().map(Datum::Int4).collect())))
                .set("total_bytes", size(c.bytes))
                .set("total_nblocks", size(c.blocks))
                .set("free_bytes", size(c.free_bytes))
                .set("free_chunks", size(c.free_chunks))
                .set("used_bytes", size(c.bytes.saturating_sub(c.free_bytes)));
            rows.push(b.finish()?);
        }
        Ok(rows)
});

define_vrel!(
    /// Producer for `pg_hba_file_rules`: reports the default local trust authentication rules when no
    /// custom `pg_hba.conf` is loaded, matching PostgreSQL's `initdb` defaults.
    pub PgHbaFileRules => relid::PG_HBA_FILE_RULES; scan(self, ctx, req) {
        let _ = req;
        let schema = self.schema()?;
        let file_name = ctx
            .session
            .database_file()
            .and_then(|p| p.parent().map(|dir| dir.join("pg_hba.conf").to_string_lossy().into_owned()))
            .unwrap_or_else(|| "pg_hba.conf".to_string());
        let all = vec!["all".to_string()];
        type HbaRule<'a> = (i32, i32, &'a str, Option<&'a str>, Option<&'a str>, &'a str);
        let rules: &[HbaRule<'_>] = &[
            (1, 1, "local", None, None, "trust"),
            (2, 2, "host", Some("127.0.0.1"), Some("255.255.255.255"), "trust"),
            (3, 3, "host", Some("::1"), Some("ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff"), "trust"),
        ];
        let mut rows = Vec::with_capacity(rules.len());
        for &(rule_number, line_number, conn_type, address, netmask, auth_method) in rules {
            let mut b = RowBuilder::new(schema);
            b.set("rule_number", d::int4(rule_number))
                .set("file_name", d::text(&file_name))
                .set("line_number", d::int4(line_number))
                .set("type", d::text(conn_type))
                .set("database", d::text_array(&all))
                .set("user_name", d::text_array(&all))
                .set("address", d::opt_text(address))
                .set("netmask", d::opt_text(netmask))
                .set("auth_method", d::text(auth_method))
                .set("options", Datum::Null)
                .set("error", Datum::Null);
            rows.push(b.finish()?);
        }
        Ok(rows)
});

define_vrel!(
    /// Producer for `pg_replication_origin`.
    pub PgReplicationOrigin => relid::PG_REPLICATION_ORIGIN; scan(self, ctx, req) {
        let _ = req;
        let schema = self.schema()?;
        let mut rows = Vec::new();
        for origin in ctx.env.snapshot().data().replication_origins.values() {
            let mut b = RowBuilder::new(schema);
            b.set("roident", Datum::Oid(origin.oid)).set("roname", d::text(&origin.name));
            rows.push(b.finish()?);
        }
        Ok(rows)
});

define_vrel!(
    /// Producer for `pg_replication_origin_status`: the origins that have progress.
    pub PgReplicationOriginStatus => relid::PG_REPLICATION_ORIGIN_STATUS; scan(self, ctx, req) {
        let _ = req;
        let schema = self.schema()?;
        let origins = &ctx.env.snapshot().data().replication_origins;
        let mut rows = Vec::new();
        for (id, remote, local) in ctx.session.replication_progress()? {
            let Some(origin) = origins.get(&id) else { continue };
            let mut b = RowBuilder::new(schema);
            b.set("local_id", Datum::Oid(id))
                .set("external_id", d::text(&origin.name))
                .set("remote_lsn", Datum::Int8(remote as i64))
                .set("local_lsn", Datum::Int8(local as i64));
            rows.push(b.finish()?);
        }
        Ok(rows)
});

define_vrel!(
    /// Producer for `pg_timezone_names`.
    pub PgTimezoneNames => relid::PG_TIMEZONE_NAMES; scan(self, ctx, _req) {
        let schema = self.schema()?;
        tz::zones_at(timezone_clock(ctx.session)?)?
            .iter()
            .map(|z| {
                let mut b = RowBuilder::new(schema);
                b.set("name", d::text(z.name));
                set_zone(&mut b, z);
                b.finish()
            })
            .collect()
});

define_vrel!(
    /// Producer for `pg_timezone_abbrevs`: what the session's zone calls an abbreviation wins over the
    /// configured set; sorted by abbreviation.
    pub PgTimezoneAbbrevs => relid::PG_TIMEZONE_ABBREVS; scan(self, ctx, _req) {
        let schema = self.schema()?;
        let now = timezone_clock(ctx.session)?;
        let mut listed = tz::session_abbrevs_at(&ctx.io_config.time_zone, now)?;
        let mut configured = tz::default_abbrevs_at(now)?;
        configured.retain(|c| listed.iter().all(|z| z.abbrev != c.abbrev));
        listed.extend(configured);
        listed.sort_by(|a, b| a.abbrev.cmp(&b.abbrev));
        listed
            .iter()
            .map(|z| {
                let mut b = RowBuilder::new(schema);
                set_zone(&mut b, z);
                b.finish()
            })
            .collect()
});

fn set_zone(b: &mut RowBuilder, z: &tz::ZoneListing) {
    b.set("abbrev", d::text(&z.abbrev)).set("utc_offset", utc_offset(z)).set("is_dst", d::bool_(z.is_dst));
}

/// Both pg_stat_get_activity and pg_stat_ssl use the negotiated backend snapshot.
pub(crate) fn ssl_column(row: &crate::session::ActivityRow, name: &str) -> Result<Datum> {
    if name == "ssl" { return Ok(Datum::Bool(row.tls.is_some())); }
    let Some(tls) = &row.tls else { return Ok(Datum::Null) };
    Ok(match name {
        "sslversion" => d::text(tls.version),
        "sslcipher" => d::text(tls.cipher),
        "sslbits" => d::int4(tls.bits),
        "ssl_client_dn" => d::opt_text(tls.client_dn.as_deref()),
        "ssl_issuer_dn" => d::opt_text(tls.issuer_dn.as_deref()),
        "ssl_client_serial" => match &tls.client_serial {
            Some(serial) => Datum::Numeric(pgarbor_types::numeric::io::parse_numeric(serial)?),
            None => Datum::Null,
        },
        _ => Datum::Null,
    })
}

define_vrel!(
    /// Producer for `pg_stat_ssl`.
    pub PgStatSsl => relid::PG_STAT_SSL; scan(self, ctx, req) {
        let _ = req;
        let schema = self.schema()?;
        let activity = ctx.session.activity()?;
        let mut rows = Vec::with_capacity(activity.len());
        let visible = may_read_stats(ctx.env.snapshot(), ctx.env.database(), ctx.env.current_user(),
            activity.iter().map(|a| a.usesysid))?;
        for (a, visible) in activity.iter().zip(visible) {
            // The PostgreSQL view filters on client_port after activity masking.
            if !visible || a.client_port.is_none() { continue; }
            let mut b = RowBuilder::new(schema);
            b.set("pid", d::int4(a.pid));
            for (column, source) in [
                ("ssl", "ssl"), ("version", "sslversion"), ("cipher", "sslcipher"), ("bits", "sslbits"),
                ("client_dn", "ssl_client_dn"), ("client_serial", "ssl_client_serial"), ("issuer_dn", "ssl_issuer_dn"),
            ] {
                b.set(column, ssl_column(a, source)?);
            }
            rows.push(b.finish()?);
        }
        Ok(rows)
});

define_vrel!(
    /// Producer for `pg_stat_gssapi`.
    pub PgStatGssapi => relid::PG_STAT_GSSAPI; scan(self, ctx, req) {
        let _ = req;
        let schema = self.schema()?;
        let activity = ctx.session.activity()?;
        let mut rows = Vec::with_capacity(activity.len());
        for a in &activity {
            // No GSSAPI in v1: not authenticated, not encrypted, no principal, no delegation.
            let mut b = RowBuilder::new(schema);
            b.set("pid", d::int4(a.pid))
                .set("gss_authenticated", d::bool_(false))
                .set("encrypted", d::bool_(false))
                .set("credentials_delegated", d::bool_(false));
            rows.push(b.finish()?);
        }
        Ok(rows)
});


define_vrel!(
    /// Producer for `pg_replication_slots` (PG 18.7 21-column set).
    pub PgReplicationSlots => relid::PG_REPLICATION_SLOTS; scan(self, ctx, _req) {
        let schema = self.schema()?;
        let snap = ctx.env.snapshot();
        ctx.session.replication_slots()?.iter().map(|s| {
            let db = s.datoid.and_then(|o| snap.database(o)).map(|d| d.name.as_str());
            let mut b = RowBuilder::new(schema);
            b.set("slot_name", d::text(&s.slot_name)).set("plugin", d::opt_text(s.plugin.as_deref()))
                .set("slot_type", d::text(&s.slot_type)).set("datoid", d::opt_oid(s.datoid)).set("database", d::opt_text(db))
                .set("temporary", d::bool_(s.temporary)).set("active", d::bool_(s.active)).set("active_pid", d::opt_int4(s.active_pid))
                .set("xmin", opt_xid(s.xmin)).set("catalog_xmin", opt_xid(s.catalog_xmin))
                .set("restart_lsn", d::opt_int8(s.restart_lsn.map(|v| v as i64)))
                .set("confirmed_flush_lsn", d::opt_int8(s.confirmed_flush_lsn.map(|v| v as i64)))
                .set("wal_status", d::text(&s.wal_status)).set("safe_wal_size", d::opt_int8(s.safe_wal_size))
                .set("two_phase", d::bool_(s.two_phase)).set("two_phase_at", d::opt_int8(s.two_phase_at.map(|v| v as i64)))
                .set("inactive_since", d::opt_tstz(s.inactive_since)).set("conflicting", d::bool_(s.conflicting))
                .set("invalidation_reason", d::opt_text(s.invalidation_reason.as_deref()))
                .set("failover", d::bool_(s.failover)).set("synced", d::bool_(s.synced));
            b.finish()
        }).collect()
});

define_vrel!(
    /// Producer for `pg_stat_replication` (PG 18.7 20-column set).
    pub PgStatReplication => relid::PG_STAT_REPLICATION; scan(self, ctx, _req) {
        let schema = self.schema()?;
        let snap = ctx.env.snapshot();
        let senders = ctx.session.stat_replication()?;
        if senders.is_empty() {
            return Ok(Vec::new());
        }
        let database = ctx.env.database();
        let me = ctx.env.current_user();
        let read_all = has_read_all_stats(snap, database, me)?;
        let act_visible = may_read_stats(snap, database, me, senders.iter().map(|r| r.usesysid.unwrap_or(0)))?;
        let mut rows = Vec::with_capacity(senders.len());
        for (r, show_act) in senders.iter().zip(act_visible) {
            let usename = r.usesysid.and_then(|o| snap.role_name(o)).or(r.usename.as_deref());
            let mut b = RowBuilder::new(schema);
            b.set("pid", d::int4(r.pid))
                .set("usesysid", d::opt_oid(r.usesysid))
                .set("usename", d::opt_text(usename))
                .set("application_name", d::text(&r.application_name))
                .set("client_addr", if show_act { host_inet(r.client_addr.as_deref()) } else { Datum::Null })
                .set("client_hostname", if show_act { d::opt_text(r.client_hostname.as_deref()) } else { Datum::Null })
                .set("client_port", if show_act { d::opt_int4(r.client_port) } else { Datum::Null })
                .set("backend_start", if show_act { d::opt_tstz(Some(r.backend_start)) } else { Datum::Null })
                .set("backend_xmin", opt_xid(r.backend_xmin))
                .set("state", if read_all { d::text(&r.state) } else { Datum::Null })
                .set("sent_lsn", if read_all { d::opt_int8(r.sent_lsn.map(|v| v as i64)) } else { Datum::Null })
                .set("write_lsn", if read_all { d::opt_int8(r.write_lsn.map(|v| v as i64)) } else { Datum::Null })
                .set("flush_lsn", if read_all { d::opt_int8(r.flush_lsn.map(|v| v as i64)) } else { Datum::Null })
                .set("replay_lsn", if read_all { d::opt_int8(r.replay_lsn.map(|v| v as i64)) } else { Datum::Null })
                .set("write_lag", if read_all { opt_interval(r.write_lag) } else { Datum::Null })
                .set("flush_lag", if read_all { opt_interval(r.flush_lag) } else { Datum::Null })
                .set("replay_lag", if read_all { opt_interval(r.replay_lag) } else { Datum::Null })
                .set("sync_priority", if read_all { d::int4(r.sync_priority) } else { Datum::Null })
                .set("sync_state", if read_all { d::text(&r.sync_state) } else { Datum::Null })
                .set("reply_time", if read_all { d::opt_tstz(r.reply_time) } else { Datum::Null });
            rows.push(b.finish()?);
        }
        Ok(rows)
});

/// Registry slice.
pub static RELATIONS: &[&dyn VirtualRelation] = &[
    &PgSettings,
    &PgStatActivity,
    &PgStatReplication,
    &PgStatProgressCopy,
    &PgLocks,
    &PgPreparedStatements,
    &PgPreparedXacts,
    &PgCursors,
    &PgBackendMemoryContexts,
    &PgHbaFileRules,
    &PgReplicationOrigin,
    &PgReplicationOriginStatus,
    &PgReplicationSlots,
    &PgStatSsl,
    &PgStatGssapi,
    &PgTimezoneNames,
    &PgTimezoneAbbrevs,
];

/// `pg_read_all_stats`.
const PG_READ_ALL_STATS: Oid = 3375;

define_vrel!(
    /// Producer for `pg_stat_progress_copy`: the COPY commands running in this branch. As in PG, a COPY run
    /// by another role shows only its pid and database unless the viewer may read that role's statistics
    /// (its own role or a member of `pg_read_all_stats`); the rest is NULL then.
    pub PgStatProgressCopy => relid::PG_STAT_PROGRESS_COPY; scan(self, ctx, _req) {
        let copies = ctx.session.copy_progress()?;
        if copies.is_empty() {
            return Ok(Vec::new());
        }
        let schema = self.schema()?;
        let snap = ctx.env.snapshot();
        let graph = crate::acl::RoleGraph::build(snap, 5)?;
        let me = ctx.env.current_user();
        let mut rows = Vec::with_capacity(copies.len());
        for c in &copies {
            let visible = graph.has_privs_of_role(me, c.usesysid)? || graph.has_privs_of_role(me, PG_READ_ALL_STATS)?;
            let stat = |v: u64| if visible { d::int8(i64::try_from(v).unwrap_or(i64::MAX)) } else { Datum::Null };
            let mut b = RowBuilder::new(schema);
            b.set("pid", d::int4(c.pid))
                .set("datid", d::oid(c.datid))
                .set("datname", d::text(&c.datname))
                .set("relid", if visible { d::oid(c.relid) } else { Datum::Null })
                .set("command", if visible { d::text(if c.from { "COPY FROM" } else { "COPY TO" }) } else { Datum::Null })
                .set("type", if visible { d::text(if c.from_file { "FILE" } else { "PIPE" }) } else { Datum::Null })
                .set("bytes_processed", stat(c.bytes_processed))
                .set("bytes_total", stat(c.bytes_total))
                .set("tuples_processed", stat(c.tuples_processed))
                .set("tuples_excluded", stat(c.tuples_excluded))
                .set("tuples_skipped", stat(c.tuples_skipped));
            rows.push(b.finish()?);
        }
        Ok(rows)
});

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vrel::{ScanContext, ScanRequest};
    use crate::env::CatalogEnv;
    use crate::session::{
        ActivityRow, CursorRow, LockRow, NullSessionInfo, PreparedStatementRow, SessionInfo, SettingRow,
    };
    use crate::testing;

    /// A session whose answers are fixed by the test.
    #[derive(Default)]
    struct FixedSession {
        settings: Vec<SettingRow>,
        activity: Vec<ActivityRow>,
        locks: Vec<LockRow>,
        prepared: Vec<PreparedStatementRow>,
        cursors: Vec<CursorRow>,
        slots: Vec<crate::session::ReplicationSlotRow>,
        stat_replication: Vec<crate::session::StatReplicationRow>,
    }

    impl SessionInfo for FixedSession {
        fn replication_slots(&self) -> Result<Vec<crate::session::ReplicationSlotRow>> { Ok(self.slots.clone()) }
        fn stat_replication(&self) -> Result<Vec<crate::session::StatReplicationRow>> { Ok(self.stat_replication.clone()) }
        fn settings(&self) -> Result<Vec<SettingRow>> {
            Ok(self.settings.clone())
        }
        fn sequence_state(&self, _oid: Oid) -> Result<Option<crate::session::SequenceStateRow>> {
            Ok(None)
        }
        fn activity(&self) -> Result<Vec<ActivityRow>> {
            Ok(self.activity.clone())
        }
        fn locks(&self) -> Result<Vec<LockRow>> {
            Ok(self.locks.clone())
        }
        fn prepared_statements(&self) -> Result<Vec<PreparedStatementRow>> {
            Ok(self.prepared.clone())
        }
        fn cursors(&self) -> Result<Vec<CursorRow>> {
            Ok(self.cursors.clone())
        }
    }

    fn setting(name: &str, enumvals: Option<Vec<String>>) -> SettingRow {
        SettingRow {
            name: name.to_string(),
            setting: Some("1".to_string()),
            category: "Test".to_string(),
            short_desc: "short".to_string(),
            context: "user".to_string(),
            vartype: "integer".to_string(),
            source: "default".to_string(),
            enumvals,
            boot_val: Some("1".to_string()),
            reset_val: Some("1".to_string()),
            ..SettingRow::default()
        }
    }

    fn ctx<'a>(env: &'a CatalogEnv, session: &'a dyn SessionInfo, io: &'a pgarbor_types::IoConfig) -> ScanContext<'a> {
        ScanContext { env, session, io_config: io }
    }

    #[test]
    fn settings_rows_follow_session_order_and_enumvals_shape() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let io = pgarbor_types::IoConfig::default();
        let session = FixedSession {
            settings: vec![
                setting("log_level", Some(vec!["debug".to_string(), "info".to_string()])),
                setting("work_mem", None),
            ],
            ..FixedSession::default()
        };
        let rows = PgSettings.scan(&ctx(&env, &session, &io), &ScanRequest::all())?;
        assert_eq!(rows.len(), 2);
        assert!(matches!(&rows[0][0], Datum::Text(n) if n == "log_level"));
        assert!(matches!(&rows[1][0], Datum::Text(n) if n == "work_mem"));
        // enumvals (column 11): text[] with two items, or NULL.
        assert!(matches!(&rows[0][11], Datum::Array(a) if a.items.len() == 2));
        assert!(matches!(&rows[1][11], Datum::Null));
        // sourceline (column 15) is NULL when unset.
        assert!(matches!(&rows[0][15], Datum::Null));
        Ok(())
    }

    #[test]
    fn settings_name_filter_keeps_only_matching_row() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let io = pgarbor_types::IoConfig::default();
        let session = FixedSession {
            settings: vec![setting("a_one", None), setting("b_two", None)],
            ..FixedSession::default()
        };
        let req = ScanRequest { eq: vec![(0, Datum::Text("b_two".to_string()))] };
        let rows = PgSettings.scan(&ctx(&env, &session, &io), &req)?;
        assert_eq!(rows.len(), 1);
        assert!(matches!(&rows[0][0], Datum::Text(n) if n == "b_two"));
        Ok(())
    }

    #[test]
    fn activity_client_addr_null_and_xid_truncated() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let io = pgarbor_types::IoConfig::default();
        let session = FixedSession {
            activity: vec![ActivityRow {
                pid: 42,
                application_name: "app".to_string(),
                client_addr: Some("127.0.0.1".to_string()),
                backend_xid: Some((1u64 << 32) | 5),
                backend_xmin: None,
                query: "select 1".to_string(),
                backend_type: "client backend".to_string(),
                ..ActivityRow::default()
            }],
            ..FixedSession::default()
        };
        let rows = PgStatActivity.scan(&ctx(&env, &session, &io), &ScanRequest::all())?;
        assert_eq!(rows.len(), 1);
        // client_addr (column 7) is always NULL.
        assert!(matches!(&rows[0][7], Datum::Null));
        // backend_xid (column 17) is the low 32 bits.
        assert!(matches!(&rows[0][17], Datum::Oid(5)));
        // backend_xmin (column 18) is NULL when invalid.
        assert!(matches!(&rows[0][18], Datum::Null));
        // datid 0 gives NULL datid and datname.
        assert!(matches!(&rows[0][0], Datum::Null));
        assert!(matches!(&rows[0][1], Datum::Null));
        Ok(())
    }

    #[test]
    fn empty_session_gives_no_lock_prepared_or_cursor_rows() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let io = pgarbor_types::IoConfig::default();
        let session = NullSessionInfo;
        let c = ctx(&env, &session, &io);
        assert!(PgLocks.scan(&c, &ScanRequest::all())?.is_empty());
        assert!(PgPreparedStatements.scan(&c, &ScanRequest::all())?.is_empty());
        assert!(PgCursors.scan(&c, &ScanRequest::all())?.is_empty());
        assert!(PgStatActivity.scan(&c, &ScanRequest::all())?.is_empty());
        Ok(())
    }

    #[test]
    fn prepared_parameter_types_is_regtype_array() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let io = pgarbor_types::IoConfig::default();
        let session = FixedSession {
            prepared: vec![PreparedStatementRow {
                name: "s1".to_string(),
                statement: "select $1".to_string(),
                parameter_types: vec![23, 25],
                result_types: None,
                from_sql: true,
                ..PreparedStatementRow::default()
            }],
            ..FixedSession::default()
        };
        let rows = PgPreparedStatements.scan(&ctx(&env, &session, &io), &ScanRequest::all())?;
        assert_eq!(rows.len(), 1);
        // parameter_types (column 3): regtype[] with element OID 2206.
        assert!(matches!(&rows[0][3], Datum::Array(a) if a.elem == 2206 && a.items.len() == 2));
        // result_types (column 4) is NULL when the statement has no result set.
        assert!(matches!(&rows[0][4], Datum::Null));
        Ok(())
    }

    #[test]
    fn plaintext_client_has_no_ssl_or_gss_details() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let io = pgarbor_types::IoConfig::default();
        let session = FixedSession {
            activity: vec![ActivityRow { pid: 7, client_port: Some(52345), ..ActivityRow::default() }],
            ..FixedSession::default()
        };
        let c = ctx(&env, &session, &io);
        let ssl = PgStatSsl.scan(&c, &ScanRequest::all())?;
        assert_eq!(ssl.len(), 1);
        assert!(matches!(&ssl[0][0], Datum::Int4(7)));
        assert!(matches!(&ssl[0][1], Datum::Bool(false)));
        assert!(matches!(&ssl[0][2], Datum::Null));
        let gss = PgStatGssapi.scan(&c, &ScanRequest::all())?;
        assert_eq!(gss.len(), 1);
        assert!(matches!(&gss[0][1], Datum::Bool(false)));
        assert!(matches!(&gss[0][2], Datum::Null));
        assert!(matches!(&gss[0][3], Datum::Bool(false)));

        let tls_session = FixedSession {
            activity: vec![ActivityRow {
                pid: 9,
                client_port: Some(54321),
                tls: Some(pgarbor_common::serverstats::TlsStats {
                    version: "TLSv1.3",
                    cipher: "TLS_AES_256_GCM_SHA384",
                    bits: 256,
                    client_dn: Some("/CN=alice".to_string()),
                    client_serial: Some("42".to_string()),
                    issuer_dn: Some("/CN=test-ca".to_string()),
                }),
                ..ActivityRow::default()
            }],
            ..FixedSession::default()
        };
        let tls_rows = PgStatSsl.scan(&ctx(&env, &tls_session, &io), &ScanRequest::all())?;
        assert_eq!(tls_rows.len(), 1);
        assert!(matches!(&tls_rows[0][0], Datum::Int4(9)));
        assert!(matches!(&tls_rows[0][1], Datum::Bool(true)));
        assert!(matches!(&tls_rows[0][2], Datum::Text(v) if v == "TLSv1.3"));
        assert!(matches!(&tls_rows[0][3], Datum::Text(v) if v == "TLS_AES_256_GCM_SHA384"));
        assert!(matches!(&tls_rows[0][4], Datum::Int4(256)));
        assert!(matches!(&tls_rows[0][5], Datum::Text(v) if v == "/CN=alice"));
        assert!(matches!(&tls_rows[0][6], Datum::Numeric(_)));
        assert!(matches!(&tls_rows[0][7], Datum::Text(v) if v == "/CN=test-ca"));
        Ok(())
    }

    #[test]
    fn replication_slots_emits_all_21_columns() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let io = pgarbor_types::IoConfig::default();
        let session = FixedSession {
            slots: vec![crate::session::ReplicationSlotRow {
                slot_name: "s1".into(), plugin: Some("pgoutput".into()), slot_type: "logical".into(),
                datoid: Some(5), temporary: false, active: true, active_pid: Some(7), xmin: None, catalog_xmin: Some(9),
                restart_lsn: Some(16), confirmed_flush_lsn: Some(32), wal_status: "reserved".into(), safe_wal_size: Some(64),
                two_phase: false, two_phase_at: None, inactive_since: None, conflicting: false, invalidation_reason: None,
                failover: false, synced: false,
            }],
            ..FixedSession::default()
        };
        let rows = PgReplicationSlots.scan(&ctx(&env, &session, &io), &ScanRequest::all())?;
        assert_eq!((rows.len(), rows[0].len()), (1, 21));
        assert!(matches!(&rows[0][0], Datum::Text(n) if n == "s1"));
        assert!(matches!(&rows[0][4], Datum::Text(n) if n == "postgres"));
        assert!(matches!(&rows[0][10], Datum::Int8(16)));
        Ok(())
    }

    #[test]
    fn stat_replication_empty_and_populated_20_columns() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let io = pgarbor_types::IoConfig::default();
        let empty = NullSessionInfo;
        assert!(PgStatReplication.scan(&ctx(&env, &empty, &io), &ScanRequest::all())?.is_empty());

        let session = FixedSession {
            stat_replication: vec![crate::session::StatReplicationRow {
                pid: 101,
                usesysid: Some(10),
                usename: Some("fallback".into()),
                application_name: "standby1".into(),
                client_addr: Some("127.0.0.1".into()),
                client_hostname: Some("replica.local".into()),
                client_port: Some(54330),
                backend_start: 1_000_000,
                backend_xmin: Some((1u64 << 32) | 7),
                state: "streaming".into(),
                sent_lsn: Some(100),
                write_lsn: Some(90),
                flush_lsn: Some(80),
                replay_lsn: None,
                write_lag: Some(500),
                flush_lag: None,
                replay_lag: Some(1500),
                sync_priority: 1,
                sync_state: "sync".into(),
                reply_time: Some(2_000_000),
            }],
            ..FixedSession::default()
        };
        let rows = PgStatReplication.scan(&ctx(&env, &session, &io), &ScanRequest::all())?;
        assert_eq!((rows.len(), rows[0].len()), (1, 20));
        let r = &rows[0];
        assert!(matches!(&r[0], Datum::Int4(101)));
        assert!(matches!(&r[1], Datum::Oid(10)));
        assert!(matches!(&r[2], Datum::Text(n) if n == "postgres"));
        assert!(matches!(&r[3], Datum::Text(n) if n == "standby1"));
        assert!(matches!(&r[4], Datum::Inet(ip) if !ip.v6 && ip.bits == 32 && &ip.addr[..4] == &[127, 0, 0, 1]));
        assert!(matches!(&r[5], Datum::Text(h) if h == "replica.local"));
        assert!(matches!(&r[6], Datum::Int4(54330)));
        assert!(matches!(&r[7], Datum::TimestampTz(1_000_000)));
        assert!(matches!(&r[8], Datum::Oid(7)));
        assert!(matches!(&r[9], Datum::Text(s) if s == "streaming"));
        assert!(matches!(&r[10], Datum::Int8(100)));
        assert!(matches!(&r[11], Datum::Int8(90)));
        assert!(matches!(&r[12], Datum::Int8(80)));
        assert!(matches!(&r[13], Datum::Null));
        assert!(matches!(&r[14], Datum::Interval(iv) if iv.micros == 500));
        assert!(matches!(&r[15], Datum::Null));
        assert!(matches!(&r[16], Datum::Interval(iv) if iv.micros == 1500));
        assert!(matches!(&r[17], Datum::Int4(1)));
        assert!(matches!(&r[18], Datum::Text(s) if s == "sync"));
        assert!(matches!(&r[19], Datum::TimestampTz(2_000_000)));
        Ok(())
    }
}
