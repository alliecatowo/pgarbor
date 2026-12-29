//! Temporary relations: `ON COMMIT` actions and removal of a session's temporary objects
//! (PG `tablecmds.c` `PreCommit_on_commit_actions`, `namespace.c` `RemoveTempRelations`).

use crate::context::ExecContext;
use crate::ddl_driver::{parallel_allowed, run_ddl, with_parallel_ddl};
use crate::ddl_followup::run_followups;
use crate::ddl_drop::truncate_storage;
use pgarbor_catalog::ddl::spec::OnCommitAction;
use pgarbor_catalog::model::{ObjClass, ObjectAddress, Persistence, RelKind, TypeDef};
use pgarbor_catalog::snapshot::CatalogSnapshot;
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{Oid, PgError, Result, SqlState};

/// PG `DefineRelation`: maintenance code running another user's functions may not create
/// temporary tables in this session.
pub(crate) fn check_temp_creation(cx: &ExecContext, persistence: Persistence) -> Result<()> {
    if persistence == Persistence::Temp && cx.stmt.security_restricted {
        return Err(PgError::new(
            SqlState::INSUFFICIENT_PRIVILEGE,
            "cannot create temporary table within security-restricted operation",
        ));
    }
    Ok(())
}

/// A temporary relation or type shadows a permanent type of the same name for the rest of the session, so
/// maintenance code running another user's functions may create neither (18.7 `DefineRelation`,
/// `typecmds.c`). An index has no type and a shell type is allowed. The error undoes the statement.
pub(crate) fn check_restricted_types(snapshot: &CatalogSnapshot, created: &[ObjectAddress]) -> Result<()> {
    let temporary = |namespace: Oid| snapshot.namespace(namespace).is_some_and(|n| n.name.starts_with("pg_temp"));
    let refuse = |what: &str| {
        let message = format!("cannot create {what} within security-restricted operation");
        Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, message))
    };
    // A relation is named before the row type it brings.
    for object in created.iter().filter(|o| o.class == ObjClass::Relation) {
        // Sequences and indexes are not among `relation`s; indexes are allowed.
        let relation = snapshot.relation(object.oid).map(|r| r.namespace);
        if relation.or_else(|| snapshot.sequence(object.oid).map(|q| q.namespace)).is_some_and(temporary) {
            return refuse("temporary table");
        }
    }
    for object in created.iter().filter(|o| o.class == ObjClass::Type) {
        // The multirange of a range type may be named into another schema than its range.
        let found = snapshot.type_obj(object.oid).is_some_and(|t| match &t.def {
            TypeDef::Shell => false,
            TypeDef::Range(range) => {
                temporary(t.namespace) || snapshot.type_obj(range.multirange).is_some_and(|m| temporary(m.namespace))
            }
            _ => temporary(t.namespace),
        });
        if found {
            return refuse("a type in a temporary schema");
        }
    }
    Ok(())
}

/// PG `RELATION_IS_OTHER_TEMP`: only the session that owns a temporary relation has its contents. `what`
/// finishes the message `cannot {what} temporary tables of other sessions`.
pub(crate) fn check_not_other_temp(env: &CatalogEnv, relid: Oid, what: &str) -> Result<()> {
    if !is_other_temp(env, relid) {
        return Ok(());
    }
    let preposition = if what == "create indexes" { " on" } else { "" };
    Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("cannot {what}{preposition} temporary tables of other sessions")))
}

/// Whether `relid`, a table or a sequence, is a temporary relation of another session.
pub(crate) fn is_other_temp(env: &CatalogEnv, relid: Oid) -> bool {
    let Some(own) = env.path().temp_namespace else { return false };
    let snap = env.snapshot();
    let found = snap.relation(relid).map(|r| (r.persistence, r.namespace));
    let found = found.or_else(|| snap.sequence(relid).map(|s| (s.persistence, s.namespace)));
    found.is_some_and(|(persistence, namespace)| persistence == Persistence::Temp && namespace != own)
}

/// Create the session's temporary namespace when `pg_temp` is where unqualified names are created and it
/// does not exist yet: asking for the current schema initializes it (PG `fetch_search_path`,
/// `activeTempCreationPending`).
pub(crate) fn init_pending_namespace(cx: &mut ExecContext) -> Result<()> {
    let path = cx.se.env.path();
    let Some(temp) = path.temp_namespace else { return Ok(()) };
    if path.creation_namespace != Some(temp) || cx.se.env.existing_temp_namespace().is_some() {
        return Ok(());
    }
    if cx.txn.is_read_only() {
        return Err(PgError::new(
            SqlState::READ_ONLY_SQL_TRANSACTION,
            "cannot create temporary tables during a read-only transaction",
        ));
    }
    run_ddl(cx, |ddl| ddl.check_creatable_namespace(temp, ""))?;
    Ok(())
}

/// Run the `ON COMMIT DELETE ROWS` and `ON COMMIT DROP` actions of this session's temporary tables.
pub fn on_commit(cx: &mut ExecContext) -> Result<()> {
    let env = cx.se.env.clone();
    let snap = env.snapshot();
    let Some(temp) = env.existing_temp_namespace() else { return Ok(()) };
    let mut emptied: Vec<Oid> = Vec::new();
    let mut dropped: Vec<ObjectAddress> = Vec::new();
    for rel in snap.user_relations() {
        if rel.namespace != temp {
            continue;
        }
        match rel.on_commit {
            OnCommitAction::DeleteRows => emptied.push(rel.oid),
            OnCommitAction::Drop => dropped.push(ObjectAddress::new(ObjClass::Relation, rel.oid)),
            OnCommitAction::Noop | OnCommitAction::PreserveRows => {}
        }
    }
    // PG `heap_truncate_check_FKs`: every table referencing an emptied one must be emptied too.
    for &parent in &emptied {
        for con in snap.foreign_keys_referencing(parent) {
            if !emptied.contains(&con.table) {
                let name = |oid: Oid| snap.relation(oid).map(|r| r.name.clone()).unwrap_or_default();
                return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "unsupported ON COMMIT and foreign key combination")
                    .with_detail(format!(
                        "Table \"{}\" references \"{}\", but they do not have the same ON COMMIT setting.",
                        name(con.table),
                        name(parent)
                    )));
            }
        }
    }
    truncate_storage(cx, snap, &emptied)?;
    if !dropped.is_empty() {
        // Own-session temp tables have no external dependents; keep parallel DDL mode so COMMIT
        // does not upgrade `cat:version` from ForShare to ForUpdate and deadlock concurrent tests.
        let parallel = parallel_allowed(cx)
            && dropped.iter().all(|a| {
                snap.relation(a.oid).is_some_and(|r| r.kind == RelKind::Table)
                    && !snap.data().triggers.values().any(|t| t.relation == a.oid)
                    && snap
                        .foreign_keys_referencing(a.oid)
                        .into_iter()
                        .all(|fk| snap.relation(fk.table).is_some_and(|r| r.namespace == temp))
                    && snap
                        .inheritance_tree(a.oid)
                        .into_iter()
                        .all(|child| snap.relation(child).is_some_and(|r| r.namespace == temp))
            });
        let (_, outcome) = with_parallel_ddl(cx, parallel, |cx| run_ddl(cx, |ddl| ddl.drop_quietly(&dropped)))?;
        run_followups(cx, &outcome.follow_ups, None, &[])?;
    }
    Ok(())
}

/// Drop every object in this session's temporary namespace (`DISCARD TEMP`, session end).
pub fn drop_temp_objects(cx: &mut ExecContext) -> Result<()> {
    let Some(temp) = cx.se.env.existing_temp_namespace() else { return Ok(()) };
    let mut targets = vec![ObjectAddress::new(ObjClass::Namespace, temp)];
    let toast = pgarbor_catalog::temp_schema::toast_namespace_of_temp(temp);
    if cx.se.env.snapshot().namespace(toast).is_some() {
        targets.push(ObjectAddress::new(ObjClass::Namespace, toast));
    }
    let (_, outcome) = run_ddl(cx, |ddl| ddl.drop_quietly(&targets))?;
    run_followups(cx, &outcome.follow_ups, None, &[])
}

/// [`drop_temp_objects`] for a session that is starting and finds what a dead one left: it waits
/// for nobody's schema change, and fails with 55P03 instead.
pub fn drop_temp_objects_if_free(cx: &mut ExecContext) -> Result<()> {
    if !cx.txn.try_lock_ddl(true)? {
        return Err(PgError::new(SqlState::LOCK_NOT_AVAILABLE, "could not obtain lock on the catalog"));
    }
    drop_temp_objects(cx)
}

/// `DISCARD TEMP`: everything temporary goes, the session's temporary schemas stay.
pub fn discard_temp_objects(cx: &mut ExecContext) -> Result<()> {
    let Some(temp) = cx.se.env.existing_temp_namespace() else { return Ok(()) };
    let (_, outcome) = run_ddl(cx, |ddl| ddl.drop_schema_contents_quietly(temp))?;
    run_followups(cx, &outcome.follow_ups, None, &[])
}
