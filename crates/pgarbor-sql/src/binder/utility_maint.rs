//! REINDEX and CLUSTER binding helpers.
use pgarbor_catalog::model::acl_mode;
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_catalog::{CatalogEnv, RelKind};
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
use sqlparser::ast::{Ident, ObjectName};

use super::super::ddl_alter;
use super::utility_ops::{def_get_boolean, index_oid, may_reindex_all, reindex_command};
use super::{check_database, ident_pos, is_table_like, Binder};
use crate::diag;
use crate::extra_stmt::{MaintenanceOption, ReindexKind};
use crate::ir::{BoundStatement, MaintenanceKind};

/// REINDEX {INDEX|TABLE|SCHEMA|DATABASE|SYSTEM}. Accepted with no physical effect.
pub(super) fn bind_reindex(
    b: &mut Binder,
    kind: ReindexKind,
    options: &[MaintenanceOption],
    name: Option<&ObjectName>,
    concurrently: bool,
) -> Result<BoundStatement> {
    let opts = reindex_options(options)?;
    // The tablespace is looked up and its CREATE right checked when the command runs (PG `ExecReindex`), after
    // the event triggers for the command have fired.
    let tablespace = opts.tablespace.clone();
    let concurrently = concurrently || opts.concurrently;
    // indexcmds.c `ExecReindex`: system catalogs cannot be rebuilt concurrently.
    if kind == ReindexKind::System && concurrently {
        return Err(system_catalogs_stay_concurrently());
    }
    let targets: Vec<Oid> = match kind {
        ReindexKind::Index => {
            let name = name.ok_or_else(|| diag::syntax_error_near(";", None))?;
            if concurrently && names_system_catalog(b, name)? {
                return Err(system_catalogs_stay_concurrently());
            }
            let index = index_oid(b, name)?;
            b.env.check_index_maintain(index)?;
            vec![index]
        }
        ReindexKind::Table => {
            let name = name.ok_or_else(|| diag::syntax_error_near(";", None))?;
            let qn = b.qual(name)?;
            check_database(b, &qn)?;
            let env: &CatalogEnv = b.env;
            let not_table = |n: &str| {
                PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{n}\" is not a table or materialized view"))
            };
            match env.resolve_class(qn.schema.as_deref(), &qn.name)? {
                ClassRef::Index(_) | ClassRef::SystemIndex(_) | ClassRef::Sequence(_) => {
                    return Err(not_table(&qn.name));
                }
                ClassRef::Relation(_) => {}
            }
            let rel = env.resolve_relation(qn.schema.as_deref(), &qn.name)?;
            if concurrently && rel.oid < pgarbor_common::FIRST_NORMAL_OID {
                return Err(system_catalogs_stay_concurrently());
            }
            if !is_table_like(rel.kind) && rel.kind != RelKind::Toast {
                return Err(not_table(&rel.name));
            }
            env.check_relation_privilege(rel, acl_mode::MAINTAIN)?;
            vec![rel.oid]
        }
        ReindexKind::Schema => {
            let name = name.ok_or_else(|| diag::syntax_error_near(";", None))?;
            let qn = b.qual(name)?;
            // The executor takes relation OIDs (an empty list means every user table), so expand the
            // schema here to its tables and materialized views, in OID order (indexcmds.c
            // `ReindexMultipleTables`). A schema without any such relation is a no-op.
            let ns = b.env.namespace_oid(&qn.name)?;
            let owner = b.env.snapshot().namespace(ns).map(|n| n.owner);
            if !may_reindex_all(b.env, owner)? {
                let kind = MaintenanceKind::ReindexNotOwner { schema: Some(ns), command: reindex_command("REINDEX SCHEMA", concurrently) };
                return Ok(BoundStatement::Maintenance { kind, targets: Vec::new(), tablespace });
            }
            let mut tables: Vec<Oid> = b
                .env
                .snapshot()
                .user_relations()
                .filter(|r| r.namespace == ns && matches!(r.kind, RelKind::Table | RelKind::MatView))
                .map(|r| r.oid)
                .collect();
            tables.sort_unstable();
            if tables.is_empty() {
                // Still a REINDEX SCHEMA: the transaction-block check precedes the schema scan.
                if tablespace.is_some() && ns == pgarbor_catalog::builtin::PG_CATALOG_NAMESPACE {
                    b.notice(ddl_alter::system_relations_stay());
                }
                // indexcmds.c `ReindexMultipleInternal`: a catalog table is skipped by a concurrent REINDEX.
                let catalogs = pgarbor_catalog::builtin::SYSTEM_RELS.iter().any(|r| r.namespace == ns && r.kind == b'r');
                let kind = MaintenanceKind::ReindexEmptySchema { concurrently, catalogs };
                return Ok(BoundStatement::Maintenance { kind, targets: Vec::new(), tablespace });
            }
            tables
        }
        ReindexKind::Database | ReindexKind::System => {
            if let Some(name) = name {
                let qn = b.qual(name)?;
                if qn.name != b.ctx.session.database {
                    return Err(PgError::new(
                        SqlState::FEATURE_NOT_SUPPORTED,
                        "can only reindex the currently open database",
                    ));
                }
            }
            let database = b.env.database();
            let owner = b.env.snapshot().database(database).map(|d| d.owner);
            if !may_reindex_all(b.env, owner)? {
                let command = if kind == ReindexKind::System { "REINDEX SYSTEM" } else { "REINDEX DATABASE" };
                let kind = MaintenanceKind::ReindexNotOwner { schema: None, command: reindex_command(command, concurrently) };
                return Ok(BoundStatement::Maintenance { kind, targets: Vec::new(), tablespace });
            }
            Vec::new()
        }
    };
    if opts.verbose {
        match kind {
            ReindexKind::Index => {
                // The index-level line names the index alone (unlike the table-level lines).
                let line = match targets.first().and_then(|&oid| b.env.snapshot().class_identity(oid)) {
                    Some((_, name, _)) => format!("index \"{name}\" was reindexed"),
                    None => return Err(PgError::internal("REINDEX INDEX target has no catalog entry")),
                };
                b.notice(PgError::notice(line).with_severity(Severity::Info));
            }
            ReindexKind::Table | ReindexKind::Schema => {
                reindex_verbose_tables(b, &targets, concurrently, kind == ReindexKind::Schema);
            }
            ReindexKind::Database | ReindexKind::System => {
                // The executor rebuilds every user table when no target is given (see exec `reindex_plan`).
                let mut tables: Vec<Oid> = b
                    .env
                    .snapshot()
                    .user_relations()
                    .filter(|r| matches!(r.kind, RelKind::Table | RelKind::MatView))
                    .map(|r| r.oid)
                    .collect();
                tables.sort_unstable();
                reindex_verbose_tables(b, &tables, concurrently, true);
            }
        }
    }
    let kind = match kind {
        _ if concurrently => {
            MaintenanceKind::ReindexConcurrently { multiple: !matches!(kind, ReindexKind::Index | ReindexKind::Table) }
        }
        ReindexKind::Schema => MaintenanceKind::ReindexMultiple("REINDEX SCHEMA"),
        ReindexKind::Database => MaintenanceKind::ReindexMultiple("REINDEX DATABASE"),
        ReindexKind::System => MaintenanceKind::ReindexMultiple("REINDEX SYSTEM"),
        ReindexKind::Index | ReindexKind::Table => MaintenanceKind::Reindex,
    };
    Ok(BoundStatement::Maintenance { kind, targets, tablespace })
}

fn system_catalogs_stay_concurrently() -> PgError {
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "cannot reindex system catalogs concurrently")
}

fn names_system_catalog(b: &mut Binder, name: &ObjectName) -> Result<bool> {
    let qn = b.qual(name)?;
    let class = b.env.resolve_class(qn.schema.as_deref(), &qn.name)?;
    Ok(matches!(class, ClassRef::SystemIndex(_)))
}

/// `REINDEX (...)` options as PG `ReindexParseOptions` reads them: VERBOSE and CONCURRENTLY take a Boolean
/// (42601 otherwise), TABLESPACE takes a name, and any other name is 42601 at the name's position.
pub(super) struct ReindexOptions {
    verbose: bool,
    concurrently: bool,
    pub(super) tablespace: Option<String>,
}

pub(super) fn reindex_options(options: &[MaintenanceOption]) -> Result<ReindexOptions> {
    let mut out = ReindexOptions { verbose: false, concurrently: false, tablespace: None };
    for opt in options {
        match opt.name.as_str() {
            "VERBOSE" => out.verbose = def_get_boolean(opt)?,
            "CONCURRENTLY" => out.concurrently = def_get_boolean(opt)?,
            "TABLESPACE" => {
                let Some(name) = opt.value.clone() else {
                    return Err(PgError::new(SqlState::SYNTAX_ERROR, "tablespace requires a parameter"));
                };
                out.tablespace = Some(name);
            }
            _ => {
                let shown = opt.name.to_ascii_lowercase();
                return Err(diag::syntax(format!("unrecognized REINDEX option \"{shown}\""), opt.pos));
            }
        }
    }
    Ok(out)
}

/// The INFO lines of `REINDEX (VERBOSE)` for each table in `tables` (indexcmds.c / index.c). Rebuilt one at a time,
/// an index is named alone, and a table is reported only by a command over many (`multiple`), if it has an index.
/// Rebuilt concurrently, both are named with their schema. PG adds a CPU timing detail to these lines; that timing
/// is not produced here.
fn reindex_verbose_tables(b: &mut Binder, tables: &[Oid], concurrently: bool, multiple: bool) {
    let lines: Vec<String> = {
        let snap = b.env.snapshot();
        let qualified = |oid: Oid| match snap.class_identity(oid) {
            Some((ns, name, _)) => match snap.namespace(ns) {
                Some(n) => format!("{}.{}", n.name, name),
                None => name.to_string(),
            },
            None => String::new(),
        };
        let mut lines = Vec::new();
        for &table in tables {
            let indexes = snap.indexes_of(table);
            for idx in &indexes {
                let shown = match snap.class_identity(idx.oid) {
                    Some((_, name, _)) if !concurrently => name.to_string(),
                    _ => qualified(idx.oid),
                };
                lines.push(format!("index \"{shown}\" was reindexed"));
            }
            if concurrently || multiple && !indexes.is_empty() {
                lines.push(format!("table \"{}\" was reindexed", qualified(table)));
            }
        }
        lines
    };
    for line in lines {
        b.notice(PgError::notice(line).with_severity(Severity::Info));
    }
}


/// CLUSTER [table [USING index]]. Plain `CLUSTER table` needs a previously clustered index
/// (indisclustered), else 42704; `targets` = `[table]` or `[table, index]`.
pub(super) fn bind_cluster(
    b: &mut Binder,
    table: Option<&ObjectName>,
    index: Option<&Ident>,
    verbose: bool,
) -> Result<BoundStatement> {
    let mut targets: Vec<Oid> = Vec::new();
    match table {
        Some(name) => {
            // cluster.c raises these errors itself, so none of them carries a statement position.
            let qn = b.qual(name)?;
            check_database(b, &qn)?;
            let env: &CatalogEnv = b.env;
            let not_table = || {
                let message = format!("\"{}\" is not a table or materialized view", qn.name);
                PgError::new(SqlState::WRONG_OBJECT_TYPE, message)
            };
            if !matches!(env.resolve_class(qn.schema.as_deref(), &qn.name)?, ClassRef::Relation(_)) {
                return Err(not_table());
            }
            let rel = env.resolve_relation(qn.schema.as_deref(), &qn.name)?.clone();
            // cluster.c accepts TOAST tables too (RELKIND_TOASTVALUE in check_relation_is_table).
            if !is_table_like(rel.kind) && rel.kind != RelKind::Toast {
                return Err(not_table());
            }
            env.check_relation_privilege(&rel, acl_mode::MAINTAIN)?;
            targets.push(rel.oid);
            match index {
                Some(idx) => {
                    // The index name is looked up in the table's namespace, not the search path
                    // (`get_relname_relid(indexname, RelationGetNamespace(rel))`).
                    let idx_name = b.ident(idx);
                    match env.lookup_class_in_namespace(rel.namespace, &idx_name) {
                        Some(ClassRef::Index(oid)) => {
                            if !env.snapshot().index(oid).is_some_and(|i| i.table == rel.oid) {
                                return Err(PgError::new(
                                    SqlState::WRONG_OBJECT_TYPE,
                                    format!("\"{idx_name}\" is not an index for table \"{}\"", rel.name),
                                ));
                            }
                            ddl_alter::check_index_is_clusterable(env.snapshot(), oid)?;
                            // `targets[1]` is the index that becomes indisclustered (exec records it).
                            targets.push(oid);
                        }
                        Some(ClassRef::SystemIndex(_)) => {}
                        Some(_) => {
                            return Err(PgError::new(
                                SqlState::WRONG_OBJECT_TYPE,
                                format!("\"{idx_name}\" is not an index"),
                            ));
                        }
                        None => {
                            return Err(PgError::new(
                                SqlState::UNDEFINED_OBJECT,
                                format!("index \"{idx_name}\" for table \"{}\" does not exist", rel.name),
                            ));
                        }
                    }
                }
                None => {
                    // Plain `CLUSTER table` reuses the index that an earlier CLUSTER / ALTER TABLE
                    // CLUSTER ON marked indisclustered; none means error 42704 (cluster.c).
                    if !env.snapshot().indexes_of(rel.oid).iter().any(|i| i.clustered) {
                        return Err(PgError::new(
                            SqlState::UNDEFINED_OBJECT,
                            format!("there is no previously clustered index for table \"{}\"", rel.name),
                        ));
                    }
                }
            }
        }
        None => {
            if let Some(idx) = index {
                return Err(diag::syntax_error_near(&idx.value, ident_pos(b, idx)));
            }
        }
    }
    Ok(BoundStatement::Maintenance { kind: MaintenanceKind::Cluster { verbose }, targets, tablespace: None })
}
