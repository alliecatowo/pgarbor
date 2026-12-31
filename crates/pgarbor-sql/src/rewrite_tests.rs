use super::*;

fn no_regclass(_: &str) -> Result<Option<String>> {
    Ok(None)
}

/// Apply the common rules with no regclass handling, then render.
fn common(text: &str, change: &NameChange) -> Result<String> {
    let lx = lex(text)?;
    let sig = lx.significant();
    let mut repl = lx.blank();
    apply_common_rules(&sig, change, &no_regclass, &mut repl)?;
    lx.render(&repl)
}

/// [`qualify_stored_definitions`] runs on each load, so it would hide a printer that leaves a qualifier out:
/// what is printed now must not need it, and must mean the same when it is read back.
#[test]
fn printed_queries_need_no_repair() {
    let tables: &[(&str, &[(&str, Oid)])] = &[("t", &[("id", 23), ("v", 23)]), ("other", &[("id", 23), ("k", 23)])];
    let (env, _) = pgarbor_catalog::testing::with_tables(tables).unwrap();
    let print = |sql: &str, bare_outer: Option<bool>| {
        with_binder(&env, sql, |b| {
            b.storing_definition = true;
            b.bare_outer = bare_outer;
            let (query, layout) = stored_query(sql)?;
            b.table_layout = layout;
            let bound = bind_subselect(b, &query, &[])?;
            let names: Vec<String> = bound.output.iter().map(|c| c.name.clone()).collect();
            Ok((deparse_viewdef(&env, &bound, &names, DeparseOptions::default(), &pgarbor_types::IoConfig::default())?, b.bare_outer))
        })
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
    };
    for (sql, part) in [
        ("SELECT id FROM t WHERE EXISTS (SELECT 1 FROM other WHERE other.id = t.id)", "(other.id = t.id)"),
        ("SELECT id FROM t WHERE id IN (SELECT t.id FROM other WHERE other.id = t.id)", "(other.id = t.id)"),
        ("SELECT id, (SELECT max(k) FROM other WHERE other.id = t.id) AS m FROM t", "(other.id = t.id)"),
        ("SELECT id FROM t WHERE EXISTS (SELECT 1 FROM other WHERE other.id = (t.*).id)", "(other.id = t.id)"),
        ("SELECT id FROM t WHERE EXISTS (SELECT 1 FROM t i WHERE i.id = t.id)", "(i.id = t.id)"),
        ("SELECT -id AS id FROM t ORDER BY t.id", "ORDER BY t.id"),
        ("SELECT -id AS id FROM t ORDER BY (t).id", "ORDER BY t.id"),
        ("SELECT -id AS id FROM t ORDER BY (t.*).id", "ORDER BY t.id"),
        ("SELECT -id AS id FROM t ORDER BY (t::t).id", "ORDER BY t.id"),
        ("SELECT DISTINCT ON ((t.*).id) -id AS id FROM t", "DISTINCT ON (t.id)"),
        ("SELECT (t.*).id FROM t ORDER BY (t.*).id", " SELECT id\n   FROM t\n  ORDER BY id"),
    ] {
        let (text, _) = print(sql, None);
        assert!(text.contains(part), "{sql}: {text}");
        assert_eq!(print(&text, None).0, text, "read back: {sql}");
        assert_eq!(print(&text, Some(false)), (text.clone(), Some(false)), "repaired: {sql}");
    }
}

#[test]
fn split_qualified_handles_quotes() {
    assert_eq!(split_qualified("s2"), Some(vec!["s2".to_string()]));
    assert_eq!(split_qualified("Public.S2"), Some(vec!["public".to_string(), "s2".to_string()]));
    assert_eq!(
        split_qualified("public.\"My\"\"Seq\""),
        Some(vec!["public".to_string(), "My\"Seq".to_string()])
    );
    assert_eq!(split_qualified("\"unterminated"), None);
    assert_eq!(split_qualified("a..b"), None);
    assert_eq!(split_qualified("a."), None);
}

#[test]
fn view_detection_and_mention_check() {
    assert!(is_view_query(" SELECT a,\n    bb AS b\n   FROM t;"));
    assert!(is_view_query(" VALUES (1)"));
    assert!(!is_view_query("((bb <> ''::text))"));
    assert!(!is_view_query("nextval('s2'::regclass)"));
    assert!(mentions("CHECK ((b <> ''::text))", "b"));
    assert!(!mentions("(a > 1)", "b"));
    assert!(mentions("\"Odd\"\"Name\" > 1", "Odd\"Name"));
}

#[test]
fn lexer_round_trips_bytes_exactly() -> Result<()> {
    let texts = [
        " SELECT a,\n    bb AS b\n   FROM t;",
        "(('é'::text || b) <> E'\\n'::text)",
        "nextval('s2'::regclass)",
    ];
    for text in texts {
        let lx = lex(text)?;
        assert_eq!(lx.render(&lx.blank())?, text);
    }
    Ok(())
}

#[test]
fn schema_rename_requalifies_function_and_type_names() -> Result<()> {
    let change = NameChange::Schema { oid: 16400, old: "s".to_string(), new: "Sx".to_string() };
    assert_eq!(common("s.f(x) + 1", &change)?, "\"Sx\".f(x) + 1");
    assert_eq!(common("'a'::s.mood", &change)?, "'a'::\"Sx\".mood");
    Ok(())
}

#[test]
fn text_search_renames_follow_reg_literals() -> Result<()> {
    let change = NameChange::RegObject {
        regtype: "regconfig",
        old_schema: "public".to_string(),
        old: "c1".to_string(),
        new_schema: "public".to_string(),
        new: "c2".to_string(),
    };
    assert_eq!(common("to_tsvector('c1'::regconfig, 'c1')", &change)?, "to_tsvector('c2'::regconfig, 'c1')");
    assert_eq!(common("'s.c1'::regconfig", &change)?, "'s.c1'::regconfig");
    Ok(())
}

#[test]
fn function_and_type_renames_touch_only_their_positions() -> Result<()> {
    let func = NameChange::Function {
        oid: 16400,
        old_schema: "s".to_string(),
        old: "f".to_string(),
        new_schema: "s".to_string(),
        new: "g".to_string(),
    };
    assert_eq!(common("f(b) + lower(f)", &func)?, "g(b) + lower(f)");
    let ty = NameChange::Type {
        oid: 16401,
        old_schema: "s".to_string(),
        old: "mood".to_string(),
        new_schema: "s".to_string(),
        new: "mood2".to_string(),
    };
    assert_eq!(common("('a'::mood)", &ty)?, "('a'::mood2)");
    assert_eq!(common("(mood = 'a')", &ty)?, "(mood = 'a')");
    assert_eq!(common("s.f() + two.f() + f()", &func)?, "s.g() + two.f() + f()");
    let moved = NameChange::Function {
        oid: 16400,
        old_schema: "a".to_string(),
        old: "f".to_string(),
        new_schema: "b".to_string(),
        new: "f".to_string(),
    };
    assert_eq!(common("a.f() + two.f()", &moved)?, "b.f() + two.f()");
    assert_eq!(common("f() + 1", &moved)?, "b.f() + 1");
    Ok(())
}

#[test]
fn projection_names_follow_aliases_and_column_names() {
    let cast = Expr::Cast {
        kind: sqlparser::ast::CastKind::DoubleColon,
        expr: Box::new(Expr::Identifier(sqlparser::ast::Ident::new("b"))),
        data_type: sqlparser::ast::DataType::Text,
        format: None,
    };
    assert_eq!(expr_output_name(&cast), Some("b".to_string()));
    assert_eq!(expr_output_name(&Expr::Identifier(sqlparser::ast::Ident::new("a"))), Some("a".to_string()));
}

#[test]
fn unmentioned_expression_is_unchanged() -> Result<()> {
    // The fast path returns before any parsing or catalog access for the needle check.
    let change = NameChange::Column { table: 16384, attnum: 2, old: "b".to_string(), new: "bb".to_string() };
    assert!(!mentions("(a > 1)", "b"));
    assert_eq!(common("(a > 1)", &change)?, "(a > 1)");
    Ok(())
}

#[test]
fn stored_query_preserves_syntax_markers() {
    let tables: &[(&str, &[(&str, Oid)])] = &[("t", &[("id", 23), ("v", 23)])];
    let (env, _) = pgarbor_catalog::testing::with_tables(tables).unwrap();
    for sql in [
        "SELECT id FROM t TABLESAMPLE bernoulli (10) REPEATABLE (1)",
        "SELECT id FROM t GROUP BY DISTINCT id",
        "SELECT id FROM t ORDER BY id FETCH FIRST (1) ROWS WITH TIES",
        "SELECT id FROM ONLY t WHERE id BETWEEN SYMMETRIC 1 AND 5",
        "SELECT id FROM t WHERE id OPERATOR(pg_catalog.=) ANY(ARRAY[1, 2])",
        "SELECT ((SELECT 1) UNION (SELECT 2) LIMIT 1)",
        "SELECT '{\"a\":1}' IS JSON OBJECT WITH UNIQUE KEYS",
        "SELECT * FROM ROWS FROM (generate_series(1, 2)) AS rf(x)",
    ] {
        with_binder(&env, sql, |b| {
            let (query, layout) = stored_query(sql)?;
            assert!(layout.is_some(), "expected table_layout for {sql}");
            b.table_layout = layout;
            let bound = bind_subselect(b, &query, &[])?;
            assert_eq!(bound.output.len(), 1, "{sql}");
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
}

#[test]
fn rule_where_condition_preserves_syntax_markers() {
    let tables: &[(&str, &[(&str, Oid)])] = &[("t", &[("id", 23), ("v", 23)])];
    let (env, _) = pgarbor_catalog::testing::with_tables(tables).unwrap();
    let ctx = BindContext {
        env: &env,
        session: BindSession { database: String::new() },
        io_config: pgarbor_types::IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    for cond in [
        "EXISTS (SELECT 1 FROM t TABLESAMPLE bernoulli (10) REPEATABLE (1))",
        "EXISTS (SELECT id FROM t GROUP BY DISTINCT id)",
        "EXISTS (SELECT id FROM t ORDER BY id FETCH FIRST (1) ROWS WITH TIES)",
        "EXISTS (SELECT id FROM ONLY t WHERE id BETWEEN SYMMETRIC 1 AND 5)",
        "EXISTS (SELECT id FROM t WHERE id OPERATOR(pg_catalog.=) ANY(ARRAY[1, 2]))",
        "'{\"a\":1}' IS JSON OBJECT",
    ] {
        let rule_sql = format!("CREATE RULE r AS ON INSERT TO t WHERE {cond} DO INSTEAD NOTHING");
        let raw = parse_one(&rule_sql).unwrap_or_else(|e| panic!("{cond}: {e:?}"));
        crate::binder::dispatch::bind_statement(&raw, &ctx)
            .unwrap_or_else(|e| panic!("{cond}: {e:?}"));
    }
}

#[test]
fn parse_expr_with_markers_roundtrips_expression_markers() {
    let tables: &[(&str, &[(&str, Oid)])] = &[("t", &[("id", 23)])];
    let (env, _) = pgarbor_catalog::testing::with_tables(tables).unwrap();
    for (sql, want_oid) in [
        ("id BETWEEN SYMMETRIC 5 AND 1", 16),
        ("id OPERATOR(pg_catalog.=) ANY(ARRAY[1, 2])", 16),
        ("'{\"a\":1}' IS JSON OBJECT WITH UNIQUE KEYS", 16),
        ("'<a/>'::xml IS DOCUMENT", 16),
        ("JSON_OBJECT('a': 1 WITH UNIQUE KEYS RETURNING jsonb FORMAT JSON)", 3802),
    ] {
        let (ast, markers) = crate::parser::parse_expr_with_markers(sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        assert!(!markers.is_empty(), "expected syntax markers for {sql}");
        with_binder(&env, sql, |b| {
            let bound = b.with_extra_markers(markers, |b| {
                crate::binder::stored::bind_relation_expr(b, &ast, 16384, ExprCtx::check())
            })?;
            assert_eq!(bound.ty.oid, want_oid, "{sql}");
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
}

#[test]
fn from_expr_does_not_shadow_inner_sqljson_or_xml_markers() {
    let (env, _) = pgarbor_catalog::testing::with_tables(&[]).unwrap();
    let ctx = BindContext {
        env: &env,
        session: BindSession { database: String::new() },
        io_config: pgarbor_types::IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    for sql in [
        "SELECT * FROM JSON_VALUE('{\"a\":1}', '$.a')",
        "SELECT * FROM XMLELEMENT(NAME a)",
        "SELECT * FROM JSON_OBJECT('a': 1 WITH UNIQUE KEYS)",
        "SELECT * FROM JSON_QUERY('{\"a\":[1,2]}', '$.a')",
    ] {
        let raw = parse_one(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        crate::binder::dispatch::bind_statement(&raw, &ctx)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
}
