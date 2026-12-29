//! `pg_config` and `pg_wait_events`: what a server says about itself.
use pgarbor_common::{Oid, Result};

use super::rowbuild::d;
use super::{Row, ScanContext, ScanRequest, VirtualRelation};
use crate::builtin::relid;

/// PostgreSQL 18.7's wait events: type, name and description, tab-separated, as its view lists them.
const WAIT_EVENTS: &str = include_str!("wait_events.tsv");

/// The build settings `pg_config` lists.
const CONFIG: &[&str] = &[
    "BINDIR",
    "DOCDIR",
    "HTMLDIR",
    "INCLUDEDIR",
    "PKGINCLUDEDIR",
    "INCLUDEDIR-SERVER",
    "LIBDIR",
    "PKGLIBDIR",
    "LOCALEDIR",
    "MANDIR",
    "SHAREDIR",
    "SYSCONFDIR",
    "PGXS",
    "CONFIGURE",
    "CC",
    "CPPFLAGS",
    "CFLAGS",
    "CFLAGS_SL",
    "LDFLAGS",
    "LDFLAGS_EX",
    "LDFLAGS_SL",
    "LIBS",
    "VERSION",
];

/// The value of a setting; what PostgreSQL shows for one its build did not record otherwise.
fn config_value(name: &str) -> String {
    match name {
        "VERSION" => format!("PostgreSQL {}", pgarbor_common::PG_VERSION),
        "BINDIR" => std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|dir| dir.display().to_string()))
            .unwrap_or_else(|| "not recorded".to_string()),
        _ => "not recorded".to_string(),
    }
}

#[derive(Clone, Copy, Debug)]
struct ServerInfo(Oid);

impl VirtualRelation for ServerInfo {
    fn oid(&self) -> Oid {
        self.0
    }

    fn scan(&self, _ctx: &ScanContext, _req: &ScanRequest) -> Result<Vec<Row>> {
        Ok(if self.0 == relid::PG_CONFIG {
            CONFIG.iter().map(|name| vec![d::text(name), d::text(&config_value(name))]).collect()
        } else {
            WAIT_EVENTS.lines().map(|line| line.splitn(3, '\t').map(d::text).collect()).collect()
        })
    }
}

/// Registry slice.
pub static RELATIONS: &[&dyn VirtualRelation] = &[&ServerInfo(relid::PG_CONFIG), &ServerInfo(relid::PG_WAIT_EVENTS)];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::NullSessionInfo;
    use crate::testing;
    use pgarbor_types::catalog_data::procs_named;
    use pgarbor_types::{Datum, IoConfig};

    #[test]
    fn wait_events_tsv_has_no_malformed_or_dropped_lines() -> Result<()> {
        let lines: Vec<&str> = WAIT_EVENTS.lines().collect();
        assert!(!lines.is_empty());
        for (idx, line) in lines.iter().enumerate() {
            let cols: Vec<&str> = line.split('\t').collect();
            assert_eq!(cols.len(), 3, "wait_events.tsv line {} is malformed: {line:?}", idx + 1);
            assert!(cols.iter().all(|c| !c.is_empty()), "wait_events.tsv line {} has empty field: {line:?}", idx + 1);
        }
        let (_kv, env) = testing::bootstrapped()?;
        let session = NullSessionInfo;
        let io = IoConfig::default();
        let scan_ctx = ScanContext { env: &env, session: &session, io_config: &io };
        let view_rows = ServerInfo(relid::PG_WAIT_EVENTS).scan(&scan_ctx, &ScanRequest::all())?;
        assert_eq!(view_rows.len(), lines.len());
        assert!(view_rows.iter().all(|r| r.len() == 3));

        let call_ctx = crate::sysfuncs::CatalogCallCtx { env: &env, session: &session, io_config: &io };
        let proc = procs_named("pg_get_wait_events").next().expect("pg_get_wait_events");
        let fn_rows = crate::sysfuncs::session_fns::call_set(&call_ctx, proc, &[])?;
        assert_eq!(fn_rows.len(), lines.len());
        assert!(fn_rows.iter().all(|r| matches!(r, Datum::Record(f) if f.len() == 3)));
        Ok(())
    }
}
