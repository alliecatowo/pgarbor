use super::*;

#[cfg(test)]
mod tests {
    use super::{include_path, interpolate, parse_bool, pattern_to_regex, unknown_command_message};
    use crate::meta::{all_names, help_lines};
    use super::closest;

    #[test]
    fn booleans_follow_psql_words_and_prefixes() {
        assert_eq!(parse_bool("On"), Some(true));
        assert_eq!(parse_bool("f"), Some(false));
        assert_eq!(parse_bool("1"), Some(true));
        assert_eq!(parse_bool("o"), None);
        assert_eq!(parse_bool("maybe"), None);
    }
    use std::collections::BTreeMap;
    use std::path::Path;

    fn vars(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn interpolation_substitutes_plain_quoted_and_flag_forms() {
        let v = vars(&[("t", "users"), ("who", "O'Neil"), ("col", "a b")]);
        assert_eq!(interpolate("select * from :t", &v), "select * from users");
        assert_eq!(interpolate("select :'who'", &v), "select 'O''Neil'");
        assert_eq!(interpolate("select :\"col\"", &v), "select \"a b\"");
        assert_eq!(interpolate("select :{?t}, :{?nope}", &v), "select TRUE, FALSE");
    }

    #[test]
    fn interpolation_leaves_quotes_comments_casts_and_unset_names_alone() {
        let v = vars(&[("t", "x")]);
        assert_eq!(interpolate("select ':t', \":t\" -- :t\n, :t", &v), "select ':t', \":t\" -- :t\n, x");
        assert_eq!(interpolate("/* :t */ select 1::int, :missing", &v), "/* :t */ select 1::int, :missing");
        assert_eq!(interpolate("select $$:t$$, $f$ :t $f$, :t", &v), "select $$:t$$, $f$ :t $f$, x");
    }

    #[test]
    fn include_path_resolves_relative_only_for_ir_inside_a_script() {
        let script = Path::new("/work/run/main.sql");
        assert_eq!(include_path("part.sql", true, Some(script)), Path::new("/work/run/part.sql"));
        assert_eq!(include_path("part.sql", false, Some(script)), Path::new("part.sql"));
        assert_eq!(include_path("/abs/x.sql", true, Some(script)), Path::new("/abs/x.sql"));
        assert_eq!(include_path("part.sql", true, None), Path::new("part.sql"));
    }

    #[test]
    fn help_lists_every_supported_command_once() {
        let rows: Vec<String> = help_lines().collect();
        let mut listed: Vec<&str> = rows.iter().filter_map(|row| row.split_whitespace().next()).collect();
        listed.sort_unstable();
        let mut expected = vec![
            "\\?",
            "\\!",
            "\\branch",
            "\\c",
            "\\cd",
            "\\conninfo",
            "\\copy",
            "\\d",
            "\\dD",
            "\\dE",
            "\\df",
            "\\dm",
            "\\dn",
            "\\dt",
            "\\di",
            "\\ds",
            "\\dT",
            "\\dv",
            "\\du",
            "\\dx",
            "\\dp",
            "\\ddp",
            "\\dy",
            "\\echo",
            "\\qecho",
            "\\warn",
            "\\setenv",
            "\\getenv",
            "\\h",
            "\\i",
            "\\if",
            "\\ir",
            "\\l",
            "\\o",
            "\\q",
            "\\set",
            "\\sf",
            "\\sv",
            "\\timing",
            "\\unset",
            "\\x",
            "\\a",
            "\\pset",
            "\\t",
            "\\csv",
            "\\e",
            "\\ef",
            "\\export",
            "\\run",
            "\\save",
            "\\saved",
            "\\watch",
            "\\restrict",
            "\\unrestrict",
        ];
        expected.sort_unstable();
        assert_eq!(listed, expected);
    }

    #[test]
    fn pattern_conversion_escapes_regex_syntax() {
        assert_eq!(pattern_to_regex("foo*"), "^foo.*$");
        assert_eq!(pattern_to_regex("a?b"), "^a.b$");
        assert_eq!(pattern_to_regex("a+b"), "^a\\+b$");
        assert_eq!(pattern_to_regex("public.foo"), "^public\\.foo$");
    }

    #[test]
    fn unknown_command_diagnostic() {
        assert_eq!(unknown_command_message("foo"), "invalid command \\foo");
    }

    #[test]
    fn mistyped_command_suggests_the_nearest_command() {
        assert_eq!(closest("dtt", &all_names()).as_deref(), Some("dt"));
        assert_eq!(closest("conninfo", &all_names()), None);
        assert_eq!(closest("qq", &all_names()).as_deref(), Some("q"));
    }
}

#[cfg(test)]
mod interpolation_tests {
    use super::interpolate;
    use std::collections::BTreeMap;

    #[test]
    fn an_escape_string_and_a_nested_comment_keep_their_variables_as_psql_does() {
        // PostgreSQL 18.6, psql with \set v 1: the backslash-quote does not close E'...', and the comment
        // nests, so :v is substituted only after the comment has closed.
        let vars = BTreeMap::from([("v".to_owned(), "1".to_owned())]);
        assert_eq!(interpolate("SELECT E'it\\'s :v' AS s, :v AS n", &vars), "SELECT E'it\\'s :v' AS s, 1 AS n");
        assert_eq!(interpolate("/* outer /* inner */ :v */ SELECT :v", &vars), "/* outer /* inner */ :v */ SELECT 1");
        // A name that ends in e is an identifier, so the quote after it is a standard string.
        assert_eq!(interpolate("SELECT ne':v', :v", &vars), "SELECT ne':v', 1");
    }

    #[test]
    fn include_stops_after_first_command_when_disconnected() {
        use super::{first_line_when_disconnected, run_meta, ShellSettings};
        use crate::ctx::Ctx;
        use std::sync::{Arc, Mutex};

        assert_eq!(first_line_when_disconnected("SELECT 1;\n\\echo after\n"), "SELECT 1;\n");
        assert_eq!(first_line_when_disconnected("\n\\echo one\n\\echo two\n"), "\n\\echo one\n");
        assert_eq!(first_line_when_disconnected("\\dt\n\\echo after\n"), "\\dt\n");
        assert_eq!(first_line_when_disconnected("-- comment\n\\echo one\n"), "");
        assert_eq!(first_line_when_disconnected("SELECT\n1;\n\\echo after\n"), "");

        #[derive(Clone, Default)]
        struct Buf(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                if let Ok(mut b) = self.0.lock() {
                    b.extend_from_slice(data);
                }
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let text_of = |b: &Buf| {
            String::from_utf8_lossy(&b.0.lock().expect("lock").clone()).into_owned()
        };

        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test.pgarbor");
        let db = pgarbor::Database::create(&db_path, pgarbor::OpenOptions::default()).expect("create db");
        let mut session = db.session("main", pgarbor::SessionOptions::default()).expect("session");

        // SQL statement in \i while disconnected prints error once and skips the rest.
        let sql_file = dir.path().join("sql.sql");
        std::fs::write(&sql_file, "SELECT 1;\n\\echo AFTER_SQL\nSELECT 2;\n").expect("write sql");
        let (out, err) = (Buf::default(), Buf::default());
        let mut ctx = Ctx::with_sinks(false, Box::new(out.clone()), Box::new(err.clone()));
        let mut settings = ShellSettings { disconnected: true, interactive: true, ..ShellSettings::default() };
        run_meta(&mut ctx, &mut session, &mut settings, "main", &format!("\\i {}", sql_file.display())).expect("run_meta");
        assert!(ctx.failed);
        assert!(!text_of(&out).contains("AFTER_SQL"), "stdout: {}", text_of(&out));
        assert_eq!(text_of(&err).matches(super::NOT_CONNECTED).count(), 1, "stderr: {}", text_of(&err));

        // Database meta-command in \i while disconnected prints error once and skips the rest.
        let meta_file = dir.path().join("meta.sql");
        std::fs::write(&meta_file, "\\dt\n\\echo AFTER_DT\n").expect("write meta");
        let (out, err) = (Buf::default(), Buf::default());
        let mut ctx = Ctx::with_sinks(false, Box::new(out.clone()), Box::new(err.clone()));
        let mut settings = ShellSettings { disconnected: true, interactive: true, ..ShellSettings::default() };
        run_meta(&mut ctx, &mut session, &mut settings, "main", &format!("\\i {}", meta_file.display())).expect("run_meta");
        assert!(ctx.failed);
        assert!(!text_of(&out).contains("AFTER_DT"), "stdout: {}", text_of(&out));
        assert_eq!(text_of(&err).matches(super::NOT_CONNECTED).count(), 1, "stderr: {}", text_of(&err));

        // First line \echo runs once and stops before the second line.
        let echo_file = dir.path().join("echo.sql");
        std::fs::write(&echo_file, "\\echo ONE\n\\echo TWO\n").expect("write echo");
        let (out, err) = (Buf::default(), Buf::default());
        let mut ctx = Ctx::with_sinks(false, Box::new(out.clone()), Box::new(err.clone()));
        let mut settings = ShellSettings { disconnected: true, interactive: true, ..ShellSettings::default() };
        run_meta(&mut ctx, &mut session, &mut settings, "main", &format!("\\i {}", echo_file.display())).expect("run_meta");
        assert!(!ctx.failed);
        assert_eq!(text_of(&out), "ONE\n");
        assert_eq!(text_of(&err), "");

        // Failed \c inside \i disconnects and stops before later lines.
        let dc_file = dir.path().join("dc.sql");
        std::fs::write(&dc_file, "\\c no_such_branch\n\\echo AFTER_C\nSELECT 1;\n").expect("write dc");
        let (out, err) = (Buf::default(), Buf::default());
        let mut ctx = Ctx::with_sinks(false, Box::new(out.clone()), Box::new(err.clone()));
        let mut settings = ShellSettings { interactive: true, ..ShellSettings::default() };
        run_meta(&mut ctx, &mut session, &mut settings, "main", &format!("\\i {}", dc_file.display())).expect("run_meta");
        assert!(settings.disconnected);
        assert!(!text_of(&out).contains("AFTER_C"), "stdout: {}", text_of(&out));
    }

    #[test]
    fn branch_meta_supports_full_workflow() {
        use super::{run_meta, ShellSettings};
        use crate::ctx::Ctx;
        use std::sync::{Arc, Mutex};

        #[derive(Clone, Default)]
        struct Buf(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                if let Ok(mut b) = self.0.lock() {
                    b.extend_from_slice(data);
                }
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let run = |session: &mut pgarbor::Session, settings: &mut ShellSettings, cmd: &str, color: bool| {
            let (out, err) = (Buf::default(), Buf::default());
            let mut ctx = Ctx::with_sinks(false, Box::new(out.clone()), Box::new(err.clone()));
            ctx.color_out = color;
            run_meta(&mut ctx, session, settings, "main", cmd).expect("run_meta");
            let stdout = String::from_utf8_lossy(&out.0.lock().expect("lock").clone()).into_owned();
            let stderr = String::from_utf8_lossy(&err.0.lock().expect("lock").clone()).into_owned();
            (ctx.failed, stdout, stderr)
        };

        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("branch-meta.pga");
        let db = pgarbor::Database::create(&db_path, pgarbor::OpenOptions::default()).expect("create db");
        let mut session = db.session("main", pgarbor::SessionOptions::default()).expect("session");
        let mut settings = ShellSettings { interactive: true, ..ShellSettings::default() };

        let (failed, out, _) = run(&mut session, &mut settings, "\\branch", false);
        assert!(!failed);
        assert_eq!(out, "Branch: main\n");

        let (failed, out, _) = run(&mut session, &mut settings, "\\branch create feat/one", false);
        assert!(!failed, "{out}");
        assert!(out.contains("Created branch \"feat/one\" from \"main\""), "{out}");

        let (failed, out, _) = run(&mut session, &mut settings, "\\branch switch feat/one", false);
        assert!(!failed);
        assert_eq!(session.branch_name(), "feat/one");
        assert!(out.contains("feat/one"), "{out}");

        let (failed, out, _) = run(&mut session, &mut settings, "\\branch list", false);
        assert!(!failed);
        assert!(out.contains("feat/one | main |") && out.contains("| *"), "{out}");

        let (failed, out, _) = run(&mut session, &mut settings, "\\branch tree", false);
        assert!(!failed);
        assert!(out.contains("main *") && out.contains("feat/one [current]"), "{out}");

        // Refuse deleting current and default branches safely.
        let (failed, _, err) = run(&mut session, &mut settings, "\\branch delete feat/one", false);
        assert!(failed);
        assert!(err.contains("cannot delete the current branch"), "{err}");
        let (failed, _, err) = run(&mut session, &mut settings, "\\branch delete main", false);
        assert!(failed);
        assert!(err.contains("cannot delete the default branch"), "{err}");

        // Diff shows schema additions with color when enabled.
        assert!(session.simple_query_raw("CREATE TABLE notes (id int)").error.is_none());
        let (failed, plain_diff, _) = run(&mut session, &mut settings, "\\branch diff", false);
        assert!(!failed);
        assert!(plain_diff.contains("+ table public.notes"), "{plain_diff}");
        assert!(!plain_diff.contains("\x1b["), "{plain_diff}");
        let (failed, color_diff, _) = run(&mut session, &mut settings, "\\branch diff main", true);
        assert!(!failed);
        assert!(color_diff.contains("\x1b[32m+ table public.notes\x1b[0m"), "{color_diff:?}");

        // Undo hint without snapshot, then snapshot + rewind.
        let (failed, out, _) = run(&mut session, &mut settings, "\\branch undo", false);
        assert!(!failed);
        assert!(out.contains("No snapshots or undo branches found"), "{out}");
        db.create_snapshot("feat/one", "before-drop").expect("snapshot");
        let (failed, out, _) = run(&mut session, &mut settings, "\\branch undo", false);
        assert!(!failed);
        assert!(out.contains("before-drop"), "{out}");
        assert!(session.simple_query_raw("CREATE TABLE extra (id int)").error.is_none());
        let (failed, out, err) = run(&mut session, &mut settings, "\\branch undo before-drop", false);
        assert!(!failed, "stderr: {err}");
        assert!(out.contains("Rewound branch \"feat/one\" to snapshot \"before-drop\""), "{out}");
        assert_eq!(session.branch_name(), "feat/one");
        let (failed, diff_after, _) = run(&mut session, &mut settings, "\\branch diff before-drop", false);
        assert!(failed || !diff_after.contains("extra"));
        let (failed, diff_now, _) = run(&mut session, &mut settings, "\\branch diff", false);
        assert!(!failed);
        assert!(diff_now.contains("notes") && !diff_now.contains("extra"), "{diff_now}");

        // Switch back and delete feat/one.
        let (failed, _, _) = run(&mut session, &mut settings, "\\branch switch main", false);
        assert!(!failed);
        let (failed, out, err) = run(&mut session, &mut settings, "\\branch delete feat/one", false);
        assert!(!failed, "stderr: {err}");
        assert!(out.contains("Deleted branch \"feat/one\""), "{out}");

        // Unknown subcommand fails cleanly.
        let (failed, _, err) = run(&mut session, &mut settings, "\\branch bogus", false);
        assert!(failed);
        assert!(err.contains("unknown \\branch subcommand"), "{err}");

        session.close();
        db.close().expect("close");
    }
}
