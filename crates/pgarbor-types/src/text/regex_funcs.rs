use super::regex_vm::{exec_slots, UNSET};
use super::{bad_param, compile, is_match, parse_flags, Regex, RegexFlags, Subj};
use crate::array::Array;
use crate::context::FuncCtx;
use crate::datum::Datum;
use crate::func::SetIter;
use crate::oids;
use crate::text::collate::refuse_nondeterministic;
use crate::text::encoding::{SQL_ASCII, UTF8};
use pgarbor_common::{PgError, Result, SqlState};

// ---------------------------------------------------------------------------------------------
// SQL function layer
// ---------------------------------------------------------------------------------------------

fn txt(d: &Datum) -> Result<&str> {
    match d {
        Datum::Text(s) => Ok(s.as_str()),
        other => Err(PgError::internal(format!("regex function expected a text argument, got {other:?}"))),
    }
}

fn int(d: &Datum) -> Result<i32> {
    match d {
        Datum::Int4(v) => Ok(*v),
        Datum::Int2(v) => Ok(*v as i32),
        Datum::Int8(v) => Ok((*v).clamp(i32::MIN as i64, i32::MAX as i64) as i32),
        other => Err(PgError::internal(format!("regex function expected an integer argument, got {other:?}"))),
    }
}

fn byte_order(ctx: &FuncCtx) -> Option<i32> {
    Some(ctx.env.database_text().encoding).filter(|e| !matches!(*e, UTF8 | SQL_ASCII))
}

fn opt_flags(d: Option<&Datum>, ctx: &FuncCtx) -> Result<RegexFlags> {
    let flags = match d {
        Some(x) => parse_flags(txt(x)?)?,
        None => parse_flags("")?,
    };
    Ok(RegexFlags { ctype: ctx.ctype(), byte_order: byte_order(ctx), ..flags })
}

fn no_global(f: &RegexFlags, fname: &str, hint: bool) -> Result<()> {
    if f.global {
        let mut e = PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("{fname} does not support the \"global\" option"),
        );
        if hint {
            e = e.with_hint("Use the regexp_matches function instead.");
        }
        return Err(e);
    }
    Ok(())
}

fn positive(name: &str, v: i32) -> Result<()> {
    if v <= 0 {
        return Err(bad_param(name, v));
    }
    Ok(())
}

fn plain_flags(icase: bool, ctx: &FuncCtx) -> RegexFlags {
    RegexFlags { case_insensitive: icase, ctype: ctx.ctype(), byte_order: byte_order(ctx), ..RegexFlags::default() }
}

fn regex_op(args: &[Datum], ctx: &FuncCtx, icase: bool, negate: bool) -> Result<Datum> {
    let s = txt(&args[0])?;
    let p = txt(&args[1])?;
    let re = compile(p, plain_flags(icase, ctx))?;
    Ok(Datum::Bool(is_match(&re, s)? != negate))
}

/// PG `pg_set_regex_collation`.
fn check_collation(ctx: &FuncCtx) -> Result<()> {
    if ctx.collation == crate::oids::INDETERMINATE_COLLATION {
        let e = PgError::new(SqlState::INDETERMINATE_COLLATION, "could not determine which collation to use for regular expression");
        return Err(e.with_hint("Use the COLLATE clause to set the collation explicitly."));
    }
    refuse_nondeterministic(ctx.env, "regular expressions")
}

pub(super) fn textregexeq(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    check_collation(ctx)?;
    regex_op(args, ctx, false, false)
}
pub(super) fn textregexne(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    check_collation(ctx)?;
    regex_op(args, ctx, false, true)
}
pub(super) fn texticregexeq(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    check_collation(ctx)?;
    regex_op(args, ctx, true, false)
}
pub(super) fn texticregexne(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    check_collation(ctx)?;
    regex_op(args, ctx, true, true)
}

pub(super) fn textregexsubstr(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    check_collation(ctx)?;
    let s = txt(&args[0])?;
    let p = txt(&args[1])?;
    regex_substring(s, p, ctx)
}

fn regex_substring(s: &str, p: &str, ctx: &FuncCtx) -> Result<Datum> {
    let re = compile(p, plain_flags(false, ctx))?;
    let subj = Subj::new(s);
    let slots = match exec_slots(&re.prog, &subj.chars, 0, false)? {
        Some(x) => x,
        None => return Ok(Datum::Null),
    };
    let (a, b) = if re.prog.ngroups > 0 { (slots[2], slots[3]) } else { (slots[0], slots[1]) };
    if a == UNSET || b == UNSET {
        return Ok(Datum::Null);
    }
    Ok(Datum::Text(subj.slice_text(a, b)))
}

/// SQL-language `substring(string, pattern, escape)`: `textregexsubstr(s, similar_to_escape(p, e))`.
pub(super) fn substring_similar(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    check_collation(ctx)?;
    let result = crate::func::call(1986, &[args[1].clone(), args[2].clone()], ctx)
        .and_then(|conv| match conv {
            Datum::Null => Ok(Datum::Null),
            Datum::Text(p) => regex_substring(txt(&args[0])?, &p, ctx),
            other => Err(PgError::internal(format!("similar_to_escape returned {other:?}"))),
        });
    result.map_err(|e| e.with_context_line("SQL function \"substring\" statement 1"))
}

/// All matches (char-index capture slots), mirroring `setup_regexp_matches`.
fn collect_matches(
    re: &Regex,
    subj: &Subj,
    start: usize,
    glob: bool,
    ignore_degenerate: bool,
) -> Result<Vec<Vec<usize>>> {
    let n = subj.n();
    let mut out: Vec<Vec<usize>> = Vec::new();
    let mut start = start;
    let mut prev_end = 0usize;
    while let Some(slots) = exec_slots(&re.prog, &subj.chars, start, false)? {
        let (so, eo) = (slots[0], slots[1]);
        if !ignore_degenerate || (so < n && eo > prev_end) {
            out.push(slots);
        }
        prev_end = eo;
        if !glob {
            break;
        }
        start = prev_end;
        if so == eo {
            start += 1;
        }
        if start > n {
            break;
        }
    }
    Ok(out)
}

/// Location of sub-pattern `j` (0-based) of a match; `use_sub` selects groups vs whole match.
fn loc(slots: &[usize], j: usize, use_sub: bool) -> Option<(usize, usize)> {
    let (a, b) = if use_sub { (slots[2 * (j + 1)], slots[2 * (j + 1) + 1]) } else { (slots[0], slots[1]) };
    if a == UNSET || b == UNSET {
        None
    } else {
        Some((a, b))
    }
}

fn text_array(items: Vec<Datum>) -> Datum {
    Datum::array(Array::from_vec(oids::TEXT, items))
}

fn match_array(subj: &Subj, slots: &[usize], nsub: usize) -> Datum {
    let use_sub = nsub > 0;
    let np = if use_sub { nsub } else { 1 };
    let mut items = Vec::with_capacity(np);
    for j in 0..np {
        items.push(match loc(slots, j, use_sub) {
            Some((a, b)) => Datum::Text(subj.slice_text(a, b)),
            None => Datum::Null,
        });
    }
    text_array(items)
}

pub(super) fn regexp_match(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    check_collation(ctx)?;
    let s = txt(&args[0])?;
    let p = txt(&args[1])?;
    let flags = opt_flags(args.get(2), ctx)?;
    no_global(&flags, "regexp_match()", true)?;
    let re = compile(p, flags)?;
    let subj = Subj::new(s);
    let ms = collect_matches(&re, &subj, 0, false, false)?;
    match ms.first() {
        None => Ok(Datum::Null),
        Some(m) => Ok(match_array(&subj, m, re.prog.ngroups)),
    }
}

pub(super) fn regexp_matches(args: &[Datum], ctx: &FuncCtx) -> Result<SetIter> {
    check_collation(ctx)?;
    let s = txt(&args[0])?;
    let p = txt(&args[1])?;
    let flags = opt_flags(args.get(2), ctx)?;
    let re = compile(p, flags)?;
    let subj = Subj::new(s);
    let ms = collect_matches(&re, &subj, 0, flags.global, false)?;
    let rows: Vec<Result<Datum>> = ms.iter().map(|m| Ok(match_array(&subj, m, re.prog.ngroups))).collect();
    Ok(Box::new(rows.into_iter()))
}

fn split_pieces(args: &[Datum], ctx: &FuncCtx, fname: &str) -> Result<Vec<String>> {
    let s = txt(&args[0])?;
    let p = txt(&args[1])?;
    let flags = opt_flags(args.get(2), ctx)?;
    no_global(&flags, fname, false)?;
    let re = compile(p, flags)?;
    let subj = Subj::new(s);
    let ms = collect_matches(&re, &subj, 0, true, true)?;
    let mut out = Vec::with_capacity(ms.len() + 1);
    let mut prev = 0usize;
    for m in &ms {
        out.push(subj.slice_text(prev, m[0]));
        prev = m[1];
    }
    out.push(subj.slice_text(prev, subj.n()));
    Ok(out)
}

pub(super) fn regexp_split_to_array(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    check_collation(ctx)?;
    let pieces = split_pieces(args, ctx, "regexp_split_to_array()")?;
    Ok(text_array(pieces.into_iter().map(Datum::Text).collect()))
}

pub(super) fn regexp_split_to_table(args: &[Datum], ctx: &FuncCtx) -> Result<SetIter> {
    check_collation(ctx)?;
    let pieces = split_pieces(args, ctx, "regexp_split_to_table()")?;
    let rows: Vec<Result<Datum>> = pieces.into_iter().map(|p| Ok(Datum::Text(p))).collect();
    Ok(Box::new(rows.into_iter()))
}

pub(super) fn regexp_like(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    check_collation(ctx)?;
    let s = txt(&args[0])?;
    let p = txt(&args[1])?;
    let flags = opt_flags(args.get(2), ctx)?;
    no_global(&flags, "regexp_like()", false)?;
    let re = compile(p, flags)?;
    Ok(Datum::Bool(is_match(&re, s)?))
}

pub(super) fn regexp_count(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    check_collation(ctx)?;
    let s = txt(&args[0])?;
    let p = txt(&args[1])?;
    let mut start = 1;
    if args.len() > 2 {
        start = int(&args[2])?;
        positive("start", start)?;
    }
    let flags = opt_flags(args.get(3), ctx)?;
    no_global(&flags, "regexp_count()", false)?;
    let re = compile(p, flags)?;
    let subj = Subj::new(s);
    let ms = collect_matches(&re, &subj, (start - 1) as usize, true, false)?;
    Ok(Datum::Int4(ms.len() as i32))
}

pub(super) fn regexp_instr(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    check_collation(ctx)?;
    let s = txt(&args[0])?;
    let p = txt(&args[1])?;
    let mut start = 1;
    let mut n = 1;
    let mut endoption = 0;
    let mut subexpr = 0;
    if args.len() > 2 {
        start = int(&args[2])?;
        positive("start", start)?;
    }
    if args.len() > 3 {
        n = int(&args[3])?;
        positive("n", n)?;
    }
    if args.len() > 4 {
        endoption = int(&args[4])?;
        if endoption != 0 && endoption != 1 {
            return Err(bad_param("endoption", endoption));
        }
    }
    if args.len() > 6 {
        subexpr = int(&args[6])?;
        if subexpr < 0 {
            return Err(bad_param("subexpr", subexpr));
        }
    }
    let flags = opt_flags(args.get(5), ctx)?;
    no_global(&flags, "regexp_instr()", false)?;
    let re = compile(p, flags)?;
    let subj = Subj::new(s);
    let ms = collect_matches(&re, &subj, (start - 1) as usize, true, false)?;
    if n as usize > ms.len() {
        return Ok(Datum::Int4(0));
    }
    let nsub = re.prog.ngroups;
    let use_sub = subexpr > 0 && nsub > 0;
    let npat = if use_sub { nsub } else { 1 };
    if subexpr as usize > npat {
        return Ok(Datum::Int4(0));
    }
    let j = if subexpr > 0 { subexpr as usize - 1 } else { 0 };
    let m = &ms[n as usize - 1];
    match loc(m, j, use_sub) {
        Some((a, b)) => Ok(Datum::Int4((if endoption == 1 { b } else { a }) as i32 + 1)),
        None => Ok(Datum::Int4(0)),
    }
}

pub(super) fn regexp_substr(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    check_collation(ctx)?;
    let s = txt(&args[0])?;
    let p = txt(&args[1])?;
    let mut start = 1;
    let mut n = 1;
    let mut subexpr = 0;
    if args.len() > 2 {
        start = int(&args[2])?;
        positive("start", start)?;
    }
    if args.len() > 3 {
        n = int(&args[3])?;
        positive("n", n)?;
    }
    if args.len() > 5 {
        subexpr = int(&args[5])?;
        if subexpr < 0 {
            return Err(bad_param("subexpr", subexpr));
        }
    }
    let flags = opt_flags(args.get(4), ctx)?;
    no_global(&flags, "regexp_substr()", false)?;
    let re = compile(p, flags)?;
    let subj = Subj::new(s);
    let ms = collect_matches(&re, &subj, (start - 1) as usize, true, false)?;
    if n as usize > ms.len() {
        return Ok(Datum::Null);
    }
    let nsub = re.prog.ngroups;
    let use_sub = subexpr > 0 && nsub > 0;
    let npat = if use_sub { nsub } else { 1 };
    if subexpr as usize > npat {
        return Ok(Datum::Null);
    }
    let j = if subexpr > 0 { subexpr as usize - 1 } else { 0 };
    let m = &ms[n as usize - 1];
    match loc(m, j, use_sub) {
        Some((a, b)) => Ok(Datum::Text(subj.slice_text(a, b))),
        None => Ok(Datum::Null),
    }
}


#[path = "regex_replace.rs"]
mod regex_replace;
pub(super) use self::regex_replace::regexp_replace;
#[cfg(test)]
pub(super) use self::regex_replace::replace_core;
