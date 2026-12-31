//! Sub-command dispatch (`bind_op`) and marker/replica helpers for `ddl_alter`.

use pgarbor_catalog::ddl::alter_column::ReplicaIdentitySetting;
use pgarbor_catalog::ddl::trigger::TriggerSelector;
use pgarbor_catalog::model::{RelKind, TriggerEnabled};
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_common::{PgError, Result, SqlState};
use sqlparser::ast::{
    AlterTableOperation, DropBehavior as AstDropBehavior, Ident, ReplicaIdentity,
};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::Parser;

use super::super::context::Binder;
use super::super::ddl_constraint::bind_table_constraint;
use super::super::ddl_table::place_constraint_clause;
use super::col::{cmd_add_column, cmd_drop_columns, cmd_rename_column};
use super::col_type::cmd_alter_column;
use super::objects::{cluster_command, multiple_set_tablespace};
use super::part::inherit_parent;
use super::perm::{foreign_keyword, reloption_strings, trigger_selector};
use super::{not_implemented, syntax_at, without_position, Evolving};
use crate::diag;
use crate::ir::AlterTableCmd;
use crate::table_layout::AlterOpMarker;

fn replica_setting(
    b: &mut Binder,
    ev: &Evolving,
    identity: &ReplicaIdentity,
) -> Result<ReplicaIdentitySetting> {
    Ok(match identity {
        ReplicaIdentity::Nothing => ReplicaIdentitySetting::Nothing,
        ReplicaIdentity::Full => ReplicaIdentitySetting::Full,
        ReplicaIdentity::Default => ReplicaIdentitySetting::Default,
        ReplicaIdentity::Index(id) => {
            let idx_name = b.ident(id);
            match b.env.lookup_class(None, &idx_name)? {
                Some(ClassRef::Index(oid)) | Some(ClassRef::SystemIndex(oid)) => {
                    ReplicaIdentitySetting::UsingIndex(oid)
                }
                _ => {
                    return Err(PgError::new(
                        SqlState::UNDEFINED_OBJECT,
                        format!(
                            "index \"{idx_name}\" for table \"{}\" does not exist",
                            ev.rel_name
                        ),
                    ));
                }
            }
        }
    })
}

fn bind_add_constraint(
    b: &mut Binder,
    ev: &Evolving,
    constraint: &sqlparser::ast::TableConstraint,
    not_valid: bool,
    out: &mut Vec<AlterTableCmd>,
) -> Result<()> {
    // PG `transformTableConstraint`: a foreign table has no index constraints nor foreign keys.
    let foreign = b.env.snapshot().relation(ev.oid).is_some_and(|r| r.kind == RelKind::ForeignTable);
    let kind = match constraint {
        sqlparser::ast::TableConstraint::PrimaryKey(_) | sqlparser::ast::TableConstraint::PrimaryKeyUsingIndex(_) => {
            Some("primary key")
        }
        sqlparser::ast::TableConstraint::Unique(_) | sqlparser::ast::TableConstraint::UniqueUsingIndex(_) => {
            Some("unique")
        }
        _ => None,
    };
    if let (true, Some(kind)) = (foreign, kind) {
        let pos = ev.added.as_ref().and_then(|e| e.clauses.first()).map(|c| c.body_pos);
        let message = format!("{kind} constraints are not supported on foreign tables");
        return Err(diag::with_position(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, message), pos));
    }
    let tctx = ev.constraint_ctx(None);
    let check = matches!(constraint, sqlparser::ast::TableConstraint::Check(_));
    let bound = bind_table_constraint(b, constraint, &tctx);
    let mut spec = bound.map_err(|e| if check { without_position(e) } else { e })?;
    place_constraint_clause(&mut spec, ev.added.as_ref().and_then(|e| e.clauses.first()));
    let written_not_valid =
        ev.added.as_ref().and_then(|e| e.clauses.first()).is_some_and(|c| c.attrs.not_valid);
    if not_valid || written_not_valid {
        spec.not_valid = true;
    }
    out.push(AlterTableCmd::AddConstraint(spec));
    Ok(())
}

fn bind_validate_op(
    b: &mut Binder,
    ev: &Evolving,
    name: &Ident,
    out: &mut Vec<AlterTableCmd>,
) -> Result<()> {
    let marker = b.table_layout.as_ref().and_then(|l| l.alter_op(name.span)).cloned();
    match marker {
        Some(AlterOpMarker::AlterConstraint { name: cname, quoted, deferrable, initially_deferred, enforced, inherit }) => {
            let written = Ident { value: cname, quote_style: quoted.then_some('"'), span: name.span };
            out.push(AlterTableCmd::AlterConstraint { name: b.ident(&written), deferrable, initially_deferred, enforced, inherit });
            Ok(())
        }
        Some(AlterOpMarker::SetAccessMethod(method)) => {
            if out.iter().any(|c| matches!(c, AlterTableCmd::SetAccessMethod(_))) {
                return Err(PgError::new(SqlState::SYNTAX_ERROR, "cannot have multiple SET ACCESS METHOD subcommands"));
            }
            out.push(AlterTableCmd::SetAccessMethod(method));
            Ok(())
        }
        Some(AlterOpMarker::SetTablespace(ts)) => {
            if out.iter().any(|c| matches!(c, AlterTableCmd::SetTablespace(_))) {
                return Err(multiple_set_tablespace());
            }
            out.push(AlterTableCmd::SetTablespace(ts));
            Ok(())
        }
        Some(AlterOpMarker::Cluster(index)) => {
            let index = index.map(|(value, quoted)| Ident { value, quote_style: quoted.then_some('"'), span: name.span });
            out.push(cluster_command(b, ev.oid, &ev.rel_name, index.as_ref())?);
            Ok(())
        }
        Some(AlterOpMarker::Inherit { inherit, parent }) => {
            let parent = Parser::new(&PostgreSqlDialect {})
                .try_with_sql(&parent)
                .and_then(|mut p| p.parse_object_name(false))
                .map_err(|_| PgError::internal("could not parse the parent table name"))?;
            out.push(AlterTableCmd::Inherit { parent: inherit_parent(b, &parent)?, inherit });
            Ok(())
        }
        Some(AlterOpMarker::OfType(written)) => {
            let of = match written {
                None => None,
                Some(written) => {
                    let ty = Parser::new(&PostgreSqlDialect {})
                        .try_with_sql(&written)
                        .and_then(|mut p| p.parse_object_name(false))
                        .map_err(|_| PgError::internal("could not parse the type name"))?;
                    let found = super::super::ddl_like::open_of_type(b, &ty, 1).map_err(|mut e| {
                        e.position = None;
                        e
                    })?;
                    Some(found.0)
                }
            };
            out.push(AlterTableCmd::OfType(of));
            Ok(())
        }
        Some(AlterOpMarker::WithoutOids) => {
            // Tables have no OIDs any more: there is nothing to remove.
            Ok(())
        }
        _ => {
            let cname = b.ident(name);
            out.push(AlterTableCmd::ValidateConstraint { name: cname });
            Ok(())
        }
    }
}

/// One sub-command other than RENAME TO / OWNER TO (those are whole-statement actions).
pub(in crate::binder) fn bind_op(
    b: &mut Binder,
    ev: &mut Evolving,
    op: &AlterTableOperation,
    out: &mut Vec<AlterTableCmd>,
) -> Result<()> {
    match op {
        AlterTableOperation::AddColumn {
            if_not_exists,
            column_def,
            column_position,
            ..
        } => cmd_add_column(
            b,
            ev,
            column_def,
            *if_not_exists,
            column_position.as_ref(),
            out,
        ),
        AlterTableOperation::DropColumn {
            column_names,
            if_exists,
            drop_behavior,
            ..
        } => {
            let cascade = matches!(drop_behavior, Some(AstDropBehavior::Cascade));
            cmd_drop_columns(b, ev, column_names, cascade, *if_exists, out)
        }
        AlterTableOperation::RenameColumn {
            old_column_name,
            new_column_name,
        } => cmd_rename_column(b, ev, old_column_name, new_column_name, out),
        AlterTableOperation::AlterColumn { column_name, op } => {
            cmd_alter_column(b, ev, column_name, op, out)
        }
        AlterTableOperation::AddConstraint {
            constraint,
            not_valid,
        } => bind_add_constraint(b, ev, constraint, *not_valid, out),
        AlterTableOperation::DropConstraint {
            if_exists,
            name,
            drop_behavior,
        } => {
            let cname = b.ident(name);
            let cascade = matches!(drop_behavior, Some(AstDropBehavior::Cascade));
            out.push(AlterTableCmd::DropConstraint {
                name: cname,
                cascade,
                missing_ok: *if_exists,
            });
            Ok(())
        }
        AlterTableOperation::RenameConstraint { old_name, new_name } => {
            let old = b.ident(old_name);
            let new = b.ident(new_name);
            out.push(AlterTableCmd::RenameConstraint { old, new });
            Ok(())
        }
        AlterTableOperation::ValidateConstraint { name } => bind_validate_op(b, ev, name, out),
        AlterTableOperation::SetOptionsParens { options } => {
            let set = reloption_strings(b, options)?;
            out.push(AlterTableCmd::SetOptions {
                set,
                reset: Vec::new(),
            });
            Ok(())
        }
        AlterTableOperation::SetTblProperties { table_properties } => {
            let set = reloption_strings(b, table_properties)?;
            out.push(AlterTableCmd::SetOptions {
                set,
                reset: Vec::new(),
            });
            Ok(())
        }
        AlterTableOperation::SetLogged => {
            out.push(AlterTableCmd::SetLogged(true));
            Ok(())
        }
        AlterTableOperation::SetUnlogged => {
            out.push(AlterTableCmd::SetLogged(false));
            Ok(())
        }
        AlterTableOperation::ReplicaIdentity { identity } => {
            let setting = replica_setting(b, ev, identity)?;
            out.push(AlterTableCmd::ReplicaIdentity(setting));
            Ok(())
        }
        AlterTableOperation::EnableRowLevelSecurity => {
            out.push(AlterTableCmd::RowSecurity {
                enable: Some(true),
                force: None,
            });
            Ok(())
        }
        AlterTableOperation::DisableRowLevelSecurity => {
            out.push(AlterTableCmd::RowSecurity {
                enable: Some(false),
                force: None,
            });
            Ok(())
        }
        AlterTableOperation::ForceRowLevelSecurity => {
            out.push(AlterTableCmd::RowSecurity {
                enable: None,
                force: Some(true),
            });
            Ok(())
        }
        AlterTableOperation::NoForceRowLevelSecurity => {
            out.push(AlterTableCmd::RowSecurity {
                enable: None,
                force: Some(false),
            });
            Ok(())
        }
        // PostgreSQL-valid, not implemented: 0A000 naming the operation.
        AlterTableOperation::AttachPartition { .. } => Err(not_implemented("ATTACH PARTITION")),
        AlterTableOperation::DetachPartition { .. } => Err(not_implemented("DETACH PARTITION")),
        AlterTableOperation::EnableTrigger { name } => {
            let which = trigger_selector(b, name);
            out.push(AlterTableCmd::EnableTrigger { which, mode: TriggerEnabled::Origin });
            Ok(())
        }
        AlterTableOperation::DisableTrigger { name } => {
            let which = trigger_selector(b, name);
            out.push(AlterTableCmd::EnableTrigger { which, mode: TriggerEnabled::Disabled });
            Ok(())
        }
        AlterTableOperation::EnableAlwaysTrigger { name } | AlterTableOperation::EnableReplicaTrigger { name } => {
            let which = trigger_selector(b, name);
            if !matches!(which, TriggerSelector::Name(_)) {
                // Only a trigger name may follow these two.
                return Err(diag::syntax_error_near(&name.value, b.pos_span(name.span)));
            }
            let mode = match op {
                AlterTableOperation::EnableAlwaysTrigger { .. } => TriggerEnabled::Always,
                _ => TriggerEnabled::Replica,
            };
            out.push(AlterTableCmd::EnableTrigger { which, mode });
            Ok(())
        }
        AlterTableOperation::EnableRule { name } => {
            out.push(AlterTableCmd::SetRuleEnabled { name: b.ident(name), mode: TriggerEnabled::Origin });
            Ok(())
        }
        AlterTableOperation::DisableRule { name } => {
            out.push(AlterTableCmd::SetRuleEnabled { name: b.ident(name), mode: TriggerEnabled::Disabled });
            Ok(())
        }
        AlterTableOperation::EnableAlwaysRule { name } => {
            out.push(AlterTableCmd::SetRuleEnabled { name: b.ident(name), mode: TriggerEnabled::Always });
            Ok(())
        }
        AlterTableOperation::EnableReplicaRule { name } => {
            out.push(AlterTableCmd::SetRuleEnabled { name: b.ident(name), mode: TriggerEnabled::Replica });
            Ok(())
        }
        AlterTableOperation::RenameTable { .. } | AlterTableOperation::OwnerTo { .. } => Err(
            PgError::internal("ddl_alter: whole-statement action reached the sub-command binder"),
        ),
        // MySQL / Hive / ClickHouse / Snowflake operations: not PostgreSQL syntax.
        _ => Err(syntax_at(foreign_keyword(op))),
    }
}
