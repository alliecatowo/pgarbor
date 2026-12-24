//! Plain output stays PostgreSQL's when the output is not a terminal: the did-you-mean extras (issue
//! 146) print only on a terminal, so a piped run of a mistyped name shows no suggestion.

use crate::support::*;

#[test]
fn piped_error_for_a_mistyped_relation_has_no_suggestion() {
    let c = Cli::new();
    c.init();
    let out = c.run(&["exec", path(&c.db), "-c", "select * from peple"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("ERROR:  relation \"peple\" does not exist"), "stderr={stderr}");
    assert!(!stderr.contains("HINT:"), "stderr={stderr}");
    assert!(!stderr.contains("did you mean"), "stderr={stderr}");
}

#[test]
fn piped_unknown_setting_has_no_suggestion() {
    let c = Cli::new();
    c.init();
    let out = c.run(&["exec", path(&c.db), "-c", "set statement_timout = 1"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("unrecognized configuration parameter \"statement_timout\""), "stderr={stderr}");
    assert!(!stderr.contains("did you mean"), "stderr={stderr}");
}

#[test]
fn piped_mistyped_backslash_command_has_no_suggestion() {
    let c = Cli::new();
    c.init();
    let out = c.input(&["shell", path(&c.db)], "\\dtt\n");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("invalid command \\dtt"), "stderr={stderr}");
    assert!(!stderr.contains("did you mean"), "stderr={stderr}");
}

#[test]
fn piped_missing_file_keeps_the_init_hint_next_to_a_similar_file() {
    let c = Cli::new();
    c.init();
    let missing = c.dir.path().join("tset.pga");
    let out = c.run(&["exec", path(&missing), "-c", "select 1"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("  hint: create it with: pgarbor init "), "stderr={stderr}");
    assert!(!stderr.contains("did you mean"), "stderr={stderr}");
}
