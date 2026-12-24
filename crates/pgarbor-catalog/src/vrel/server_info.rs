//! `pg_config` and `pg_wait_events`: what a server says about itself.
use pgarbor_common::{Oid, Result};

use super::rowbuild::d;
use super::{Row, ScanContext, ScanRequest, VirtualRelation};
use crate::builtin::relid;

/// PostgreSQL 18.6's wait events: type, name and description, tab-separated, as its view lists them.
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
