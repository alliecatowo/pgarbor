//! Indexes whose text keys an older PGArbor wrote in another encoding (amendment
//! `catalog-opclass-key-encoding`). The first client of a database in a file opened for writing rebuilds
//! them before it runs a statement. One that cannot be rebuilt, such as a unique index over rows the old
//! keys let in twice, stays unread and refuses writes until it is rebuilt by hand.

use std::collections::HashSet;

use pgarbor_common::error::{PgError, Result};
use pgarbor_common::Oid;
use pgarbor_types::text::format::quote_identifier;

use crate::bootstrap::{connect_internal_as, read_catalog_in};
use crate::database::Database;
use crate::session::Session;
use pgarbor_branches::BranchRef;
use crate::types::SessionOptions;

pub(crate) type Seen = HashSet<(BranchRef, Oid)>;

/// Rebuild the old indexes of the database `session` is connected to, once per process.
pub(crate) fn rebuild_old_keys(db: &Database, session: &Session) -> Result<()> {
    if db.inner.engine.is_read_only() {
        return Ok(());
    }
    let fast_key = (BranchRef::id(session.handle.branch()), session.database_oid);
    {
        let seen = db.inner.rebuilt_keys.lock().map_err(|_| PgError::internal("index rebuild lock is poisoned"))?;
        if seen.contains(&fast_key) {
            return Ok(());
        }
    }
    let (id, snapshot) = read_catalog_in(db, &session.branch_name(), session.database_oid)?;
    let branch = BranchRef::id(id);
    let key = (branch.clone(), session.database_oid);
    // Held while rebuilding, so that no other first client runs statements beside the rebuild.
    let mut seen = db.inner.rebuilt_keys.lock().map_err(|_| PgError::internal("index rebuild lock is poisoned"))?;
    if seen.contains(&key) {
        return Ok(());
    }
    if snapshot.data().indexes.values().all(|i| i.keys_by_opclass) {
        seen.insert(key);
        return Ok(());
    }
    let Some(database) = snapshot.database(session.database_oid).map(|d| d.name.clone()) else { return Ok(()) };
    let guc = |name: &str, value: &str| (name.to_string(), value.to_string());
    let options = SessionOptions {
        database,
        startup_gucs: vec![
            guc("search_path", ""),
            guc("event_triggers", "off"),
            guc("default_transaction_read_only", "off"),
            guc("lock_timeout", "2s"),
        ],
        ..SessionOptions::default()
    };
    let mut worker = connect_internal_as(db, &branch, options, pgarbor_catalog::builtin::BOOTSTRAP_SUPERUSER)?;
    worker.simple_query("SELECT 1")?;
    let Some(env) = worker.env.clone() else { return Err(PgError::internal("no catalog environment")) };
    let snapshot = env.snapshot();
    let mut stale = Vec::new();
    for index in snapshot.data().indexes.values().filter(|i| i.stale_opclass_keys(&env)) {
        let namespace = snapshot.relation(index.table).and_then(|t| snapshot.namespace(t.namespace));
        if let Some(namespace) = namespace {
            stale.push(format!("{}.{}", quote_identifier(&namespace.name)?, quote_identifier(&index.name)?));
        }
    }
    let mut busy = false;
    for name in stale {
        // A failure (duplicate keys, say) leaves the index refused, which its users are told of.
        if let Err(error) = worker.simple_query(&format!("REINDEX INDEX {name}")) {
            busy |= error.sqlstate.code() == "55P03";
        }
    }
    if !busy {
        seen.insert(key);
    }
    Ok(())
}
