//! Partition bound validation and source-position scanning for `CREATE TABLE ... PARTITION OF`
//! and `ALTER TABLE ... ATTACH PARTITION`.
//!
//! Extracted from `ddl_partition.rs` to keep both modules concise. PG references:
//! `parse_utilcmd.c` (`transformPartitionBound`, `transformPartitionBoundValue`,
//! `transformPartitionRangeBounds`, `validateInfiniteBounds`), `partbounds.c` (`create_hash_bounds`).
use pgarbor_catalog::ddl::spec::PartitionOfSpec;
use pgarbor_catalog::model::Relation;
use pgarbor_catalog::partition::{self, BoundPositions, PartitionBound, RangeValue};
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::context::IoConfig;
use pgarbor_types::{io, Datum, IoCtx, TypeEnv, TypeId};
use sqlparser::ast::{Expr, ForValues, ObjectName, ObjectNamePart, PartitionBoundValue};

use super::at;
use super::super::coerce::coerce_assignment;
use super::super::context::{Binder, BoundArg, ExprCtx};
use crate::diag::{self, ExprClause};
use crate::ir::{BoundExpr, ExprKind};

/// PG `MaxAllocSize` (`memutils.h`): largest single `palloc` request (1 GiB - 1).
const MAX_ALLOC_SIZE: u64 = 0x3fff_ffff;

/// Match PG `create_hash_bounds` (`partbounds.c`): `palloc(greatest_modulus * sizeof(int))`
/// when `RelationGetPartitionDesc(parent, true)` builds bounds for existing hash partitions.
/// Because every hash partition modulus must divide the next larger one, `greatest_modulus`
/// equals the maximum modulus across non-detached hash partitions.
fn check_existing_hash_bounds(env: &CatalogEnv, parent: &Relation) -> Result<()> {
    let snap = env.snapshot();
    let mut greatest = 0u64;
    for (oid, bound) in partition::all_partitions_of(snap, parent.oid)? {
        if snap.relation(oid).is_some_and(|r| r.detach_pending) {
            continue;
        }
        if let PartitionBound::Hash { modulus, .. } = bound {
            greatest = greatest.max(u64::from(modulus));
        }
    }
    let size = greatest.saturating_mul(4);
    if size > MAX_ALLOC_SIZE {
        return Err(PgError::internal(format!("invalid memory alloc request size {size}")));
    }
    Ok(())
}

/// Like `ddl_alter::fold_bound_value`, also folding constant `ROW(...)` / composite expressions
/// (including nested rows, casts, collations, and unconstrained domains).
fn fold_bound_expr(b: &Binder, e: &BoundExpr) -> Result<Option<Datum>> {
    match &e.kind {
        ExprKind::Row(row) => {
            let mut fields = Vec::with_capacity(row.args.len());
            for arg in &row.args {
                match fold_bound_expr(b, arg)? {
                    Some(v) => fields.push(v),
                    None => return Ok(None),
                }
            }
            Ok(Some(Datum::Record(pgarbor_types::record_version::planned(b.env, e.ty, row.version, fields))))
        }
        ExprKind::Collate(c) => fold_bound_expr(b, &c.arg),
        ExprKind::CoerceToDomain(c) if !domain_is_constrained(b.env, c.domain) => fold_bound_expr(b, &c.arg),
        ExprKind::Cast(c) if c.plan.user_functions().is_empty() => {
            let Some(v) = fold_bound_expr(b, &c.arg)? else { return Ok(None) };
            let ts = pgarbor_types::context::TestSession {
                now: b.ctx.statement_timestamp,
                ..pgarbor_types::context::TestSession::default()
            };
            let ctx = pgarbor_types::context::FuncCtx {
                env: b.env,
                io: &b.ctx.io_config,
                session: &ts,
                arg_types: &[],
                result_type: e.ty,
                collation: 0,
            };
            Ok(Some(pgarbor_types::cast::apply_cast(&c.plan, v, &ctx)?))
        }
        _ => super::super::ddl_alter::fold_bound_value(b, e),
    }
}

/// Expression context of partition bound values (PG `EXPR_KIND_PARTITION_BOUND`).
fn partition_bound_ctx() -> ExprCtx {
    ExprCtx {
        clause: ExprClause::Other("partition bound"),
        aggs_ok: false,
        windows_ok: false,
        srf_ok: false,
        sublinks_ok: false,
        columns_ok: false,
    }
}

/// Text of a datum in the bound's canonical (ISO, DateStyle-independent) form.
fn datum_text(env: &dyn TypeEnv, ty: TypeId, d: &Datum) -> Result<String> {
    let cfg = IoConfig::default();
    io::output(&IoCtx::new(env, &cfg), ty, d)
}

/// Whether `domain` or a domain it is based on has a CHECK or NOT NULL constraint.
fn domain_is_constrained(env: &CatalogEnv, mut domain: Oid) -> bool {
    loop {
        if !env.snapshot().domain_constraints(domain).is_empty() {
            return true;
        }
        match TypeEnv::type_info(env, domain) {
            Some(info) if info.typtype == b'd' && info.basetype != domain => domain = info.basetype,
            _ => return false,
        }
    }
}

/// One bound value coerced to the key item type (PG `transformPartitionBoundValue`). `None` = NULL.
fn bound_value(b: &mut Binder, e: &Expr, col_name: &str, ty: TypeId) -> Result<Option<String>> {
    let pos = b.pos(e);
    let bound = super::super::expr::bind_expr(b, e, partition_bound_ctx())?;
    let coerced = match coerce_assignment(b, &BoundArg::new(bound.clone(), pos), col_name, ty) {
        Ok(c) => c,
        Err(err) if err.sqlstate == SqlState::DATATYPE_MISMATCH || err.sqlstate == SqlState::CANNOT_COERCE => {
            let tn = b.type_name_typmod(ty);
            return Err(at(
                PgError::new(
                    SqlState::DATATYPE_MISMATCH,
                    format!("specified value cannot be cast to type {tn} for column \"{col_name}\""),
                ),
                pos,
            ));
        }
        Err(err) => return Err(err),
    };
    let env = b.env;
    if let ExprKind::Const(d) = &coerced.kind {
        if d.is_null() {
            return Ok(None);
        }
        return Ok(Some(datum_text(env, ty, d)?));
    }
    // A cast over a constant: re-read the constant's text with the key type's input function.
    let mut inner = &coerced;
    loop {
        match &inner.kind {
            ExprKind::Const(d) => {
                if d.is_null() {
                    return Ok(None);
                }
                let text = datum_text(env, inner.ty, d)?;
                let cfg = IoConfig::default();
                let v = io::input(&IoCtx::new(env, &cfg), ty, &text)?;
                return Ok(Some(datum_text(env, ty, &v)?));
            }
            ExprKind::FuncCall(f) if f.args.len() == 1 => inner = &f.args[0],
            ExprKind::Cast(c) => inner = &c.arg,
            // A written `COLLATE` does not change the value, which PG folds here.
            ExprKind::Collate(c) => inner = &c.arg,
            // A domain without constraints only relabels; checking one here is not supported yet.
            ExprKind::CoerceToDomain(c) if !domain_is_constrained(env, c.domain) => inner = &c.arg,
            _ => break,
        }
    }
    // Built from constants, built-in functions (`2 + 1`, `current_timestamp`), or `ROW(...)`: PG evaluates it now.
    match fold_bound_expr(b, &coerced)? {
        Some(d) if d.is_null() => Ok(None),
        Some(d) => Ok(Some(datum_text(env, ty, &d)?)),
        None => Err(at(PgError::unimplemented("SQL-30", "non-constant partition bound expressions"), pos)),
    }
}

/// `FOR VALUES ...` / `DEFAULT` against the parent's partition key (PG `transformPartitionBound`).
pub(in super::super) fn bind_partition_bound(
    b: &mut Binder,
    parent: &Relation,
    fv: &ForValues,
    after: Option<usize>,
) -> Result<PartitionOfSpec> {
    let mut positions = match after {
        Some(byte) => bound_positions(b.src, byte),
        None => BoundPositions::default(),
    };
    let Some(key) = &parent.partition_key else {
        return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{}\" is not partitioned", parent.name)));
    };
    let types = partition::key_types(parent);
    let names = partition::key_names(b.env, parent);
    let strategy = key.strategy;
    // PG `DefineRelation` (`tablecmds.c`) calls `RelationGetPartitionDesc(parent, true)` before
    // `transformPartitionBound`, which builds bounds over existing hash partitions.
    if strategy == b'h' {
        check_existing_hash_bounds(b.env, parent)?;
        partition::hash_procs(b.env, parent)?;
    }
    let bound = match fv {
        ForValues::Default => {
            if strategy == b'h' {
                return Err(PgError::new(
                    SqlState::INVALID_TABLE_DEFINITION,
                    "a hash-partitioned table may not have a default partition",
                ));
            }
            PartitionBound::Default
        }
        ForValues::With { modulus, remainder } => {
            if strategy != b'h' {
                return Err(diag::with_position(wrong_strategy(strategy), positions.spec));
            }
            if *modulus == 0 || *modulus > i32::MAX as u64 {
                return Err(PgError::new(
                    SqlState::INVALID_TABLE_DEFINITION,
                    "modulus for hash partition must be an integer value greater than zero",
                ));
            }
            if remainder >= modulus {
                return Err(PgError::new(
                    SqlState::INVALID_TABLE_DEFINITION,
                    "remainder for hash partition must be less than modulus",
                ));
            }
            PartitionBound::Hash { modulus: *modulus as u32, remainder: *remainder as u32 }
        }
        ForValues::In(values) => {
            if strategy != b'l' {
                return Err(diag::with_position(wrong_strategy(strategy), positions.spec));
            }
            let ty = types.first().copied().unwrap_or(TypeId::TEXT);
            let name = names.first().cloned().unwrap_or_default();
            let mut out: Vec<Option<String>> = Vec::new();
            let mut list_pos: Vec<Option<u32>> = Vec::new();
            for (i, v) in values.iter().enumerate() {
                let val = bound_value(b, v, &name, ty)?;
                if !out.contains(&val) {
                    out.push(val);
                    list_pos.push(positions.list.get(i).copied().flatten());
                }
            }
            positions.list = list_pos;
            PartitionBound::List(out)
        }
        ForValues::From { from, to } => {
            if strategy != b'r' {
                return Err(diag::with_position(wrong_strategy(strategy), positions.spec));
            }
            if from.len() != types.len() {
                return Err(PgError::new(
                    SqlState::INVALID_TABLE_DEFINITION,
                    "FROM must specify exactly one value per partitioning column",
                ));
            }
            if to.len() != types.len() {
                return Err(PgError::new(
                    SqlState::INVALID_TABLE_DEFINITION,
                    "TO must specify exactly one value per partitioning column",
                ));
            }
            let lower = range_values(b, from, &types, &names, &positions.lower)?;
            let upper = range_values(b, to, &types, &names, &positions.upper)?;
            PartitionBound::Range { lower, upper }
        }
    };
    Ok(PartitionOfSpec { parent: parent.oid, bound, positions })
}

fn wrong_strategy(strategy: u8) -> PgError {
    PgError::new(
        SqlState::INVALID_TABLE_DEFINITION,
        format!("invalid bound specification for a {} partition", partition::strategy_name(strategy)),
    )
}

/// `positions` are the error cursors of the bound's items (PG `parser_errposition` on the datum).
fn range_values(
    b: &mut Binder,
    vals: &[PartitionBoundValue],
    types: &[TypeId],
    names: &[String],
    positions: &[Option<u32>],
) -> Result<Vec<RangeValue>> {
    let mut out = Vec::with_capacity(vals.len());
    for (i, v) in vals.iter().enumerate() {
        out.push(match v {
            PartitionBoundValue::MinValue => RangeValue::MinValue,
            PartitionBoundValue::MaxValue => RangeValue::MaxValue,
            PartitionBoundValue::Expr(e) => {
                let ty = types.get(i).copied().unwrap_or(TypeId::TEXT);
                let name = names.get(i).cloned().unwrap_or_default();
                match bound_value(b, e, &name, ty)? {
                    Some(s) => RangeValue::Value(s),
                    None => {
                        return Err(PgError::new(SqlState::INVALID_TABLE_DEFINITION, "cannot specify NULL in range bound"))
                    }
                }
            }
        });
    }
    // validateInfiniteBounds
    let mut kind = 0u8;
    for (i, v) in out.iter().enumerate() {
        let at = positions.get(i).copied().flatten();
        let k = match v {
            RangeValue::Value(_) => 0,
            RangeValue::MinValue => 1,
            RangeValue::MaxValue => 2,
        };
        if k == kind {
            continue;
        }
        match kind {
            0 => kind = k,
            2 => {
                let err = PgError::new(SqlState::DATATYPE_MISMATCH, "every bound following MAXVALUE must also be MAXVALUE");
                return Err(diag::with_position(err, at));
            }
            _ => {
                let err = PgError::new(SqlState::DATATYPE_MISMATCH, "every bound following MINVALUE must also be MINVALUE");
                return Err(diag::with_position(err, at));
            }
        }
    }
    Ok(out)
}

/// Byte offset just after the `PARTITION OF` parent name (start of the bound scan).
pub(in super::super) fn after_parent_name(b: &Binder, name: &ObjectName) -> Option<usize> {
    match name.0.last() {
        Some(ObjectNamePart::Identifier(id)) => b.src.byte_offset(id.span.end),
        _ => None,
    }
}

/// Error cursor positions of the bound written after byte `start` (`FOR VALUES ...` / `DEFAULT`):
/// a light scan of the source text (quotes, parentheses, commas, words).
fn bound_positions(src: &crate::source::SourceMap, start: usize) -> BoundPositions {
    let text = src.text();
    let bytes = text.as_bytes();
    // (upper-cased word or punctuation, byte offset, paren depth)
    let mut toks: Vec<(String, usize, i32)> = Vec::new();
    let mut i = start.min(bytes.len());
    let mut depth = 0i32;
    while i < bytes.len() {
        let c = bytes[i];
        if c.is_ascii_whitespace() {
            i += 1;
        } else if c == b'-' && bytes.get(i + 1) == Some(&b'-') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if c == b'\'' {
            let st = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            toks.push(("'".to_string(), st, depth));
        } else if c == b'(' {
            toks.push(("(".to_string(), i, depth));
            depth += 1;
            i += 1;
        } else if c == b')' {
            depth -= 1;
            toks.push((")".to_string(), i, depth));
            i += 1;
        } else if c == b',' || c == b';' {
            toks.push((String::from(c as char), i, depth));
            i += 1;
            if c == b';' {
                break;
            }
        } else {
            let st = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() && !matches!(bytes[i], b'(' | b')' | b',' | b'\'' | b';') {
                i += 1;
            }
            toks.push((text[st..i].to_ascii_uppercase(), st, depth));
        }
        if toks.len() > 4096 {
            break;
        }
    }
    let pos = |byte: usize| Some(src.pos_of_byte(byte));
    let mut out = BoundPositions::default();
    let Some(k) = toks.iter().position(|t| t.0 == "FOR" || t.0 == "DEFAULT") else { return out };
    // PartitionBoundSpec.location: the word after `FOR VALUES`, or `DEFAULT`.
    let spec = if toks[k].0 == "FOR" { toks.get(k + 2).unwrap_or(&toks[k]) } else { &toks[k] };
    out.spec = pos(spec.1);
    if toks[k].0 == "FOR" && toks.get(k + 1).is_some_and(|t| t.0 == "VALUES") {
        out.bound_keyword = toks.get(k + 2).and_then(|t| pos(t.1));
    }
    // Items of the parenthesized list starting at token index `open`.
    let items = |open: usize| -> Vec<Option<u32>> {
        let mut v = Vec::new();
        let mut expect = true;
        for t in toks.iter().skip(open + 1) {
            if t.2 == 0 && t.0 == ")" {
                break;
            }
            if t.2 == 1 && t.0 == "," {
                expect = true;
                continue;
            }
            if expect {
                v.push(pos(t.1));
                expect = false;
            }
        }
        v
    };
    for (j, t) in toks.iter().enumerate().skip(k) {
        let open = toks.get(j + 1).filter(|n| n.0 == "(").map(|_| j + 1);
        match (t.0.as_str(), open) {
            ("IN", Some(o)) if out.list.is_empty() => out.list = items(o),
            ("FROM", Some(o)) if out.lower.is_empty() => out.lower = items(o),
            ("TO", Some(o)) if out.upper.is_empty() => out.upper = items(o),
            _ => {}
        }
    }
    out
}
