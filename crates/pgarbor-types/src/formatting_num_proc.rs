use super::keywords::{NUM_KEYWORDS, Node, NumId};
use super::num_desc::{NUM_F_BRACKET, NUM_LSIGN_POST, NUM_LSIGN_PRE, NumDesc};
use super::{
    L_CURRENCY_SYMBOL, L_NEGATIVE_SIGN, L_POSITIVE_SIGN, L_THOUSANDS_SEP, get_th, lossy, mblen,
};
use pgarbor_common::{PgError, Result, SqlState};

#[path = "formatting_num_proc_parts.rs"]
mod parts;

/// State of `NUM_processor` (`NUMProc`) for both directions.
struct NumProc<'a> {
    is_to_char: bool,
    num: NumDesc,
    /// `'+'`, `'-'` or 0.
    sign: u8,
    sign_wrote: bool,
    num_count: i32,
    num_in: bool,
    num_curr: i32,
    out_pre_spaces: i32,
    read_dec: bool,
    read_post: i32,
    read_pre: i32,
    number: Vec<u8>,
    number_p: usize,
    inout: &'a [u8],
    inout_p: usize,
    out: Vec<u8>,
    last_relevant: Option<usize>,
}

impl<'a> NumProc<'a> {
    fn nb(&self, i: usize) -> u8 {
        self.number.get(i).copied().unwrap_or(0)
    }
    fn ib(&self, i: usize) -> u8 {
        self.inout.get(i).copied().unwrap_or(0)
    }
    /// `OVERLOAD_TEST`: reached the end of the input.
    fn overload(&self) -> bool {
        self.inout_p >= self.inout.len()
    }
    /// `AMOUNT_TEST(s)`: at least `s` bytes remain.
    fn amount_test(&self, s: usize) -> bool {
        self.inout_p + s <= self.inout.len()
    }
    fn is_predec_space(&self) -> bool {
        !self.num.is_zero() && self.number_p == 0 && self.nb(0) == b'0' && self.num.post != 0
    }
    fn last_relevant_is_dot(&self) -> bool {
        self.last_relevant.is_some_and(|i| self.nb(i) == b'.')
    }
    fn add_symbol(&mut self, s: &str) {
        self.out.extend_from_slice(s.as_bytes());
    }
    fn sign_symbol(&self) -> &'static str {
        if self.sign == b'-' {
            L_NEGATIVE_SIGN
        } else {
            L_POSITIVE_SIGN
        }
    }
    fn set_number(&mut self, c: u8) {
        self.number.truncate(self.number_p);
        self.number.push(c);
        self.number_p += 1;
    }

    /// `last_relevant` for fill mode (`get_last_relevant_decnum`): index of the last relevant digit
    /// after the decimal point, or of the point itself.
    fn get_last_relevant_decnum(&self) -> Option<usize> {
        let p = self.number.iter().position(|c| *c == b'.')?;
        let mut result = p;
        for (i, c) in self.number.iter().enumerate().skip(p + 1) {
            if *c == 0 {
                break;
            }
            if *c != b'0' {
                result = i;
            }
        }
        Some(result)
    }

    /// The main node loop of `NUM_processor`. Returns whether the node list ran to completion.
    fn run(&mut self, nodes: &[Node]) -> Result<()> {
        for n in nodes {
            if !self.is_to_char && self.overload() {
                break;
            }
            match n {
                Node::Action { key, .. } => {
                    let id = NUM_KEYWORDS[*key].id;
                    // `advance` false mirrors a C `continue` (skip the trailing `inout_p++`).
                    let advance: bool = match id {
                        NumId::N9 | NumId::N0 | NumId::Dec | NumId::D => {
                            if self.is_to_char {
                                self.numpart_to_char(id);
                                false
                            } else {
                                self.numpart_from_char(id);
                                true
                            }
                        }
                        NumId::Comma => {
                            if self.is_to_char {
                                if !self.num_in {
                                    if self.num.is_fillmode() {
                                        false
                                    } else {
                                        self.out.push(b' ');
                                        true
                                    }
                                } else {
                                    self.out.push(b',');
                                    true
                                }
                            } else if !self.num_in && self.num.is_fillmode() {
                                false
                            } else {
                                self.ib(self.inout_p) == b','
                            }
                        }
                        NumId::G => {
                            if self.is_to_char {
                                if !self.num_in {
                                    if self.num.is_fillmode() {
                                        false
                                    } else {
                                        for _ in L_THOUSANDS_SEP.chars() {
                                            self.out.push(b' ');
                                        }
                                        true
                                    }
                                } else {
                                    self.add_symbol(L_THOUSANDS_SEP);
                                    true
                                }
                            } else if !self.num_in && self.num.is_fillmode() {
                                false
                            } else if self.amount_test(L_THOUSANDS_SEP.len())
                                && self.inout[self.inout_p..]
                                    .starts_with(L_THOUSANDS_SEP.as_bytes())
                            {
                                self.inout_p += L_THOUSANDS_SEP.len() - 1;
                                true
                            } else {
                                false
                            }
                        }
                        NumId::L => {
                            if self.is_to_char {
                                self.add_symbol(L_CURRENCY_SYMBOL);
                                true
                            } else {
                                self.eat_non_data_chars(L_CURRENCY_SYMBOL.chars().count());
                                false
                            }
                        }
                        NumId::RN | NumId::rn => {
                            if self.is_to_char {
                                let rest: Vec<u8> =
                                    self.number.get(self.number_p..).unwrap_or(&[]).to_vec();
                                let mut text = lossy(&rest);
                                if id == NumId::rn {
                                    text = text.to_ascii_lowercase();
                                }
                                if self.num.is_fillmode() {
                                    self.out.extend_from_slice(text.as_bytes());
                                } else {
                                    self.out.extend_from_slice(format!("{text:>15}").as_bytes());
                                }
                                true
                            } else {
                                let roman = self.roman_to_int();
                                if roman < 0 {
                                    return Err(PgError::new(
                                        SqlState::INVALID_TEXT_REPRESENTATION,
                                        "invalid Roman numeral",
                                    ));
                                }
                                let s = roman.to_string();
                                for c in s.bytes() {
                                    self.set_number(c);
                                }
                                self.num.pre = s.len() as i32;
                                self.num.post = 0;
                                false
                            }
                        }
                        NumId::th | NumId::TH => {
                            if self.num.is_roman()
                                || self.nb(0) == b'#'
                                || self.sign == b'-'
                                || self.num.is_decimal()
                            {
                                false
                            } else if self.is_to_char {
                                let text = lossy(&self.number);
                                let t = get_th(&text, id == NumId::TH)?;
                                self.add_symbol(t);
                                true
                            } else {
                                // All variants of 'th' occupy 2 characters.
                                self.eat_non_data_chars(2);
                                false
                            }
                        }
                        NumId::MI => {
                            if self.is_to_char {
                                if self.sign == b'-' {
                                    self.out.push(b'-');
                                    true
                                } else if self.num.is_fillmode() {
                                    false
                                } else {
                                    self.out.push(b' ');
                                    true
                                }
                            } else if self.ib(self.inout_p) == b'-' {
                                self.number[0] = b'-';
                                true
                            } else {
                                self.eat_non_data_chars(1);
                                false
                            }
                        }
                        NumId::PL => {
                            if self.is_to_char {
                                if self.sign == b'+' {
                                    self.out.push(b'+');
                                    true
                                } else if self.num.is_fillmode() {
                                    false
                                } else {
                                    self.out.push(b' ');
                                    true
                                }
                            } else if self.ib(self.inout_p) == b'+' {
                                self.number[0] = b'+';
                                true
                            } else {
                                self.eat_non_data_chars(1);
                                false
                            }
                        }
                        NumId::SG => {
                            if self.is_to_char {
                                self.out.push(self.sign);
                                true
                            } else {
                                let c = self.ib(self.inout_p);
                                if c == b'-' {
                                    self.number[0] = b'-';
                                    true
                                } else if c == b'+' {
                                    self.number[0] = b'+';
                                    true
                                } else {
                                    self.eat_non_data_chars(1);
                                    false
                                }
                            }
                        }
                        NumId::B
                        | NumId::C
                        | NumId::E
                        | NumId::FM
                        | NumId::PR
                        | NumId::S
                        | NumId::SP
                        | NumId::V => false,
                    };
                    if !advance {
                        continue;
                    }
                }
                Node::Lit { text, .. } => {
                    // to_char copies the literal; to_number skips one input character per literal.
                    if self.is_to_char {
                        self.out.extend_from_slice(text.as_bytes());
                    } else {
                        self.inout_p += mblen(self.inout, self.inout_p).max(1);
                    }
                    continue;
                }
            }
            if !self.is_to_char {
                self.inout_p += 1;
            }
        }
        Ok(())
    }
}

/// `NUM_processor` for to_char. `number` is the digit string (without sign) or roman numeral.
pub(super) fn num_processor_to_char(
    nodes: &[Node],
    num: &mut NumDesc,
    number: &str,
    out_pre_spaces: i32,
    sign: u8,
) -> Result<String> {
    if num.zero_start != 0 {
        num.zero_start -= 1;
    }
    if num.is_eeee() {
        return Ok(number.to_string());
    }
    let mut np = NumProc {
        is_to_char: true,
        num: *num,
        sign,
        sign_wrote: false,
        num_count: 0,
        num_in: false,
        num_curr: 0,
        out_pre_spaces,
        read_dec: false,
        read_post: 0,
        read_pre: 0,
        number: number.as_bytes().to_vec(),
        number_p: 0,
        inout: &[],
        inout_p: 0,
        out: Vec::new(),
        last_relevant: None,
    };

    // Sign handling.
    if np.num.is_plus() || np.num.is_minus() {
        np.sign_wrote = !(np.num.is_plus() && !np.num.is_minus());
    } else {
        if np.sign != b'-' && np.num.is_fillmode() {
            np.num.flag &= !NUM_F_BRACKET;
        }
        // A '+' in fill mode without a locale sign needs no sign.
        np.sign_wrote = np.sign == b'+' && np.num.is_fillmode() && !np.num.is_lsign();
        if np.num.lsign == NUM_LSIGN_PRE && np.num.pre == np.num.pre_lsign_num {
            np.num.lsign = NUM_LSIGN_POST;
        }
    }

    np.num_count = np.num.post + np.num.pre - 1;

    if np.num.is_fillmode() && np.num.is_decimal() {
        np.last_relevant = np.get_last_relevant_decnum();
        // If any '0' specifiers are present, make sure we don't strip those digits.
        if np.last_relevant.is_some() && np.num.zero_end > np.out_pre_spaces {
            let len = np.number.len() as i32;
            let last_zero_pos = (len - 1).min(np.num.zero_end - np.out_pre_spaces);
            let last_zero = last_zero_pos.max(0) as usize;
            if np.last_relevant.is_some_and(|lr| lr < last_zero) {
                np.last_relevant = Some(last_zero);
            }
        }
    }
    if !np.sign_wrote && np.out_pre_spaces == 0 {
        np.num_count += 1;
    }

    np.run(nodes)?;
    *num = np.num;
    // The C buffer is a NUL-terminated string: cut at the first NUL.
    if let Some(p) = np.out.iter().position(|c| *c == 0) {
        np.out.truncate(p);
    }
    Ok(lossy(&np.out))
}

/// `NUM_processor` for to_number: returns the extracted number string (sign slot first).
pub(super) fn num_processor_from_char(nodes: &[Node], num: &mut NumDesc, input: &[u8]) -> Result<String> {
    if num.zero_start != 0 {
        num.zero_start -= 1;
    }
    if num.is_eeee() {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            "\"EEEE\" not supported for input",
        ));
    }
    let mut np = NumProc {
        is_to_char: false,
        num: *num,
        sign: 0,
        sign_wrote: false,
        num_count: 0,
        num_in: false,
        num_curr: 0,
        out_pre_spaces: 0,
        read_dec: false,
        read_post: 0,
        read_pre: 0,
        number: vec![b' '],
        number_p: 1,
        inout: input,
        inout_p: 0,
        out: Vec::new(),
        last_relevant: None,
    };
    np.num_count = np.num.post + np.num.pre - 1;
    np.run(nodes)?;
    // Terminate the number string.
    let end = if np.number_p >= 1 && np.nb(np.number_p - 1) == b'.' {
        np.number_p - 1
    } else {
        np.number_p
    };
    np.number.truncate(end);
    np.num.post = np.read_post;
    *num = np.num;
    Ok(lossy(&np.number))
}
