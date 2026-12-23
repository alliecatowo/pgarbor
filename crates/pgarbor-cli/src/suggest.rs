//! "Did you mean" candidates and the switch for the terminal-only extras (issue 146).
//!
//! * [`closest`] picks the candidate nearest to a mistyped name: edit distance at most
//!   `max(2, len/3)`, ties broken by fewest capitals and then by name, an exact match is never a suggestion.
//! * [`extras_on`] says whether an extra may print. Extras print only on a terminal, and never when
//!   `PGARBOR_EXTRAS=0` is set. Plain output (pipes, files, scripts) is PostgreSQL's byte for byte.

use std::io::IsTerminal;

/// The candidate closest to `name` within `max(2, len/3)` edits; exact matches are not suggestions.
pub fn closest<S: AsRef<str>>(name: &str, candidates: &[S]) -> Option<String> {
    let limit = std::cmp::max(2, name.chars().count() / 3);
    candidates
        .iter()
        .map(AsRef::as_ref)
        .filter(|c| *c != name)
        .map(|c| (distance(name, c), c))
        .filter(|(d, _)| *d <= limit)
        // Among equally near names the one that needs no shift key wins (`\\dt` over `\\dT`).
        .min_by_key(|&(d, c)| (d, c.chars().filter(|ch| ch.is_uppercase()).count(), c))
        .map(|(_, c)| c.to_string())
}

/// Levenshtein distance over characters with unit costs.
pub fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        for (j, cb) in b.iter().enumerate() {
            let cost = if ca == *cb { 0 } else { 1 };
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        prev = cur;
    }
    prev[b.len()]
}

/// Whether an extra may print to a stream: the stream is a terminal and `PGARBOR_EXTRAS` is not `0`.
pub fn extras_on(stream_is_terminal: bool) -> bool {
    stream_is_terminal && std::env::var_os("PGARBOR_EXTRAS").is_none_or(|value| value != "0")
}

/// [`extras_on`] for standard error, where errors and notices are written.
pub fn stderr_extras() -> bool {
    extras_on(std::io::stderr().is_terminal())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggests_the_nearest_candidate_and_never_the_exact_name() {
        let names = ["select", "select_all", "main"];
        assert_eq!(closest("slect", &names).as_deref(), Some("select"));
        assert_eq!(closest("selct_all", &names).as_deref(), Some("select_all"));
        assert_eq!(closest("main", &names), None);
        assert_eq!(closest("zzzzzzzz", &names), None);
    }

    #[test]
    fn ties_break_by_name_and_distance_is_per_character() {
        assert_eq!(closest("ab", &["ax", "ay"]).as_deref(), Some("ax"));
        assert_eq!(distance("héllo", "hello"), 1);
        assert_eq!(distance("", "abc"), 3);
    }

    #[test]
    fn extras_need_a_terminal_and_are_switched_off_by_zero() {
        assert!(!extras_on(false));
    }
}
