//! What-to-do-next facts for branch-name errors (contract: `contracts/amendments/pgarbor-cli-branch-errors.md`).
//!
//! The engine's messages stay unchanged (they are the PostgreSQL-shaped facts). The CLI adds a `hint`
//! to two of them, so the human output and `--json` carry the same text:
//! * 42704 `branch "x" does not exist`: `did you mean "y"?` for the live branch name closest to `x`
//!   (edit distance at most `max(2, len/3)`, ties broken by name), else `see the branches with: pgarbor branch list`.
//! * 42710 `branch "x" already exists`: `choose another name, or see the branches with: pgarbor branch list`.
//!
//! Exit codes are not changed here (`Exit::NOT_FOUND` / `Exit::EXISTS` come from the SQLSTATE).
use pgarbor::Database;

use crate::ctx::CliError;

/// Add a hint to a branch-name error when it has none. Errors that are not branch-name errors, or that
/// already carry a hint, pass through unchanged. Reading the branch list can fail; then the error is
/// returned without the closest-name hint rather than masking the original error.
pub fn explain_branch_error(err: CliError, db: &Database) -> CliError {
    if err.hint.is_some() {
        return err;
    }
    match (err.sqlstate.as_deref(), branch_name_in(&err.message)) {
        (Some("42704"), Some(name)) => {
            let hint = match db.list_branches(false) {
                Ok(branches) => {
                    let names: Vec<String> = branches.into_iter().map(|b| b.name).collect();
                    match closest(&name, &names) {
                        Some(near) => format!("did you mean \"{near}\"?"),
                        None => "see the branches with: pgarbor branch list".to_string(),
                    }
                }
                Err(_) => "see the branches with: pgarbor branch list".to_string(),
            };
            err.with_hint(hint)
        }
        (Some("42710"), Some(_)) => err.with_hint("choose another name, or see the branches with: pgarbor branch list"),
        _ => err,
    }
}

/// The quoted name in `branch "<name>" does not exist` or `branch "<name>" already exists`.
fn branch_name_in(message: &str) -> Option<String> {
    let rest = message.strip_prefix("branch \"")?;
    let end = rest.rfind('"')?;
    let tail = &rest[end + 1..];
    if tail == " does not exist" || tail == " already exists" {
        Some(rest[..end].to_string())
    } else {
        None
    }
}

/// The candidate closest to `name` within `max(2, len/3)` edits; exact matches are not suggestions.
fn closest(name: &str, candidates: &[String]) -> Option<String> {
    let limit = std::cmp::max(2, name.chars().count() / 3);
    candidates
        .iter()
        .filter(|c| c.as_str() != name)
        .map(|c| (distance(name, c), c))
        .filter(|(d, _)| *d <= limit)
        .min_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)))
        .map(|(_, c)| c.clone())
}

/// Levenshtein distance over characters with unit costs.
fn distance(a: &str, b: &str) -> usize {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_branch_names_from_engine_messages() {
        assert_eq!(branch_name_in("branch \"mian\" does not exist").as_deref(), Some("mian"));
        assert_eq!(branch_name_in("branch \"a\"b\" already exists").as_deref(), Some("a\"b"));
        assert_eq!(branch_name_in("snapshot \"s\" of branch \"main\" does not exist"), None);
    }

    #[test]
    fn suggests_the_closest_live_name() {
        let names = vec!["main".to_string(), "feature/auth".to_string()];
        assert_eq!(closest("mian", &names).as_deref(), Some("main"));
        assert_eq!(closest("feature/aut", &names).as_deref(), Some("feature/auth"));
        assert_eq!(closest("zzzzzzzz", &names), None);
        assert_eq!(closest("main", &names), None);
    }
}
