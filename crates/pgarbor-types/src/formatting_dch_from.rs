use super::dch_parse::{
    FromChar, TzAbbrev, adjust_partial_year_to_2020, decode_tz_abbrev_prefix, from_char_seq_search,
    from_char_set_int, from_char_set_mode, is_next_separator, parse_int_len, scan_y_yyy,
    skip_thth,
};
use super::keywords::{DCH_KEYWORDS, Dch, DchKw, LitKind, Node};
use super::{
    ADBC_STRINGS, ADBC_STRINGS_LONG, AMPM_STRINGS, AMPM_STRINGS_LONG, DAYS_FULL, DAYS_SHORT,
    MONTHS_ABBR, MONTHS_FULL, RM_MONTHS_LOWER, S_FM, bytes_at, c_isspace, fmt_err,
    is_separator_char, lossy, mblen,
};
use crate::context::{TimeZoneSetting, TzAbbrevSet};
use pgarbor_common::{PgError, Result, SqlState};

struct DchFromCtx<'a> {
    out: FromChar,
    input: &'a [u8],
    s: usize,
    extra_skip: i32,
    fx_mode: bool,
    setting: &'a TimeZoneSetting,
    abbrev_set: TzAbbrevSet,
}

impl<'a> DchFromCtx<'a> {
    fn parse_time_or_tz(&mut self, kwd: &DchKw, sfx: u8, slurp: bool) -> Result<()> {
        let name = kwd.name;
        let klen = name.len();
        match kwd.id {
            Dch::FX => self.fx_mode = true,
            Dch::A_M | Dch::P_M | Dch::a_m | Dch::p_m => {
                let v = from_char_seq_search(self.input, &mut self.s, &AMPM_STRINGS_LONG, name)?;
                from_char_set_int(&mut self.out.pm, (v % 2) as i32, name)?;
                self.out.clock12 = true;
            }
            Dch::AM | Dch::PM | Dch::am | Dch::pm => {
                let v = from_char_seq_search(self.input, &mut self.s, &AMPM_STRINGS, name)?;
                from_char_set_int(&mut self.out.pm, (v % 2) as i32, name)?;
                self.out.clock12 = true;
            }
            Dch::HH | Dch::HH12 => {
                parse_int_len(Some(&mut self.out.hh), self.input, &mut self.s, 2, name, slurp)?;
                self.out.clock12 = true;
                skip_thth(self.input, &mut self.s, sfx);
            }
            Dch::HH24 => {
                parse_int_len(Some(&mut self.out.hh), self.input, &mut self.s, 2, name, slurp)?;
                skip_thth(self.input, &mut self.s, sfx);
            }
            Dch::MI => {
                parse_int_len(Some(&mut self.out.mi), self.input, &mut self.s, klen, name, slurp)?;
                skip_thth(self.input, &mut self.s, sfx);
            }
            Dch::SS => {
                parse_int_len(Some(&mut self.out.ss), self.input, &mut self.s, klen, name, slurp)?;
                skip_thth(self.input, &mut self.s, sfx);
            }
            Dch::MS => {
                let len = parse_int_len(Some(&mut self.out.ms), self.input, &mut self.s, 3, name, slurp)?;
                self.out.ms = self.out.ms.wrapping_mul(if len == 1 {
                    100
                } else if len == 2 {
                    10
                } else {
                    1
                });
                skip_thth(self.input, &mut self.s, sfx);
            }
            Dch::FF1 | Dch::FF2 | Dch::FF3 | Dch::FF4 | Dch::FF5 | Dch::FF6 | Dch::US => {
                let width = match kwd.id {
                    Dch::US => 6,
                    Dch::FF1 => {
                        self.out.ff = 1;
                        1
                    }
                    Dch::FF2 => {
                        self.out.ff = 2;
                        2
                    }
                    Dch::FF3 => {
                        self.out.ff = 3;
                        3
                    }
                    Dch::FF4 => {
                        self.out.ff = 4;
                        4
                    }
                    Dch::FF5 => {
                        self.out.ff = 5;
                        5
                    }
                    _ => {
                        self.out.ff = 6;
                        6
                    }
                };
                let len = parse_int_len(Some(&mut self.out.us), self.input, &mut self.s, width, name, slurp)?;
                self.out.us = self.out.us.wrapping_mul(match len {
                    1 => 100_000,
                    2 => 10_000,
                    3 => 1_000,
                    4 => 100,
                    5 => 10,
                    _ => 1,
                });
                skip_thth(self.input, &mut self.s, sfx);
            }
            Dch::SsssUpper => {
                parse_int_len(Some(&mut self.out.ssss), self.input, &mut self.s, klen, name, slurp)?;
                skip_thth(self.input, &mut self.s, sfx);
            }
            Dch::tz | Dch::TZ | Dch::OF => {
                let mut handled = false;
                if matches!(kwd.id, Dch::tz | Dch::TZ) {
                    let rest = &self.input[self.s.min(self.input.len())..];
                    match decode_tz_abbrev_prefix(rest, self.setting, self.abbrev_set)? {
                        Some((tzlen, abbrev)) => {
                            self.out.has_tz = true;
                            self.out.tzsign = 0;
                            match abbrev {
                                TzAbbrev::Fixed(east) => {
                                    self.out.gmtoffset = east;
                                    self.out.dyn_tz = None;
                                }
                                TzAbbrev::Dynamic { word, session } => {
                                    self.out.dyn_tz = Some((word, session));
                                }
                            }
                            self.s += tzlen;
                            handled = true;
                        }
                        None => {
                            if bytes_at(self.input, self.s).is_ascii_alphabetic() {
                                return Err(fmt_err(format!(
                                    "invalid value \"{}\" for \"{name}\"",
                                    lossy(rest)
                                ))
                                .with_detail("Time zone abbreviation is not recognized."));
                            }
                        }
                    }
                }
                if !handled {
                    let c = bytes_at(self.input, self.s);
                    if c == b'+' || c == b'-' || c == b' ' {
                        self.out.tzsign = if c == b'-' { -1 } else { 1 };
                        self.s += 1;
                    } else if self.extra_skip > 0 && self.s > 0 && self.input[self.s - 1] == b'-' {
                        self.out.tzsign = -1;
                    } else {
                        self.out.tzsign = 1;
                    }
                    parse_int_len(Some(&mut self.out.tzh), self.input, &mut self.s, 2, name, slurp)?;
                    if bytes_at(self.input, self.s) == b':' {
                        self.s += 1;
                        parse_int_len(Some(&mut self.out.tzm), self.input, &mut self.s, 2, name, slurp)?;
                    }
                }
            }
            Dch::TzhUpper => {
                let c = bytes_at(self.input, self.s);
                if c == b'+' || c == b'-' || c == b' ' {
                    self.out.tzsign = if c == b'-' { -1 } else { 1 };
                    self.s += 1;
                } else if self.extra_skip > 0 && self.s > 0 && self.input[self.s - 1] == b'-' {
                    self.out.tzsign = -1;
                } else {
                    self.out.tzsign = 1;
                }
                parse_int_len(Some(&mut self.out.tzh), self.input, &mut self.s, 2, name, slurp)?;
            }
            Dch::TzmUpper => {
                if self.out.tzsign == 0 {
                    self.out.tzsign = 1;
                }
                parse_int_len(Some(&mut self.out.tzm), self.input, &mut self.s, 2, name, slurp)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn parse_date(&mut self, kwd: &DchKw, sfx: u8, slurp: bool) -> Result<()> {
        let name = kwd.name;
        let klen = name.len();
        match kwd.id {
            Dch::A_D | Dch::B_C | Dch::a_d | Dch::b_c => {
                let v = from_char_seq_search(self.input, &mut self.s, &ADBC_STRINGS_LONG, name)?;
                from_char_set_int(&mut self.out.bc, (v % 2) as i32, name)?;
            }
            Dch::AD | Dch::BC | Dch::ad | Dch::bc => {
                let v = from_char_seq_search(self.input, &mut self.s, &ADBC_STRINGS, name)?;
                from_char_set_int(&mut self.out.bc, (v % 2) as i32, name)?;
            }
            Dch::MonthUpper | Dch::Month | Dch::month => {
                let v = from_char_seq_search(self.input, &mut self.s, &MONTHS_FULL, name)?;
                from_char_set_int(&mut self.out.mm, v as i32 + 1, name)?;
            }
            Dch::MonUpper | Dch::Mon | Dch::mon => {
                let v = from_char_seq_search(self.input, &mut self.s, &MONTHS_ABBR, name)?;
                from_char_set_int(&mut self.out.mm, v as i32 + 1, name)?;
            }
            Dch::MM => {
                parse_int_len(Some(&mut self.out.mm), self.input, &mut self.s, klen, name, slurp)?;
                skip_thth(self.input, &mut self.s, sfx);
            }
            Dch::DayUpper | Dch::Day | Dch::day => {
                let v = from_char_seq_search(self.input, &mut self.s, &DAYS_FULL, name)?;
                from_char_set_int(&mut self.out.d, v as i32, name)?;
                self.out.d = self.out.d.wrapping_add(1);
            }
            Dch::DY | Dch::Dy | Dch::dy => {
                let v = from_char_seq_search(self.input, &mut self.s, &DAYS_SHORT, name)?;
                from_char_set_int(&mut self.out.d, v as i32, name)?;
                self.out.d = self.out.d.wrapping_add(1);
            }
            Dch::DddUpper => {
                parse_int_len(Some(&mut self.out.ddd), self.input, &mut self.s, klen, name, slurp)?;
                skip_thth(self.input, &mut self.s, sfx);
            }
            Dch::IdddUpper => {
                parse_int_len(Some(&mut self.out.ddd), self.input, &mut self.s, 3, name, slurp)?;
                skip_thth(self.input, &mut self.s, sfx);
            }
            Dch::DD => {
                parse_int_len(Some(&mut self.out.dd), self.input, &mut self.s, klen, name, slurp)?;
                skip_thth(self.input, &mut self.s, sfx);
            }
            Dch::D => {
                parse_int_len(Some(&mut self.out.d), self.input, &mut self.s, klen, name, slurp)?;
                skip_thth(self.input, &mut self.s, sfx);
            }
            Dch::ID => {
                parse_int_len(Some(&mut self.out.d), self.input, &mut self.s, 1, name, slurp)?;
                // Shift numbering to match Gregorian where Sunday = 1.
                self.out.d = self.out.d.wrapping_add(1);
                if self.out.d > 7 {
                    self.out.d = 1;
                }
                skip_thth(self.input, &mut self.s, sfx);
            }
            Dch::WW | Dch::IW => {
                parse_int_len(Some(&mut self.out.ww), self.input, &mut self.s, klen, name, slurp)?;
                skip_thth(self.input, &mut self.s, sfx);
            }
            Dch::Q => {
                // Parsed but ignored.
                parse_int_len(None, self.input, &mut self.s, klen, name, slurp)?;
                skip_thth(self.input, &mut self.s, sfx);
            }
            Dch::CC => {
                parse_int_len(Some(&mut self.out.cc), self.input, &mut self.s, klen, name, slurp)?;
                skip_thth(self.input, &mut self.s, sfx);
            }
            Dch::Y_YYY => {
                let rest = &self.input[self.s.min(self.input.len())..];
                let Some((millennia, years, nch)) = scan_y_yyy(rest) else {
                    return Err(fmt_err(format!(
                        "invalid value \"{}\" for \"Y,YYY\"",
                        lossy(rest)
                    )));
                };
                let total = millennia
                    .checked_mul(1000)
                    .and_then(|m| m.checked_add(years));
                let overflow = || {
                    PgError::new(
                        SqlState::DATETIME_FIELD_OVERFLOW,
                        "value for \"Y,YYY\" in source string is out of range",
                    )
                };
                let total = total.ok_or_else(overflow)?;
                let total = i32::try_from(total).map_err(|_| overflow())?;
                from_char_set_int(&mut self.out.year, total, name)?;
                self.out.yysz = 4;
                self.s += nch;
                skip_thth(self.input, &mut self.s, sfx);
            }
            Dch::YyyyUpper | Dch::IyyyUpper => {
                parse_int_len(Some(&mut self.out.year), self.input, &mut self.s, klen, name, slurp)?;
                self.out.yysz = 4;
                skip_thth(self.input, &mut self.s, sfx);
            }
            Dch::YyyUpper | Dch::IyyUpper | Dch::YY | Dch::IY | Dch::Y | Dch::I => {
                let len = parse_int_len(Some(&mut self.out.year), self.input, &mut self.s, klen, name, slurp)?;
                if len < 4 {
                    self.out.year = adjust_partial_year_to_2020(self.out.year);
                }
                self.out.yysz = match kwd.id {
                    Dch::YyyUpper | Dch::IyyUpper => 3,
                    Dch::YY | Dch::IY => 2,
                    _ => 1,
                };
                skip_thth(self.input, &mut self.s, sfx);
            }
            Dch::RM | Dch::rm => {
                let v = from_char_seq_search(self.input, &mut self.s, &RM_MONTHS_LOWER, name)?;
                from_char_set_int(&mut self.out.mm, 12 - v as i32, name)?;
            }
            Dch::W => {
                parse_int_len(Some(&mut self.out.w), self.input, &mut self.s, klen, name, slurp)?;
                skip_thth(self.input, &mut self.s, sfx);
            }
            Dch::J => {
                parse_int_len(Some(&mut self.out.j), self.input, &mut self.s, klen, name, slurp)?;
                skip_thth(self.input, &mut self.s, sfx);
            }
            _ => {}
        }
        Ok(())
    }
}

/// `std` is the SQL standard's strict matching: exact separators and literals, the whole format
/// used and nothing left over.
pub(super) fn dch_from_char(
    nodes: &[Node],
    input: &[u8],
    std: bool,
    setting: &TimeZoneSetting,
    abbrev_set: TzAbbrevSet,
) -> Result<FromChar> {
    let mut cx = DchFromCtx {
        out: FromChar::default(),
        input,
        s: 0,
        extra_skip: 0,
        fx_mode: std,
        setting,
        abbrev_set,
    };
    let mut ni = 0usize;
    while ni < nodes.len() && bytes_at(cx.input, cx.s) != 0 {
        let n = &nodes[ni];
        let is_action = matches!(n, Node::Action { .. });
        let is_fx = matches!(n, Node::Action { key, .. } if DCH_KEYWORDS[*key].id == Dch::FX);
        if !cx.fx_mode && !is_fx && (is_action || ni == 0) {
            while bytes_at(cx.input, cx.s) != 0 && c_isspace(cx.input[cx.s]) {
                cx.s += 1;
                cx.extra_skip += 1;
            }
        }
        let (ki, sfx) = match n {
            Node::Lit { kind, text } if std => {
                if !cx.input[cx.s..].starts_with(text.as_bytes()) {
                    let what = match kind {
                        LitKind::Char => "character",
                        _ => "separator",
                    };
                    let msg = format!("unmatched format {what} \"{text}\"");
                    return Err(PgError::new(SqlState::INVALID_DATETIME_FORMAT, msg));
                }
                cx.s += text.len();
                ni += 1;
                continue;
            }
            Node::Lit {
                kind: LitKind::Space | LitKind::Separator,
                ..
            } => {
                if !cx.fx_mode {
                    cx.extra_skip -= 1;
                    let c = bytes_at(cx.input, cx.s);
                    if c_isspace(c) || is_separator_char(c) {
                        cx.s += 1;
                        cx.extra_skip += 1;
                    }
                } else {
                    cx.s += mblen(cx.input, cx.s);
                }
                ni += 1;
                continue;
            }
            Node::Lit {
                kind: LitKind::Char,
                ..
            } => {
                if !cx.fx_mode {
                    if cx.extra_skip > 0 {
                        cx.extra_skip -= 1;
                    } else {
                        cx.s += mblen(cx.input, cx.s);
                    }
                } else {
                    cx.s += mblen(cx.input, cx.s);
                }
                ni += 1;
                continue;
            }
            Node::Action { key, suffix } => (*key, *suffix),
        };
        let kwd = &DCH_KEYWORDS[ki];
        let slurp = (sfx & S_FM != 0) || is_next_separator(nodes, ni);
        from_char_set_mode(&mut cx.out, kwd.mode)?;
        match kwd.id {
            Dch::FX
            | Dch::A_M
            | Dch::P_M
            | Dch::a_m
            | Dch::p_m
            | Dch::AM
            | Dch::PM
            | Dch::am
            | Dch::pm
            | Dch::HH
            | Dch::HH12
            | Dch::HH24
            | Dch::MI
            | Dch::SS
            | Dch::MS
            | Dch::FF1
            | Dch::FF2
            | Dch::FF3
            | Dch::FF4
            | Dch::FF5
            | Dch::FF6
            | Dch::US
            | Dch::SsssUpper
            | Dch::tz
            | Dch::TZ
            | Dch::OF
            | Dch::TzhUpper
            | Dch::TzmUpper => cx.parse_time_or_tz(kwd, sfx, slurp)?,
            Dch::A_D
            | Dch::B_C
            | Dch::a_d
            | Dch::b_c
            | Dch::AD
            | Dch::BC
            | Dch::ad
            | Dch::bc
            | Dch::MonthUpper
            | Dch::Month
            | Dch::month
            | Dch::MonUpper
            | Dch::Mon
            | Dch::mon
            | Dch::MM
            | Dch::DayUpper
            | Dch::Day
            | Dch::day
            | Dch::DY
            | Dch::Dy
            | Dch::dy
            | Dch::DddUpper
            | Dch::IdddUpper
            | Dch::DD
            | Dch::D
            | Dch::ID
            | Dch::WW
            | Dch::IW
            | Dch::Q
            | Dch::CC
            | Dch::Y_YYY
            | Dch::YyyyUpper
            | Dch::IyyyUpper
            | Dch::YyyUpper
            | Dch::IyyUpper
            | Dch::YY
            | Dch::IY
            | Dch::Y
            | Dch::I
            | Dch::RM
            | Dch::rm
            | Dch::W
            | Dch::J => cx.parse_date(kwd, sfx, slurp)?,
        }
        // Ignore all spaces after fields.
        if !cx.fx_mode {
            cx.extra_skip = 0;
            while bytes_at(cx.input, cx.s) != 0 && c_isspace(cx.input[cx.s]) {
                cx.s += 1;
                cx.extra_skip += 1;
            }
        }
        ni += 1;
    }
    if std {
        let invalid = |msg: &str| PgError::new(SqlState::INVALID_DATETIME_FORMAT, msg);
        if ni < nodes.len() {
            return Err(invalid("input string is too short for datetime format"));
        }
        while c_isspace(bytes_at(cx.input, cx.s)) {
            cx.s += 1;
        }
        if bytes_at(cx.input, cx.s) != 0 {
            return Err(invalid("trailing characters remain in input string after datetime format"));
        }
    }
    Ok(cx.out)
}
