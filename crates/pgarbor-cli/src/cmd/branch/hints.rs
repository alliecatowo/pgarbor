//! What-to-do-next facts for branch-name errors (contract: `contracts/amendments/pgarbor-cli-branch-errors.md`).
//!
//! The engine's messages stay unchanged (they are the PostgreSQL-shaped facts). The CLI adds a `hint`,
//! so the human output and `--json` carry the same text:
//! * unknown branch: the closest live name (`restore`: the closest deleted name), the way to restore a
//!   deleted branch of exactly that name, or else `see the branches with: pgarbor branch list`;
//! * unknown snapshot: the closest label of that branch, or how to list them;
//! * taken names, deleted or not-deleted branches, and branches other sessions use: the next command.
//!
//! Edit distance is at most `max(2, len/3)`, ties broken by name. Exit codes are not changed here
//! (`Exit::NOT_FOUND` / `Exit::EXISTS` / `Exit::LOCKED` come from the SQLSTATE).
use pgarbor::{BranchInfo, Database, PgError};

use crate::ctx::CliError;

const SEE_BRANCHES: &str = "see the branches with: pgarbor branch list";

/// A branch-name problem read back from an engine message.
#[derive(Debug, PartialEq)]
enum Problem<'a> {
    UnknownBranch(&'a str),
    TakenBranch(&'a str),
    DeletedBranch(&'a str),
    NotDeleted(&'a str),
    BusyBranch,
    UnknownSnapshot { branch: &'a str, label: &'a str },
    TakenSnapshot { branch: &'a str, label: &'a str },
}

fn parse(message: &str) -> Option<Problem<'_>> {
    if let Some(rest) = message.strip_prefix("snapshot \"") {
        if let Some(rest) = rest.strip_suffix("\" does not exist") {
            let (label, branch) = rest.split_once("\" of branch \"")?;
            return Some(Problem::UnknownSnapshot { branch, label });
        }
        let (label, branch) = rest.strip_suffix('"')?.split_once("\" already exists on branch \"")?;
        return Some(Problem::TakenSnapshot { branch, label });
    }
    let rest = message.strip_prefix("branch \"")?;
    let end = rest.rfind('"')?;
    let name = &rest[..end];
    match &rest[end + 1..] {
        " does not exist" => Some(Problem::UnknownBranch(name)),
        " already exists" => Some(Problem::TakenBranch(name)),
        " has been deleted" => Some(Problem::DeletedBranch(name)),
        " is not deleted" => Some(Problem::NotDeleted(name)),
        " is being accessed by other sessions" => Some(Problem::BusyBranch),
        _ => None,
    }
}

/// The next step for `problem`, given every branch including deleted ones (`None`: unreadable).
fn next_step(problem: &Problem<'_>, branches: Option<&[BranchInfo]>, restoring: bool) -> String {
    let all = branches.unwrap_or_default();
    match *problem {
        Problem::UnknownBranch(name) => {
            if !restoring && all.iter().any(|b| b.deleted && b.name == name) {
                return format!("it was deleted; restore it with: pgarbor branch restore {name}");
            }
            let names: Vec<String> = all.iter().filter(|b| b.deleted == restoring).map(|b| b.name.clone()).collect();
            match closest(name, &names) {
                Some(near) => format!("did you mean \"{near}\"?"),
                None if restoring => "see the deleted branches with: pgarbor branch list --all".to_string(),
                None => SEE_BRANCHES.to_string(),
            }
        }
        Problem::TakenBranch(_) => format!("choose another name, or {SEE_BRANCHES}"),
        Problem::DeletedBranch(name) => format!("restore it with: pgarbor branch restore {name}"),
        Problem::NotDeleted(_) => "see the deleted branches with: pgarbor branch list --all".to_string(),
        Problem::BusyBranch => "close those sessions and run the command again".to_string(),
        Problem::UnknownSnapshot { branch, label } => {
            let labels = all.iter().find(|b| !b.deleted && b.name == branch).map(|b| b.snapshots.as_slice());
            match closest(label, labels.unwrap_or_default()) {
                Some(near) => format!("did you mean \"{near}\"?"),
                None => format!("see the snapshots with: pgarbor branch snapshot list {branch}"),
            }
        }
        Problem::TakenSnapshot { branch, label } => {
            format!("choose another name, or drop it first with: pgarbor branch snapshot drop {branch} {label}")
        }
    }
}

/// Add a hint to a branch-name error when it has none. Other errors, and errors that already carry a
/// hint, pass through unchanged. `restoring` makes suggestions come from deleted branches. Reading the
/// branch list can fail; then the hint names no branch rather than masking the original error.
pub fn explain_branch_error(mut err: CliError, db: &Database, restoring: bool) -> CliError {
    if err.hint.is_some() {
        return err;
    }
    let hint = parse(&err.message).map(|problem| next_step(&problem, db.list_branches(true).ok().as_deref(), restoring));
    err.hint = hint;
    err
}

/// `map_err` adapter for commands that open the database themselves.
pub fn explain(db: &Database) -> impl Fn(PgError) -> CliError + '_ {
    move |error| explain_branch_error(CliError::from(error), db, false)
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
    fn parses_branch_and_snapshot_problems() {
        assert_eq!(parse("branch \"mian\" does not exist"), Some(Problem::UnknownBranch("mian")));
        assert_eq!(parse("branch \"a\"b\" already exists"), Some(Problem::TakenBranch("a\"b")));
        assert_eq!(
            parse("snapshot \"s\" of branch \"main\" does not exist"),
            Some(Problem::UnknownSnapshot { branch: "main", label: "s" })
        );
        assert_eq!(
            parse("snapshot \"s\" already exists on branch \"main\""),
            Some(Problem::TakenSnapshot { branch: "main", label: "s" })
        );
        assert_eq!(parse("relation \"t\" does not exist"), None);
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
