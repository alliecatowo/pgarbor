//! Structure check of ICU collation tailoring rules (`CREATE COLLATION ... (rules = '...')`), following the
//! syntax of the Unicode LDML collation rules: chains `& position relation string ...`, `#` comments and `[...]`
//! settings. It finds the rules that ICU refuses with `U_INVALID_FORMAT_ERROR`. PGArbor cannot sort by custom
//! rules, so nothing is built from the well-formed ones.

/// What the rules amount to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleCheck {
    /// Only white space and comments: the locale's own order.
    NoTailoring,
    /// ICU cannot parse them.
    Malformed,
    /// Rules that change the order, or a construct this check does not decide.
    Tailoring,
}

/// Marks a syntax error.
struct Malformed;

type Parsed<T> = Result<T, Malformed>;

/// Relation strengths, strongest first.
pub(super) const PRIMARY: u8 = 0;
pub(super) const SECONDARY: u8 = 1;
pub(super) const TERTIARY: u8 = 2;
const QUATERNARY: u8 = 3;
pub(super) const IDENTICAL: u8 = 4;

const SPECIAL_POSITIONS: &[&str] = &[
    "first tertiary ignorable",
    "last tertiary ignorable",
    "first secondary ignorable",
    "last secondary ignorable",
    "first primary ignorable",
    "last primary ignorable",
    "first variable",
    "last variable",
    "first regular",
    "last regular",
    "first implicit",
    "last implicit",
    "first trailing",
    "last trailing",
    "top",
    "variable top",
];

/// `& anchor` and the strings after it, each with its strength.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Chain {
    pub anchor: String,
    pub relations: Vec<(u8, String)>,
}

/// Characters one range of a starred relation may stand for.
const MAX_RANGE: u32 = 5000;

struct Rules {
    text: Vec<char>,
    pos: usize,
    chains: Vec<Chain>,
    /// A construct that [`Chain`] does not describe.
    beyond: Option<&'static str>,
}

/// Check `rules`. `standalone` says that the locale has no rules of its own. ICU reads the rules as a continuation
/// of the locale's, so only then is a relation at the very beginning certainly an error.
pub fn check(rules: &str, standalone: bool) -> RuleCheck {
    let mut p = Rules { text: rules.chars().collect(), pos: 0, chains: Vec::new(), beyond: None };
    p.check(standalone)
}

/// The rules as chains, or the construct that is in the way.
pub(super) fn chains(rules: &str) -> Result<Vec<Chain>, &'static str> {
    let mut p = Rules { text: rules.chars().collect(), pos: 0, chains: Vec::new(), beyond: None };
    let verdict = p.check(true);
    match p.beyond {
        _ if verdict == RuleCheck::Malformed => Err("a relation before the first position"),
        Some(what) => Err(what),
        None => Ok(p.chains),
    }
}

/// `Pattern_White_Space`.
fn is_space(c: char) -> bool {
    matches!(c, '\t'..='\r' | ' ' | '\u{85}' | '\u{200E}' | '\u{200F}' | '\u{2028}' | '\u{2029}')
}

impl Rules {
    fn check(&mut self, standalone: bool) -> RuleCheck {
        let mut result = RuleCheck::NoTailoring;
        loop {
            self.skip_space();
            match self.peek() {
                None => return result,
                Some('#') => self.skip_comment(),
                Some('!') => self.pos += 1,
                Some('&') => {
                    if self.chain().is_err() {
                        return RuleCheck::Malformed;
                    }
                    result = RuleCheck::Tailoring;
                }
                Some('[' | '@') => {
                    self.beyond = Some("settings");
                    return RuleCheck::Tailoring;
                }
                Some(_) if standalone || result == RuleCheck::Tailoring => return RuleCheck::Malformed,
                Some(_) => return RuleCheck::Tailoring,
            }
        }
    }

    fn peek(&self) -> Option<char> {
        self.text.get(self.pos).copied()
    }

    /// Consume `c` if it is next.
    fn eat(&mut self, c: char) -> bool {
        let found = self.peek() == Some(c);
        self.pos += usize::from(found);
        found
    }

    fn skip_space(&mut self) {
        while self.peek().is_some_and(is_space) {
            self.pos += 1;
        }
    }

    fn skip_comment(&mut self) {
        while let Some(c) = self.peek() {
            self.pos += 1;
            if matches!(c, '\n' | '\u{0C}' | '\r' | '\u{85}' | '\u{2028}' | '\u{2029}') {
                return;
            }
        }
    }

    /// `& position` and the relations that follow it.
    fn chain(&mut self) -> Parsed<()> {
        self.pos += 1;
        self.skip_space();
        let before = self.before_strength();
        if before.is_some() {
            self.beyond = Some("[before n]");
        }
        let anchor = if self.peek() == Some('[') {
            self.special_position()?;
            self.beyond = Some("a special position");
            String::new()
        } else {
            self.required_string()?
        };
        self.chains.push(Chain { anchor, relations: Vec::new() });
        let mut first = true;
        loop {
            self.skip_space();
            if self.peek() == Some('#') {
                self.skip_comment();
                continue;
            }
            let Some((strength, starred)) = self.relation() else {
                return if first { Err(Malformed) } else { Ok(()) };
            };
            // `[before n]` needs a first relation of just that strength and no stronger one after it.
            if before.is_some_and(|b| if first { strength != b } else { strength < b }) {
                return Err(Malformed);
            }
            let strings = if starred { self.starred_strings()? } else { vec![self.relation_string()?] };
            if let Some(chain) = self.chains.last_mut() {
                chain.relations.extend(strings.into_iter().map(|s| (strength, s)));
            }
            first = false;
        }
    }

    /// `[before 1]`, `[before 2]` or `[before 3]`.
    fn before_strength(&mut self) -> Option<u8> {
        let start = self.pos;
        let strength = self.words().and_then(|w| match w.as_str() {
            "before 1" => Some(PRIMARY),
            "before 2" => Some(SECONDARY),
            "before 3" => Some(TERTIARY),
            _ => None,
        });
        if strength.is_none() {
            self.pos = start;
        }
        self.skip_space();
        strength
    }

    fn special_position(&mut self) -> Parsed<()> {
        let words = self.words().ok_or(Malformed)?;
        if !SPECIAL_POSITIONS.contains(&words.as_str()) {
            return Err(Malformed);
        }
        self.skip_space();
        Ok(())
    }

    /// The words of `[word word ...]`, separated by single spaces.
    fn words(&mut self) -> Option<String> {
        if !self.eat('[') {
            return None;
        }
        let start = self.pos;
        while self.peek().is_some_and(|c| c != ']') {
            self.pos += 1;
        }
        let inner: String = self.text.get(start..self.pos)?.iter().collect();
        self.eat(']').then(|| inner.split(is_space).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" "))
    }

    /// A relation operator: its strength and whether it is the starred form.
    fn relation(&mut self) -> Option<(u8, bool)> {
        if self.eat(';') {
            return Some((SECONDARY, false));
        }
        if self.eat(',') {
            return Some((TERTIARY, false));
        }
        if self.eat('=') {
            return Some((IDENTICAL, self.eat('*')));
        }
        if !self.eat('<') {
            return None;
        }
        let mut strength = PRIMARY;
        while strength < QUATERNARY && self.eat('<') {
            strength += 1;
        }
        Some((strength, self.eat('*')))
    }

    /// `string`, `prefix | string`, each optionally followed by `/ extension`.
    fn relation_string(&mut self) -> Parsed<String> {
        let string = self.required_string()?;
        if self.eat('|') {
            self.required_string()?;
            self.beyond = Some("a prefix");
        }
        if self.eat('/') {
            self.required_string()?;
            self.beyond = Some("an expansion");
        }
        Ok(string)
    }

    /// The characters and `a-z` ranges after a starred operator.
    fn starred_strings(&mut self) -> Parsed<Vec<String>> {
        self.skip_space();
        let mut out = self.string()?;
        let mut range_start = Some(*out.last().ok_or(Malformed)?);
        while self.eat('-') {
            let start = range_start.ok_or(Malformed)?;
            let next = self.string()?;
            let end = *next.first().ok_or(Malformed)?;
            if end < start {
                return Err(Malformed);
            }
            if u32::from(end) - u32::from(start) > MAX_RANGE {
                self.beyond = Some("a long range");
            } else {
                out.extend((start..=end).skip(1));
            }
            out.extend(next.iter().skip(1));
            // The end of a range does not start another one.
            range_start = if next.len() > 1 { next.last().copied() } else { None };
        }
        self.skip_space();
        Ok(out.into_iter().map(String::from).collect())
    }

    fn required_string(&mut self) -> Parsed<String> {
        self.skip_space();
        let string: String = self.string()?.into_iter().collect();
        if string.is_empty() {
            return Err(Malformed);
        }
        self.skip_space();
        Ok(string)
    }

    /// Literal text up to white space or an unquoted ASCII symbol. `'...'` quotes text, `''` is an apostrophe and
    /// a backslash quotes one character.
    fn string(&mut self) -> Parsed<Vec<char>> {
        let mut out = Vec::new();
        while let Some(c) = self.peek() {
            if c == '\\' {
                self.pos += 1;
                out.push(self.peek().ok_or(Malformed)?);
            } else if c == '\'' {
                self.pos += 1;
                if self.peek() != Some('\'') {
                    self.quoted(&mut out)?;
                    continue;
                }
                out.push('\'');
            } else if c.is_ascii_punctuation() || is_space(c) {
                break;
            } else {
                out.push(c);
            }
            self.pos += 1;
        }
        if out.iter().any(|c| matches!(c, '\u{FFFD}'..='\u{FFFF}')) {
            return Err(Malformed);
        }
        Ok(out)
    }

    /// The rest of a quoted text, through its closing apostrophe.
    fn quoted(&mut self, out: &mut Vec<char>) -> Parsed<()> {
        loop {
            let c = self.peek().ok_or(Malformed)?;
            self.pos += 1;
            if c == '\'' && !self.eat('\'') {
                return Ok(());
            }
            out.push(c);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each verdict is what PostgreSQL 18.6 does with the rules and locale `und`.
    #[test]
    fn malformed_rules_are_found() {
        for rules in [
            "&V << ", "&V", "<< w", "&a < 'b", "&a <* b-", "&a <* d-b", "&[before 1] a << b", "&[nope] < b", "&a < b\\",
            "& < b", "&a < b / ", "&a < b c", "&a <* b-d-f",
        ] {
            assert_eq!(check(rules, true), RuleCheck::Malformed, "{rules}");
        }
        for rules in ["&V << w <<< W", "&a < b # note", "&[top] < b = c , d ; e <<<< f @ !", "&[before 2]a << 'b c' <<< ''"] {
            assert_eq!(check(rules, true), RuleCheck::Tailoring, "{rules}");
        }
        for rules in ["", "  # nothing\n ! "] {
            assert_eq!(check(rules, true), RuleCheck::NoTailoring, "{rules}");
        }
    }

    #[test]
    fn a_leading_relation_can_continue_the_rules_of_the_locale() {
        assert_eq!(check("<< w", false), RuleCheck::Tailoring);
        assert_eq!(check("&V <<", false), RuleCheck::Malformed);
    }
}
