//! `pgarbor complete-values <branches|files>`: a hidden helper that the completion scripts call for
//! values a static script cannot know (branch names of a database, `.pga` files in a folder).
//!
//! It prints one candidate per line and never fails: a missing or unreadable database prints
//! nothing and exits 0, so the shell keeps working and shows no candidates instead of an error.
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::cli::{CompleteArgs, CompleteKind};
use crate::ctx::{CliResult, Ctx};
use crate::exit::Exit;
use crate::{open, paths};

/// Most candidates one call prints. A folder with more files than this still completes by prefix.
const MAX_CANDIDATES: usize = 1000;

pub fn run(ctx: &mut Ctx, args: &CompleteArgs) -> CliResult<Exit> {
    let candidates = match args.kind {
        CompleteKind::Branches => branch_names(args.db.as_deref()),
        CompleteKind::Files => file_candidates(&args.prefix, &list_folder(&args.prefix)),
    };
    for candidate in candidates {
        // A closed pipe (the shell stopped reading) is not an error for a completion helper.
        if writeln!(ctx.out, "{candidate}").is_err() {
            break;
        }
    }
    Ok(Exit::OK)
}

/// Branch names of the database at `db`, or of the one found from the current folder.
fn branch_names(db: Option<&Path>) -> Vec<String> {
    let Ok(target) = paths::resolve_target(db, &Default::default()) else { return Vec::new() };
    let Ok(database) = open::open_database(&target.db_path, &open::OpenSpec::read_only()) else { return Vec::new() };
    let names = match database.list_branches(false) {
        Ok(branches) => {
            let mut names: Vec<String> = branches.into_iter().map(|b| b.name).collect();
            names.sort();
            names.truncate(MAX_CANDIDATES);
            names
        }
        Err(_) => Vec::new(),
    };
    let _ = database.close();
    names
}

/// The entries of the folder that `prefix` points into, as `(name, is_folder)`. Unreadable
/// folders have no entries.
fn list_folder(prefix: &str) -> Vec<(String, bool)> {
    let (folder, _) = split_prefix(prefix);
    let dir: PathBuf = if folder.is_empty() { PathBuf::from(".") } else { PathBuf::from(folder) };
    let Ok(read) = std::fs::read_dir(dir) else { return Vec::new() };
    read.filter_map(|entry| {
        let entry = entry.ok()?;
        let name = entry.file_name().into_string().ok()?;
        let is_folder = entry.file_type().ok()?.is_dir();
        Some((name, is_folder))
    }).collect()
}

/// Split a typed path at its last separator: `("sub/dir/", "fi")` for `sub/dir/fi`.
fn split_prefix(prefix: &str) -> (&str, &str) {
    match prefix.rfind(['/', '\\']) {
        Some(at) => prefix.split_at(at + 1),
        None => ("", prefix),
    }
}

/// The candidates for a typed path: folders (with a trailing `/`) and `.pga` files whose names
/// start with what was typed after the last separator. Hidden names need a leading dot typed.
/// Pure: the folder listing is passed in.
pub fn file_candidates(prefix: &str, entries: &[(String, bool)]) -> Vec<String> {
    let (folder, base) = split_prefix(prefix);
    let mut out: Vec<String> = entries
        .iter()
        .filter(|(name, _)| name.starts_with(base))
        .filter(|(name, _)| !name.starts_with('.') || base.starts_with('.'))
        .filter_map(|(name, is_folder)| {
            if *is_folder {
                Some(format!("{folder}{name}/"))
            } else if std::path::Path::new(name).extension().is_some_and(|e| e == "pga") {
                Some(format!("{folder}{name}"))
            } else {
                None
            }
        })
        .collect();
    out.sort();
    out.truncate(MAX_CANDIDATES);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries() -> Vec<(String, bool)> {
        vec![
            ("alpha.pga".to_string(), false),
            ("notes.txt".to_string(), false),
            ("archive".to_string(), true),
            (".hidden.pga".to_string(), false),
            ("beta.pga".to_string(), false),
        ]
    }

    #[test]
    fn offers_pga_files_and_folders_only() {
        assert_eq!(file_candidates("", &entries()), ["alpha.pga", "archive/", "beta.pga"]);
    }

    #[test]
    fn filters_by_the_typed_name_and_keeps_the_typed_folder() {
        assert_eq!(file_candidates("data/b", &entries()), ["data/beta.pga"]);
        assert_eq!(file_candidates("data/", &entries()), ["data/alpha.pga", "data/archive/", "data/beta.pga"]);
    }

    #[test]
    fn hidden_names_need_a_leading_dot() {
        assert_eq!(file_candidates(".", &entries()), [".hidden.pga"]);
    }

    #[test]
    fn splits_at_the_last_separator_of_either_kind() {
        assert_eq!(split_prefix("a/b\\c"), ("a/b\\", "c"));
        assert_eq!(split_prefix("plain"), ("", "plain"));
    }
}
