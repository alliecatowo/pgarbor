//! The text every match of an anchored regular expression starts with (PG `regprefix`).

/// The fixed prefix of `pattern`, and whether the pattern matches that string only. `None` without
/// one. It may be shorter than the longest there is, never longer.
pub(crate) fn regex_prefix(pattern: &str) -> Option<(String, bool)> {
    let chars: Vec<char> = pattern.strip_prefix('^')?.chars().collect();
    if branches(&chars) {
        return None;
    }
    let mut prefix = String::new();
    let exact = sequence(&chars, &mut prefix);
    (exact || !prefix.is_empty()).then_some((prefix, exact))
}

/// Past the bracket expression that starts at `at`.
fn bracket_end(chars: &[char], at: usize) -> usize {
    let mut i = at + 1;
    if chars.get(i) == Some(&'^') {
        i += 1;
    }
    // A `]` in first place is a member.
    if chars.get(i) == Some(&']') {
        i += 1;
    }
    while chars.get(i).is_some_and(|c| *c != ']') {
        // `[:alpha:]` and the like hold a `]` of their own.
        if chars[i] == '[' && matches!(chars.get(i + 1), Some(':' | '.' | '=')) {
            let mark = chars[i + 1];
            i += 2;
            while i < chars.len() && !(chars[i] == mark && chars.get(i + 1) == Some(&']')) {
                i += 1;
            }
            i += 1;
        } else if chars[i] == '\\' {
            i += 1;
        }
        i += 1;
    }
    i + 1
}

/// Where the character at depth 0 that satisfies `wanted` is.
fn outside(chars: &[char], wanted: impl Fn(char, usize) -> bool) -> Option<usize> {
    let (mut i, mut depth) = (0, 0usize);
    while i < chars.len() {
        let c = chars[i];
        if c == ')' {
            depth = depth.saturating_sub(1);
        }
        if wanted(c, depth) {
            return Some(i);
        }
        match c {
            '\\' => i += 2,
            '[' => i = bracket_end(chars, i),
            _ => {
                depth += usize::from(c == '(');
                i += 1;
            }
        }
    }
    None
}

/// Whether there is a choice between branches outside all parentheses.
fn branches(chars: &[char]) -> bool {
    outside(chars, |c, depth| c == '|' && depth == 0).is_some()
}

/// Appends what a match of `chars` starts with. Whether that is all of it up to a final `$`.
fn sequence(chars: &[char], prefix: &mut String) -> bool {
    let mut i = 0;
    while let Some(&c) = chars.get(i) {
        let optional = |at: usize| matches!(chars.get(at), Some('*' | '?' | '{'));
        match c {
            '$' => return i + 1 == chars.len(),
            '(' => {
                let rest = &chars[i..];
                let Some(close) = outside(rest, |c, depth| c == ')' && depth == 0) else { return false };
                let mut inner = &rest[1..close];
                if inner.first() == Some(&'?') {
                    if inner.get(1) != Some(&':') {
                        return false;
                    }
                    inner = &inner[2..];
                }
                let after = i + close + 1;
                if optional(after) || branches(inner) || pgarbor_common::stack::check().is_err() {
                    return false;
                }
                // A `$` inside ends nothing that is known here.
                if outside(inner, |c, _| c == '$').is_some() || !sequence_to_end(inner, prefix) || chars.get(after) == Some(&'+') {
                    return false;
                }
                i = after;
            }
            '\\' => match chars.get(i + 1) {
                Some(&e) if !e.is_alphanumeric() && !optional(i + 2) => {
                    prefix.push(e);
                    if chars.get(i + 2) == Some(&'+') {
                        return false;
                    }
                    i += 2;
                }
                _ => return false,
            },
            '.' | '+' | '*' | '?' | '{' | ')' | '[' | ']' | '^' | '|' => return false,
            _ if optional(i + 1) => return false,
            _ => {
                prefix.push(c);
                if chars.get(i + 1) == Some(&'+') {
                    return false;
                }
                i += 1;
            }
        }
    }
    false
}

/// Whether all of `chars`, which hold no `$`, is fixed text.
fn sequence_to_end(chars: &[char], prefix: &mut String) -> bool {
    let mut closed: Vec<char> = chars.to_vec();
    closed.push('$');
    sequence(&closed, prefix)
}

#[cfg(test)]
mod tests {
    use super::regex_prefix;

    #[test]
    fn prefixes_of_anchored_patterns() {
        let of = |p: &str| regex_prefix(p).map(|(prefix, exact)| (prefix, exact));
        let some = |p: &str, exact| Some((p.to_string(), exact));
        assert_eq!(of("^abc"), some("abc", false));
        assert_eq!(of("^abc$"), some("abc", true));
        assert_eq!(of("^abcd*e"), some("abc", false));
        assert_eq!(of("^abc+d"), some("abc", false));
        assert_eq!(of("^(abc)(def)"), some("abcdef", false));
        assert_eq!(of("^(abc)$"), some("abc", true));
        assert_eq!(of("^(abc)?d"), None);
        assert_eq!(of("^abcd(x|(?=\\w\\w)q)"), some("abcd", false));
        assert_eq!(of("^abc|def"), None);
        assert_eq!(of("abc"), None);
    }
}
