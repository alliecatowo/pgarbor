//! Temporary relations: `ON COMMIT` actions and removal of a session's temporary objects
//! (PG `tablecmds.c` `PreCommit_on_commit_actions`, `namespace.c` `RemoveTempRelations`).

use crate::context::ExecContext;
use crate::ddl_driver::run_ddl;
use crate::ddl_followup::run_followups;
use crate::ddl_drop::truncate_storage;
use pgarbor_catalog::ddl::spec::OnCommitAction;
use pgarbor_catalog::model::{ObjClass, ObjectAddress, Persistence, TypeDef};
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
        let found = snapshot.type_obj(object.oid).is_some_and(|t| !matches!(t.def, TypeDef::Shell) && temporary(t.namespace));
        if found {
            return refuse("a type in a temporary schema");
        }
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
