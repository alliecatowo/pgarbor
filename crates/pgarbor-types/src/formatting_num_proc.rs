use super::keywords::{NUM_KEYWORDS, Node, NumId};
use super::num_desc::{
    NUM_F_BRACKET, NUM_LSIGN_POST, NUM_LSIGN_PRE, NumDesc, is_valid_sub_comb, roman_val,
};
use super::{
    L_CURRENCY_SYMBOL, L_DECIMAL, L_NEGATIVE_SIGN, L_POSITIVE_SIGN, L_THOUSANDS_SEP,
    MAX_ROMAN_LEN, c_isspace, get_th, lossy, mblen,
};
use pgarbor_common::{PgError, Result, SqlState};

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

    /// `NUM_numpart_to_char`.
    fn numpart_to_char(&mut self, id: NumId) {
        if self.num.is_roman() {
            return;
        }
        self.num_in = false;

        // Write the sign if a real number will be written to the output.
        if !self.sign_wrote
            && (self.num_curr >= self.out_pre_spaces
                || (self.num.is_zero() && self.num.zero_start == self.num_curr))
            && (!self.is_predec_space() || self.last_relevant_is_dot())
        {
            if self.num.is_lsign() {
                if self.num.lsign == NUM_LSIGN_PRE {
                    let sym = self.sign_symbol();
                    self.add_symbol(sym);
                    self.sign_wrote = true;
                }
            } else if self.num.is_bracket() {
                self.out.push(if self.sign == b'+' { b' ' } else { b'<' });
                self.sign_wrote = true;
            } else if self.sign == b'+' {
                if !self.num.is_fillmode() {
                    self.out.push(b' ');
                }
                self.sign_wrote = true;
            } else if self.sign == b'-' {
                self.out.push(b'-');
                self.sign_wrote = true;
            }
        }

        // Digits / FM / zero / decimal point.
        if matches!(id, NumId::N9 | NumId::N0 | NumId::D | NumId::Dec) {
            if self.num_curr < self.out_pre_spaces
                && (self.num.zero_start > self.num_curr || !self.num.is_zero())
            {
                // Write blank space.
                if !self.num.is_fillmode() {
                    self.out.push(b' ');
                }
            } else if self.num.is_zero()
                && self.num_curr < self.out_pre_spaces
                && self.num.zero_start <= self.num_curr
            {
                // Write zero.
                self.out.push(b'0');
                self.num_in = true;
            } else {
                if self.nb(self.number_p) == b'.' {
                    // Write the decimal point.
                    if self.last_relevant.is_none() || !self.last_relevant_is_dot() {
                        self.add_symbol(L_DECIMAL);
                    } else if self.num.is_fillmode() && self.last_relevant_is_dot() {
                        // Oracle 'n' -- FM9.9 --> 'n.'
                        self.add_symbol(L_DECIMAL);
                    }
                } else if self.last_relevant.is_some_and(|lr| self.number_p > lr) && id != NumId::N0
                {
                    // Beyond the last relevant digit: write nothing.
                } else if self.is_predec_space() {
                    // '0.1' -- 9.9 --> '  .1'
                    if !self.num.is_fillmode() {
                        self.out.push(b' ');
                    } else if self.last_relevant_is_dot() {
                        // '0' -- FM9.9 --> '0.'
                        self.out.push(b'0');
                    }
                } else {
                    // Write digit.
                    let c = self.nb(self.number_p);
                    self.out.push(c);
                    self.num_in = true;
                }
                // Do not exceed the string length.
                if self.nb(self.number_p) != 0 {
                    self.number_p += 1;
                }
            }

            let mut end = self.num_count
                + i32::from(self.out_pre_spaces != 0)
                + i32::from(self.num.is_decimal());
            if self.last_relevant.is_some_and(|lr| lr == self.number_p) {
                end = self.num_curr;
            }
            if self.num_curr + 1 == end {
                if self.sign_wrote && self.num.is_bracket() {
                    self.out.push(if self.sign == b'+' { b' ' } else { b'>' });
                } else if self.num.is_lsign() && self.num.lsign == NUM_LSIGN_POST {
                    let sym = self.sign_symbol();
                    self.add_symbol(sym);
                }
            }
        }
        self.num_curr += 1;
    }

    /// `NUM_eat_non_data_chars`.
    fn eat_non_data_chars(&mut self, n: usize) {
        for _ in 0..n {
            if self.overload() {
                break;
            }
            let c = self.ib(self.inout_p);
            if b"0123456789.,+-".contains(&c) {
                break;
            }
            self.inout_p += mblen(self.inout, self.inout_p).max(1);
        }
    }

    /// `NUM_numpart_from_char`.
    fn numpart_from_char(&mut self, id: NumId) {
        let mut isread = false;
        if self.overload() {
            return;
        }
        if self.ib(self.inout_p) == b' ' {
            self.inout_p += 1;
        }
        if self.overload() {
            return;
        }

        // Read the sign before the number.
        if self.nb(0) == b' '
            && matches!(id, NumId::N0 | NumId::N9)
            && self.read_pre + self.read_post == 0
        {
            if self.num.is_lsign() && self.num.lsign == NUM_LSIGN_PRE {
                if self.amount_test(L_NEGATIVE_SIGN.len())
                    && self.inout[self.inout_p..].starts_with(L_NEGATIVE_SIGN.as_bytes())
                {
                    self.inout_p += L_NEGATIVE_SIGN.len();
                    self.number[0] = b'-';
                } else if self.amount_test(L_POSITIVE_SIGN.len())
                    && self.inout[self.inout_p..].starts_with(L_POSITIVE_SIGN.as_bytes())
                {
                    self.inout_p += L_POSITIVE_SIGN.len();
                    self.number[0] = b'+';
                }
            } else {
                let c = self.ib(self.inout_p);
                if c == b'-' || (self.num.is_bracket() && c == b'<') {
                    self.number[0] = b'-';
                    self.inout_p += 1;
                } else if c == b'+' {
                    self.number[0] = b'+';
                    self.inout_p += 1;
                }
            }
        }
        if self.overload() {
            return;
        }

        // Read digit or decimal point.
        if self.ib(self.inout_p).is_ascii_digit() {
            if self.read_dec && self.read_post == self.num.post {
                return;
            }
            let c = self.ib(self.inout_p);
            self.set_number(c);
            if self.read_dec {
                self.read_post += 1;
            } else {
                self.read_pre += 1;
            }
            isread = true;
        } else if self.num.is_decimal() && !self.read_dec {
            let x = L_DECIMAL.len();
            if self.amount_test(x) && self.inout[self.inout_p..].starts_with(L_DECIMAL.as_bytes()) {
                self.inout_p += x - 1;
                self.set_number(b'.');
                self.read_dec = true;
                isread = true;
            }
        }
        if self.overload() {
            return;
        }

        // Read the sign behind the "last" number.
        if self.nb(0) == b' ' && self.read_pre + self.read_post > 0 {
            if self.num.is_lsign()
                && isread
                && self.inout_p + 1 < self.inout.len()
                && !self.ib(self.inout_p + 1).is_ascii_digit()
            {
                let tmp = self.inout_p;
                self.inout_p += 1;
                if self.amount_test(L_NEGATIVE_SIGN.len())
                    && self.inout[self.inout_p..].starts_with(L_NEGATIVE_SIGN.as_bytes())
                {
                    self.inout_p += L_NEGATIVE_SIGN.len() - 1;
                    self.number[0] = b'-';
                } else if self.amount_test(L_POSITIVE_SIGN.len())
                    && self.inout[self.inout_p..].starts_with(L_POSITIVE_SIGN.as_bytes())
                {
                    self.inout_p += L_POSITIVE_SIGN.len() - 1;
                    self.number[0] = b'+';
                }
                if self.nb(0) == b' ' {
                    // No sign read.
                    self.inout_p = tmp;
                }
            } else if !isread && !self.num.is_lsign() && (self.num.is_plus() || self.num.is_minus())
            {
                let c = self.ib(self.inout_p);
                if c == b'-' || c == b'+' {
                    self.number[0] = c;
                }
            }
        }
    }

    /// `roman_to_int`; -1 for an invalid numeral. Advances `inout_p` past the characters consumed.
    fn roman_to_int(&mut self) -> i32 {
        let mut result = 0i32;
        let mut repeat_count = 1;
        let (mut v_count, mut l_count, mut d_count) = (0, 0, 0);
        let mut subtraction_encountered = false;
        let mut last_subtracted_value = 0;

        while !self.overload() && c_isspace(self.ib(self.inout_p)) {
            self.inout_p += 1;
        }
        let mut chars = [0u8; MAX_ROMAN_LEN];
        let mut values = [0i32; MAX_ROMAN_LEN];
        let mut len = 0usize;
        while len < MAX_ROMAN_LEN && !self.overload() {
            let c = self.ib(self.inout_p).to_ascii_uppercase();
            let v = roman_val(c);
            if v == 0 {
                break;
            }
            chars[len] = c;
            values[len] = v;
            self.inout_p += 1;
            len += 1;
        }
        if len == 0 {
            return -1;
        }

        let mut i = 0usize;
        while i < len {
            let curr_char = chars[i];
            let curr_value = values[i];
            if subtraction_encountered && curr_value >= last_subtracted_value {
                return -1;
            }
            if (v_count > 0 && curr_value >= roman_val(b'V'))
                || (l_count > 0 && curr_value >= roman_val(b'L'))
                || (d_count > 0 && curr_value >= roman_val(b'D'))
            {
                return -1;
            }
            match curr_char {
                b'V' => v_count += 1,
                b'L' => l_count += 1,
                b'D' => d_count += 1,
                _ => {}
            }
            if i < len - 1 {
                let next_char = chars[i + 1];
                let next_value = values[i + 1];
                if curr_value < next_value {
                    if !is_valid_sub_comb(curr_char, next_char) {
                        return -1;
                    }
                    if repeat_count > 1 {
                        return -1;
                    }
                    if (v_count > 0 && next_value >= roman_val(b'V'))
                        || (l_count > 0 && next_value >= roman_val(b'L'))
                        || (d_count > 0 && next_value >= roman_val(b'D'))
                    {
                        return -1;
                    }
                    match next_char {
                        b'V' => v_count += 1,
                        b'L' => l_count += 1,
                        b'D' => d_count += 1,
                        _ => {}
                    }
                    i += 1;
                    repeat_count = 1;
                    subtraction_encountered = true;
                    last_subtracted_value = curr_value;
                    result += next_value - curr_value;
                } else {
                    if curr_char == next_char {
                        repeat_count += 1;
                        if repeat_count > 3 {
                            return -1;
                        }
                    } else {
                        repeat_count = 1;
                    }
                    result += curr_value;
                }
            } else {
                result += curr_value;
            }
            i += 1;
        }
        result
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
