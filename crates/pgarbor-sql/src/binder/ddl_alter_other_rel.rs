//! ALTER SEQUENCE and ALTER MATERIALIZED VIEW binders.

use pgarbor_catalog::ddl::alter_column::ColumnAttribute;
use pgarbor_catalog::ddl::spec::{SeqBound, SequenceOptions};
use pgarbor_catalog::model::{ObjectAddress, RelKind};
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_catalog::{errors, CatalogEnv};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::{oids, TypeId};
use sqlparser::ast::SequenceOptions as AstSequenceOption;
use sqlparser::ast::{Expr, ObjectName, ObjectNamePart, Value, ValueWithSpan};
use sqlparser::tokenizer::Span;

use super::super::context::Binder;
use super::super::ddl_objects::bind_sequence_options;
use super::super::rights::require_owner;
use super::super::types::resolve_data_type;
use super::{bind_name, ident_role, noop, rel_kind_plural, unsupported, alter};
use crate::extra_stmt::{AlterMatViewAction, AlterSequenceAction, ColumnAttrAction, MatViewCmd, RelOptionAction, SequenceOptionAst};
use crate::ir::{AlterAction, AlterRelKeyword, AlterTableCmd, BoundAlterTable, BoundStatement};

/// `ExtraStatement::AlterSequence`.
pub fn bind_alter_sequence(
    b: &mut Binder,
    if_exists: bool,
    name: &ObjectName,
    action: &AlterSequenceAction,
) -> Result<BoundStatement> {
    let env = b.env;
    let qn = bind_name(b, name)?;
    let schema = qn.schema_str();
    let oid = match env.lookup_class(schema, &qn.name)? {
        Some(ClassRef::Sequence(oid)) => oid,
        // AlterSequence() opens the relation with sequence_open: "cannot open relation" + DETAIL.
        Some(other) if matches!(action, AlterSequenceAction::Options(_)) => {
            let word = match other {
                ClassRef::Relation(rel_oid) => match env.snapshot().relation(rel_oid).map(|r| &r.kind) {
                    Some(RelKind::Table) => "tables",
                    Some(RelKind::PartitionedTable) => "partitioned tables",
                    Some(RelKind::View) => "views",
                    Some(RelKind::MatView) => "materialized views",
                    Some(RelKind::CompositeType) => "composite types",
                    Some(RelKind::ForeignTable) => "foreign tables",
                    _ => "this kind of relation",
                },
                _ => "indexes",
            };
            return Err(errors::operation_not_supported_for(&format!("cannot open relation \"{}\"", qn.name), word));
        }
        Some(_) => return Err(errors::not_a(&qn.name, "sequence")),
        None if if_exists => {
            return Ok(noop("ALTER SEQUENCE", errors::kind_does_not_exist_skipping("relation", None, &qn.name)))
        }
        None => return Err(env.missing_relation(schema, &qn.name)),
    };
    let cur = seq_cur(env, oid)?;
    match action {
        AlterSequenceAction::Options(opts) => {
            // PG checks ownership before it reads any option.
            require_owner(b, &ObjectAddress::relation(oid), None)?;
            let (options, owned_by) = alter_sequence_options(b, env, &cur, opts)?;
            Ok(alter(AlterAction::Sequence { sequence: oid, options, owned_by }))
        }
        AlterSequenceAction::SetLogged(logged) => Ok(BoundStatement::AlterTable(Box::new(BoundAlterTable {
            relation: oid,
            keyword: AlterRelKeyword::Sequence,
            commands: vec![AlterTableCmd::SetLogged(*logged)],
            only: false,
        }))),
        AlterSequenceAction::RenameTo(id) => {
            let new_name = b.ident(id);
            Ok(alter(AlterAction::RenameRelation { rel: oid, new_name, keyword: AlterRelKeyword::Sequence }))
        }
        AlterSequenceAction::OwnerTo(id) => {
            let new_owner = ident_role(b, id)?;
            Ok(alter(AlterAction::RelationOwner { rel: oid, new_owner, keyword: AlterRelKeyword::Sequence }))
        }
        AlterSequenceAction::SetSchema(id) => {
            let s = b.ident(id);
            let new_schema = env.explicit_namespace_oid(&s)?;
            Ok(alter(AlterAction::SetRelationSchema { rel: oid, new_schema, keyword: AlterRelKeyword::Sequence }))
        }
    }
}


/// `ExtraStatement::AlterMaterializedView`.
pub fn bind_alter_matview(
    b: &mut Binder,
    if_exists: bool,
    name: &ObjectName,
    action: &AlterMatViewAction,
) -> Result<BoundStatement> {
    let env = b.env;
    let rel = match lookup_matview(b, if_exists, name)? {
        Ok(oid) => oid,
        Err(skipped) => return Ok(skipped),
    };
    let keyword = AlterRelKeyword::MaterializedView;
    match action {
        AlterMatViewAction::RenameTo(id) => {
            let new_name = b.ident(id);
            Ok(alter(AlterAction::RenameRelation { rel, new_name, keyword }))
        }
        AlterMatViewAction::SetSchema(id) => {
            let s = b.ident(id);
            let new_schema = env.explicit_namespace_oid(&s)?;
            Ok(alter(AlterAction::SetRelationSchema { rel, new_schema, keyword }))
        }
        AlterMatViewAction::OwnerTo(id) => {
            let new_owner = ident_role(b, id)?;
            Ok(alter(AlterAction::RelationOwner { rel, new_owner, keyword }))
        }
        AlterMatViewAction::RenameColumn { old, new } => {
            let o = b.ident(old);
            let n = b.ident(new);
            Ok(BoundStatement::AlterTable(Box::new(BoundAlterTable {
                relation: rel,
                keyword,
                commands: vec![AlterTableCmd::RenameColumn { old: o, new: n }],
                only: false,
            })))
        }
    }
}

/// `ExtraStatement::AlterMaterializedViewCmds`: `ALTER MATERIALIZED VIEW [IF EXISTS] m cmd [, cmd ...]`.
/// Every command is checked against the catalog state before the statement runs, so a failing command
/// applies none of them (the executor runs the whole `BoundAlterTable` in one catalog transaction).
/// Storage-parameter and CLUSTER commands are the ones `ALTER TABLE` uses; PG `ATPrepCmd` allows them
/// for materialized views, so they bind with keyword `MaterializedView`.
pub fn bind_alter_matview_cmds(
    b: &mut Binder,
    if_exists: bool,
    name: &ObjectName,
    cmds: &[MatViewCmd],
) -> Result<BoundStatement> {
    let rel = match lookup_matview(b, if_exists, name)? {
        Ok(oid) => oid,
        Err(skipped) => return Ok(skipped),
    };
    let env = b.env;
    let rel_name = bind_name(b, name)?.name;
    let mut commands = Vec::with_capacity(cmds.len());
    if cmds.iter().filter(|c| matches!(c, MatViewCmd::AccessMethod(_))).count() > 1 {
        return Err(PgError::new(SqlState::SYNTAX_ERROR, "cannot have multiple SET ACCESS METHOD subcommands"));
    }
    if cmds.iter().filter(|c| matches!(c, MatViewCmd::Tablespace(_))).count() > 1 {
        return Err(super::super::ddl_alter::multiple_set_tablespace());
    }
    for cmd in cmds {
        match cmd {
            MatViewCmd::Tablespace(name) => commands.push(AlterTableCmd::SetTablespace(b.ident(name))),
            MatViewCmd::AccessMethod(method) => {
                commands.push(AlterTableCmd::SetAccessMethod(method.as_ref().map(|m| b.ident(m))));
            }
            MatViewCmd::Options(RelOptionAction::SetOptions(opts)) => {
                commands.push(AlterTableCmd::SetOptions { set: opts.clone(), reset: Vec::new() });
            }
            MatViewCmd::Options(RelOptionAction::ResetOptions(names)) => {
                commands.push(AlterTableCmd::SetOptions { set: Vec::new(), reset: names.clone() });
            }
            MatViewCmd::Options(RelOptionAction::SetTablespace(name)) => {
                commands.push(AlterTableCmd::SetTablespace(b.ident(name)));
            }
            MatViewCmd::ClusterOn(index) => {
                let target = match index {
                    None => None,
                    Some(id) => {
                        let idx_name = b.ident(id);
                        let found = env.snapshot().indexes_of(rel).into_iter().find(|i| i.name == idx_name);
                        match found {
                            Some(i) => Some(i.oid),
                            None => {
                                return Err(PgError::new(
                                    SqlState::UNDEFINED_OBJECT,
                                    format!("index \"{idx_name}\" for table \"{rel_name}\" does not exist"),
                                ))
                            }
                        }
                    }
                };
                commands.push(AlterTableCmd::ClusterOn { index: target });
            }
            MatViewCmd::Column { column, action } => {
                let col = b.ident(column);
                if matches!(col.as_str(), "tableoid" | "xmin" | "cmin" | "xmax" | "cmax" | "ctid") {
                    return Err(PgError::new(
                        SqlState::FEATURE_NOT_SUPPORTED,
                        format!("cannot alter system column \"{col}\""),
                    ));
                }
                let exists = env.snapshot().relation(rel).is_some_and(|r| r.column_by_name(&col).is_some());
                if !exists {
                    return Err(errors::column_of_relation_does_not_exist(&col, &rel_name));
                }
                let attr = column_attribute(b, action)?;
                commands.push(AlterTableCmd::SetColumnAttribute { column: col, attr });
            }
        }
    }
    Ok(BoundStatement::AlterTable(Box::new(BoundAlterTable {
        relation: rel,
        keyword: AlterRelKeyword::MaterializedView,
        commands,
        only: false,
    })))
}

/// Target of an `ALTER MATERIALIZED VIEW`: the relation OID, or the `IF EXISTS` notice for a missing
/// name (`Err` carries the no-op statement). Other kinds are 42809 `"x" is not a materialized view`.
fn lookup_matview(b: &mut Binder, if_exists: bool, name: &ObjectName) -> Result<std::result::Result<Oid, BoundStatement>> {
    let env = b.env;
    let qn = bind_name(b, name)?;
    let schema = qn.schema_str();
    match env.lookup_class(schema, &qn.name)? {
        Some(ClassRef::Relation(oid)) => {
            let r = env.snapshot().relation(oid).ok_or_else(|| errors::cache_lookup_failed("relation", oid))?;
            if !matches!(r.kind, RelKind::MatView) {
                return Err(errors::not_a(&qn.name, "materialized view"));
            }
            require_owner(b, &ObjectAddress::relation(oid), None)?;
            Ok(Ok(oid))
        }
        Some(_) => Err(errors::not_a(&qn.name, "materialized view")),
        None if if_exists => Ok(Err(noop(
            "ALTER MATERIALIZED VIEW",
            errors::kind_does_not_exist_skipping("relation", None, &qn.name),
        ))),
        None => Err(env.missing_relation(schema, &qn.name)),
    }
}

/// The stored code of a `SET COMPRESSION` method name.
pub(in super::super) fn compression_code(name: &str) -> Result<u8> {
    match name {
        "pglz" => Ok(b'p'),
        "lz4" => Ok(b'l'),
        "default" => Ok(0),
        _ => Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid compression method \"{name}\""))),
    }
}

/// `ColumnAttribute` of one `ALTER MATERIALIZED VIEW ... ALTER COLUMN` subcommand. STORAGE and
/// COMPRESSION names are checked here (22023 with the written name); the catalog checks the rest.
fn column_attribute(b: &mut Binder, action: &ColumnAttrAction) -> Result<ColumnAttribute> {
    Ok(match action {
        ColumnAttrAction::Statistics(n) => ColumnAttribute::Statistics(*n),
        ColumnAttrAction::Storage(id) => {
            let name = b.ident(id);
            let code = match name.as_str() {
                "plain" => b'p',
                "external" => b'e',
                "main" => b'm',
                "extended" => b'x',
                _ => {
                    return Err(PgError::new(
                        SqlState::INVALID_PARAMETER_VALUE,
                        format!("invalid storage type \"{name}\""),
                    ))
                }
            };
            ColumnAttribute::Storage(code)
        }
        ColumnAttrAction::Compression(id) => ColumnAttribute::Compression(compression_code(&b.ident(id))?),
        ColumnAttrAction::Options(opts) => ColumnAttribute::Options(opts.clone()),
        ColumnAttrAction::ResetOptions(names) => ColumnAttribute::ResetOptions(names.clone()),
    })
}

/// PG `errorConflictingDefElem`: a second occurrence of the same option (42601).
pub(super) fn note_option(seen: &mut Vec<&'static str>, key: &'static str) -> Result<()> {
    if seen.contains(&key) {
        return Err(PgError::new(SqlState::SYNTAX_ERROR, "conflicting or redundant options"));
    }
    seen.push(key);
    Ok(())
}


// ---- sequences -------------------------------------------------------------------------------

/// Current catalog values of a sequence, copied out of the snapshot.
struct SeqCur {
    name: String,
    owner: Oid,
    namespace: Oid,
    type_oid: Oid,
    increment: i64,
    min: i64,
    max: i64,
    start: i64,
    cache: i64,
    cycle: bool,
    identity: bool,
    owned_table: Option<Oid>,
}

fn seq_cur(env: &CatalogEnv, oid: Oid) -> Result<SeqCur> {
    let s = env.snapshot().sequence(oid).ok_or_else(|| errors::cache_lookup_failed("sequence", oid))?;
    Ok(SeqCur {
        name: s.name.clone(),
        owner: s.owner,
        namespace: s.namespace,
        type_oid: s.type_oid,
        increment: s.increment,
        min: s.min,
        max: s.max,
        start: s.start,
        cache: s.cache,
        cycle: s.cycle,
        identity: s.identity,
        owned_table: s.owned_by.map(|(t, _)| t),
    })
}

pub(super) fn num_expr(text: &str) -> Expr {
    Expr::Value(ValueWithSpan { value: Value::Number(text.to_string(), false), span: Span::empty() })
}

/// PG `init_params` defaults: ascending sequences start at 1 / end at the type maximum, descending
/// ones end at -1 / start at the type minimum.
fn int_type_min(oid: Oid) -> i64 {
    match oid {
        oids::INT2 => -32768,
        oids::INT4 => i32::MIN as i64,
        _ => i64::MIN,
    }
}

fn int_type_max(oid: Oid) -> i64 {
    match oid {
        oids::INT2 => 32767,
        oids::INT4 => i32::MAX as i64,
        _ => i64::MAX,
    }
}

pub(super) fn default_min(type_oid: Oid, increment: i64) -> i64 {
    if increment > 0 {
        1
    } else {
        int_type_min(type_oid)
    }
}

pub(super) fn default_max(type_oid: Oid, increment: i64) -> i64 {
    if increment > 0 {
        int_type_max(type_oid)
    } else {
        -1
    }
}

pub(super) fn parse_bigint(text: &str) -> Result<i64> {
    text.parse::<i64>().map_err(|_| {
        PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, format!("value \"{text}\" is out of range for type bigint"))
    })
}

/// Refuse a change of ownership of an identity sequence (PG 55000 / 0A000 `cannot change ownership`).
fn check_identity(env: &CatalogEnv, cur: &SeqCur) -> Result<()> {
    if cur.identity {
        let table = cur
            .owned_table
            .and_then(|t| env.snapshot().relation(t))
            .map(|r| r.name.clone())
            .unwrap_or_default();
        return Err(errors::cannot_alter_identity_sequence("change ownership", &cur.name, &table));
    }
    Ok(())
}

/// `OWNED BY table.column` (PG `process_owned_by`): table kind, owner, schema, column, identity.
fn resolve_owned_by(b: &mut Binder, env: &CatalogEnv, cur: &SeqCur, name: &ObjectName) -> Result<(Oid, i16)> {
    let (col_part, tbl_parts) = match name.0.split_last() {
        Some((ObjectNamePart::Identifier(col), rest)) if !rest.is_empty() => (col, rest),
        _ => {
            return Err(PgError::new(SqlState::SYNTAX_ERROR, "invalid OWNED BY option")
                .with_hint("Specify OWNED BY table.column or OWNED BY NONE."))
        }
    };
    let tbl_name = ObjectName(tbl_parts.to_vec());
    let tqn = bind_name(b, &tbl_name)?;
    let col = b.ident(col_part);
    let tschema = tqn.schema_str();
    let (rel_oid, kind) = match env.lookup_class(tschema, &tqn.name)? {
        None => return Err(errors::relation_does_not_exist(tschema, &tqn.name)),
        Some(ClassRef::Relation(o)) => {
            let r = env.snapshot().relation(o).ok_or_else(|| errors::cache_lookup_failed("relation", o))?;
            (o, r.kind)
        }
        Some(ClassRef::Index(o)) | Some(ClassRef::SystemIndex(o)) => (o, RelKind::Index),
        Some(ClassRef::Sequence(o)) => (o, RelKind::Sequence),
    };
    match kind {
        RelKind::Table | RelKind::View | RelKind::ForeignTable | RelKind::PartitionedTable => {}
        other => {
            return Err(PgError::new(
                SqlState::WRONG_OBJECT_TYPE,
                format!("sequence cannot be owned by relation \"{}\"", tqn.name),
            )
            .with_detail(format!("This operation is not supported for {}.", rel_kind_plural(&other))))
        }
    }
    let Some(rel) = env.snapshot().relation(rel_oid) else {
        // A system catalog: never in the schema of a sequence.
        return Err(if cur.owner == pgarbor_catalog::builtin::BOOTSTRAP_SUPERUSER {
            errors::sequence_schema_mismatch()
        } else {
            errors::sequence_owner_mismatch()
        });
    };
    if rel.owner != cur.owner {
        return Err(errors::sequence_owner_mismatch());
    }
    if rel.namespace != cur.namespace {
        return Err(errors::sequence_schema_mismatch());
    }
    let attnum = rel
        .columns
        .iter()
        .find(|c| !c.dropped && c.name == col)
        .map(|c| c.attnum)
        .ok_or_else(|| errors::column_of_relation_does_not_exist(&col, &tqn.name))?;
    check_identity(env, cur)?;
    Ok((rel_oid, attnum))
}

/// ALTER SEQUENCE option list (PG `init_params` with `isInit = false`).
///
/// The merged list handed to `bind_sequence_options` carries the CURRENT values for every option
/// the statement leaves out, so the range checks see the effective sequence, as PG does. Only the
/// options the statement actually names are returned as `Some` in the result.
type AlterSeqResult = (SequenceOptions, Option<Option<(Oid, i16)>>);

fn alter_sequence_options(
    b: &mut Binder,
    env: &CatalogEnv,
    cur: &SeqCur,
    opts: &[SequenceOptionAst],
) -> Result<AlterSeqResult> {
    let mut seen: Vec<&'static str> = Vec::new();
    let mut as_type: Option<TypeId> = None;
    let mut inc: Option<String> = None;
    let mut min_opt: Option<Option<String>> = None;
    let mut max_opt: Option<Option<String>> = None;
    let mut start_opt: Option<String> = None;
    let mut restart_opt: Option<Option<String>> = None;
    let mut cache_opt: Option<String> = None;
    let mut cycle_opt: Option<bool> = None;
    let mut owned_opt: Option<Option<ObjectName>> = None;
    for o in opts {
        match o {
            SequenceOptionAst::As(dt) => {
                note_option(&mut seen, "as")?;
                as_type = Some(resolve_data_type(b, dt, None)?.id);
            }
            SequenceOptionAst::IncrementBy(s) => {
                note_option(&mut seen, "increment")?;
                inc = Some(s.clone());
            }
            SequenceOptionAst::MinValue(v) => {
                note_option(&mut seen, "minvalue")?;
                min_opt = Some(v.clone());
            }
            SequenceOptionAst::MaxValue(v) => {
                note_option(&mut seen, "maxvalue")?;
                max_opt = Some(v.clone());
            }
            SequenceOptionAst::StartWith(s) => {
                note_option(&mut seen, "start")?;
                start_opt = Some(s.clone());
            }
            SequenceOptionAst::Restart(v) => {
                note_option(&mut seen, "restart")?;
                restart_opt = Some(v.clone());
            }
            SequenceOptionAst::Cache(s) => {
                note_option(&mut seen, "cache")?;
                cache_opt = Some(s.clone());
            }
            SequenceOptionAst::Cycle(c) => {
                note_option(&mut seen, "cycle")?;
                cycle_opt = Some(*c);
            }
            SequenceOptionAst::OwnedBy(v) => {
                note_option(&mut seen, "owned_by")?;
                owned_opt = Some(v.clone());
            }
            // Produced only for CREATE SEQUENCE; the ALTER parser reports these as unsupported.
            SequenceOptionAst::Logged(_) | SequenceOptionAst::SequenceName => {
                return Err(unsupported("ALTER SEQUENCE ... LOGGED / UNLOGGED / SEQUENCE NAME"));
            }
        }
    }

    // AS type: only smallint / integer / bigint (PG `init_params`).
    let old_type = cur.type_oid;
    let type_oid = match as_type {
        Some(t) => {
            if !matches!(t.oid, oids::INT2 | oids::INT4 | oids::INT8) {
                return Err(errors::sequence_bad_type());
            }
            t.oid
        }
        None => old_type,
    };
    // A bound equal to the old type's extreme value follows the new type (PG `reset_min/max_value`).
    let (reset_min, reset_max) = if as_type.is_some() {
        (cur.min == int_type_min(old_type), cur.max == int_type_max(old_type))
    } else {
        (false, false)
    };

    let inc_text = inc.clone().unwrap_or_else(|| cur.increment.to_string());
    let start_text = start_opt.clone().unwrap_or_else(|| cur.start.to_string());
    let cache_text = cache_opt.clone().unwrap_or_else(|| cur.cache.to_string());
    let merged: Vec<AstSequenceOption> = vec![
        AstSequenceOption::IncrementBy(num_expr(&inc_text), true),
        AstSequenceOption::MinValue(match &min_opt {
            Some(v) => v.as_deref().map(num_expr),
            // NO MINVALUE or a reset takes the new type's own extreme, whatever the direction.
            None if reset_min => Some(num_expr(&int_type_min(type_oid).to_string())),
            None => Some(num_expr(&cur.min.to_string())),
        }),
        AstSequenceOption::MaxValue(match &max_opt {
            Some(v) => v.as_deref().map(num_expr),
            None if reset_max => Some(num_expr(&int_type_max(type_oid).to_string())),
            None => Some(num_expr(&cur.max.to_string())),
        }),
        AstSequenceOption::StartWith(num_expr(&start_text), true),
        AstSequenceOption::Cache(num_expr(&cache_text)),
        AstSequenceOption::Cycle(cycle_opt.unwrap_or(cur.cycle)),
    ];

    let r = bind_sequence_options(b, &merged, type_oid, None)?;

    // Effective values after the merge (what RESTART is checked against).
    let inc_eff = r.increment.unwrap_or(cur.increment);
    let eff_min = match r.minvalue {
        Some(SeqBound::Value(v)) => v,
        Some(SeqBound::Default) => default_min(type_oid, inc_eff),
        None => cur.min,
    };
    let eff_max = match r.maxvalue {
        Some(SeqBound::Value(v)) => v,
        Some(SeqBound::Default) => default_max(type_oid, inc_eff),
        None => cur.max,
    };
    let eff_start = r.start.unwrap_or(cur.start);

    let restart = match restart_opt {
        None => None,
        Some(None) => Some(None),
        Some(Some(t)) => {
            let v = parse_bigint(&t)?;
            if v < eff_min {
                return Err(errors::sequence_restart_below_min(v, eff_min));
            }
            if v > eff_max {
                return Err(errors::sequence_restart_above_max(v, eff_max));
            }
            Some(Some(v))
        }
    };

    let owned_by = match owned_opt {
        None => None,
        Some(None) => {
            check_identity(env, cur)?;
            Some(None)
        }
        Some(Some(name)) => Some(Some(resolve_owned_by(b, env, cur, &name)?)),
    };

    let minvalue = if min_opt.is_some() || reset_min { Some(SeqBound::Value(eff_min)) } else { None };
    let maxvalue = if max_opt.is_some() || reset_max { Some(SeqBound::Value(eff_max)) } else { None };
    let options = SequenceOptions {
        type_oid: as_type.map(|t| t.oid),
        increment: if inc.is_some() { Some(inc_eff) } else { None },
        minvalue,
        maxvalue,
        start: if start_opt.is_some() { Some(eff_start) } else { None },
        restart,
        cache: if cache_opt.is_some() { r.cache.or(Some(cur.cache)) } else { None },
        cycle: cycle_opt,
        logged: None,
    };
    Ok((options, owned_by))
}
