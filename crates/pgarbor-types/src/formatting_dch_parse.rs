use super::keywords::{DCH_KEYWORDS, DateMode, Node};
use super::{TOKMAXLEN, bytes_at, c_isspace, fmt_err, lossy, mblen, s_th};
use crate::context::{TimeZoneSetting, TzAbbrevSet};
use crate::datetime::tz::{self, ZoneSpec};
use pgarbor_common::{PgError, Result, SqlState};

// ---------------------------------------------------------------------------------------------
// Datetime from-char (`DCH_from_char`, `do_to_timestamp`)
// ---------------------------------------------------------------------------------------------

/// Parsed fields (`TmFromChar`).
#[derive(Clone, Debug, Default)]
pub(super) struct FromChar {
    pub(super) mode: Option<DateMode>,
    pub(super) hh: i32,
    pub(super) pm: i32,
    pub(super) mi: i32,
    pub(super) ss: i32,
    pub(super) ssss: i32,
    pub(super) d: i32,
    pub(super) dd: i32,
    pub(super) ddd: i32,
    pub(super) mm: i32,
    pub(super) ms: i32,
    pub(super) year: i32,
    pub(super) bc: i32,
    pub(super) ww: i32,
    pub(super) w: i32,
    pub(super) cc: i32,
    pub(super) j: i32,
    pub(super) us: i32,
    pub(super) yysz: i32,
    pub(super) clock12: bool,
    pub(super) tzsign: i32,
    pub(super) tzh: i32,
    pub(super) tzm: i32,
    pub(super) ff: i32,
    pub(super) has_tz: bool,
    /// Seconds EAST of UTC for a TZ abbreviation.
    pub(super) gmtoffset: i32,
    /// A TZ abbreviation whose offset depends on the time: `(word, session)` (see `TzAbbrev`).
    pub(super) dyn_tz: Option<(String, bool)>,
}

fn strspace_len(b: &[u8], s: usize) -> usize {
    let mut n = 0;
    while s + n < b.len() && c_isspace(b[s + n]) {
        n += 1;
    }
    n
}

/// C `strtol(base 10)` starting at `start`: (value, end index, ERANGE). No digits -> end == start.
fn strtol(b: &[u8], start: usize) -> (i64, usize, bool) {
    let mut i = start;
    while i < b.len() && c_isspace(b[i]) {
        i += 1;
    }
    let mut neg = false;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        neg = b[i] == b'-';
        i += 1;
    }
    let ds = i;
    let mut acc: i128 = 0;
    let mut range = false;
    while i < b.len() && b[i].is_ascii_digit() {
        if !range {
            acc = acc * 10 + i128::from(b[i] - b'0');
            if acc > i128::from(i64::MAX) + 1 {
                range = true;
            }
        }
        i += 1;
    }
    if i == ds {
        return (0, start, false);
    }
    let v = if neg { -acc } else { acc };
    if range || v > i128::from(i64::MAX) || v < i128::from(i64::MIN) {
        return (if neg { i64::MIN } else { i64::MAX }, i, true);
    }
    (v as i64, i, false)
}

pub(super) fn from_char_set_mode(fc: &mut FromChar, mode: DateMode) -> Result<()> {
    if mode != DateMode::None {
        match fc.mode {
            None => fc.mode = Some(mode),
            Some(m) if m != mode => {
                return Err(fmt_err("invalid combination of date conventions")
                    .with_hint("Do not mix Gregorian and ISO week date conventions in a formatting template."));
            }
            _ => {}
        }
    }
    Ok(())
}

pub(super) fn from_char_set_int(dest: &mut i32, value: i32, name: &str) -> Result<()> {
    if *dest != 0 && *dest != value {
        return Err(fmt_err(format!(
            "conflicting values for \"{name}\" field in formatting string"
        ))
        .with_detail("This value contradicts a previous setting for the same field type."));
    }
    *dest = value;
    Ok(())
}

/// `from_char_parse_int_len`; returns the number of characters consumed (including skipped blanks).
pub(super) fn parse_int_len(
    dest: Option<&mut i32>,
    inb: &[u8],
    s: &mut usize,
    len: usize,
    name: &str,
    slurp: bool,
) -> Result<usize> {
    let init = *s;
    *s += strspace_len(inb, *s);
    let rest = &inb[(*s).min(inb.len())..];
    let used_total = rest.len();
    let copy = &rest[..used_total.min(len)];
    let result: i64;
    let erange: bool;
    if slurp {
        let (v, end, er) = strtol(inb, init);
        result = v;
        erange = er;
        *s = end;
    } else {
        if used_total < len {
            return Err(fmt_err(format!(
                "source string too short for \"{name}\" formatting field"
            ))
            .with_detail(format!(
                "Field requires {len} characters, but only {used_total} remain."
            ))
            .with_hint(
                "If your source string is not fixed-width, try using the \"FM\" modifier.",
            ));
        }
        let (v, end, er) = strtol(copy, 0);
        let used = end;
        if used > 0 && used < len {
            return Err(
                fmt_err(format!("invalid value \"{}\" for \"{name}\"", lossy(copy)))
                    .with_detail(format!(
                        "Field requires {len} characters, but only {used} could be parsed."
                    ))
                    .with_hint(
                        "If your source string is not fixed-width, try using the \"FM\" modifier.",
                    ),
            );
        }
        result = v;
        erange = er;
        *s += used;
    }
    if *s == init {
        return Err(
            fmt_err(format!("invalid value \"{}\" for \"{name}\"", lossy(copy)))
                .with_detail("Value must be an integer."),
        );
    }
    if erange || result < i64::from(i32::MIN) || result > i64::from(i32::MAX) {
        return Err(PgError::new(
            SqlState::DATETIME_VALUE_OUT_OF_RANGE,
            format!("value for \"{name}\" in source string is out of range"),
        )
        .with_detail(format!(
            "Value must be in the range {} to {}.",
            i32::MIN,
            i32::MAX
        )));
    }
    if let Some(d) = dest {
        from_char_set_int(d, result as i32, name)?;
    }
    Ok(*s - init)
}

/// `seq_search_ascii`: case-insensitive prefix match against `array`; (index, matched length).
fn seq_search_ascii(name: &[u8], array: &[&str]) -> Option<(usize, usize)> {
    if name.is_empty() {
        return None;
    }
    let firstc = name[0].to_ascii_lowercase();
    for (idx, a) in array.iter().enumerate() {
        let ab = a.as_bytes();
        if ab.is_empty() || ab[0].to_ascii_lowercase() != firstc {
            continue;
        }
        let mut p = 1usize;
        let mut n = 1usize;
        loop {
            if p >= ab.len() {
                return Some((idx, n));
            }
            if n >= name.len() {
                break;
            }
            if !ab[p].eq_ignore_ascii_case(&name[n]) {
                break;
            }
            p += 1;
            n += 1;
        }
    }
    None
}

pub(super) fn from_char_seq_search(inb: &[u8], s: &mut usize, array: &[&str], name: &str) -> Result<usize> {
    let rest = &inb[(*s).min(inb.len())..];
    match seq_search_ascii(rest, array) {
        Some((idx, len)) => {
            *s += len;
            Ok(idx)
        }
        None => {
            let end = rest
                .iter()
                .position(|c| c_isspace(*c))
                .unwrap_or(rest.len());
            Err(fmt_err(format!(
                "invalid value \"{}\" for \"{name}\"",
                lossy(&rest[..end])
            ))
            .with_detail("The given value did not match any of the allowed values for this field."))
        }
    }
}

pub(super) fn skip_thth(inb: &[u8], s: &mut usize, sfx: u8) {
    if s_th(sfx) {
        for _ in 0..2 {
            if bytes_at(inb, *s) != 0 {
                *s += mblen(inb, *s).max(1);
            }
        }
    }
}

/// `is_next_separator` for node `i`.
pub(super) fn is_next_separator(nodes: &[Node], i: usize) -> bool {
    let Some(cur) = nodes.get(i) else {
        return false;
    };
    if let Node::Action { suffix, .. } = cur
        && s_th(*suffix) {
            return true;
        }
    match nodes.get(i + 1) {
        None => true,
        Some(Node::Action { key, .. }) => !DCH_KEYWORDS[*key].is_digit,
        Some(Node::Lit { text, .. }) => {
            let tb = text.as_bytes();
            !(tb.len() == 1 && tb[0].is_ascii_digit())
        }
    }
}

pub(super) fn adjust_partial_year_to_2020(year: i32) -> i32 {
    if year < 70 {
        year + 2000
    } else if year < 100 {
        year + 1900
    } else if year < 520 {
        year + 2000
    } else if year < 1000 {
        year + 1000
    } else {
        year
    }
}

/// A time zone abbreviation found by `DecodeTimezoneAbbrevPrefix`: a fixed offset (seconds east), or one
/// whose offset depends on the time. `session`: the session zone's own abbreviation; otherwise one that
/// follows a zone, as the abbreviation tables say.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum TzAbbrev {
    Fixed(i32),
    Dynamic { word: String, session: bool },
}

/// `DecodeTimezoneAbbrevPrefix`: (length, abbreviation) of a recognised abbreviation at the start of `rest`.
/// The session zone is consulted first, then the abbreviation tables.
pub(super) fn decode_tz_abbrev_prefix(
    rest: &[u8],
    setting: &TimeZoneSetting,
    abbrev_set: TzAbbrevSet,
) -> Result<Option<(usize, TzAbbrev)>> {
    let mut len = 0usize;
    while len < TOKMAXLEN && len < rest.len() && rest[len].is_ascii_alphabetic() {
        len += 1;
    }
    let low: Vec<u8> = rest[..len].iter().map(|c| c.to_ascii_lowercase()).collect();
    while len > 0 {
        let word = lossy(&low[..len]);
        match tz::session_abbrev(setting, &word)? {
            tz::SessionAbbrev::Unknown => {}
            tz::SessionAbbrev::Fixed(east) => return Ok(Some((len, TzAbbrev::Fixed(east)))),
            tz::SessionAbbrev::Dynamic => return Ok(Some((len, TzAbbrev::Dynamic { word, session: true }))),
        }
        match tz::lookup_zone_with(abbrev_set, &word)? {
            Ok(ZoneSpec::Fixed { secs_east, .. }) => return Ok(Some((len, TzAbbrev::Fixed(secs_east)))),
            Ok(ZoneSpec::Region(_)) if !tz::region_is_zone_in(abbrev_set, &word) => {
                return Ok(Some((len, TzAbbrev::Dynamic { word, session: false })));
            }
            _ => {}
        }
        len -= 1;
    }
    Ok(None)
}

/// Minimal `sscanf("%d,%03d%n")`: returns (millennia, years, chars consumed) when both fields match.
pub(super) fn scan_y_yyy(b: &[u8]) -> Option<(i64, i64, usize)> {
    let mut i = 0usize;
    while i < b.len() && c_isspace(b[i]) {
        i += 1;
    }
    let (m, end, _) = strtol(b, i);
    if end == i {
        return None;
    }
    i = end;
    if bytes_at(b, i) != b',' {
        return None;
    }
    i += 1;
    while i < b.len() && c_isspace(b[i]) {
        i += 1;
    }
    // %03d: at most three characters, sign included.
    let start = i;
    let limit = (i + 3).min(b.len());
    let (y, end, _) = strtol(&b[..limit], start);
    if end == start {
        return None;
    }
    Some((m, y, end))
}
