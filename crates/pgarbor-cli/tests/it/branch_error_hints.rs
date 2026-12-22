use crate::support;
use serde_json::Value;
use support::*;

fn error_json(output: &std::process::Output) -> Value {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let value: Value = serde_json::from_str(stderr.trim()).unwrap_or_else(|e| panic!("stderr is not JSON ({e}): {stderr}"));
    value["error"].clone()
}

#[test]
fn unknown_branch_suggests_the_closest_live_name_in_text_and_json() {
    let c = Cli::new();
    c.init();
    let out = c.run(&["branch", "set-default", "mian", "--db", path(&c.db)]);
    code(&out, 5);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("branch \"mian\" does not exist"), "stderr={stderr}");
    assert!(stderr.contains("  hint: did you mean \"main\"?"), "stderr={stderr}");

    let out = c.run(&["--json", "branch", "set-default", "mian", "--db", path(&c.db)]);
    code(&out, 5);
    let err = error_json(&out);
    assert_eq!(err["sqlstate"], "42704");
    assert_eq!(err["hint"], "did you mean \"main\"?");
}

#[test]
fn unknown_branch_without_a_close_name_points_at_branch_list() {
    let c = Cli::new();
    c.init();
    let out = c.run(&["--json", "branch", "set-default", "zzqqxxyy", "--db", path(&c.db)]);
    code(&out, 5);
    assert_eq!(error_json(&out)["hint"], "see the branches with: pgarbor branch list");
}

#[test]
fn existing_branch_name_says_what_to_do_and_keeps_exit_6() {
    let c = Cli::new();
    c.init();
    ok(c.run(&["branch", "create", "feature/auth", "--from", "main", "--db", path(&c.db)]));
    let out = c.run(&["--json", "branch", "create", "feature/auth", "--from", "main", "--db", path(&c.db)]);
    code(&out, 6);
    let err = error_json(&out);
    assert_eq!(err["sqlstate"], "42710");
    assert_eq!(err["message"], "branch \"feature/auth\" already exists");
    assert_eq!(err["hint"], "choose another name, or see the branches with: pgarbor branch list");
}

#[test]
fn failed_branch_command_leaves_the_branches_unchanged() {
    let c = Cli::new();
    c.init();
    ok(c.run(&["branch", "create", "feature/auth", "--from", "main", "--db", path(&c.db)]));
    code(&c.run(&["branch", "rename", "feature/aut", "feature/x", "--db", path(&c.db)]), 5);
    let listed = json_ok(c.run(&["--json", "branch", "list", "--db", path(&c.db)]));
    let text = listed.to_string();
    assert!(text.contains("feature/auth") && !text.contains("feature/x"), "list={text}");
}

#[test]
fn commands_that_open_the_file_themselves_suggest_names_too() {
    let c = Cli::new();
    c.init();
    for args in [&["branch", "diff", "mian"][..], &["branch", "compare", "main", "mian"], &["branch", "apply", "mian"]] {
        let mut full = vec!["--json"];
        full.extend_from_slice(args);
        full.extend_from_slice(&["--db", path(&c.db)]);
        let out = c.run(&full);
        code(&out, 5);
        assert_eq!(error_json(&out)["hint"], "did you mean \"main\"?", "{args:?}");
    }
}

#[test]
fn unknown_snapshot_and_deleted_branch_say_what_to_run() {
    let c = Cli::new();
    c.init();
    ok(c.run(&["branch", "snapshot", "create", "main", "before", "--db", path(&c.db)]));
    let out = c.run(&["--json", "branch", "snapshot", "drop", "main", "befor", "--db", path(&c.db)]);
    code(&out, 5);
    assert_eq!(error_json(&out)["hint"], "did you mean \"before\"?");

    ok(c.run(&["branch", "create", "old", "--from", "main", "--db", path(&c.db)]));
    ok(c.run(&["branch", "delete", "old", "--yes", "--db", path(&c.db)]));
    let out = c.run(&["--json", "branch", "set-default", "old", "--db", path(&c.db)]);
    code(&out, 5);
    assert_eq!(error_json(&out)["hint"], "it was deleted; restore it with: pgarbor branch restore old");
}
