//! Binding for mixed `ALTER [FOREIGN] TABLE` statements that combine standalone `OPTIONS (...)`
//! or `ALTER [COLUMN] col OPTIONS (...)` actions with other `ALTER TABLE` actions.

use pgarbor_catalog::ddl::common::is_system_column_name;
use pgarbor_catalog::errors;
use pgarbor_catalog::model::RelKind;
use pgarbor_common::{PgError, Result, SqlState};
use sqlparser::ast::{AlterTable, AlterTableOperation, Ident, Statement};

use super::context::Binder;
use super::ddl_alter::{
    alter_target, bind_op, disallowed_action, kind_plural, not_implemented, qualify,
    refuse_on_typed_table, syntax_at, Evolving,
};
use crate::ext_stmt::OptionElem;
use crate::ir::{AlterRelKeyword, AlterTableCmd, BoundAlterTable, BoundStatement};
use crate::parser::{Parsed, RawStatement};

/// Bind `ForeignStmt::TableMixed`.
pub(super) fn bind_mixed(
    b: &mut Binder,
    foreign: bool,
    alter: &RawStatement,
    slots: &[Option<(Option<Ident>, Vec<OptionElem>)>],
) -> Result<BoundStatement> {
    let at = match &alter.parsed {
        Parsed::Ast(ast) => match ast.as_ref() {
            Statement::AlterTable(at) => at,
            _ => return Err(PgError::internal("mixed ALTER TABLE did not parse as AlterTable")),
        },
        Parsed::Extra(_) => return Err(PgError::internal("mixed ALTER TABLE did not parse as AST")),
    };
    let saved_id = std::mem::replace(&mut b.identity_groups, alter.identity_groups.iter().cloned().collect());
    let saved_fk = std::mem::replace(&mut b.fk_set_groups, alter.fk_set_groups.clone());
    let saved_layout = std::mem::replace(&mut b.table_layout, alter.table_layout.clone());
    let res = bind_mixed_inner(b, foreign, at, slots);
    b.identity_groups = saved_id;
    b.fk_set_groups = saved_fk;
    b.table_layout = saved_layout;
    res
}

fn bind_mixed_inner(
    b: &mut Binder,
    foreign: bool,
    at: &AlterTable,
    slots: &[Option<(Option<Ident>, Vec<OptionElem>)>],
) -> Result<BoundStatement> {
    if at.location.is_some() {
        return Err(syntax_at("LOCATION"));
    }
    if at.on_cluster.is_some() {
        return Err(syntax_at("ON"));
    }
    if at.table_type.is_some() {
        return Err(syntax_at(""));
    }
    let qn = qualify(b, &at.name)?;
    let (oid, kind) = match alter_target(b, &qn)? {
        Some(found) => found,
        None => {
            if at.if_exists {
                return Ok(BoundStatement::Noop {
                    tag: if foreign { "ALTER FOREIGN TABLE" } else { "ALTER TABLE" }.to_string(),
                    notices: vec![errors::kind_does_not_exist_skipping("relation", None, &qn.name)],
                });
            }
            return Err(b.env.missing_relation(qn.schema_str(), &qn.name));
        }
    };
    if foreign && kind != RelKind::ForeignTable {
        return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{}\" is not a foreign table", qn.name)));
    }
    if kind == RelKind::CompositeType {
        return Err(
            PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{}\" is a composite type", qn.name))
                .with_hint("Use ALTER TYPE instead."),
        );
    }
    let renames = |op: &AlterTableOperation| {
        matches!(
            op,
            AlterTableOperation::RenameTable { .. }
                | AlterTableOperation::RenameColumn { .. }
                | AlterTableOperation::RenameConstraint { .. }
        )
    };
    if slots.len() > 1
        && let Some(at_rename) = at.operations.iter().position(renames)
    {
        return Err(syntax_at(if at_rename == 0 && matches!(slots.first(), Some(None)) { "," } else { "RENAME" }));
    }
    if slots.len() > 1
        && at.operations.iter().any(|op| {
            matches!(op, AlterTableOperation::RenameTable { .. } | AlterTableOperation::OwnerTo { .. })
        })
    {
        return Err(not_implemented("combining this ALTER TABLE action with others"));
    }
    if let Some(rel) = b.env.snapshot().relation(oid) {
        super::ddl_table::remember_identity_table(b, rel.namespace, &qn.name);
    }
    let mut ev = Evolving::load(b.env, oid, &qn.name);
    let mut cmds: Vec<AlterTableCmd> = Vec::new();
    let is_add = |op: &AlterTableOperation| {
        matches!(op, AlterTableOperation::AddColumn { .. } | AlterTableOperation::AddConstraint { .. })
    };
    let added = b.table_layout.as_mut().map(|l| std::mem::take(&mut l.elements)).unwrap_or_default();
    let index_clauses = added
        .iter()
        .flat_map(|e| &e.clauses)
        .any(|c| !c.index_options.is_empty() || c.index_tablespace.is_some());
    if index_clauses && added.len() != at.operations.iter().filter(|op| is_add(op)).count() {
        return Err(not_implemented("ALTER TABLE ADD of an index constraint with options next to this other ADD"));
    }
    let mut added = added.into_iter();
    let mut ops = at.operations.iter();
    for slot in slots {
        match slot {
            None => {
                let op = ops
                    .next()
                    .ok_or_else(|| PgError::internal("mixed ALTER TABLE missing parsed operation"))?;
                if is_add(op) {
                    ev.added = added.next();
                }
                if let Some(action) = disallowed_action(b.table_layout.as_ref(), kind, op) {
                    let real_kind = b.env.snapshot().class_identity(oid).map_or(kind, |(_, _, k)| k);
                    return Err(errors::alter_action_not_supported(action, &qn.name, kind_plural(real_kind)));
                }
                if b.env.snapshot().relation(oid).is_some_and(|r| r.of_type.is_some()) {
                    refuse_on_typed_table(b, op)?;
                }
                bind_op(b, &mut ev, op, &mut cmds)?;
            }
            Some((col, opts)) => {
                if kind != RelKind::ForeignTable {
                    let real_kind = b.env.snapshot().class_identity(oid).map_or(kind, |(_, _, k)| k);
                    let action = if col.is_some() { "ALTER COLUMN ... OPTIONS" } else { "OPTIONS" };
                    return Err(errors::alter_action_not_supported(action, &qn.name, kind_plural(real_kind)));
                }
                let column = match col {
                    None => None,
                    Some(ident) => {
                        let col_name = b.ident(ident);
                        if is_system_column_name(&col_name) {
                            return Err(errors::cannot_alter_system_column(&col_name));
                        }
                        if ev.find(&col_name).is_none() {
                            return Err(PgError::new(
                                SqlState::UNDEFINED_COLUMN,
                                format!("column \"{col_name}\" of relation \"{}\" does not exist", ev.rel_name),
                            ));
                        }
                        Some(col_name)
                    }
                };
                cmds.push(AlterTableCmd::ForeignOptions { column, changes: super::ddl_ext::option_changes(b, opts) });
            }
        }
    }
    let keyword = if foreign || kind == RelKind::ForeignTable {
        AlterRelKeyword::ForeignTable
    } else {
        AlterRelKeyword::Table
    };
    Ok(BoundStatement::AlterTable(Box::new(BoundAlterTable {
        relation: oid,
        keyword,
        commands: cmds,
        only: at.only,
    })))
}

#[cfg(test)]
mod tests {
    use pgarbor_catalog::ddl::foreign::{ForeignDdl, OptionAction, OptionChange};
    use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableExtra, CreateTableSpec, ForeignTableSpec};
    use pgarbor_catalog::model::{Persistence, RelKind};
    use pgarbor_catalog::testing;
    use pgarbor_types::context::IoConfig;
    use pgarbor_types::TypeId;

    use super::super::{bind, BindContext, BindSession};
    use crate::ir::{AlterRelKeyword, AlterTableCmd, BoundStatement};

    fn setup_env() -> pgarbor_catalog::CatalogEnv {
        let (mut kv, env) = testing::bootstrapped().unwrap();
        let (_, env) = testing::run(&mut kv, &env, |ddl| {
            ddl.run_foreign(&ForeignDdl::CreateWrapper {
                name: "fdw".into(),
                handler: None,
                validator: None,
                options: vec![],
            })?;
            ddl.run_foreign(&ForeignDdl::CreateServer {
                if_not_exists: false,
                name: "srv".into(),
                server_type: None,
                version: None,
                wrapper: "fdw".into(),
                options: vec![],
            })?;
            let ft_spec = CreateTableSpec {
                namespace: pgarbor_catalog::builtin::PUBLIC_NAMESPACE,
                name: "ft".into(),
                owner: 10,
                kind: RelKind::ForeignTable,
                persistence: Persistence::Permanent,
                columns: vec![ColumnSpec::new("a", TypeId::INT4)],
                constraints: vec![],
                options: vec![],
                if_not_exists: false,
                inherits: vec![],
                extra: CreateTableExtra {
                    foreign: Some(ForeignTableSpec { server: "srv".into(), options: vec![], columns: vec![] }),
                    ..Default::default()
                },
            };
            ddl.create_table(&ft_spec)?;
            let t_spec = CreateTableSpec {
                namespace: pgarbor_catalog::builtin::PUBLIC_NAMESPACE,
                name: "t".into(),
                owner: 10,
                kind: RelKind::Table,
                persistence: Persistence::Permanent,
                columns: vec![ColumnSpec::new("a", TypeId::INT4)],
                constraints: vec![],
                options: vec![],
                if_not_exists: false,
                inherits: vec![],
                extra: Default::default(),
            };
            ddl.create_table(&t_spec)?;
            Ok(())
        })
        .unwrap();
        env
    }

    fn bind_sql(env: &pgarbor_catalog::CatalogEnv, sql: &str) -> pgarbor_common::Result<BoundStatement> {
        let raw = crate::parser::parse_one(sql)?;
        let ctx = BindContext {
            env,
            session: BindSession { database: "postgres".into() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        Ok(bind(&raw, &ctx)?.statement)
    }

    #[test]
    fn mixed_add_column_and_options_binds_in_order() {
        let env = setup_env();
        let stmt = bind_sql(
            &env,
            "ALTER FOREIGN TABLE ft ADD COLUMN b text, ALTER COLUMN b OPTIONS (ADD force_not_null 'true'), OPTIONS (SET format 'text')",
        )
        .unwrap();
        let BoundStatement::AlterTable(at) = stmt else { panic!("expected AlterTable") };
        assert_eq!(at.keyword, AlterRelKeyword::ForeignTable);
        assert_eq!(at.commands.len(), 3);
        assert!(matches!(&at.commands[0], AlterTableCmd::AddColumn { spec, .. } if spec.name == "b"));
        assert_eq!(
            at.commands[1],
            AlterTableCmd::ForeignOptions {
                column: Some("b".into()),
                changes: vec![OptionChange { action: OptionAction::Add, name: "force_not_null".into(), value: "true".into() }],
            }
        );
        assert_eq!(
            at.commands[2],
            AlterTableCmd::ForeignOptions {
                column: None,
                changes: vec![OptionChange { action: OptionAction::Set, name: "format".into(), value: "text".into() }],
            }
        );
    }

    #[test]
    fn drop_then_column_options_and_regular_table_errors() {
        let env = setup_env();
        let err = bind_sql(&env, "ALTER FOREIGN TABLE ft DROP COLUMN a, ALTER COLUMN a OPTIONS (SET x '1')").unwrap_err();
        assert_eq!(err.sqlstate, pgarbor_common::SqlState::UNDEFINED_COLUMN);
        let err = bind_sql(&env, "ALTER TABLE t ADD COLUMN b int, OPTIONS (SET x '1')").unwrap_err();
        assert_eq!(err.sqlstate, pgarbor_common::SqlState::WRONG_OBJECT_TYPE);
        let err = bind_sql(&env, "ALTER FOREIGN TABLE t ADD COLUMN b int, OPTIONS (SET x '1')").unwrap_err();
        assert_eq!(err.sqlstate, pgarbor_common::SqlState::WRONG_OBJECT_TYPE);
        let err = bind_sql(&env, "ALTER FOREIGN TABLE ft ALTER COLUMN ctid OPTIONS (SET x '1'), ADD COLUMN b int").unwrap_err();
        assert_eq!(err.sqlstate, pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED);
        let noop = bind_sql(&env, "ALTER FOREIGN TABLE IF EXISTS missing ADD COLUMN b int, OPTIONS (SET x '1')").unwrap();
        assert!(matches!(noop, BoundStatement::Noop { ref tag, .. } if tag == "ALTER FOREIGN TABLE"));
    }
}
