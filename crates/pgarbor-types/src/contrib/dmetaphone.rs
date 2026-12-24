//! Double Metaphone (`dmetaphone.c`, after Lawrence Philips' algorithm). The rules look at bytes, as
//! the original does, and its structure is kept.

struct Word {
    /// The upper case input and five blanks.
    bytes: Vec<u8>,
    primary: String,
    secondary: String,
}

impl Word {
    fn get(&self, at: isize) -> u8 {
        usize::try_from(at).ok().and_then(|i| self.bytes.get(i)).copied().unwrap_or(0)
    }

    fn vowel(&self, at: isize) -> bool {
        matches!(self.get(at), b'A' | b'E' | b'I' | b'O' | b'U' | b'Y')
    }

    /// `StringAt`: whether one of `tests` is at `start`, comparing `length` bytes.
    fn any(&self, start: isize, length: usize, tests: &[&str]) -> bool {
        if start < 0 || start as usize >= self.bytes.len() {
            return false;
        }
        tests.iter().any(|test| {
            (0..length).all(|i| {
                let wanted = test.as_bytes().get(i).copied().unwrap_or(0);
                if self.get(start + i as isize) != wanted {
                    return false;
                }
                true
            })
        })
    }

    fn add(&mut self, primary: &str, secondary: &str) {
        self.primary.push_str(primary);
        self.secondary.push_str(secondary);
    }

    fn both(&mut self, sound: &str) {
        self.add(sound, sound);
    }
}

/// The primary and the alternate code, four characters at most.
pub(super) fn codes(input: &str) -> (String, String) {
    let mut bytes = input.as_bytes().to_ascii_uppercase();
    let length = bytes.len() as isize;
    let last = length - 1;
    bytes.extend_from_slice(b"     ");
    let slavo_germanic = bytes.windows(1).any(|w| w == b"W" || w == b"K") || bytes.windows(2).any(|w| w == b"CZ");
    let mut w = Word { bytes, primary: String::new(), secondary: String::new() };
    let mut at: isize = 0;
    if w.any(0, 2, &["GN", "KN", "PN", "WR", "PS"]) {
        at += 1;
    }
    if w.get(0) == b'X' {
        w.both("S");
        at += 1;
    }
    while (w.primary.len() < 4 || w.secondary.len() < 4) && at < length {
        at += w.sound(at, last, slavo_germanic);
    }
    w.primary.truncate(4);
    w.secondary.truncate(4);
    (w.primary, w.secondary)
}

impl Word {
    /// Codes the sound at `c` and returns how many bytes it took.
    fn sound(&mut self, c: isize, last: isize, slavo_germanic: bool) -> isize {
        let next = self.get(c + 1);
        let doubled = |letter: u8| if next == letter { 2 } else { 1 };
        let germanic = self.any(0, 4, &["VAN ", "VON "]) || self.any(0, 3, &["SCH"]);
        match self.get(c) {
            b'A' | b'E' | b'I' | b'O' | b'U' | b'Y' => {
                if c == 0 {
                    self.both("A");
                }
                1
            }
            b'B' => {
                self.both("P");
                doubled(b'B')
            }
            0xc7 => {
                self.both("S");
                1
            }
            b'C' => self.sound_c(c, germanic),
            b'D' => {
                if self.any(c, 2, &["DG"]) {
                    if self.any(c + 2, 1, &["I", "E", "Y"]) {
                        self.both("J");
                        3
                    } else {
                        self.both("TK");
                        2
                    }
                } else {
                    self.both("T");
                    if self.any(c, 2, &["DT", "DD"]) {
                        2
                    } else {
                        1
                    }
                }
            }
            b'F' => {
                self.both("F");
                doubled(b'F')
            }
            b'G' => self.sound_g(c, germanic, slavo_germanic),
            b'H' => {
                if (c == 0 || self.vowel(c - 1)) && self.vowel(c + 1) {
                    self.both("H");
                    2
                } else {
                    1
                }
            }
            b'J' => {
                if self.any(c, 4, &["JOSE"]) || self.any(0, 4, &["SAN "]) {
                    if (c == 0 && self.get(c + 4) == b' ') || self.any(0, 4, &["SAN "]) {
                        self.both("H");
                    } else {
                        self.add("J", "H");
                    }
                    return 1;
                }
                if c == 0 {
                    self.add("J", "A");
                } else if self.vowel(c - 1) && !slavo_germanic && matches!(next, b'A' | b'O') {
                    self.add("J", "H");
                } else if c == last {
                    self.add("J", "");
                } else if !self.any(c + 1, 1, &["L", "T", "K", "S", "N", "M", "B", "Z"])
                    && !self.any(c - 1, 1, &["S", "K", "L"])
                {
                    self.both("J");
                }
                doubled(b'J')
            }
            b'K' => {
                self.both("K");
                doubled(b'K')
            }
            b'L' => {
                if next == b'L' {
                    let length = last + 1;
                    if (c == length - 3 && self.any(c - 1, 4, &["ILLO", "ILLA", "ALLE"]))
                        || ((self.any(last - 1, 2, &["AS", "OS"]) || self.any(last, 1, &["A", "O"]))
                            && self.any(c - 1, 4, &["ALLE"]))
                    {
                        self.add("L", "");
                        return 2;
                    }
                }
                self.both("L");
                doubled(b'L')
            }
            b'M' => {
                let taken = if (self.any(c - 1, 3, &["UMB"]) && (c + 1 == last || self.any(c + 2, 2, &["ER"])))
                    || next == b'M'
                {
                    2
                } else {
                    1
                };
                self.both("M");
                taken
            }
            b'N' => {
                self.both("N");
                doubled(b'N')
            }
            0xd1 => {
                self.both("N");
                1
            }
            b'P' => {
                if next == b'H' {
                    self.both("F");
                    return 2;
                }
                let taken = if self.any(c + 1, 1, &["P", "B"]) { 2 } else { 1 };
                self.both("P");
                taken
            }
            b'Q' => {
                self.both("K");
                doubled(b'Q')
            }
            b'R' => {
                if c == last && !slavo_germanic && self.any(c - 2, 2, &["IE"]) && !self.any(c - 4, 2, &["ME", "MA"]) {
                    self.add("", "R");
                } else {
                    self.both("R");
                }
                doubled(b'R')
            }
            b'S' => self.sound_s(c, last, slavo_germanic),
            b'T' => {
                if self.any(c, 4, &["TION"]) || self.any(c, 3, &["TIA", "TCH"]) {
                    self.both("X");
                    3
                } else if self.any(c, 2, &["TH"]) || self.any(c, 3, &["TTH"]) {
                    if self.any(c + 2, 2, &["OM", "AM"]) || germanic {
                        self.both("T");
                    } else {
                        self.add("0", "T");
                    }
                    2
                } else {
                    let taken = if self.any(c + 1, 1, &["T", "D"]) { 2 } else { 1 };
                    self.both("T");
                    taken
                }
            }
            b'V' => {
                self.both("F");
                doubled(b'V')
            }
            b'W' => {
                if self.any(c, 2, &["WR"]) {
                    self.both("R");
                    return 2;
                }
                if c == 0 && (self.vowel(c + 1) || self.any(c, 2, &["WH"])) {
                    if self.vowel(c + 1) {
                        self.add("A", "F");
                    } else {
                        self.both("A");
                    }
                }
                if (c == last && self.vowel(c - 1))
                    || self.any(c - 1, 5, &["EWSKI", "EWSKY", "OWSKI", "OWSKY"])
                    || self.any(0, 3, &["SCH"])
                {
                    self.add("", "F");
                    1
                } else if self.any(c, 4, &["WICZ", "WITZ"]) {
                    self.add("TS", "FX");
                    4
                } else {
                    1
                }
            }
            b'X' => {
                if !(c == last && (self.any(c - 3, 3, &["IAU", "EAU"]) || self.any(c - 2, 2, &["AU", "OU"]))) {
                    self.both("KS");
                }
                if self.any(c + 1, 1, &["C", "X"]) {
                    2
                } else {
                    1
                }
            }
            b'Z' => {
                if next == b'H' {
                    self.both("J");
                    return 2;
                }
                if self.any(c + 1, 2, &["ZO", "ZI", "ZA"]) || (slavo_germanic && c > 0 && self.get(c - 1) != b'T') {
                    self.add("S", "TS");
                } else {
                    self.both("S");
                }
                doubled(b'Z')
            }
            _ => 1,
        }
    }

    fn sound_c(&mut self, c: isize, germanic: bool) -> isize {
        if c > 1
            && !self.vowel(c - 2)
            && self.any(c - 1, 3, &["ACH"])
            && self.get(c + 2) != b'I'
            && (self.get(c + 2) != b'E' || self.any(c - 2, 6, &["BACHER", "MACHER"]))
        {
            self.both("K");
            return 2;
        }
        if c == 0 && self.any(c, 6, &["CAESAR"]) {
            self.both("S");
            return 2;
        }
        if self.any(c, 4, &["CHIA"]) {
            self.both("K");
            return 2;
        }
        if self.any(c, 2, &["CH"]) {
            if c > 0 && self.any(c, 4, &["CHAE"]) {
                self.add("K", "X");
                return 2;
            }
            if c == 0
                && (self.any(c + 1, 5, &["HARAC", "HARIS"]) || self.any(c + 1, 3, &["HOR", "HYM", "HIA", "HEM"]))
                && !self.any(0, 5, &["CHORE"])
            {
                self.both("K");
                return 2;
            }
            if germanic
                || self.any(c - 2, 6, &["ORCHES", "ARCHIT", "ORCHID"])
                || self.any(c + 2, 1, &["T", "S"])
                || ((self.any(c - 1, 1, &["A", "O", "U", "E"]) || c == 0)
                    && self.any(c + 2, 1, &["L", "R", "N", "M", "B", "H", "F", "V", "W", " "]))
            {
                self.both("K");
            } else if c == 0 {
                self.both("X");
            } else if self.any(0, 2, &["MC"]) {
                self.both("K");
            } else {
                self.add("X", "K");
            }
            return 2;
        }
        if self.any(c, 2, &["CZ"]) && !self.any(c - 2, 4, &["WICZ"]) {
            self.add("S", "X");
            return 2;
        }
        if self.any(c + 1, 3, &["CIA"]) {
            self.both("X");
            return 3;
        }
        if self.any(c, 2, &["CC"]) && !(c == 1 && self.get(0) == b'M') {
            if self.any(c + 2, 1, &["I", "E", "H"]) && !self.any(c + 2, 2, &["HU"]) {
                if (c == 1 && self.get(c - 1) == b'A') || self.any(c - 1, 5, &["UCCEE", "UCCES"]) {
                    self.both("KS");
                } else {
                    self.both("X");
                }
                return 3;
            }
            self.both("K");
            return 2;
        }
        if self.any(c, 2, &["CK", "CG", "CQ"]) {
            self.both("K");
            return 2;
        }
        if self.any(c, 2, &["CI", "CE", "CY"]) {
            if self.any(c, 3, &["CIO", "CIE", "CIA"]) {
                self.add("S", "X");
            } else {
                self.both("S");
            }
            return 2;
        }
        self.both("K");
        if self.any(c + 1, 2, &[" C", " Q", " G"]) {
            3
        } else if self.any(c + 1, 1, &["C", "K", "Q"]) && !self.any(c + 1, 2, &["CE", "CI"]) {
            2
        } else {
            1
        }
    }

    fn sound_g(&mut self, c: isize, germanic: bool, slavo_germanic: bool) -> isize {
        let next = self.get(c + 1);
        if next == b'H' {
            if c > 0 && !self.vowel(c - 1) {
                self.both("K");
                return 2;
            }
            if c == 0 {
                if self.get(c + 2) == b'I' {
                    self.both("J");
                } else {
                    self.both("K");
                }
                return 2;
            }
            // Parker's rule: the GH of "hugh", "bough", "broughton" is silent.
            let silent = (c > 1 && self.any(c - 2, 1, &["B", "H", "D"]))
                || (c > 2 && self.any(c - 3, 1, &["B", "H", "D"]))
                || (c > 3 && self.any(c - 4, 1, &["B", "H"]));
            if !silent {
                if c > 2 && self.get(c - 1) == b'U' && self.any(c - 3, 1, &["C", "G", "L", "R", "T"]) {
                    self.both("F");
                } else if c > 0 && self.get(c - 1) != b'I' {
                    self.both("K");
                }
            }
            return 2;
        }
        if next == b'N' {
            if c == 1 && self.vowel(0) && !slavo_germanic {
                self.add("KN", "N");
            } else if !self.any(c + 2, 2, &["EY"]) && self.get(c + 1) != b'Y' && !slavo_germanic {
                self.add("N", "KN");
            } else {
                self.both("KN");
            }
            return 2;
        }
        if self.any(c + 1, 2, &["LI"]) && !slavo_germanic {
            self.add("KL", "L");
            return 2;
        }
        if c == 0
            && (next == b'Y'
                || self.any(c + 1, 2, &["ES", "EP", "EB", "EL", "EY", "IB", "IL", "IN", "IE", "EI", "ER"]))
        {
            self.add("K", "J");
            return 2;
        }
        if (self.any(c + 1, 2, &["ER"]) || next == b'Y')
            && !self.any(0, 6, &["DANGER", "RANGER", "MANGER"])
            && !self.any(c - 1, 1, &["E", "I"])
            && !self.any(c - 1, 3, &["RGY", "OGY"])
        {
            self.add("K", "J");
            return 2;
        }
        if self.any(c + 1, 1, &["E", "I", "Y"]) || self.any(c - 1, 4, &["AGGI", "OGGI"]) {
            if germanic || self.any(c + 1, 2, &["ET"]) {
                self.both("K");
            } else if self.any(c + 1, 4, &["IER "]) {
                self.both("J");
            } else {
                self.add("J", "K");
            }
            return 2;
        }
        let taken = if next == b'G' { 2 } else { 1 };
        self.both("K");
        taken
    }

    fn sound_s(&mut self, c: isize, last: isize, slavo_germanic: bool) -> isize {
        if self.any(c - 1, 3, &["ISL", "YSL"]) {
            return 1;
        }
        if c == 0 && self.any(c, 5, &["SUGAR"]) {
            self.add("X", "S");
            return 1;
        }
        if self.any(c, 2, &["SH"]) {
            if self.any(c + 1, 4, &["HEIM", "HOEK", "HOLM", "HOLZ"]) {
                self.both("S");
            } else {
                self.both("X");
            }
            return 2;
        }
        if self.any(c, 3, &["SIO", "SIA"]) || self.any(c, 4, &["SIAN"]) {
            if !slavo_germanic {
                self.add("S", "X");
            } else {
                self.both("S");
            }
            return 3;
        }
        if (c == 0 && self.any(c + 1, 1, &["M", "N", "L", "W"])) || self.any(c + 1, 1, &["Z"]) {
            self.add("S", "X");
            return if self.any(c + 1, 1, &["Z"]) { 2 } else { 1 };
        }
        if self.any(c, 2, &["SC"]) {
            if self.get(c + 2) == b'H' {
                if self.any(c + 3, 2, &["OO", "ER", "EN", "UY", "ED", "EM"]) {
                    if self.any(c + 3, 2, &["ER", "EN"]) {
                        self.add("X", "SK");
                    } else {
                        self.both("SK");
                    }
                } else if c == 0 && !self.vowel(3) && self.get(3) != b'W' {
                    self.add("X", "S");
                } else {
                    self.both("X");
                }
                return 3;
            }
            if self.any(c + 2, 1, &["I", "E", "Y"]) {
                self.both("S");
                return 3;
            }
            self.both("SK");
            return 3;
        }
        if c == last && self.any(c - 2, 2, &["AI", "OI"]) {
            self.add("", "S");
        } else {
            self.both("S");
        }
        if self.any(c + 1, 1, &["S", "Z"]) {
            2
        } else {
            1
        }
    }
}
