//! Sequence option binding and CREATE SEQUENCE (split from `ddl_objects.rs`).
use super::*;

/// Sequence type range (PG `init_params` maxima), `None` for a non-sequence type.
fn seq_type_range(type_oid: Oid) -> Option<(i64, i64)> {
    match type_oid {
        oids::INT2 => Some((i16::MIN as i64, i16::MAX as i64)),
        oids::INT4 => Some((i32::MIN as i64, i32::MAX as i64)),
        oids::INT8 => Some((i64::MIN, i64::MAX)),
        _ => None,
    }
}

/// `format_type` name used in the sequence range messages.
fn seq_type_name(type_oid: Oid) -> &'static str {
    match type_oid {
        oids::INT2 => "smallint",
        oids::INT4 => "integer",
        _ => "bigint",
    }
}

/// Default MAXVALUE of a new sequence (PG `init_params`): ascending uses the type maximum, descending -1.
fn default_max(increment: i64, type_max: i64) -> i64 {
    if increment > 0 {
        type_max
    } else {
        -1
    }
}

/// Default MINVALUE of a new sequence (PG `init_params`): ascending 1, descending the type minimum.
fn default_min(increment: i64, type_min: i64) -> i64 {
    if increment < 0 {
        type_min
    } else {
        1
    }
}

/// `OWNED BY NONE`: the bare keyword NONE (an unquoted identifier spelled NONE).
fn is_none_name(name: &ObjectName) -> bool {
    match name.0.as_slice() {
        [ObjectNamePart::Identifier(id)] => id.quote_style.is_none() && id.value == "NONE",
        _ => false,
    }
}

/// `OWNED BY table.column` -> (table OID, attnum). `OWNED BY NONE` -> `None`. Relation kinds other than
/// tables/views are passed through with attnum 0: the catalog reports PG's 42809 for them.
fn bind_owned_by(b: &mut Binder, name: &ObjectName) -> Result<Option<(Oid, i16)>> {
    let pos = obj_pos(b, name);
    if is_none_name(name) {
        return Ok(None);
    }
    // PG `process_owned_by` raises these without a parse position (no `parser_errposition`).
    if name.0.len() < 2 {
        return Err(PgError::new(SqlState::SYNTAX_ERROR, "invalid OWNED BY option")
            .with_hint("Specify OWNED BY table.column or OWNED BY NONE."));
    }
    let column = match &name.0[name.0.len() - 1] {
        ObjectNamePart::Identifier(id) => b.ident(id),
        ObjectNamePart::Function(_) => return Err(diag::syntax("syntax error", pos)),
    };
    let table_name = ObjectName(name.0[..name.0.len() - 1].to_vec());
    // The table is looked up like `RangeVarGetRelid` (no position on 42P01), and so is its column.
    let (schema, table, _) = target_name(b, &table_name)?;
    let env = b.env;
    let class = env
        .lookup_class(schema.as_deref(), &table)?
        .ok_or_else(|| env.missing_relation(schema.as_deref(), &table))?;
    match class {
        ClassRef::Relation(oid) => {
            let rel = env
                .snapshot()
                .relation(oid)
                .ok_or_else(|| errors::cache_lookup_failed("relation", oid))?;
            match rel.columns.iter().find(|c| !c.dropped && c.name == column) {
                Some(col) => Ok(Some((oid, col.attnum))),
                None => Err(diag::column_of_relation_missing(&column, &table, None)),
            }
        }
        other => Ok(Some((other.oid(), 0))),
    }
}

/// Positions of the options of `CREATE SEQUENCE name <options>`, in written order (PG's `DefElem`
/// locations, used by `errorConflictingDefElem`). Empty when the statement text cannot be lexed.
fn seq_option_starts(b: &Binder, name: &ObjectName) -> Vec<Option<u32>> {
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::tokenizer::{Token, Tokenizer};
    let Some(ObjectNamePart::Identifier(last)) = name.0.last() else {
        return Vec::new();
    };
    let dialect = PostgreSqlDialect {};
    let Ok(toks) = Tokenizer::new(&dialect, b.src.text()).tokenize_with_location() else {
        return Vec::new();
    };
    let after = (last.span.end.line, last.span.end.column);
    let mut out: Vec<Option<u32>> = Vec::new();
    let mut prev: Option<String> = None;
    let mut depth = 0i32;
    // 0 = not in an OWNED BY name, 1 = expecting a name part, 2 = after a name part.
    let mut owned = 0u8;
    for t in toks.iter().filter(|t| (t.span.start.line, t.span.start.column) >= after) {
        match &t.token {
            Token::Whitespace(_) => continue,
            Token::SemiColon if depth == 0 => break,
            Token::LParen => depth += 1,
            Token::RParen => depth -= 1,
            _ => {}
        }
        if owned == 2 {
            if matches!(t.token, Token::Period) {
                owned = 1;
                prev = None;
                continue;
            }
            owned = 0;
        }
        if let Token::Word(w) = &t.token {
            if owned == 1 {
                owned = 2;
                prev = None;
                continue;
            }
            if depth == 0 && w.quote_style.is_none() {
                let up = w.value.to_ascii_uppercase();
                let after_no = prev.as_deref() == Some("NO") && matches!(up.as_str(), "CYCLE" | "MINVALUE" | "MAXVALUE");
                if up == "BY" && prev.as_deref() == Some("OWNED") {
                    owned = 1;
                } else if !after_no
                    && matches!(
                        up.as_str(),
                        "AS" | "CACHE" | "CYCLE" | "NO" | "INCREMENT" | "MAXVALUE" | "MINVALUE" | "OWNED" | "START" | "RESTART"
                            | "LOGGED" | "UNLOGGED" | "SEQUENCE"
                    )
                {
                    out.push(b.pos_span(t.span));
                }
                prev = Some(up);
                continue;
            }
        }
        prev = None;
    }
    out
}

/// `ExtraStatement::CreateSequence` (PG `DefineSequence` + `init_params`). The options arrive in the
/// order written; PG accepts any order, and a repeated option is 42601 `conflicting or redundant
/// options`.
pub fn bind_create_sequence(
    b: &mut Binder,
    temporary: bool,
    unlogged: bool,
    if_not_exists: bool,
    name: &ObjectName,
    options: &[SequenceOptionAst],
) -> Result<BoundStatement> {
    let pos = obj_pos(b, name);
    let (schema, seq_name, _qpos) = target_name(b, name)?;
    let written = if temporary {
        Persistence::Temp
    } else if unlogged {
        Persistence::Unlogged
    } else {
        Persistence::Permanent
    };
    let (namespace, persistence) = b.env.relation_creation_target(schema.as_deref(), &seq_name, written)?;
    // The option loop of `init_params`: conflicts and the two options CREATE rejects, in written order.
    let starts = seq_option_starts(b, name);
    let mut seen: Vec<&'static str> = Vec::new();
    let mut note = |key: &'static str, opos: Option<u32>| -> Result<()> {
        if seen.contains(&key) {
            return Err(conflicting_options(opos));
        }
        seen.push(key);
        Ok(())
    };
    let mut data_type = None;
    let mut owned_by: Option<&Option<ObjectName>> = None;
    let mut ast: Vec<AstSequenceOption> = Vec::with_capacity(options.len());
    for (idx, o) in options.iter().enumerate() {
        let opos = starts.get(idx).copied().flatten().or(pos);
        match o {
            SequenceOptionAst::As(dt) => {
                note("as", opos)?;
                data_type = Some((dt, starts.get(idx).copied().flatten()));
            }
            SequenceOptionAst::IncrementBy(t) => {
                note("increment", opos)?;
                ast.push(AstSequenceOption::IncrementBy(number_expr(t), true));
            }
            SequenceOptionAst::MinValue(v) => {
                note("minvalue", opos)?;
                ast.push(AstSequenceOption::MinValue(v.as_deref().map(number_expr)));
            }
            SequenceOptionAst::MaxValue(v) => {
                note("maxvalue", opos)?;
                ast.push(AstSequenceOption::MaxValue(v.as_deref().map(number_expr)));
            }
            SequenceOptionAst::StartWith(t) => {
                note("start", opos)?;
                ast.push(AstSequenceOption::StartWith(number_expr(t), true));
            }
            // `RESTART` is accepted and has no effect on a new sequence.
            SequenceOptionAst::Restart(_) => note("restart", opos)?,
            SequenceOptionAst::Cache(t) => {
                note("cache", opos)?;
                ast.push(AstSequenceOption::Cache(number_expr(t)));
            }
            SequenceOptionAst::Cycle(c) => {
                note("cycle", opos)?;
                ast.push(AstSequenceOption::Cycle(*c));
            }
            SequenceOptionAst::OwnedBy(v) => {
                note("owned_by", opos)?;
                owned_by = Some(v);
            }
            SequenceOptionAst::Logged(l) => {
                let word = if *l { "logged" } else { "unlogged" };
                return Err(PgError::internal(format!("option \"{word}\" not recognized")));
            }
            SequenceOptionAst::SequenceName => {
                return Err(diag::syntax("invalid sequence option SEQUENCE NAME", pos));
            }
        }
    }
    // `AS type` picks the sequence type; without it the type is bigint (PG `init_params`).
    let as_type = match data_type {
        None => oids::INT8,
        Some((dt, as_pos)) => {
            // PG places an error about the type at the type name, the token after `AS`.
            let type_pos = as_pos.and_then(|p| token_after_as(b, p)).or(pos);
            let resolved = types::resolve_data_type(b, dt, type_pos)?;
            if seq_type_range(resolved.id.oid).is_none() {
                return Err(errors::sequence_bad_type());
            }
            resolved.id.oid
        }
    };
    let bound = bind_sequence_options(b, &ast, as_type, None)?;
    let owned = match owned_by {
        Some(Some(n)) => bind_owned_by(b, n)?,
        _ => None,
    };
    let owner = b.env.current_user();
    let spec = CreateSequenceSpec {
        namespace,
        name: seq_name,
        owner,
        persistence,
        options: bound,
        owned_by: owned,
        if_not_exists,
    };
    Ok(BoundStatement::CreateSequence(Box::new(spec)))
}

/// A numeric option value kept as text (`-5`, `+3`, `99999999999999999999`) as an expression, so the
/// shared option binder range-checks it like a parsed literal.
pub(super) fn number_expr(text: &str) -> Expr {
    Expr::Value(sqlparser::ast::ValueWithSpan {
        value: Value::Number(text.to_string(), false),
        span: sqlparser::tokenizer::Span::empty(),
    })
}

/// Resolve sequence option lists (CREATE SEQUENCE, identity columns) into `SequenceOptions`,
/// applying type-dependent defaults and the range validations (module docs). `data_type` is the
/// column/sequence type oid (int2/int4/int8).
///
/// The result is fully specified (PG `init_params` for a new sequence): `type_oid`, `increment`,
/// `minvalue`, `maxvalue`, `start`, `cache` and `cycle` are all `Some`, with absent clauses replaced
/// by their defaults. Callers that resolve an existing sequence (ALTER) must not use this function.
pub fn bind_sequence_options(b: &mut Binder, options: &[AstSequenceOption], data_type: Oid, pos: Option<u32>) -> Result<SequenceOptions> {
    let Some((type_min, type_max)) = seq_type_range(data_type) else {
        return Err(diag::with_position(errors::sequence_bad_type(), pos));
    };
    let type_name = seq_type_name(data_type);
    let mut increment: Option<i64> = None;
    let mut min_opt: Option<SeqBound> = None;
    let mut max_opt: Option<SeqBound> = None;
    let mut start: Option<i64> = None;
    let mut cache: Option<i64> = None;
    let mut cycle: Option<bool> = None;

    for opt in options {
        match opt {
            AstSequenceOption::IncrementBy(e, _) => {
                if increment.is_some() {
                    return Err(conflicting_options(pos));
                }
                let v = seq_int(b, e, pos)?;
                if v == 0 {
                    return Err(errors::sequence_increment_zero());
                }
                increment = Some(v);
            }
            AstSequenceOption::MinValue(v) => {
                if min_opt.is_some() {
                    return Err(conflicting_options(pos));
                }
                min_opt = Some(match v {
                    Some(e) => SeqBound::Value(seq_int(b, e, pos)?),
                    None => SeqBound::Default,
                });
            }
            AstSequenceOption::MaxValue(v) => {
                if max_opt.is_some() {
                    return Err(conflicting_options(pos));
                }
                max_opt = Some(match v {
                    Some(e) => SeqBound::Value(seq_int(b, e, pos)?),
                    None => SeqBound::Default,
                });
            }
            AstSequenceOption::StartWith(e, _) => {
                if start.is_some() {
                    return Err(conflicting_options(pos));
                }
                start = Some(seq_int(b, e, pos)?);
            }
            AstSequenceOption::Cache(e) => {
                if cache.is_some() {
                    return Err(conflicting_options(pos));
                }
                cache = Some(seq_int(b, e, pos)?);
            }
            AstSequenceOption::Cycle(v) => {
                if cycle.is_some() {
                    return Err(conflicting_options(pos));
                }
                cycle = Some(*v);
            }
        }
    }

    let inc = increment.unwrap_or(1);
    // PG checks MAXVALUE before MINVALUE, then MINVALUE < MAXVALUE, then START, then CACHE.
    let max = match max_opt {
        Some(SeqBound::Value(v)) => v,
        _ => default_max(inc, type_max),
    };
    if max < type_min || max > type_max {
        return Err(errors::sequence_bound_out_of_range("MAXVALUE", max, type_name));
    }
    let min = match min_opt {
        Some(SeqBound::Value(v)) => v,
        _ => default_min(inc, type_min),
    };
    if min < type_min || min > type_max {
        return Err(errors::sequence_bound_out_of_range("MINVALUE", min, type_name));
    }
    if min >= max {
        return Err(errors::sequence_min_not_less_than_max(min, max));
    }
    let start_value = match start {
        Some(v) => v,
        None => {
            if inc > 0 {
                min
            } else {
                max
            }
        }
    };
    if start_value < min {
        return Err(errors::sequence_start_below_min(start_value, min));
    }
    if start_value > max {
        return Err(errors::sequence_start_above_max(start_value, max));
    }
    let cache_value = cache.unwrap_or(1);
    if cache_value < 1 {
        return Err(errors::sequence_cache_not_positive(cache_value));
    }

    Ok(SequenceOptions {
        type_oid: Some(data_type),
        increment: Some(inc),
        minvalue: Some(SeqBound::Value(min)),
        maxvalue: Some(SeqBound::Value(max)),
        start: Some(start_value),
        restart: None,
        cache: Some(cache_value),
        cycle: Some(cycle.unwrap_or(false)),
        logged: None,
    })
}
