//! Number-part and Roman-numeral helpers on [`NumProc`], split from [`super`].
use super::super::keywords::NumId;
use super::super::num_desc::{
    NUM_LSIGN_POST, NUM_LSIGN_PRE, is_valid_sub_comb, roman_val,
};
use super::super::{L_DECIMAL, L_NEGATIVE_SIGN, L_POSITIVE_SIGN, MAX_ROMAN_LEN, c_isspace, mblen};
use super::NumProc;

impl<'a> NumProc<'a> {
    /// `NUM_numpart_to_char`.
    pub(super) fn numpart_to_char(&mut self, id: NumId) {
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
    pub(super) fn eat_non_data_chars(&mut self, n: usize) {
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
    pub(super) fn numpart_from_char(&mut self, id: NumId) {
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
    pub(super) fn roman_to_int(&mut self) -> i32 {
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
}
