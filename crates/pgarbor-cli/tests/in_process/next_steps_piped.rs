//! Piped and file output stays plain: the next-step lines of `init` and the first-run guide are
//! terminal-only, and `branch list --tree` draws ASCII when it is not on a terminal.
use std::io::Write;
use std::sync::{Arc, Mutex};

use pgarbor_cli::{ctx::Ctx, run_with};

#[derive(Clone)]
struct Shared(Arc<Mutex<Vec<u8>>>);

impl Write for Shared {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().map_err(|_| std::io::Error::other("output lock poisoned"))?.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn run(args: &[String]) -> (u8, String, String) {
    let stdout = Arc::new(Mutex::new(Vec::new()));
    let stderr = Arc::new(Mutex::new(Vec::new()));
    let (out, err) = (stdout.clone(), stderr.clone());
    let code = run_with(args.to_vec(), move |_| Ctx::with_sinks(false, Box::new(Shared(out)), Box::new(Shared(err))));
    let out = String::from_utf8_lossy(&stdout.lock().map(|v| v.clone()).unwrap_or_default()).into_owned();
    let err = String::from_utf8_lossy(&stderr.lock().map(|v| v.clone()).unwrap_or_default()).into_owned();
    (code.code(), out, err)
}

fn argv(words: &[&str]) -> Vec<String> {
    std::iter::once("pgarbor").chain(words.iter().copied()).map(String::from).collect()
}

#[test]
fn init_prints_only_the_created_line_when_piped() {
    let dir = std::env::temp_dir().join(format!("pgarbor-next-steps-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let file = dir.join("plain.pga");
    let file_text = file.display().to_string();
    let (code, out, err) = run(&argv(&["init", &file_text]));
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(code, 0, "stderr: {err}");
    assert_eq!(out.lines().count(), 1, "piped init printed more than the created line: {out}");
    assert!(out.starts_with(&format!("created {file_text} (branch main, page size 8192, id ")), "{out}");
}

#[test]
fn branch_tree_is_ascii_when_piped() {
    let dir = std::env::temp_dir().join(format!("pgarbor-tree-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let file = dir.join("tree.pga");
    let file_text = file.display().to_string();
    let steps: [&[&str]; 3] = [
        &["init", &file_text],
        &["branch", "create", "feature/auth", "--db", &file_text, "--from", "main"],
        &["branch", "list", "--tree", "--db", &file_text],
    ];
    let mut last = (1, String::new(), String::new());
    for step in steps {
        last = run(&argv(step));
        assert_eq!(last.0, 0, "step {step:?} failed: {}", last.2);
    }
    let _ = std::fs::remove_dir_all(&dir);
    let out = last.1;
    assert_eq!(out, "main *\n`-- feature/auth\n", "{out}");
}
