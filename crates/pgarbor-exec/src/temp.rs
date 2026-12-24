//! Temporary relations: `ON COMMIT` actions and removal of a session's temporary objects
//! (PG `tablecmds.c` `PreCommit_on_commit_actions`, `namespace.c` `RemoveTempRelations`).

use crate::context::ExecContext;
use crate::ddl_driver::run_ddl;
use crate::ddl_followup::run_followups;
use crate::ddl_drop::truncate_storage;
use pgarbor_catalog::ddl::spec::OnCommitAction;
use pgarbor_catalog::model::{ObjClass, ObjectAddress, Persistence, RelKind};
use pgarbor_catalog::snapshot::CatalogSnapshot;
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

/// A temporary type shadows a permanent one like a temporary table does, so maintenance code running
/// another user's functions may not create one either (18.7 `typecmds.c`). The error undoes the
/// statement that made it.
pub(crate) fn check_restricted_types(snapshot: &CatalogSnapshot, created: &[ObjectAddress]) -> Result<()> {
    let temporary = |namespace: Oid| snapshot.namespace(namespace).is_some_and(|n| n.name.starts_with("pg_temp"));
    for object in created {
        let what = match object.class {
            ObjClass::Relation => match snapshot.relation(object.oid) {
                Some(r) if r.kind == RelKind::CompositeType && temporary(r.namespace) => "temporary table",
                _ => continue,
            },
            ObjClass::Type => match snapshot.type_obj(object.oid) {
                Some(t) if temporary(t.namespace) => "a type in a temporary schema",
                _ => continue,
            },
            _ => continue,
        };
        let message = format!("cannot create {what} within security-restricted operation");
        return Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, message));
    }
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
        let (_, outcome) = run_ddl(cx, |ddl| ddl.drop_quietly(&dropped))?;
        run_followups(cx, &outcome.follow_ups, None, &[])?;
    }
    Ok(())
}

/// Drop every object in this session's temporary namespace (`DISCARD TEMP`, session end).
pub fn drop_temp_objects(cx: &mut ExecContext) -> Result<()> {
    let Some(temp) = cx.se.env.existing_temp_namespace() else { return Ok(()) };
    let target = [ObjectAddress::new(ObjClass::Namespace, temp)];
    let (_, outcome) = run_ddl(cx, |ddl| ddl.drop_quietly(&target))?;
    run_followups(cx, &outcome.follow_ups, None, &[])
}
