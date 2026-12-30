//! ALTER TYPE attributes, ALTER VIEW, ALTER INDEX, table options, and CLUSTER ON binders for
//! `ddl_alter`.

use pgarbor_catalog::ddl::statistics::relkind_not_supported_detail;
use pgarbor_catalog::errors;
use pgarbor_catalog::model::RelKind;
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use sqlparser::ast::{
    AlterColumnOperation, AlterIndexOperation, ColumnDef, ColumnOption, ColumnOptionDef, Expr,
    Ident, ObjectName, ObjectNamePart, Statement,
};

use super::super::context::Binder;
use super::super::ddl_view::check_alter_view_check_option;
use super::super::types::{custom_type_pos, is_pseudo_type, resolve_data_type};
use super::col::{cmd_add_column, cmd_drop_columns};
use super::col_type::{cmd_alter_column, cmd_alter_column_type};
use super::perm::{kind_plural, serial_kind};
use super::{alter_target, bind_collation, check_typed_tables, qualify, rename_target, Evolving};
use crate::diag;
use crate::ext_stmt::{AttributeAction, AttributeChange};
use crate::extra_stmt::RelOptionAction;
use crate::ir::{AlterAction, AlterRelKeyword, AlterTableCmd, BoundAlterTable, BoundStatement};

/// `ALTER TYPE t {ADD | DROP | ALTER} ATTRIBUTE ..., ...`. PG looks `t` up as a relation and runs
/// the actions in passes (drops, then type changes, then additions); a type change is prepared
/// against the attributes that exist before the statement. CASCADE only matters for typed tables:
/// the executor carries the change on to them.
pub fn bind_alter_type_attributes(b: &mut Binder, name: &ObjectName, actions: &[AttributeAction]) -> Result<BoundStatement> {
    let qn = qualify(b, name)?;
    // The type name resolves through its namespace first: an unknown schema is 3F000, not 42P01.
    if let Some(schema) = qn.schema_str() {
        b.env.explicit_namespace_oid(schema)?;
    }
    let (oid, kind) = match alter_target(b, &qn)? {
        Some(found) => found,
        None => return Err(errors::relation_does_not_exist(qn.schema_str(), &qn.name)),
    };
    if kind != RelKind::CompositeType {
        return Err(errors::not_a(&qn.name, "composite type"));
    }
    let mut ev = Evolving::load(b.env, oid, &qn.name);
    // PG prepares the actions in the order written. A type change looks up its column and type
    // before the typed tables are checked; a drop or an addition does not.
    let typed_tables = b.env.snapshot().typed_tables_of(oid);
    if !typed_tables.is_empty() {
        for action in actions {
            if let AttributeChange::AlterType { name, data_type, .. } = &action.kind {
                let column = b.ident(name);
                if ev.find(&column).is_none() {
                    return Err(errors::column_of_relation_does_not_exist(&column, &qn.name));
                }
                resolve_data_type(b, data_type, custom_type_pos(b, data_type))?;
            }
            check_typed_tables(b, oid, &qn.name, action.cascade)?;
        }
    }

    let mut retypes: Vec<AlterTableCmd> = Vec::new();
    for action in actions {
        let AttributeChange::AlterType { name, data_type, collation } = &action.kind else { continue };
        let column = b.ident(name);
        if ev.find(&column).is_none() {
            return Err(errors::column_of_relation_does_not_exist(&column, &qn.name));
        }
        let rt = resolve_data_type(b, data_type, custom_type_pos(b, data_type))?;
        if is_pseudo_type(rt.id.oid) {
            return Err(PgError::new(
                SqlState::INVALID_TABLE_DEFINITION,
                format!("column \"{column}\" has pseudo-type {}", b.type_name(rt.id)),
            ));
        }
        let new_collation = match collation {
            Some(c) => Some(bind_collation(b, c, rt.id)?),
            None => None,
        };
        retypes.push(AlterTableCmd::AlterColumnType {
            column: column.clone(),
            new_type: rt.id,
            new_collation,
            new_ndims: rt.ndims,
            using: None,
            new_default: None,
            inheritor_defaults: Vec::new(),
            needs_rewrite: false,
        });
        // A typed table converts its rows and default like ALTER TABLE does.
        for &table in &typed_tables {
            let typed = Evolving::load(b.env, table, b.env.snapshot().relation(table).map_or("", |r| r.name.as_str()));
            let Some(idx) = typed.find(&column) else { continue };
            let mut own = Vec::new();
            cmd_alter_column_type(b, &typed, idx, &column, data_type, None, &mut own)?;
            for mut cmd in own {
                if let AlterTableCmd::AlterColumnType { new_collation: collation, .. } = &mut cmd {
                    *collation = new_collation;
                }
                retypes.push(AlterTableCmd::OnTypedTable { table, cmd: Box::new(cmd) });
            }
        }
    }

    let mut cmds: Vec<AlterTableCmd> = Vec::new();
    for action in actions {
        let AttributeChange::Drop { if_exists, name } = &action.kind else { continue };
        cmd_drop_columns(b, &mut ev, std::slice::from_ref(name), action.cascade, *if_exists, &mut cmds)?;
    }
    cmds.append(&mut retypes);
    for action in actions {
        let AttributeChange::Add { name, data_type, collation } = &action.kind else { continue };
        if serial_kind(data_type).is_some() {
            return Err(PgError::new(
                SqlState::WRONG_OBJECT_TYPE,
                format!("sequence cannot be owned by relation \"{}\"", qn.name),
            )
            .with_detail("This operation is not supported for composite types."));
        }
        let options = collation
            .iter()
            .map(|c| ColumnOptionDef { name: None, option: ColumnOption::Collation(c.clone()) })
            .collect();
        let def = ColumnDef { name: name.clone(), data_type: data_type.clone(), options };
        cmd_add_column(b, &mut ev, &def, false, None, &mut cmds)?;
    }

    Ok(BoundStatement::AlterTable(Box::new(BoundAlterTable {
        relation: oid,
        keyword: AlterRelKeyword::Type,
        commands: cmds,
        only: false,
    })))
}


/// Position of the `AS` keyword that follows the view name in `ALTER VIEW v [(cols)] AS query`.
fn as_keyword_pos(b: &Binder, name: &ObjectName) -> Option<u32> {
    let first = match name.0.first() {
        Some(ObjectNamePart::Identifier(id)) => id,
        _ => return None,
    };
    let start = b.pos_span(first.span)?;
    let text = b.src.text();
    let chars: Vec<char> = text.chars().collect();
    let is_sep = |c: char| c.is_whitespace() || c == '(' || c == ')' || c == ',' || c == ';';
    let mut i = (start as usize).checked_sub(1)?;
    // Skip the name token itself.
    while i < chars.len() && !is_sep(chars[i]) {
        i += 1;
    }
    while i < chars.len() {
        if is_sep(chars[i]) {
            i += 1;
            continue;
        }
        let word_start = i;
        while i < chars.len() && !is_sep(chars[i]) {
            i += 1;
        }
        let word: String = chars[word_start..i].iter().collect();
        if word.eq_ignore_ascii_case("AS") {
            return Some((word_start + 1) as u32);
        }
    }
    None
}

/// `Statement::AlterView`. sqlparser 0.63 only represents `ALTER VIEW v [(cols)] [WITH ..] AS query`,
/// which is not PostgreSQL grammar: PG reports the `AS` keyword as a syntax error. The ALTER VIEW
/// RENAME / OWNER / SET forms do not reach this function (see the contract break notes).
pub fn bind_alter_view(b: &mut Binder, stmt: &Statement) -> Result<BoundStatement> {
    match stmt {
        Statement::AlterView { name, .. } => {
            let pos = as_keyword_pos(b, name);
            Err(diag::syntax_error_near("AS", pos))
        }
        _ => Err(PgError::internal(
            "ddl_alter::bind_alter_view called with a non-ALTER VIEW statement",
        )),
    }
}

/// `ALTER INDEX r RENAME TO new_name` renames any relation but a composite type (PG
/// `RangeVarCallbackForAlterRelation`); only an index is renamed under the weaker lock.
fn rename_by_alter_index(name: &str, (rel, kind): (Oid, RelKind), new_name: String) -> Result<BoundStatement> {
    let keyword = match kind {
        RelKind::CompositeType => {
            return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{name}\" is a composite type"))
                .with_hint("Use ALTER TYPE instead."))
        }
        RelKind::Index | RelKind::PartitionedIndex => AlterRelKeyword::Index,
        _ => AlterRelKeyword::Table,
    };
    let rename = AlterAction::RenameRelation { rel, new_name, keyword };
    Ok(BoundStatement::Alter(Box::new(match keyword {
        AlterRelKeyword::Index => rename,
        _ => AlterAction::Routine { tag: "ALTER INDEX", inner: Box::new(rename) },
    })))
}

/// `Statement::AlterIndex`: `ALTER INDEX i RENAME TO j` (the only form sqlparser represents).
pub fn bind_alter_index(b: &mut Binder, stmt: &Statement) -> Result<BoundStatement> {
    match stmt {
        Statement::AlterIndex { name, operation } => match operation {
            AlterIndexOperation::RenameIndex { index_name } => {
                let qn = qualify(b, name)?;
                let Some(target) = alter_target(b, &qn)? else {
                    return Err(b.env.missing_relation(qn.schema_str(), &qn.name));
                };
                let new_name = rename_target(b, index_name)?;
                rename_by_alter_index(&qn.name, target, new_name)
            }
        },
        _ => Err(PgError::internal(
            "ddl_alter::bind_alter_index called with a non-ALTER INDEX statement",
        )),
    }
}

/// `ExtraStatement::AlterIndexRename`: `ALTER INDEX IF EXISTS i RENAME TO j`. A missing index is a
/// NOTICE and a no-op; the error for a missing index carries no position, like PG's.
pub fn bind_alter_index_rename(
    b: &mut Binder,
    if_exists: bool,
    name: &ObjectName,
    new_name: &Ident,
) -> Result<BoundStatement> {
    let qn = qualify(b, name)?;
    let target = match alter_target(b, &qn)? {
        Some(target) => target,
        None if if_exists => {
            return Ok(BoundStatement::Noop {
                tag: "ALTER INDEX".to_string(),
                notices: vec![errors::kind_does_not_exist_skipping("relation", None, &qn.name)],
            })
        }
        None => return Err(b.env.missing_relation(qn.schema_str(), &qn.name)),
    };
    let new_name = b.ident(new_name);
    rename_by_alter_index(&qn.name, target, new_name)
}

pub(in crate::binder) fn system_relations_stay() -> PgError {
    PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, "cannot move system relations, skipping all")
        .with_severity(pgarbor_common::Severity::Warning)
}

pub(in crate::binder) fn multiple_set_tablespace() -> PgError {
    PgError::new(SqlState::SYNTAX_ERROR, "cannot have multiple SET TABLESPACE subcommands")
}

/// `ExtraStatement::AlterIndexColumnOptions`: `ALTER INDEX [IF EXISTS] i ALTER COLUMN c SET (..)` /
/// `RESET (..)`. PG checks the relation first, then refuses the subcommand for every index (SQLSTATE
/// 42809, detail by kind, "...for indexes." or "...for partitioned indexes."); the column is not looked up.
pub fn bind_alter_index_column_options(
    b: &mut Binder,
    if_exists: bool,
    name: &ObjectName,
    set: bool,
) -> Result<BoundStatement> {
    let qn = qualify(b, name)?;
    match alter_target(b, &qn)? {
        Some((oid, kind @ (RelKind::Index | RelKind::PartitionedIndex))) => {
            let kind = b.env.snapshot().class_identity(oid).map_or(kind, |(_, _, kind)| kind);
            let verb = if set { "SET" } else { "RESET" };
            Err(PgError::new(
                SqlState::WRONG_OBJECT_TYPE,
                format!("ALTER action ALTER COLUMN ... {verb} cannot be performed on relation \"{}\"", qn.name),
            )
            .with_detail(relkind_not_supported_detail(kind)))
        }
        Some(_) => Err(errors::not_a(&qn.name, "index")),
        None if if_exists => Ok(BoundStatement::Noop {
            tag: "ALTER INDEX".to_string(),
            notices: vec![errors::kind_does_not_exist_skipping("relation", qn.schema_str(), &qn.name)],
        }),
        None => Err(errors::relation_does_not_exist(qn.schema_str(), &qn.name)),
    }
}

/// `ExtraStatement::AlterIndexColumnStatistics`.
pub fn bind_alter_index_column_statistics(
    b: &mut Binder,
    if_exists: bool,
    name: &ObjectName,
    column: &pgarbor_catalog::ddl::spec::IndexColumnSpec,
    target: i32,
) -> Result<BoundStatement> {
    let qn = qualify(b, name)?;
    let index = match alter_target(b, &qn)? {
        Some((oid, RelKind::Index)) | Some((oid, RelKind::PartitionedIndex)) => oid,
        Some(_) => return Err(errors::not_a(&qn.name, "index")),
        None if if_exists => {
            return Ok(BoundStatement::Noop {
                tag: "ALTER INDEX".to_string(),
                notices: vec![errors::kind_does_not_exist_skipping("relation", None, &qn.name)],
            })
        }
        None => return Err(b.env.missing_relation(qn.schema_str(), &qn.name)),
    };
    Ok(BoundStatement::Alter(Box::new(AlterAction::IndexStatistics { index, column: column.clone(), target })))
}

/// `ExtraStatement::AlterIndex`: `ALTER INDEX [IF EXISTS] i SET (..) | RESET (..) | SET TABLESPACE t`,
/// comma-separated. PG applies the subcommands in order; the catalog takes one reset list and one set
/// list and applies the resets first, so a RESET after a SET in the same statement is 0A000 here.
pub fn bind_alter_index_options(
    b: &mut Binder,
    if_exists: bool,
    name: &ObjectName,
    actions: &[RelOptionAction],
) -> Result<BoundStatement> {
    let qn = qualify(b, name)?;
    let oid = match alter_target(b, &qn)? {
        Some((oid, RelKind::Index)) | Some((oid, RelKind::PartitionedIndex)) => oid,
        Some(_) => return Err(errors::not_a(&qn.name, "index")),
        None if if_exists => {
            return Ok(BoundStatement::Noop {
                tag: "ALTER INDEX".to_string(),
                notices: vec![errors::kind_does_not_exist_skipping("relation", None, &qn.name)],
            })
        }
        None => return Err(b.env.missing_relation(qn.schema_str(), &qn.name)),
    };
    let mut set: Vec<String> = Vec::new();
    let mut tablespace: Option<String> = None;
    let mut reset: Vec<String> = Vec::new();
    for action in actions {
        match action {
            RelOptionAction::SetOptions(opts) => set.extend(opts.iter().cloned()),
            RelOptionAction::ResetOptions(names) => {
                if !set.is_empty() {
                    return Err(diag::unsupported_construct(
                        "ALTER INDEX ... RESET after SET in one statement",
                        None,
                    ));
                }
                reset.extend(names.iter().cloned());
            }
            RelOptionAction::SetTablespace(id) => {
                if tablespace.is_some() {
                    return Err(multiple_set_tablespace());
                }
                tablespace = Some(b.ident(id));
            }
        }
    }
    let Some(tablespace) = tablespace else {
        return Ok(BoundStatement::Alter(Box::new(AlterAction::IndexOptions { index: oid, set, reset })));
    };
    let mut commands = vec![AlterTableCmd::SetTablespace(tablespace)];
    if !(set.is_empty() && reset.is_empty()) {
        commands.push(AlterTableCmd::SetOptions { set, reset });
    }
    let keyword = AlterRelKeyword::Index;
    Ok(BoundStatement::AlterTable(Box::new(BoundAlterTable { relation: oid, keyword, commands, only: false })))
}

/// `ExtraStatement::AlterTableOptions`: `ALTER TABLE [IF EXISTS] t RESET (..)` (optionally followed by more
/// `SET (..)` / `RESET (..)` actions). The catalog applies resets before sets, so a RESET after a SET in
/// one statement is 0A000 here.
pub fn bind_alter_table_options(
    b: &mut Binder,
    if_exists: bool,
    name: &ObjectName,
    actions: &[RelOptionAction],
) -> Result<BoundStatement> {
    let qn = qualify(b, name)?;
    let oid = match alter_target(b, &qn)? {
        Some((oid, RelKind::Table | RelKind::PartitionedTable | RelKind::View | RelKind::MatView | RelKind::Index)) => oid,
        Some((_, kind)) => {
            let action = if matches!(actions.first(), Some(RelOptionAction::SetOptions(_))) { "SET" } else { "RESET" };
            return Err(errors::alter_action_not_supported(action, &qn.name, kind_plural(kind)));
        }
        None if if_exists => {
            return Ok(BoundStatement::Noop {
                tag: "ALTER TABLE".to_string(),
                notices: vec![errors::kind_does_not_exist_skipping("relation", None, &qn.name)],
            })
        }
        None => return Err(b.env.missing_relation(qn.schema_str(), &qn.name)),
    };
    let mut set: Vec<String> = Vec::new();
    let mut reset: Vec<String> = Vec::new();
    for action in actions {
        match action {
            RelOptionAction::SetOptions(opts) => set.extend(opts.iter().cloned()),
            RelOptionAction::ResetOptions(names) => {
                if !set.is_empty() {
                    return Err(diag::unsupported_construct("ALTER TABLE ... RESET after SET in one statement", None));
                }
                reset.extend(names.iter().cloned());
            }
            RelOptionAction::SetTablespace(_) => return Err(diag::syntax_error_near("TABLESPACE", None)),
        }
    }
    Ok(BoundStatement::AlterTable(Box::new(BoundAlterTable {
        relation: oid,
        keyword: AlterRelKeyword::Table,
        commands: vec![AlterTableCmd::SetOptions { set, reset }],
        only: false,
    })))
}

/// PG `check_index_is_clusterable`: an index can only order its table if its access method can, it
/// covers every row and it is valid.
pub(crate) fn check_index_is_clusterable(snap: &pgarbor_catalog::snapshot::CatalogSnapshot, index: Oid) -> Result<()> {
    let Some(index) = snap.index(index) else { return Ok(()) };
    let reason = if !index.method.can_cluster() {
        format!("cannot cluster on index \"{}\" because access method does not support clustering", index.name)
    } else if index.predicate.is_some() {
        format!("cannot cluster on partial index \"{}\"", index.name)
    } else if !index.valid {
        format!("cannot cluster on invalid index \"{}\"", index.name)
    } else {
        return Ok(());
    };
    Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, reason))
}

/// The command of `CLUSTER ON index` (`Some`) or `SET WITHOUT CLUSTER` on the table `rel`. The index
/// name is looked up in the table's namespace; a partitioned table takes no cluster mark.
pub(super) fn cluster_command(b: &mut Binder, rel: Oid, rel_name: &str, index: Option<&Ident>) -> Result<AlterTableCmd> {
    let namespace = b.env.snapshot().relation(rel).map(|r| r.namespace);
    let target = match index {
        None => None,
        Some(id) => {
            let idx_name = b.ident(id);
            let class = namespace.and_then(|ns| b.env.lookup_class_in_namespace(ns, &idx_name));
            let Some(class) = class else {
                return Err(PgError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!("index \"{idx_name}\" for table \"{rel_name}\" does not exist"),
                ));
            };
            match class {
                ClassRef::Index(i) if b.env.snapshot().index(i).is_some_and(|x| x.table == rel) => {
                    check_index_is_clusterable(b.env.snapshot(), i)?;
                    Some(i)
                }
                ClassRef::Index(_) | ClassRef::SystemIndex(_) => {
                    return Err(PgError::new(
                        SqlState::WRONG_OBJECT_TYPE,
                        format!("\"{idx_name}\" is not an index for table \"{rel_name}\""),
                    ))
                }
                _ => return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{idx_name}\" is not an index"))),
            }
        }
    };
    if b.env.snapshot().relation(rel).is_some_and(|r| r.kind == RelKind::PartitionedTable) {
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "cannot mark index clustered in partitioned table"));
    }
    Ok(AlterTableCmd::ClusterOn { index: target })
}

/// `ExtraStatement::AlterTableCluster`: `ALTER TABLE [IF EXISTS] t CLUSTER ON idx` / `SET WITHOUT CLUSTER`.
/// The index is looked up in the table's namespace and must index this table (tablecmds.c
/// `ATExecClusterOn`: 42704 `index "i" for table "t" does not exist`).
pub fn bind_alter_table_cluster(
    b: &mut Binder,
    if_exists: bool,
    name: &ObjectName,
    index: Option<&Ident>,
) -> Result<BoundStatement> {
    let qn = qualify(b, name)?;
    let oid = match alter_target(b, &qn)? {
        Some((oid, RelKind::Table | RelKind::MatView | RelKind::PartitionedTable)) => oid,
        Some(_) => return Err(errors::not_a(&qn.name, "table or materialized view")),
        None if if_exists => {
            return Ok(BoundStatement::Noop {
                tag: "ALTER TABLE".to_string(),
                notices: vec![errors::kind_does_not_exist_skipping("relation", None, &qn.name)],
            })
        }
        None => return Err(b.env.missing_relation(qn.schema_str(), &qn.name)),
    };
    let command = cluster_command(b, oid, &qn.name, index)?;
    Ok(BoundStatement::AlterTable(Box::new(BoundAlterTable {
        relation: oid,
        keyword: AlterRelKeyword::Table,
        commands: vec![command],
        only: false,
    })))
}


/// `ExtraStatement::AlterView`: `ALTER VIEW [IF EXISTS] v SET (..) | RESET (..)`, comma-separated.
/// `SET (check_option = ..)` requires an automatically updatable view (checked by
/// `ddl_view::check_alter_view_check_option`, before the catalog applies the change).
pub fn bind_alter_view_options(
    b: &mut Binder,
    if_exists: bool,
    name: &ObjectName,
    actions: &[RelOptionAction],
) -> Result<BoundStatement> {
    let qn = qualify(b, name)?;
    let oid = match alter_target(b, &qn)? {
        Some((oid, RelKind::View)) => oid,
        Some(_) => return Err(errors::not_a(&qn.name, "view")),
        None if if_exists => {
            return Ok(BoundStatement::Noop {
                tag: "ALTER VIEW".to_string(),
                notices: vec![errors::kind_does_not_exist_skipping("relation", None, &qn.name)],
            })
        }
        None => return Err(b.env.missing_relation(qn.schema_str(), &qn.name)),
    };
    let mut set: Vec<String> = Vec::new();
    let mut reset: Vec<String> = Vec::new();
    for action in actions {
        match action {
            RelOptionAction::SetOptions(opts) => set.extend(opts.iter().cloned()),
            RelOptionAction::ResetOptions(names) => {
                if !set.is_empty() {
                    return Err(diag::unsupported_construct(
                        "ALTER VIEW ... RESET after SET in one statement",
                        None,
                    ));
                }
                reset.extend(names.iter().cloned());
            }
            RelOptionAction::SetTablespace(_) => {
                return Err(errors::alter_action_not_supported("SET TABLESPACE", &qn.name, kind_plural(RelKind::View)));
            }
        }
    }
    check_alter_view_check_option(b, oid, &set)?;
    Ok(BoundStatement::Alter(Box::new(AlterAction::ViewOptions { view: oid, set, reset })))
}

/// `ExtraStatement::AlterViewColumnDefault`: `ALTER VIEW [IF EXISTS] v ALTER [COLUMN] c SET DEFAULT e`
/// or `DROP DEFAULT`. The column is bound exactly like `ALTER TABLE ... ALTER COLUMN c SET DEFAULT`
/// (`cmd_alter_column`), and the command list runs through the same `AlterTableCmd::SetDefault`
/// catalog call, tagged `ALTER VIEW`. A non-view relation is 42809 `"x" is not a view`.
pub fn bind_alter_view_column_default(
    b: &mut Binder,
    if_exists: bool,
    name: &ObjectName,
    column: &Ident,
    default: Option<&Expr>,
) -> Result<BoundStatement> {
    let qn = qualify(b, name)?;
    let oid = match alter_target(b, &qn)? {
        Some((oid, RelKind::View)) => oid,
        Some(_) => return Err(errors::not_a(&qn.name, "view")),
        None if if_exists => {
            return Ok(BoundStatement::Noop {
                tag: "ALTER VIEW".to_string(),
                notices: vec![errors::kind_does_not_exist_skipping("relation", None, &qn.name)],
            })
        }
        None => return Err(b.env.missing_relation(qn.schema_str(), &qn.name)),
    };
    let op = match default {
        Some(value) => AlterColumnOperation::SetDefault { value: value.clone() },
        None => AlterColumnOperation::DropDefault,
    };
    let mut ev = Evolving::load(b.env, oid, &qn.name);
    let mut commands: Vec<AlterTableCmd> = Vec::new();
    cmd_alter_column(b, &mut ev, column, &op, &mut commands)?;
    Ok(BoundStatement::AlterTable(Box::new(BoundAlterTable {
        relation: oid,
        keyword: AlterRelKeyword::View,
        commands,
        only: false,
    })))
}
