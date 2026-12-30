use super::super::regex_compile::Program;
use super::super::regex_vm::{exec_slots, UNSET};
use super::super::{bad_param, compile, parse_flags, RegexFlags, Subj};
use super::{byte_order, check_collation, int, opt_flags, plain_flags, positive, txt};
use crate::context::FuncCtx;
use crate::datum::Datum;
use crate::text::encoding::{decode_raw_bytes, encode_raw_bytes, has_raw_bytes};
use pgarbor_common::{PgError, Result, SqlState};

fn push_bytes_checked(out: &mut Vec<u8>, bytes: &[u8]) -> Result<()> {
    let new_len = out.len().checked_add(bytes.len()).ok_or_else(|| {
        PgError::internal("invalid memory alloc request size")
    })?;
    crate::text::funcs::check_value_size(new_len)?;
    out.extend_from_slice(bytes);
    Ok(())
}

/// `replace_text_regexp`: replace the `n`th match (all when `n == 0`), searching from char `search_start`.
pub(in crate::text::regex) fn replace_core(s: &str, p: &str, r: &str, flags: RegexFlags, search_start: usize, n: i32) -> Result<String> {
    let re = compile(p, flags)?;
    let subj = Subj::new(s);
    let len = subj.n();
    if subj.raw.is_some() || has_raw_bytes(r) {
        let r_raw = decode_raw_bytes(r);
        let mut out = Vec::with_capacity(s.len() + 8);
        let mut data_pos = 0usize;
        let mut nmatches = 0i32;
        let mut search = search_start;
        while search <= len {
            let slots = match exec_slots(&re.prog, &subj.chars, search, false)? {
                Some(x) => x,
                None => break,
            };
            let (so, eo) = (slots[0], slots[1]);
            nmatches += 1;
            if n > 0 && nmatches != n {
                search = eo;
                if so == eo {
                    search += 1;
                }
                continue;
            }
            if so > data_pos {
                push_bytes_checked(&mut out, subj.slice_bytes(data_pos, so))?;
            }
            append_replacement_bytes(&mut out, &r_raw, &subj, &slots)?;
            data_pos = eo;
            if n > 0 {
                break;
            }
            search = data_pos;
            if so == eo {
                search += 1;
            }
        }
        if data_pos < len {
            // Mirror PG `replace_text_regexp`: copy through the end of the original varlena bytes.
            push_bytes_checked(&mut out, subj.slice_to_end_bytes(data_pos))?;
        }
        return Ok(encode_raw_bytes(&out));
    }
    let parts = parse_replacement(r);
    let mut lit_bytes = 0usize;
    let mut group_refs = 0usize;
    for part in &parts {
        match part {
            ReplPart::Literal(t) => lit_bytes = lit_bytes.saturating_add(t.len()),
            ReplPart::Group(_) => group_refs = group_refs.saturating_add(1),
        }
    }
    let max_per_match = lit_bytes.saturating_add(group_refs.saturating_mul(s.len()));
    let max_matches = if n > 0 { 1usize } else { len.saturating_add(1) };
    let may_overflow = s
        .len()
        .saturating_add(max_matches.saturating_mul(max_per_match))
        >= crate::text::size_limit::MAX_ALLOC_SIZE;
    if may_overflow {
        // Check the exact byte budget first without allocating up to 1 GB.
        let mut total = 0usize;
        run_replace_text(&re.prog, &subj, &parts, search_start, n, |chunk| {
            crate::text::format::check_room(total, chunk.len())?;
            total += chunk.len();
            Ok(())
        })?;
        let mut out = String::with_capacity(total);
        run_replace_text(&re.prog, &subj, &parts, search_start, n, |chunk| {
            out.push_str(chunk);
            Ok(())
        })?;
        return Ok(out);
    }
    let mut out = String::with_capacity(s.len() + 8);
    run_replace_text(&re.prog, &subj, &parts, search_start, n, |chunk| {
        crate::text::format::push_checked(&mut out, chunk)
    })?;
    Ok(out)
}

enum ReplPart<'a> {
    Literal(&'a str),
    Group(usize),
}

fn parse_replacement(r: &str) -> Vec<ReplPart<'_>> {
    let mut parts = Vec::new();
    let bytes = r.as_bytes();
    let mut k = 0usize;
    while k < bytes.len() {
        if bytes[k] != b'\\' {
            let end = bytes[k..].iter().position(|&c| c == b'\\').map_or(bytes.len(), |i| k + i);
            if let Some(chunk) = r.get(k..end) {
                parts.push(ReplPart::Literal(chunk));
            }
            k = end;
            continue;
        }
        k += 1;
        if k >= bytes.len() {
            parts.push(ReplPart::Literal("\\"));
            break;
        }
        match bytes[k] {
            b'1'..=b'9' => {
                parts.push(ReplPart::Group((bytes[k] - b'0') as usize));
                k += 1;
            }
            b'&' => {
                parts.push(ReplPart::Group(0));
                k += 1;
            }
            b'\\' => {
                parts.push(ReplPart::Literal("\\"));
                k += 1;
            }
            _ => {
                parts.push(ReplPart::Literal("\\"));
            }
        }
    }
    parts
}

fn run_replace_text(
    prog: &Program,
    subj: &Subj,
    parts: &[ReplPart<'_>],
    search_start: usize,
    n: i32,
    mut emit: impl FnMut(&str) -> Result<()>,
) -> Result<()> {
    let len = subj.n();
    let mut data_pos = 0usize;
    let mut nmatches = 0i32;
    let mut search = search_start;
    while search <= len {
        let slots = match exec_slots(prog, &subj.chars, search, false)? {
            Some(x) => x,
            None => break,
        };
        let (so, eo) = (slots[0], slots[1]);
        nmatches += 1;
        if n > 0 && nmatches != n {
            search = eo;
            if so == eo {
                search += 1;
            }
            continue;
        }
        if so > data_pos {
            emit(subj.slice(data_pos, so))?;
        }
        for part in parts {
            match part {
                ReplPart::Literal(t) => emit(t)?,
                ReplPart::Group(idx) => {
                    if 2 * idx + 1 < slots.len() {
                        let (a, b) = (slots[2 * idx], slots[2 * idx + 1]);
                        if a != UNSET && b != UNSET {
                            emit(subj.slice(a, b))?;
                        }
                    }
                }
            }
        }
        data_pos = eo;
        if n > 0 {
            break;
        }
        search = data_pos;
        if so == eo {
            search += 1;
        }
    }
    if data_pos < len {
        emit(subj.slice(data_pos, len))?;
    }
    Ok(())
}

fn append_replacement_bytes(out: &mut Vec<u8>, rc: &[u8], subj: &Subj, slots: &[usize]) -> Result<()> {
    let group = |idx: usize| -> Option<(usize, usize)> {
        if 2 * idx + 1 >= slots.len() {
            return None;
        }
        let (a, b) = (slots[2 * idx], slots[2 * idx + 1]);
        if a == UNSET || b == UNSET { None } else { Some((a, b)) }
    };
    let mut k = 0usize;
    while k < rc.len() {
        let ch = rc[k];
        if ch != b'\\' {
            let end = rc[k..].iter().position(|&c| c == b'\\').map_or(rc.len(), |i| k + i);
            push_bytes_checked(out, &rc[k..end])?;
            k = end;
            continue;
        }
        k += 1;
        if k >= rc.len() {
            push_bytes_checked(out, b"\\")?;
            break;
        }
        let d = rc[k];
        let span = match d {
            b'1'..=b'9' => {
                k += 1;
                group(usize::from(d - b'0'))
            }
            b'&' => {
                k += 1;
                group(0)
            }
            b'\\' => {
                push_bytes_checked(out, b"\\")?;
                k += 1;
                continue;
            }
            _ => {
                push_bytes_checked(out, b"\\")?;
                continue;
            }
        };
        if let Some((a, b)) = span {
            push_bytes_checked(out, subj.slice_bytes(a, b))?;
        }
    }
    Ok(())
}

pub(in crate::text::regex) fn regexp_replace(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    check_collation(ctx)?;
    let s = txt(&args[0])?;
    let p = txt(&args[1])?;
    let r = txt(&args[2])?;
    match args.len() {
        3 => Ok(Datum::Text(replace_core(s, p, r, plain_flags(false, ctx), 0, 1)?)),
        4 if matches!(args[3], Datum::Text(_)) => {
            let opt = txt(&args[3])?;
            if let Some(first) = opt.chars().next()
                && first.is_ascii_digit() {
                    return Err(PgError::new(
                        SqlState::INVALID_PARAMETER_VALUE,
                        format!("invalid regular expression option: \"{first}\""),
                    )
                    .with_hint(
                        "If you meant to use regexp_replace() with a start parameter, cast the fourth argument to integer explicitly.",
                    ));
                }
            let flags = RegexFlags { ctype: ctx.ctype(), byte_order: byte_order(ctx), ..parse_flags(opt)? };
            Ok(Datum::Text(replace_core(s, p, r, flags, 0, if flags.global { 0 } else { 1 })?))
        }
        _ => {
            let start = int(&args[3])?;
            positive("start", start)?;
            let mut n = 1;
            if args.len() > 4 {
                n = int(&args[4])?;
                if n < 0 {
                    return Err(bad_param("n", n));
                }
            }
            let flags = opt_flags(args.get(5), ctx)?;
            if args.len() <= 4 {
                n = if flags.global { 0 } else { 1 };
            }
            Ok(Datum::Text(replace_core(s, p, r, flags, (start - 1) as usize, n)?))
        }
    }
}
