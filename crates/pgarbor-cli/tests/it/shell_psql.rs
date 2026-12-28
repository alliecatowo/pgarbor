//! `pgarbor shell` reading a pipe or a file prints what psql 18 prints: the expected bytes below were
//! taken from the PostgreSQL 18.6 oracle for the same input.

use crate::support::*;

fn shell(input: &str) -> (i32, String, String) {
    let c = Cli::new();
    c.init();
    let out = c.input(&["shell", path(&c.db)], input);
    (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
}

#[test]
fn tables_wrap_lines_and_end_with_an_empty_line() {
    let (code, out, _) = shell("select 1 as a, E'multi\\nl' as b;\nselect;\nselect true where false;\n");
    assert_eq!(code, 0);
    assert_eq!(out, " a |   b   \n---+-------\n 1 | multi+\n   | l\n(1 row)\n\n--\n(1 row)\n\n ?column? \n----------\n(0 rows)\n\n");
}

#[test]
fn expanded_tables_mark_their_records() {
    let (_, out, _) = shell("\\x\nselect E'a\\nbb' as n, 'zz' as a_very_long_column_name;\n");
    assert_eq!(out, "Expanded display is on.\n-[ RECORD 1 ]-----------+---\nn                       | a +\n                        | bb\na_very_long_column_name | zz\n\n");
}

#[test]
fn a_piped_script_goes_on_after_errors_and_places_them_as_psql_does() {
    let (code, out, err) = shell("-- c\nselect\n nope;\nselect 1 as x;\n\\foo\nselect 'open\n");
    assert_eq!(code, 0);
    assert_eq!(out, " x \n---\n 1\n(1 row)\n\n");
    assert_eq!(err, "ERROR:  column \"nope\" does not exist\nLINE 2:  nope;\n         ^\ninvalid command \\foo\nERROR:  unterminated quoted string at or near \"'open\"\nLINE 1: select 'open\n               ^\n");
}

#[test]
fn a_script_file_names_its_lines_and_on_error_stop_exits_three() {
    let c = Cli::new();
    c.init();
    let script = c.dir.path().join("s.sql");
    std::fs::write(&script, "\\set ON_ERROR_STOP on\nselect nope;\nselect 2;\n").unwrap();
    let out = c.run(&["shell", path(&c.db), "-f", path(&script)]);
    assert_eq!(out.status.code(), Some(3));
    assert!(out.stdout.is_empty());
    let expected = format!("psql:{}:2: ERROR:  column \"nope\" does not exist\nLINE 1: select nope;\n               ^\n", path(&script));
    assert_eq!(String::from_utf8_lossy(&out.stderr), expected);
}

#[test]
fn a_command_string_is_one_query() {
    let c = Cli::new();
    c.init();
    let failed = c.run(&["shell", path(&c.db), "-c", "create table q(); select 1/0"]);
    assert_eq!(failed.status.code(), Some(1));
    let after = c.run(&["shell", path(&c.db), "-c", "select to_regclass('q') is null as gone"]);
    assert_eq!(String::from_utf8_lossy(&after.stdout), " gone \n------\n t\n(1 row)\n\n");
}

#[test]
fn copy_to_stdout_prints_only_the_data() {
    let (_, out, _) = shell("create table c(a int);\ninsert into c values (1);\ncopy c to stdout;\n\\copy c to stdout\n");
    assert_eq!(out, "CREATE TABLE\nINSERT 0 1\n1\n1\n");
}

#[test]
fn timing_is_printed_with_the_results() {
    let (_, out, err) = shell("\\timing\nselect 1;\n");
    assert!(out.contains("(1 row)\n\nTime: ") && out.ends_with(" ms\n"), "out={out}");
    assert!(err.is_empty(), "err={err}");
}

#[test]
fn describe_and_listings_follow_psql() {
    let (_, out, err) = shell(concat!(
        "create table p(k int, v text) partition by range (k);\n",
        "create table p1 partition of p default;\n",
        "create sequence sq;\n",
        "\\d p\n\\d sq\n\\dt\n\\dv\n",
    ));
    let described = "      Partitioned table \"public.p\"\n Column |  Type   | Collation | Nullable | Default \n--------+---------+-----------+----------+---------\n k      | integer |           |          | \n v      | text    |           |          | \nPartition key: RANGE (k)\nNumber of partitions: 1 (Use \\d+ to list them.)\n\n";
    assert!(out.contains(described), "out={out}");
    assert!(out.contains("                             Sequence \"public.sq\"\n"), "out={out}");
    assert!(out.contains("             List of tables\n Schema | Name |       Type        |  Owner   \n"), "out={out}");
    assert_eq!(err, "Did not find any views.\n");
}

#[test]
fn dump_keeps_schema_and_function_privileges_and_round_trips() {
    let c = Cli::new();
    c.init();
    let setup = "create schema app; create role reader; grant usage on schema app to reader; \
        create function app.f() returns int language sql as 'select 1'; grant execute on function app.f() to reader; \
        create table app.a(id serial); create table app.b(id int generated always as identity)";
    c.sql("main", setup);
    let first = c.dir.path().join("first.sql");
    assert!(c.run(&["dump", path(&c.db), "-o", path(&first)]).status.success());
    let text = std::fs::read_to_string(&first).unwrap();
    assert!(text.contains("GRANT USAGE ON SCHEMA app TO reader;"), "{text}");
    assert!(text.contains("GRANT EXECUTE ON FUNCTION app.f() TO reader;"), "{text}");
    let restored = Cli::new();
    restored.init();
    restored.sql("main", "create role reader");
    assert!(restored.run(&["shell", path(&restored.db), "-f", path(&first)]).status.success());
    let second = restored.dir.path().join("second.sql");
    assert!(restored.run(&["dump", path(&restored.db), "-o", path(&second)]).status.success());
    assert_eq!(std::fs::read_to_string(&second).unwrap(), text);
}

/// A column grant on a view is dumped as PostgreSQL 18.6 `pg_dump` writes it: `GRANT SELECT(a) ON TABLE`
/// for the view (oracle: `pg_dump` of `grant select (a) on v to public`).
#[test]
fn dump_writes_a_column_grant_on_a_view_as_pg_dump_does() {
    let c = Cli::new();
    c.init();
    c.sql("main", "create view v as select 1 as a; grant select (a) on v to public");
    let out = c.run(&["dump", path(&c.db)]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("GRANT SELECT(a) ON TABLE public.v TO PUBLIC;"));
}

/// `\g`, `\gx`, `\gset` and `\gexec` end their statements; `\g` alone sends the previous query
/// again; the expected bytes are psql 18.6's for the same input.
#[test]
fn send_commands_end_statements_and_store_or_run_their_results() {
    let (code, out, err) = shell("select 1 as a \\gset p_\n\\echo :p_a\nselect 'select 7 as z' \\gexec\nselect 1 where false \\gset\nselect 2 \\gx\n\\g\nselect 3 as c, null as n \\gset q_\n\\echo [:q_c] [:q_n]\nselect 4 \\gset x_\ncreate temp table tg(x int) \\gset\nselect 'select 5' \\gexec\n");
    assert_eq!(code, 0);
    assert_eq!(out, "1\n z \n---\n 7\n(1 row)\n\n-[ RECORD 1 ]\n?column? | 2\n\n ?column? \n----------\n        2\n(1 row)\n\n[3] [:q_n]\nCREATE TABLE\n ?column? \n----------\n        5\n(1 row)\n\n");
    assert_eq!(err, "no rows returned for \\gset\ninvalid variable name: \"x_?column?\"\n");
}

/// `\gdesc` lists the columns of a result without running the statement, or says there are none.
#[test]
fn gdesc_lists_columns_without_running_the_statement() {
    let (code, out, err) = shell("select 1 as a, 'x'::text as bb \\gdesc\nselect nope \\gdesc\n\\echo next\ncreate temp table td(x int) \\gdesc\nselect 1 where false \\gdesc\n");
    assert_eq!(code, 0);
    assert_eq!(out, " Column |  Type   \n--------+---------\n a      | integer\n bb     | text\n(2 rows)\n\nnext\nThe command has no result, or the result has no columns.\n  Column  |  Type   \n----------+---------\n ?column? | integer\n(1 row)\n\n");
    assert_eq!(err, "ERROR:  column \"nope\" does not exist\nLINE 1: select nope \n               ^\n");
}

/// `\;` inside a line separates statements, each with its own result; the expected bytes are
/// psql 18.6's for the same input.
#[test]
fn backslash_semicolon_runs_each_part_with_its_own_result() {
    let (code, out, err) = shell("select 1 as a \\; select 2 as b;\nselect 3 \\; select 4 \\g\n\\echo done\n");
    assert_eq!(code, 0);
    assert_eq!(out, " a \n---\n 1\n(1 row)\n\n b \n---\n 2\n(1 row)\n\n ?column? \n----------\n        3\n(1 row)\n\n ?column? \n----------\n        4\n(1 row)\n\ndone\n");
    assert_eq!(err, "");
}

/// `\set` takes a quoted value without its quotes; `:'name'`, `:"name"` and `:{?name}` expand; the
/// result variables ERROR, SQLSTATE, ROW_COUNT and LAST_ERROR_MESSAGE follow each query. The expected
/// bytes are psql 18.6's for the same input.
#[test]
fn variables_expand_and_result_variables_follow_each_query() {
    let (code, out, err) = shell("\\set v 'hi there'\nselect :'v' as q, :\"v\" as dq;\n\\echo :{?v} :{?nope}\nselect 1 from generate_series(1,3);\n\\echo :ROW_COUNT :SQLSTATE\nselect nope;\n\\echo [:ERROR] [:SQLSTATE] [:LAST_ERROR_MESSAGE]\n\\unset v\n\\echo [:v]\n\\set n 5\n\\echo :n\n");
    assert_eq!(code, 0);
    assert_eq!(out, "TRUE FALSE\n ?column? \n----------\n        1\n        1\n        1\n(3 rows)\n\n3 00000\n[true] [42703] [column \"nope\" does not exist]\n[:v]\n5\n");
    assert_eq!(err, "ERROR:  column \"hi there\" does not exist\nLINE 1: select 'hi there' as q, \"hi there\" as dq;\n                                ^\nERROR:  column \"nope\" does not exist\nLINE 1: select nope;\n               ^\n");
}

/// psql starts LAST_ERROR_MESSAGE and LAST_ERROR_SQLSTATE empty, and `\!` sets SHELL_ERROR and
/// SHELL_EXIT_CODE from the command's exit status (oracle: psql 18.6 on the same input).
#[test]
fn last_error_and_shell_result_variables_start_and_follow_as_psql_sets_them() {
    let (code, out, _) = shell("\\echo [:LAST_ERROR_MESSAGE] [:LAST_ERROR_SQLSTATE]\n\\! true\n\\echo [:SHELL_ERROR] [:SHELL_EXIT_CODE]\n\\! false\n\\echo [:SHELL_ERROR] [:SHELL_EXIT_CODE]\n");
    assert_eq!(code, 0);
    assert_eq!(out, "[] [00000]\n[false] [0]\n[true] [1]\n");
}

/// `\o |COMMAND` sends the output into the command. Closing it with `\o` waits for the command and
/// sets SHELL_ERROR and SHELL_EXIT_CODE; a command that exits 3 gives `[true] [3]`.
#[test]
fn output_piped_to_a_command_reaches_its_stdin_and_sets_the_exit_status() {
    let (code, out, _) = shell("\\o | tr a-z A-Z\nselect 'piped' as w;\n\\o\n\\echo [:SHELL_ERROR] [:SHELL_EXIT_CODE]\n\\o |cat >/dev/null; exit 3\nselect 1 as one;\n\\o\n\\echo [:SHELL_ERROR] [:SHELL_EXIT_CODE]\n");
    assert_eq!(code, 0);
    assert_eq!(out, "   W   \n-------\n PIPED\n(1 ROW)\n\n[false] [0]\n[true] [3]\n");
}

/// A backtick in a backslash argument runs its command and takes the output without one final
/// newline; the exit status sets SHELL_ERROR and SHELL_EXIT_CODE. Backticks inside single quotes
/// stay as typed (oracle: psql 18.6 on the same input).
#[test]
fn backticks_in_a_backslash_argument_take_the_command_output() {
    let (code, out, _) = shell("\\set bt `echo hi`\n\\echo [:bt]\n\\set n `echo 5; exit 2`\n\\echo [:n] [:SHELL_ERROR] [:SHELL_EXIT_CODE]\n\\set q 'a`b`c'\n\\echo [:q]\n");
    assert_eq!(code, 0);
    assert_eq!(out, "[hi]\n[5] [true] [2]\n[a`b`c]\n");
}

/// Each `-c` is its own input source: a bare `\g` in a later one has no previous query, so it sends
/// nothing and prints nothing (oracle: psql 18.6, `-c 'select 7 as seven' -c '\g'`).
#[test]
fn a_bare_send_command_in_its_own_command_string_sends_nothing() {
    let c = Cli::new();
    c.init();
    let out = c.run(&["shell", path(&c.db), "-X", "-c", "select 7 as seven", "-c", "\\g"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout), " seven \n-------\n     7\n(1 row)\n\n");
    assert!(out.stderr.is_empty());
}

#[test]
fn an_if_that_an_included_file_leaves_open_does_not_skip_its_caller() {
    // psql 18.6 keeps a conditional stack per input: the included file reports its own open \if at its end,
    // and the including file goes on.
    let c = Cli::new();
    c.init();
    let inner = c.dir.path().join("inner.sql");
    std::fs::write(&inner, "\\if false\nselect 'skipped';\n").unwrap();
    let outer = c.dir.path().join("outer.sql");
    std::fs::write(&outer, format!("\\i {}\nselect 2;\n", path(&inner))).unwrap();
    let out = c.run(&["shell", path(&c.db), "-f", path(&outer)]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), " ?column? \n----------\n        2\n(1 row)\n\n");
    let expected = format!("psql:{}:2: error: reached EOF without finding closing \\endif(s)\n", path(&inner));
    assert_eq!(String::from_utf8_lossy(&out.stderr), expected);
}

#[test]
fn run_refuses_a_saved_query_that_is_already_running() {
    let c = Cli::new();
    c.init();
    let script = c.dir.path().join("in.sql");
    std::fs::write(
        &script,
        "\\save loop \\run loop\n\\run loop\n\\save a \\run b\n\\save b \\run a\n\\run a\n\\save two select 2 as t;\n\\run two\n\\run two\n",
    )
    .unwrap();
    let out = c.command().env("PGARBOR_QUERIES", c.dir.path().join("queries.json"))
        .args(["shell", path(&c.db), "-f", path(&script)]).output().unwrap();
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    for name in ["loop", "a"] {
        assert!(stderr.contains(&format!("saved query \"{name}\" is already running")), "{stderr}");
    }
    // The session goes on, and a query that has ended may run again.
    assert_eq!(stdout.matches(" t \n---\n 2\n").count(), 2, "{stdout}");
}

/// `\e` asks for a terminal on standard input, so the shell gets one end of a pseudo-terminal.
#[cfg(unix)]
#[test]
fn what_the_editor_does_not_save_is_not_run() {
    use std::os::fd::{FromRawFd, OwnedFd};
    let (mut main, mut side) = (0, 0);
    // SAFETY: openpty writes two new descriptors, which are owned from here on.
    let (_main, side) = unsafe {
        use std::ptr::null_mut;
        assert_eq!(libc::openpty(&mut main, &mut side, null_mut(), null_mut(), null_mut()), 0);
        (OwnedFd::from_raw_fd(main), OwnedFd::from_raw_fd(side))
    };
    let c = Cli::new();
    c.init();
    let file = c.dir.path().join("q.sql");
    std::fs::write(&file, "insert into t values (100);\n").unwrap();
    let script = c.dir.path().join("in.sql");
    std::fs::write(
        &script,
        format!(
            "create table t(a int);\ncreate function f() returns int language sql as 'select 1';\n\
             insert into t values (1);\n\\e\n\\e {}\n\\ef f\nselect count(*) as n from t;\n",
            path(&file)
        ),
    )
    .unwrap();
    let run = |editor: &str| {
        let out = c.command().env("EDITOR", editor).stdin(side.try_clone().unwrap())
            .args(["shell", path(&c.db), "-f", path(&script)]).output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let out = run("true");
    assert!(out.contains("No changes\n") && out.contains(" n \n---\n 1\n"), "{out}");
    // A save counts even if the text is the same: `\e` inserts again, and so does the file.
    std::fs::write(&script, format!("insert into t values (2);\n\\e\n\\e {}\nselect count(*) as n from t;\n", path(&file))).unwrap();
    let out = run("f() { cp \"$1\" \"$1.c\" && sleep 1 && cp \"$1.c\" \"$1\"; }; f");
    assert!(out.contains(" n \n---\n 4\n"), "{out}");
}

#[test]
fn a_failed_copy_and_a_misplaced_else_stop_a_script_that_stops_on_errors() {
    for (lines, message) in [
        ("\\copy", "\\copy: arguments required"),
        ("\\copy t from", "\\copy: "),
        ("\\copy t from '/nonexistent/x'", "/nonexistent/x: No such file or directory"),
        ("\\copy (select 1) to '/nonexistent/x'", "/nonexistent/x: No such file or directory"),
        ("\\if false\n\\else\n\\else\n\\endif", "\\else: cannot occur after \\else"),
        ("\\if true\n\\else\n\\elif true\n\\endif", "\\elif: cannot occur after \\else"),
        ("\\e /nonexistent/x", "needs an interactive terminal"),
    ] {
        let (code, out, err) = shell(&format!("\\set ON_ERROR_STOP on\ncreate table t(a int);\n{lines}\nselect 99 as after;\n"));
        assert_eq!(code, 3, "{lines}: {err}");
        assert!(err.contains(message) && !out.contains("after"), "{lines}: {err}{out}");
    }
    // Without ON_ERROR_STOP the second `\else` changes nothing: the first branch after `\else` goes on.
    let (code, out, _) = shell("\\if false\n\\else\n\\else\nselect 1 as a;\n\\endif\n");
    assert_eq!((code, out.as_str()), (0, " a \n---\n 1\n(1 row)\n\n"));
}

#[test]
fn shells_that_save_at_the_same_time_keep_every_query() {
    let c = Cli::new();
    let store = c.dir.path().join("queries.json");
    let shells: Vec<_> = (0..8)
        .map(|shell| {
            let db = c.dir.path().join(format!("{shell}.pgarbor"));
            ok(c.run(&["init", path(&db)]));
            let script = c.dir.path().join(format!("{shell}.sql"));
            std::fs::write(&script, (0..25).map(|n| format!("\\save q{shell}_{n} select 1\n")).collect::<String>()).unwrap();
            (db, script)
        })
        .collect();
    let running: Vec<_> = shells
        .iter()
        .map(|(db, script)| {
            c.command().env("PGARBOR_QUERIES", &store).args(["shell", path(db), "-f", path(script)])
                .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped()).spawn().unwrap()
        })
        .collect();
    for shell in running {
        let out = shell.wait_with_output().unwrap();
        assert_eq!((out.status.code(), String::from_utf8_lossy(&out.stderr).as_ref()), (Some(0), ""));
    }
    let saved: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&store).unwrap()).unwrap();
    assert_eq!(saved.as_object().unwrap().len(), 200);
}

/// A new export file is created, never opened: whatever took the name since it was looked at is kept. A link to a
/// file that does not exist yet stands for that, since it looks free and is not.
#[cfg(unix)]
#[test]
fn export_does_not_write_into_a_name_that_is_taken() {
    let c = Cli::new();
    c.init();
    let (link, target) = (c.dir.path().join("out.csv"), c.dir.path().join("other"));
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let out = c.input(&["shell", path(&c.db)], &format!("select 1 as a;\n\\export {}\n", path(&link)));
    assert!(String::from_utf8_lossy(&out.stderr).contains("already exists"), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!target.exists());
}

/// psql ends a script when `\c` cannot connect, so no later statement runs on the old connection:
/// exit 2 without `ON_ERROR_STOP`, and 3 with it (checked against psql 18.6 for the same input).
#[test]
fn a_script_whose_connect_fails_stops_and_runs_nothing_after_it() {
    let (code, out, err) = shell("select 1 as before;\n\\c no_such_branch\nselect 2 as after;\n");
    assert_eq!(code, 2, "{err}");
    assert!(out.contains("before") && !out.contains("after"), "{out}");
    let (code, out, _) = shell("\\set ON_ERROR_STOP 1\nselect 1 as before;\n\\c no_such_branch\nselect 2 as after;\n");
    assert_eq!(code, 3);
    assert!(out.contains("before") && !out.contains("after"), "{out}");
}

#[test]
fn a_failed_connect_in_a_saved_query_ends_the_script_that_ran_it() {
    let c = Cli::new();
    c.init();
    let script = c.dir.path().join("s.sql");
    for (first, status) in [("", 2), ("\\set ON_ERROR_STOP 1\n", 3)] {
        std::fs::write(&script, format!("{first}\\save s \\c no_such_branch\n\\run s\n\\echo after\n")).unwrap();
        let out = c.command().env("PGARBOR_QUERIES", c.dir.path().join("queries.json"))
            .args(["shell", path(&c.db), "-f", path(&script)]).output().unwrap();
        assert_eq!(out.status.code(), Some(status), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(!String::from_utf8_lossy(&out.stdout).contains("after"));
    }
}

#[test]
fn a_failed_connect_given_to_c_exits_one() {
    let c = Cli::new();
    c.init();
    let script = c.dir.path().join("s.sql");
    std::fs::write(&script, "\\c no_such_branch\n").unwrap();
    for command in ["\\c no_such_branch".to_owned(), format!("\\i {}", path(&script))] {
        let out = c.run(&["shell", path(&c.db), "-c", &command]);
        assert_eq!(out.status.code(), Some(1), "{}", String::from_utf8_lossy(&out.stderr));
    }
}

/// psql 18.6 has no connection after a `\c` in a script fails, so later `-c` and `-f` actions run nothing:
/// a query prints "not connected" and fails (status 1 for `-c`, 2 for a file); `\echo` still works.
#[test]
fn a_failed_connect_leaves_the_later_actions_without_a_connection() {
    let c = Cli::new();
    c.init();
    let script = c.dir.path().join("s.sql");
    std::fs::write(&script, "select 99 as after;\n\\echo more\n").unwrap();
    let run = |actions: &[&str]| {
        let mut args = vec!["shell", path(&c.db), "-c", "\\c no_such_branch"];
        args.extend_from_slice(actions);
        let out = c.run(&args);
        (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    for (actions, status) in [(["-c", "select 99"], 1), (["-f", path(&script)], 2)] {
        let (code, out, err) = run(&actions);
        assert_eq!(code, Some(status), "{err}");
        assert!(err.contains("You are currently not connected to a database."), "{err}");
        assert!(!out.contains("99") && !out.contains("more"), "{out}");
    }
    let (code, out, err) = run(&["-c", "\\echo still"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(out.contains("still"), "{out}");
}

/// At a prompt psql ends an included file whose `\c` fails, and is left without a connection.
#[cfg(unix)]
#[test]
fn a_failed_connect_in_an_included_file_leaves_the_prompt_without_a_connection() {
    use std::io::Write;
    use std::os::fd::{FromRawFd, OwnedFd};
    let (mut main, mut side) = (0, 0);
    // SAFETY: openpty writes two new descriptors, which are owned from here on.
    let (main, side) = unsafe {
        use std::ptr::null_mut;
        assert_eq!(libc::openpty(&mut main, &mut side, null_mut(), null_mut(), null_mut()), 0);
        (OwnedFd::from_raw_fd(main), OwnedFd::from_raw_fd(side))
    };
    let c = Cli::new();
    c.init();
    let inner = c.dir.path().join("inner.sql");
    std::fs::write(&inner, "\\c no_such_branch\nselect 42 as ran_after;\n").unwrap();
    let outer = c.dir.path().join("outer.sql");
    std::fs::write(&outer, format!("\\i {}\nselect 43 as ran_after;\n", path(&inner))).unwrap();
    let mut keys = std::fs::File::from(main);
    write!(keys, "\\i {}\nselect 1 as still;\n\\dt\n\\c main\n\\echo end\n\\q\n", path(&outer)).unwrap();
    let out = c.command().env("TERM", "dumb").env("HOME", c.dir.path()).stdin(side)
        .args(["shell", path(&c.db)]).output().unwrap();
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert_eq!((out.status.code(), stdout.as_ref()), (Some(0), "end\n"), "{stderr}");
    assert_eq!(stderr.matches("You are currently not connected to a database.").count(), 2, "{stderr}");
    assert!(stderr.contains("No database connection exists to re-use parameters from"), "{stderr}");
}

#[test]
fn a_failed_connect_inside_an_open_if_keeps_its_exit_status() {
    let (code, _, err) = shell("\\if true\n\\c no_such_branch\n\\endif\n");
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("reached EOF without finding closing"), "{err}");
}

/// psql reads a condition that is not a boolean as false with a complaint. The complaint does not stop
/// a script under `ON_ERROR_STOP`, and the `\else` branch of that `\if` runs.
#[test]
fn a_bad_if_value_is_a_complaint_and_the_else_branch_runs_under_on_error_stop() {
    let c = Cli::new();
    c.init();
    let script = c.dir.path().join("s.sql");
    std::fs::write(&script, "\\set ON_ERROR_STOP on\n\\if maybe\n\\echo in\n\\else\n\\echo else\n\\endif\n\\echo after\n\\if\n\\echo empty\n\\else\n\\echo empty-else\n\\endif\n").unwrap();
    let out = ok(c.run(&["shell", path(&c.db), "-f", path(&script)]));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "else\nafter\nempty-else\n");
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(err.contains("error: unrecognized value \"maybe\" for \"\\if expression\": Boolean expected\n"), "{err}");
    assert!(err.contains("error: unrecognized value \"\" for \"\\if expression\": Boolean expected\n"), "{err}");
}

/// `\watch` ends an unterminated statement, as `\g` does: the statement runs again every second until
/// the process is stopped, and the title names the interval as psql's does.
#[test]
fn a_watch_ends_an_unterminated_statement_and_runs_it_again() {
    let c = Cli::new();
    c.init();
    let script = c.dir.path().join("w.sql");
    std::fs::write(&script, "select 7 as seven\\watch 1\n").unwrap();
    let mut child = c.command().args(["shell", path(&c.db), "-f", path(&script)]).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1500));
    child.kill().unwrap();
    let out = child.wait_with_output().unwrap();
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned());
    assert!(stdout.matches("(every 1s)").count() >= 1 && stdout.contains("seven"), "{stdout}");
    assert!(!stderr.contains("syntax error"), "{stderr}");
}

/// psql refuses `\watch` with no query before it, and `-c` starts with an empty buffer: the command
/// fails at once instead of running an empty statement again and again.
#[test]
fn a_watch_with_no_query_before_it_fails_at_once() {
    let c = Cli::new();
    c.init();
    let out = c.run(&["shell", path(&c.db), "-c", "\\watch 1"]);
    assert_ne!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stderr).contains("\\watch cannot be used with an empty query"), "{}", String::from_utf8_lossy(&out.stderr));
}

/// A watched statement that fails ends the watch, as psql's does, and the shell goes on.
#[test]
fn a_watch_ends_when_its_statement_fails() {
    let (code, out, err) = shell("select 1/0\\watch 1\n\\echo still-here\n");
    assert_eq!(code, 0);
    assert!(err.contains("division by zero"), "{err}");
    assert!(out.ends_with("still-here\n"), "{out}");
    assert_eq!(out.matches("(every 1s)").count(), 1, "{out}");
}

/// `\echo` reads the escapes of a single-quoted word as psql does: `\n`, octal and hex codes, and a
/// backslash before any other character stands for that character.
#[test]
fn echo_reads_backslash_escapes_inside_single_quotes_as_psql_does() {
    let (code, out, _) = shell("\\echo 'a\\nb' 'x\\\\y' 'q\\'r' 'c\\101d' '\\x41'\n");
    assert_eq!(code, 0);
    assert_eq!(out, "a\nb x\\y q'r cAd A\n");
}

#[test]
fn shell_tracks_standard_conforming_strings_when_splitting_quotes() {
    let (code, out, err) = shell(
        "SET standard_conforming_strings = off;\n\
         SELECT 'it\\'s' AS a, 'a\\\\' AS b, $$it\\'s$$ AS c;\n\
         SET standard_conforming_strings = on;\n\
         SELECT 'a\\' AS d;\n",
    );
    assert_eq!(code, 0, "stderr={err}");
    assert_eq!(
        out,
        "SET\n  a   | b  |   c   \n------+----+-------\n it's | a\\ | it\\'s\n(1 row)\n\nSET\n d  \n----\n a\\\n(1 row)\n\n",
        "stderr={err}"
    );
    assert!(!err.contains("unterminated"), "stderr={err}");

    let (code, out, err) = shell("SET standard_conforming_strings = off; SELECT 'it\\'s' AS a;\nSELECT 2 AS b;\n");
    assert_eq!(code, 0, "stderr={err}");
    assert!(out.contains("it's") && out.contains(" 2\n"), "stdout={out}\nstderr={err}");
    assert!(!err.contains("unterminated"), "stderr={err}");
}
