use super::*;

fn ok(r: Result<ResolvedOptions>) -> ResolvedOptions {
    match r {
        Ok(v) => v,
        Err(e) => panic!("unexpected error: {} ({})", e.message, e.sqlstate.code()),
    }
}

fn err(r: Result<ResolvedOptions>) -> PgError {
    match r {
        Ok(_) => panic!("expected an error"),
        Err(e) => e,
    }
}

fn opt(name: &str, arg: Option<CopyArg>) -> CopyOptionAst {
    CopyOptionAst { name: name.to_string(), arg, pos: Some(7) }
}

fn text(name: &str, value: &str) -> CopyOptionAst {
    opt(name, Some(CopyArg::Text(value.to_string())))
}

fn flag(name: &str) -> CopyOptionAst {
    opt(name, None)
}

fn list(name: &str, items: &[&str]) -> CopyOptionAst {
    opt(name, Some(CopyArg::List(items.iter().map(|s| s.to_string()).collect())))
}

fn col(attnum: i16, name: &'static str, dropped: bool, generated: bool) -> ColSpec<'static> {
    ColSpec { attnum, name, dropped, generated }
}

#[test]
fn text_defaults() {
    let r = ok(resolve_options(&[], true));
    assert_eq!(r.format, CopyFormat::Text);
    assert_eq!(r.delimiter, '\t');
    assert_eq!(r.null_string, "\\N");
    assert_eq!(r.header, Header::No);
    assert_eq!(r.quote, '"');
    assert_eq!(r.escape, '"');
    assert_eq!(r.encoding, None);
    assert!(!r.freeze);
}

#[test]
fn csv_defaults_and_header() {
    let defs = vec![text("format", "csv"), flag("header")];
    let r = ok(resolve_options(&defs, false));
    assert_eq!(r.format, CopyFormat::Csv);
    assert_eq!(r.delimiter, ',');
    assert_eq!(r.null_string, "");
    assert_eq!(r.header, Header::Yes);
    assert_eq!(r.quote, '"');
    assert_eq!(r.escape, '"');
}

#[test]
fn header_is_allowed_in_text_mode() {
    let r = ok(resolve_options(&[flag("header")], false));
    assert_eq!(r.format, CopyFormat::Text);
    assert_eq!(r.header, Header::Yes);
}

#[test]
fn quote_requires_csv() {
    let e = err(resolve_options(&[text("quote", "'")], true));
    assert_eq!(e.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
    assert_eq!(e.message, "COPY QUOTE requires CSV mode");
}

#[test]
fn escape_requires_csv() {
    let e = err(resolve_options(&[text("escape", "\\")], false));
    assert_eq!(e.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
    assert_eq!(e.message, "COPY ESCAPE requires CSV mode");
}

#[test]
fn binary_rejects_delimiter_and_null() {
    let defs = vec![text("format", "binary"), text("delimiter", ",")];
    let e = err(resolve_options(&defs, true));
    assert_eq!(e.sqlstate, SqlState::SYNTAX_ERROR);
    assert_eq!(e.message, "cannot specify DELIMITER in BINARY mode");
    let defs = vec![text("format", "binary"), text("null", "x")];
    assert_eq!(err(resolve_options(&defs, true)).message, "cannot specify NULL in BINARY mode");
}

#[test]
fn duplicate_option_conflicts() {
    let defs = vec![text("format", "csv"), text("format", "text")];
    let e = err(resolve_options(&defs, true));
    assert_eq!(e.sqlstate, SqlState::SYNTAX_ERROR);
    assert_eq!(e.message, "conflicting or redundant options");
}

#[test]
fn unknown_format() {
    let e = err(resolve_options(&[text("format", "xml")], true));
    assert_eq!(e.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(e.message, "COPY format \"xml\" not recognized");
}

#[test]
fn delimiter_rules() {
    let e = err(resolve_options(&[text("delimiter", "ab")], true));
    assert_eq!(e.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
    assert_eq!(e.message, "COPY delimiter must be a single one-byte character");
    let e = err(resolve_options(&[text("delimiter", "a")], true));
    assert_eq!(e.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(e.message, "COPY delimiter cannot be \"a\"");
    // Letters are allowed as delimiters in CSV mode.
    let defs = vec![text("format", "csv"), text("delimiter", "a")];
    assert_eq!(ok(resolve_options(&defs, true)).delimiter, 'a');
}

#[test]
fn csv_delimiter_must_differ_from_quote() {
    let defs = vec![text("format", "csv"), text("delimiter", "|"), text("quote", "|")];
    let e = err(resolve_options(&defs, true));
    assert_eq!(e.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(e.message, "COPY delimiter and quote must be different");
}

#[test]
fn null_must_not_contain_delimiter() {
    let defs = vec![text("format", "csv"), text("null", ",")];
    let e = err(resolve_options(&defs, true));
    assert_eq!(e.message, "COPY delimiter character must not appear in the NULL specification");
    let defs = vec![text("format", "csv"), text("null", "\"")];
    let e = err(resolve_options(&defs, true));
    assert_eq!(e.message, "CSV quote character must not appear in the NULL specification");
}

#[test]
fn freeze_and_direction_rules() {
    let e = err(resolve_options(&[flag("freeze")], false));
    assert_eq!(e.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(e.message, "COPY FREEZE cannot be used with COPY TO");
    assert!(ok(resolve_options(&[flag("freeze")], true)).freeze);
    let defs = vec![text("format", "csv"), list("force_quote", &["a"])];
    let e = err(resolve_options(&defs, true));
    assert_eq!(e.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
    assert_eq!(e.message, "COPY FORCE_QUOTE cannot be used with COPY FROM");
    let defs = vec![text("format", "csv"), list("force_null", &["a"])];
    assert_eq!(err(resolve_options(&defs, false)).message, "COPY FORCE_NULL cannot be used with COPY TO");
}

#[test]
fn convert_selectively_is_given_once() {
    // PG `copy.c`: a second convert_selectively is errorConflictingDefElem.
    let defs = vec![list("convert_selectively", &["a"]), list("convert_selectively", &["b"])];
    let e = err(resolve_options(&defs, true));
    assert_eq!(e.sqlstate, SqlState::SYNTAX_ERROR);
    assert_eq!(e.message, "conflicting or redundant options");
    let r = ok(resolve_options(&[flag("convert_selectively")], true));
    assert_eq!(r.convert_selectively, Some(ColumnSet::Names(Vec::new())));
}

#[test]
fn encodings() {
    let r = ok(resolve_options(&[text("encoding", "utf-8")], true));
    assert_eq!(r.encoding.as_deref(), Some("UTF8"));
    let r = ok(resolve_options(&[text("encoding", "iso-8859-1")], true));
    assert_eq!(r.encoding.as_deref(), Some("LATIN1"));
    let e = err(resolve_options(&[text("encoding", "nonsense")], true));
    assert_eq!(e.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
}

#[test]
fn column_list_resolution() {
    let specs = vec![
        col(1, "a", false, false),
        col(2, "dropped", true, false),
        col(3, "g", false, true),
        col(4, "b", false, false),
    ];
    // Default list: live, non-generated columns.
    assert_eq!(copy_attnums(&specs, Some("t"), None).expect("default"), vec![1, 4]);
    // Explicit list keeps the given order.
    let names = vec!["b".to_string(), "a".to_string()];
    assert_eq!(copy_attnums(&specs, Some("t"), Some(names.as_slice())).expect("explicit"), vec![4, 1]);
    // Unknown column.
    let names = vec!["x".to_string()];
    let e = copy_attnums(&specs, Some("t"), Some(names.as_slice())).err().expect("unknown");
    assert_eq!(e.sqlstate, SqlState::UNDEFINED_COLUMN);
    assert_eq!(e.message, "column \"x\" of relation \"t\" does not exist");
    // Generated column.
    let names = vec!["g".to_string()];
    let e = copy_attnums(&specs, Some("t"), Some(names.as_slice())).err().expect("generated");
    assert_eq!(e.sqlstate, SqlState::INVALID_COLUMN_REFERENCE);
    assert_eq!(e.message, "column \"g\" is a generated column");
    assert_eq!(e.detail.as_deref(), Some("Generated columns cannot be used in COPY."));
    // Duplicate column.
    let names = vec!["a".to_string(), "a".to_string()];
    let e = copy_attnums(&specs, None, Some(names.as_slice())).err().expect("duplicate");
    assert_eq!(e.sqlstate, SqlState::DUPLICATE_COLUMN);
    assert_eq!(e.message, "column \"a\" specified more than once");
    // Without a relation name (COPY (query)).
    let names = vec!["zz".to_string()];
    let e = copy_attnums(&specs, None, Some(names.as_slice())).err().expect("query unknown");
    assert_eq!(e.message, "column \"zz\" does not exist");
}

#[test]
fn endpoints_follow_direction() {
    assert_eq!(copy_endpoint(&CopyTargetAst::Pipe, false), CopyEndpoint::Stdout);
    assert_eq!(copy_endpoint(&CopyTargetAst::Pipe, true), CopyEndpoint::Stdin);
    assert_eq!(copy_endpoint(&CopyTargetAst::File("f".to_string()), true), CopyEndpoint::File("f".to_string()));
}

#[test]
fn option_values_and_positions() {
    // `defGetBoolean` takes the full words only.
    assert_eq!(err(resolve_options(&[text("header", "t")], false)).message, "header requires a Boolean value or \"match\"");
    assert_eq!(ok(resolve_options(&[text("header", "MATCH")], true)).header, Header::Match);
    assert_eq!(err(resolve_options(&[text("header", "match")], false)).message, "cannot use \"match\" with HEADER in COPY TO");
    assert_eq!(err(resolve_options(&[flag("format")], false)).message, "format requires a parameter");
    let e = err(resolve_options(&[text("force_quote", "a")], false));
    assert_eq!((e.message.as_str(), e.position), ("argument to option \"force_quote\" must be a list of column names", Some(7)));
    let e = err(resolve_options(&[flag("zork")], false));
    assert_eq!((e.message.as_str(), e.position), ("option \"zork\" not recognized", Some(7)));
    let e = err(resolve_options(&[text("on_error", "stop")], false));
    assert_eq!((e.message.as_str(), e.position), ("COPY ON_ERROR cannot be used with COPY TO", Some(7)));
}

#[test]
fn default_and_reject_limit_rules() {
    let e = err(resolve_options(&[text("default", "\\N")], true));
    assert_eq!(e.message, "NULL specification and DEFAULT specification cannot be the same");
    let e = err(resolve_options(&[text("default", "x")], false));
    assert_eq!(e.message, "COPY DEFAULT cannot be used with COPY TO");
    let limit = |n: &str| opt("reject_limit", Some(CopyArg::Number(n.to_string())));
    assert_eq!(err(resolve_options(&[limit("0")], true)).message, "REJECT_LIMIT (0) must be greater than zero");
    assert_eq!(err(resolve_options(&[limit("3")], true)).message, "COPY REJECT_LIMIT requires ON_ERROR to be set to IGNORE");
    let r = ok(resolve_options(&[limit("3"), text("on_error", "ignore")], true));
    assert_eq!((r.on_error_ignore, r.reject_limit), (true, Some(3)));
}

#[test]
fn forced_columns_must_be_copied() {
    let specs = vec![col(1, "a", false, false), col(2, "b", false, false)];
    let r = ok(resolve_options(&[text("format", "csv"), list("force_quote", &["b"])], false));
    let e = resolve_forces(&specs, Some("t"), &[1], &r).expect_err("b is not copied");
    assert_eq!(e.message, "FORCE_QUOTE column \"b\" not referenced by COPY");
    assert_eq!(resolve_forces(&specs, Some("t"), &[1, 2], &r).expect("copied").quote, vec![2]);
}

#[test]
fn copy_where_allows_tableoid_but_rejects_other_system_columns() -> Result<()> {
    use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec};
    use pgarbor_catalog::model::{Persistence, RelKind};
    use pgarbor_catalog::testing;
    use pgarbor_types::context::IoConfig;
    use pgarbor_types::TypeId;

    let (mut kv, env) = testing::bootstrapped()?;
    let (_oid, env) = testing::run(&mut kv, &env, |txn| {
        let spec = CreateTableSpec {
            namespace: pgarbor_catalog::builtin::PUBLIC_NAMESPACE,
            name: "copy_sys_t".to_string(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("a", TypeId::INT4)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        txn.create_table(&spec).map(|_| ())
    })?;
    let ctx = crate::binder::BindContext {
        env: &env,
        session: crate::binder::BindSession { database: "postgres".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let bound = crate::bind(&crate::parse_one("COPY copy_sys_t FROM STDIN WHERE tableoid = 1234")?, &ctx)?;
    assert!(matches!(bound.statement, crate::ir::BoundStatement::Copy(_)));
    let err = crate::bind(&crate::parse_one("COPY copy_sys_t FROM STDIN WHERE ctid = '(0,1)'")?, &ctx)
        .expect_err("ctid still unimplemented");
    assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
    Ok(())
}
