use crate::support;
use support::*;

/// The object kinds that `pgarbor dump` writes beyond tables: a collation with a column that names
/// it, a comment on a table and a column, and a row-level security policy. The expected lines are
/// the ones PostgreSQL 18.6 accepts when it reloads the dump.
#[test]
fn dump_writes_collations_comments_and_policies_for_a_reload() {
    let c=Cli::new(); c.init();
    json_ok(c.sql("main","CREATE COLLATION c1 (provider = libc, locale = 'C'); CREATE TABLE t(id int, v text COLLATE c1); COMMENT ON TABLE t IS 'hi'; COMMENT ON COLUMN t.v IS 'val'; ALTER TABLE t ENABLE ROW LEVEL SECURITY; CREATE POLICY p ON t FOR INSERT WITH CHECK (id > 0)"));
    let dump=c.dir.path().join("dump.sql");
    ok(c.run(&["dump",path(&c.db),"--output",path(&dump)]));
    let text=std::fs::read_to_string(&dump).unwrap();
    for line in [
        "CREATE COLLATION public.c1 (provider = libc, locale = 'C');",
        "CREATE TABLE public.t (id integer, v text COLLATE public.c1);",
        "ALTER TABLE public.t ENABLE ROW LEVEL SECURITY;",
        "CREATE POLICY p ON public.t FOR INSERT WITH CHECK ((id > 0));",
        "COMMENT ON TABLE public.t IS 'hi';",
        "COMMENT ON COLUMN public.t.v IS 'val';",
    ] {
        assert!(text.contains(line), "missing `{line}` in:\n{text}");
    }
}
