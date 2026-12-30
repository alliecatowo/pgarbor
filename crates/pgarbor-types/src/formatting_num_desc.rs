use super::keywords::{NUM_KEYWORDS, Node, NumId, parse_format};
use super::{MAX_ROMAN_LEN, RM1, RM10, RM100, syntax_err};
use pgarbor_common::Result;

// ---------------------------------------------------------------------------------------------
// Number formatting (`NUMDesc`, `NUM_processor`)
// ---------------------------------------------------------------------------------------------

pub(super) const NUM_F_DECIMAL: u32 = 1 << 1;
const NUM_F_LDECIMAL: u32 = 1 << 2;
const NUM_F_ZERO: u32 = 1 << 3;
const NUM_F_BLANK: u32 = 1 << 4;
const NUM_F_FILLMODE: u32 = 1 << 5;
const NUM_F_LSIGN: u32 = 1 << 6;
pub(super) const NUM_F_BRACKET: u32 = 1 << 7;
const NUM_F_MINUS: u32 = 1 << 8;
const NUM_F_PLUS: u32 = 1 << 9;
const NUM_F_ROMAN: u32 = 1 << 10;
const NUM_F_MULTI: u32 = 1 << 11;
const NUM_F_PLUS_POST: u32 = 1 << 12;
const NUM_F_MINUS_POST: u32 = 1 << 13;
const NUM_F_EEEE: u32 = 1 << 14;

pub(super) const NUM_LSIGN_PRE: i32 = -1;
pub(super) const NUM_LSIGN_POST: i32 = 1;
const NUM_LSIGN_NONE: i32 = 0;

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct NumDesc {
    pub(super) pre: i32,
    pub(super) post: i32,
    pub(super) lsign: i32,
    pub(super) flag: u32,
    pub(super) pre_lsign_num: i32,
    pub(super) multi: i32,
    pub(super) zero_start: i32,
    pub(super) zero_end: i32,
}

impl NumDesc {
    fn has(&self, f: u32) -> bool {
        self.flag & f != 0
    }
    pub(super) fn is_decimal(&self) -> bool {
        self.has(NUM_F_DECIMAL)
    }
    pub(super) fn is_zero(&self) -> bool {
        self.has(NUM_F_ZERO)
    }
    pub(super) fn is_fillmode(&self) -> bool {
        self.has(NUM_F_FILLMODE)
    }
    pub(super) fn is_bracket(&self) -> bool {
        self.has(NUM_F_BRACKET)
    }
    pub(super) fn is_lsign(&self) -> bool {
        self.has(NUM_F_LSIGN)
    }
    pub(super) fn is_plus(&self) -> bool {
        self.has(NUM_F_PLUS)
    }
    pub(super) fn is_minus(&self) -> bool {
        self.has(NUM_F_MINUS)
    }
    pub(super) fn is_roman(&self) -> bool {
        self.has(NUM_F_ROMAN)
    }
    pub(super) fn is_multi(&self) -> bool {
        self.has(NUM_F_MULTI)
    }
    pub(super) fn is_eeee(&self) -> bool {
        self.has(NUM_F_EEEE)
    }
}

/// `NUMDesc_prepare`: account for one keyword of a number picture.
fn numdesc_prepare(num: &mut NumDesc, id: NumId) -> Result<()> {
    if num.is_eeee() && id != NumId::E {
        return Err(syntax_err("\"EEEE\" must be the last pattern used"));
    }
    match id {
        NumId::N9 => {
            if num.is_bracket() {
                return Err(syntax_err("\"9\" must be ahead of \"PR\""));
            }
            if num.is_multi() {
                num.multi += 1;
            } else if num.is_decimal() {
                num.post += 1;
            } else {
                num.pre += 1;
            }
        }
        NumId::N0 => {
            if num.is_bracket() {
                return Err(syntax_err("\"0\" must be ahead of \"PR\""));
            }
            if !num.is_zero() && !num.is_decimal() {
                num.flag |= NUM_F_ZERO;
                num.zero_start = num.pre + 1;
            }
            if !num.is_decimal() {
                num.pre += 1;
            } else {
                num.post += 1;
            }
            num.zero_end = num.pre + num.post;
        }
        NumId::B => {
            if num.pre == 0 && num.post == 0 && !num.is_zero() {
                num.flag |= NUM_F_BLANK;
            }
        }
        NumId::D | NumId::Dec => {
            if id == NumId::D {
                num.flag |= NUM_F_LDECIMAL;
            }
            if num.is_decimal() {
                return Err(syntax_err("multiple decimal points"));
            }
            if num.is_multi() {
                return Err(syntax_err("cannot use \"V\" and decimal point together"));
            }
            num.flag |= NUM_F_DECIMAL;
        }
        NumId::FM => num.flag |= NUM_F_FILLMODE,
        NumId::S => {
            if num.is_lsign() {
                return Err(syntax_err("cannot use \"S\" twice"));
            }
            if num.is_plus() || num.is_minus() || num.is_bracket() {
                return Err(syntax_err(
                    "cannot use \"S\" and \"PL\"/\"MI\"/\"SG\"/\"PR\" together",
                ));
            }
            if !num.is_decimal() {
                num.lsign = NUM_LSIGN_PRE;
                num.pre_lsign_num = num.pre;
                num.flag |= NUM_F_LSIGN;
            } else if num.lsign == NUM_LSIGN_NONE {
                num.lsign = NUM_LSIGN_POST;
                num.flag |= NUM_F_LSIGN;
            }
        }
        NumId::MI => {
            if num.is_lsign() {
                return Err(syntax_err("cannot use \"S\" and \"MI\" together"));
            }
            num.flag |= NUM_F_MINUS;
            if num.is_decimal() {
                num.flag |= NUM_F_MINUS_POST;
            }
        }
        NumId::PL => {
            if num.is_lsign() {
                return Err(syntax_err("cannot use \"S\" and \"PL\" together"));
            }
            num.flag |= NUM_F_PLUS;
            if num.is_decimal() {
                num.flag |= NUM_F_PLUS_POST;
            }
        }
        NumId::SG => {
            if num.is_lsign() {
                return Err(syntax_err("cannot use \"S\" and \"SG\" together"));
            }
            num.flag |= NUM_F_MINUS;
            num.flag |= NUM_F_PLUS;
        }
        NumId::PR => {
            if num.is_lsign() || num.is_plus() || num.is_minus() {
                return Err(syntax_err(
                    "cannot use \"PR\" and \"S\"/\"PL\"/\"MI\"/\"SG\" together",
                ));
            }
            num.flag |= NUM_F_BRACKET;
        }
        NumId::rn | NumId::RN => {
            if num.is_roman() {
                return Err(syntax_err("cannot use \"RN\" twice"));
            }
            num.flag |= NUM_F_ROMAN;
        }
        NumId::L | NumId::G => {}
        NumId::V => {
            if num.is_decimal() {
                return Err(syntax_err("cannot use \"V\" and decimal point together"));
            }
            num.flag |= NUM_F_MULTI;
        }
        NumId::E => {
            if num.is_eeee() {
                return Err(syntax_err("cannot use \"EEEE\" twice"));
            }
            if num.has(NUM_F_BLANK)
                || num.is_fillmode()
                || num.is_lsign()
                || num.is_bracket()
                || num.is_minus()
                || num.is_plus()
                || num.is_roman()
                || num.is_multi()
            {
                return Err(
                    syntax_err("\"EEEE\" is incompatible with other formats").with_detail(
                        "\"EEEE\" may only be used together with digit and decimal point patterns.",
                    ),
                );
            }
            num.flag |= NUM_F_EEEE;
        }
        NumId::Comma | NumId::C | NumId::SP | NumId::TH | NumId::th => {}
    }
    if num.is_roman() && (num.flag & !(NUM_F_ROMAN | NUM_F_FILLMODE)) != 0 {
        return Err(syntax_err("\"RN\" is incompatible with other formats")
            .with_detail("\"RN\" may only be used together with \"FM\"."));
    }
    Ok(())
}

pub(super) fn parse_num_format(fmt: &str) -> Result<(Vec<Node>, NumDesc)> {
    let mut num = NumDesc::default();
    let nodes = parse_format(fmt, false, false, &mut |k| {
        numdesc_prepare(&mut num, NUM_KEYWORDS[k].id)
    })?;
    Ok((nodes, num))
}

/// `int_to_roman`: upper-case, not blank-padded; out-of-range gives fifteen `#`.
pub(super) fn int_to_roman(number: i32) -> String {
    if !(1..=3999).contains(&number) {
        return "#".repeat(MAX_ROMAN_LEN);
    }
    let digits = number.to_string();
    let mut len = digits.len();
    let mut result = String::new();
    for ch in digits.bytes() {
        let d = i32::from(ch) - i32::from(b'0' + 1);
        if d >= 0 {
            let d = d as usize;
            match len {
                4 => {
                    for _ in 0..=d {
                        result.push('M');
                    }
                }
                3 => result.push_str(RM100[d]),
                2 => result.push_str(RM10[d]),
                1 => result.push_str(RM1[d]),
                _ => {}
            }
        }
        len -= 1;
    }
    result
}

pub(super) fn roman_val(c: u8) -> i32 {
    match c {
        b'I' => 1,
        b'V' => 5,
        b'X' => 10,
        b'L' => 50,
        b'C' => 100,
        b'D' => 500,
        b'M' => 1000,
        _ => 0,
    }
}

pub(super) fn is_valid_sub_comb(curr: u8, next: u8) -> bool {
    (curr == b'I' && (next == b'V' || next == b'X'))
        || (curr == b'X' && (next == b'L' || next == b'C'))
        || (curr == b'C' && (next == b'D' || next == b'M'))
}
