//! Next-step suggestions for people at a terminal: the first-run guide (`pgarbor` with no
//! arguments) and the closing line of `init` and `import`. Every suggestion is decoration. It is
//! printed only on a terminal (`Ctx::hint`, `line_edit::terminal_supports_editing`), never with
//! `--json` or `--quiet`, so a pipe, a file or a script sees exactly the plain output it always did.
use std::path::Path;

/// The `.pga` database files directly inside `dir`, sorted by name. A folder that cannot be read
/// has none: the guide then suggests creating one, which reports the real error if it matters.
pub fn databases_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.ends_with(".pga") && name.len() > ".pga".len())
        .collect();
    names.sort();
    names
}

/// Lines of the first-run guide for a folder holding `databases` (as `databases_in` returns them).
pub fn first_run_lines(databases: &[String]) -> Vec<String> {
    let mut lines = vec!["PGArbor: a single-file, branch-native, PostgreSQL-compatible database".to_string(), String::new()];
    match databases {
        [] => {
            lines.push("No database file in this folder yet. Create one, then open a shell on it:".into());
            lines.push("  pgarbor init app.pga".into());
            lines.push("  pgarbor shell app.pga".into());
        }
        [one] => {
            lines.push(format!("Found {one} in this folder. Look at it, then open a shell on it:"));
            lines.push(format!("  pgarbor status {one}"));
            lines.push(format!("  pgarbor shell {one}"));
        }
        [first, ..] => {
            lines.push(format!("Found {} database files in this folder: {}.", databases.len(), databases.join(", ")));
            lines.push("Open one with a shell:".into());
            lines.push(format!("  pgarbor shell {first}"));
        }
    }
    lines.push(String::new());
    lines.push("Run `pgarbor --help` to see every command, with examples.".into());
    lines
}

/// The line that ends `init` on a terminal: the next command to run on `file`.
pub fn next_after_init(file: &str) -> String {
    format!("Next: pgarbor shell {}", shell_word(file))
}

/// The line that ends a successful `import` on a terminal: a shell on the branch just loaded.
pub fn next_after_import(file: &str, branch: &str) -> String {
    format!("Next: pgarbor shell {} --branch {}", shell_word(file), shell_word(branch))
}

/// `word` as one POSIX shell word, so the suggested command can be pasted as it is. Plain words
/// pass through; anything else is single-quoted with embedded quotes escaped.
pub fn shell_word(word: &str) -> String {
    let plain = !word.is_empty() && word.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:@+=,".contains(c));
    if plain { word.to_string() } else { format!("'{}'", word.replace('\'', "'\\''")) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guide_for_an_empty_folder_suggests_init() {
        let lines = first_run_lines(&[]);
        assert!(lines.iter().any(|l| l == "  pgarbor init app.pga"));
        assert!(lines.last().is_some_and(|l| l.contains("--help")));
    }

    #[test]
    fn guide_for_one_database_names_it() {
        let lines = first_run_lines(&["shop.pga".to_string()]);
        assert!(lines.iter().any(|l| l == "  pgarbor shell shop.pga"));
        assert!(lines.iter().any(|l| l == "  pgarbor status shop.pga"));
    }

    #[test]
    fn guide_for_several_databases_lists_them_all() {
        let names = vec!["a.pga".to_string(), "b.pga".to_string()];
        let lines = first_run_lines(&names);
        assert!(lines.iter().any(|l| l == "Found 2 database files in this folder: a.pga, b.pga."));
        assert!(lines.iter().any(|l| l == "  pgarbor shell a.pga"));
    }

    #[test]
    fn suggested_commands_quote_unusual_names() {
        assert_eq!(next_after_init("app.pga"), "Next: pgarbor shell app.pga");
        assert_eq!(next_after_import("my db.pga", "feature/x"), "Next: pgarbor shell 'my db.pga' --branch feature/x");
        assert_eq!(shell_word("it's.pga"), "'it'\\''s.pga'");
    }

    #[test]
    fn databases_in_ignores_other_files_and_sorts() {
        let dir = std::env::temp_dir().join(format!("pgarbor-hints-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub.pga")).unwrap();
        std::fs::write(dir.join("zeta.pga"), b"").unwrap();
        std::fs::write(dir.join("alpha.pga"), b"").unwrap();
        std::fs::write(dir.join("notes.txt"), b"").unwrap();
        std::fs::write(dir.join(".pga"), b"").unwrap();
        let found = databases_in(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(found, vec!["alpha.pga".to_string(), "zeta.pga".to_string()]);
    }
}
