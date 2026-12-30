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
use super::{
    not_implemented, syntax_at, without_position, Evolving, ALTER_CONSTRAINT_MARKER,
    SET_ACCESS_METHOD_MARKER, SET_TABLESPACE_MARKER,
};
use crate::diag;
use crate::ir::AlterTableCmd;

/// Decode the item `parser::mark_alter_constraint` wrote.
fn alter_constraint_cmd(b: &mut Binder, marked: &Ident) -> Result<AlterTableCmd> {
    let (flags, name) = marked
        .value
        .strip_prefix(ALTER_CONSTRAINT_MARKER)
        .and_then(|rest| rest.split_once(':'))
        .ok_or_else(|| PgError::internal("malformed ALTER CONSTRAINT marker"))?;
    let mut flags = flags.chars().map(|c| match c {
        'y' => Some(true),
        'n' => Some(false),
        _ => None,
    });
    let mut next = || flags.next().flatten();
    let (deferrable, initially_deferred, enforced, inherit, quoted) = (next(), next(), next(), next(), next());
    let written = Ident { value: name.to_string(), quote_style: (quoted == Some(true)).then_some('"'), span: marked.span };
    Ok(AlterTableCmd::AlterConstraint { name: b.ident(&written), deferrable, initially_deferred, enforced, inherit })
}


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
    if name.value.starts_with(ALTER_CONSTRAINT_MARKER) {
            out.push(alter_constraint_cmd(b, name)?);
            Ok(())
    } else if name.value.starts_with(SET_ACCESS_METHOD_MARKER) {
            if out.iter().any(|c| matches!(c, AlterTableCmd::SetAccessMethod(_))) {
                return Err(PgError::new(SqlState::SYNTAX_ERROR, "cannot have multiple SET ACCESS METHOD subcommands"));
            }
            let method = &name.value[SET_ACCESS_METHOD_MARKER.len()..];
            out.push(AlterTableCmd::SetAccessMethod((!method.is_empty()).then(|| method.to_string())));
            Ok(())
    } else if name.value.starts_with(SET_TABLESPACE_MARKER) {
            if out.iter().any(|c| matches!(c, AlterTableCmd::SetTablespace(_))) {
                return Err(multiple_set_tablespace());
            }
            out.push(AlterTableCmd::SetTablespace(name.value[SET_TABLESPACE_MARKER.len()..].to_string()));
            Ok(())
    } else if name.value.starts_with(crate::parser::CLUSTER_MARKER) {
            let mut written = name.value[crate::parser::CLUSTER_MARKER.len()..].chars();
            let quoted = written.next();
            let index = quoted.map(|q| Ident { value: written.as_str().to_string(), quote_style: (q == 'q').then_some('"'), span: name.span });
            out.push(cluster_command(b, ev.oid, &ev.rel_name, index.as_ref())?);
            Ok(())
    } else if name.value.starts_with(crate::parser::INHERIT_MARKER) {
            let mut written = name.value[crate::parser::INHERIT_MARKER.len()..].chars();
            let inherit = written.next() == Some('i');
            let parent = Parser::new(&PostgreSqlDialect {})
                .try_with_sql(written.as_str())
                .and_then(|mut p| p.parse_object_name(false))
                .map_err(|_| PgError::internal("could not parse the parent table name"))?;
            out.push(AlterTableCmd::Inherit { parent: inherit_parent(b, &parent)?, inherit });
            Ok(())
    } else if name.value.starts_with(crate::parser::OF_TYPE_MARKER) {
            let written = &name.value[crate::parser::OF_TYPE_MARKER.len()..];
            let of = if written.is_empty() {
                None
            } else {
                let ty = Parser::new(&PostgreSqlDialect {})
                    .try_with_sql(written)
                    .and_then(|mut p| p.parse_object_name(false))
                    .map_err(|_| PgError::internal("could not parse the type name"))?;
                let found = super::super::ddl_like::open_of_type(b, &ty, 1).map_err(|mut e| {
                    e.position = None;
                    e
                })?;
                Some(found.0)
            };
            out.push(AlterTableCmd::OfType(of));
            Ok(())
    } else if name.value == crate::parser::WITHOUT_OIDS_MARKER {
        // Tables have no OIDs any more: there is nothing to remove.
        Ok(())
    } else {
            let cname = b.ident(name);
            out.push(AlterTableCmd::ValidateConstraint { name: cname });
            Ok(())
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
