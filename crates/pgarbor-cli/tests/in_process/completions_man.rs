use std::io::Write;
use std::sync::{Arc, Mutex};

use pgarbor_cli::cmd::man::pages;
use pgarbor_cli::{ctx::Ctx, run_with};

#[derive(Clone)]
struct Shared(Arc<Mutex<Vec<u8>>>);

impl Write for Shared {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().map_err(|_| std::io::Error::new(std::io::ErrorKind::Other, "output lock poisoned"))?.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn run(args: Vec<String>) -> (u8, String, String) {
    let stdout = Arc::new(Mutex::new(Vec::new()));
    let stderr = Arc::new(Mutex::new(Vec::new()));
    let out = stdout.clone();
    let err = stderr.clone();
    let code = run_with(args, move |_| Ctx::with_sinks(false, Box::new(Shared(out)), Box::new(Shared(err))));
    let out = String::from_utf8_lossy(&stdout.lock().map(|v| v.clone()).unwrap_or_default()).into_owned();
    let err = String::from_utf8_lossy(&stderr.lock().map(|v| v.clone()).unwrap_or_default()).into_owned();
    (code.code(), out, err)
}

#[test]
fn completion_scripts_name_the_binary_for_each_shell() {
    let cases = [("bash", "complete -F _pgarbor"), ("zsh", "#compdef pgarbor"), ("fish", "complete -c pgarbor"), ("powershell", "Register-ArgumentCompleter")];
    for (shell, marker) in cases {
        let (code, out, _) = run(vec!["pgarbor".into(), "completions".into(), shell.into()]);
        assert_eq!(code, 0, "{shell}");
        assert!(out.contains(marker), "{shell} script lacks {marker:?}");
        assert!(out.contains("branch"), "{shell} script lacks the branch subcommand");
    }
}

#[test]
fn completions_rejects_unknown_shell() {
    let (code, out, _) = run(vec!["pgarbor".into(), "completions".into(), "tcsh".into()]);
    assert_eq!(code, 64);
    assert!(out.is_empty());
}

#[test]
fn man_has_a_page_per_command_and_subcommand() {
    let files: Vec<String> = pages().into_iter().map(|p| p.file).collect();
    for expected in ["pgarbor.1", "pgarbor-init.1", "pgarbor-branch.1", "pgarbor-branch-create.1", "pgarbor-branch-set-default.1", "pgarbor-version.1"] {
        assert!(files.iter().any(|f| f == expected), "missing {expected}");
    }
    for page in pages() {
        assert!(page.text.starts_with(".TH "), "{} has no title line", page.file);
        assert!(page.text.contains(".SH NAME"), "{} has no NAME section", page.file);
    }
}

#[test]
fn man_writes_pages_into_directory() {
    let dir = std::env::temp_dir().join(format!("pgarbor-man-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (code, _, _) = run(vec!["pgarbor".into(), "man".into(), "--out-dir".into(), dir.display().to_string()]);
    assert_eq!(code, 0);
    let top = std::fs::read_to_string(dir.join("pgarbor.1")).unwrap_or_default();
    assert!(top.starts_with(".TH PGARBOR 1"));
    assert!(dir.join("pgarbor-branch-create.1").is_file());
    let _ = std::fs::remove_dir_all(&dir);
}
