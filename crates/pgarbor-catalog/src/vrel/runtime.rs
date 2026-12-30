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
        let mut configured = tz::abbrevs_for_set_at(ctx.io_config.timezone_abbreviations, now)?;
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
            // A role dropped while its walsender is connected has no name (PG joins `pg_authid`).
            let usename = r.usesysid.and_then(|o| snap.role_name(o));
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
#[path = "runtime_tests.rs"]
mod tests;
