use super::*;
use crate::binder::context::{BindContext, BindSession};
use crate::ir::{BoundValues, RangeColumn};
use crate::source::SourceMap;
use pgarbor_catalog::testing;
use pgarbor_types::context::IoConfig;

fn values_entry(alias: &str, cols: &[(&str, bool)]) -> RangeEntry {
    RangeEntry {
        kind: RangeKind::Values { values: BoundValues { rows: Vec::new(), types: Vec::new() } },
        alias: alias.to_string(),
        columns: cols
            .iter()
            .map(|(n, dropped)| RangeColumn { name: n.to_string(), ty: TypeId::INT4, dropped: *dropped, mark: Default::default() })
            .collect(),
        lateral: false,
        visible: true,
        written_alias: false,
        access: AccessNeeded::default(),
    }
}

/// Range entry of `alias` with `cols`, visible by name and by column.
fn add_table(b: &mut Binder, alias: &str, cols: &[(&str, bool)]) -> u32 {
    let idx = add_range_entry(b, values_entry(alias, cols)).unwrap();
    add_namespace_for_range(b, idx, true, true).unwrap();
    idx
}

fn q(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|s| s.to_string()).collect()
}

fn with_binder<T>(f: impl FnOnce(&mut Binder) -> T) -> T {
    let (_kv, env) = testing::bootstrapped().unwrap();
    let src = SourceMap::new("");
    let ctx = BindContext {
        env: &env,
        session: BindSession { database: "postgres".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let mut b = Binder::new(&ctx, &src);
    b.scopes.push(QueryScope::new(ScopeKind::Select));
    f(&mut b)
}

#[test]
fn ambiguous_unqualified_column_is_42702() {
    with_binder(|b| {
        add_table(b, "t1", &[("a", false)]);
        add_table(b, "t2", &[("a", false)]);
        let e = resolve_column(b, &[], "a", Some(8), true).unwrap_err();
        assert_eq!(e.sqlstate, SqlState::AMBIGUOUS_COLUMN);
        assert_eq!(e.message, "column reference \"a\" is ambiguous");
        assert_eq!(e.position, Some(8));
    });
}

#[test]
fn unqualified_column_resolves_to_column_ref() {
    with_binder(|b| {
        add_table(b, "t1", &[("a", false), ("b", false)]);
        let r = resolve_column(b, &[], "b", None, true).unwrap().unwrap();
        assert_eq!(r.levels_up, 0);
        let ExprKind::Column(c) = r.expr.kind else { panic!("expected a column reference") };
        assert_eq!((c.levels_up, c.rt_index, c.attnum), (0, 1, 2));
    });
}

#[test]
fn missing_qualified_column_and_table() {
    with_binder(|b| {
        add_table(b, "t1", &[("a", false)]);
        let e = resolve_column(b, &q(&["t1"]), "zz", Some(4), true).unwrap_err();
        assert_eq!(e.sqlstate, SqlState::UNDEFINED_COLUMN);
        assert_eq!(e.message, "column t1.zz does not exist");
        assert_eq!(e.position, Some(4));
        let e = resolve_column(b, &q(&["nope"]), "a", None, true).unwrap_err();
        assert_eq!(e.sqlstate, SqlState::UNDEFINED_TABLE);
        assert_eq!(e.message, "missing FROM-clause entry for table \"nope\"");
        assert_eq!(resolve_column(b, &q(&["nope"]), "a", None, false).unwrap(), None);
    });
}

#[test]
fn unknown_unqualified_column_and_fuzzy_hint() {
    with_binder(|b| {
        add_table(b, "t", &[("abc", false)]);
        let e = resolve_column(b, &[], "abd", None, true).unwrap_err();
        assert_eq!(e.message, "column \"abd\" does not exist");
        assert_eq!(e.hint.as_deref(), Some("Perhaps you meant to reference the column \"t.abc\"."));
        let e = resolve_column(b, &[], "zz", None, true).unwrap_err();
        assert_eq!(e.message, "column \"zz\" does not exist");
        assert!(e.hint.is_none());
    });
}

#[test]
fn correlated_reference_has_levels_up_one() {
    with_binder(|b| {
        add_table(b, "t1", &[("a", false)]);
        b.scopes.push(QueryScope::new(ScopeKind::Select));
        add_table(b, "t2", &[("b", false)]);
        let r = resolve_column(b, &[], "a", None, true).unwrap().unwrap();
        assert_eq!(r.levels_up, 1);
        let ExprKind::Column(c) = r.expr.kind else { panic!("expected a column reference") };
        assert_eq!((c.levels_up, c.rt_index, c.attnum), (1, 1, 1));
        assert!(b.scopes[0].range_table[0].access.select_cols.contains(&1));
    });
}

#[test]
fn star_expansion_skips_dropped_columns_in_order() {
    with_binder(|b| {
        add_table(b, "t", &[("a", false), ("b", true), ("c", false)]);
        let out = expand_star(b, None, None).unwrap();
        let names: Vec<&str> = out.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, vec!["a", "c"]);
        let qn = QualName::simple("t");
        let out = expand_star(b, Some(&qn), None).unwrap();
        let names: Vec<&str> = out.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, vec!["a", "c"]);
    });
}

#[test]
fn star_without_from_is_42601() {
    with_binder(|b| {
        let e = expand_star(b, None, Some(8)).unwrap_err();
        assert_eq!(e.sqlstate, SqlState::SYNTAX_ERROR);
        assert_eq!(e.message, "SELECT * with no tables specified is not valid");
    });
}

#[test]
fn whole_row_reference_has_attnum_zero() {
    with_binder(|b| {
        add_table(b, "t", &[("a", false)]);
        let r = resolve_column(b, &[], "t", None, true).unwrap().unwrap();
        assert_eq!(r.expr.ty.oid, pgarbor_types::oids::RECORD);
        let ExprKind::Column(c) = r.expr.kind else { panic!("expected a column reference") };
        assert_eq!((c.rt_index, c.attnum), (1, 0));
    });
}

#[test]
fn excluded_relation_may_share_the_target_name_and_makes_references_ambiguous() {
    // PG adds the ON CONFLICT `excluded` relation without checkNameSpaceConflicts (insert_conflict).
    with_binder(|b| {
        add_table(b, "excluded", &[("a", false)]);
        let idx = add_range_entry(b, values_entry("excluded", &[("b", false)])).unwrap();
        add_namespace_item(b, idx, true, true, false).unwrap();
        let e = find_rel_item(b, None, "excluded", None).unwrap_err();
        assert_eq!(e.sqlstate, AMBIGUOUS_ALIAS);
        assert_eq!(e.message, "table reference \"excluded\" is ambiguous");
    });
}

#[test]
fn duplicate_visible_alias_is_42712() {
    with_binder(|b| {
        add_table(b, "t", &[("a", false)]);
        let idx = add_range_entry(b, values_entry("t", &[("b", false)])).unwrap();
        let e = add_namespace_for_range(b, idx, true, true).unwrap_err();
        assert_eq!(e.sqlstate, SqlState::DUPLICATE_ALIAS);
        assert_eq!(e.message, "table name \"t\" specified more than once");
    });
}

#[test]
fn levenshtein_matches_textbook_value() {
    assert_eq!(levenshtein("kitten", "sitting"), 3);
    assert_eq!(levenshtein("", "abc"), 3);
    assert_eq!(levenshtein("abc", "abc"), 0);
}

#[test]
fn expand_star_allows_same_db_and_formats_cross_db_with_star() {
    with_binder(|b| {
        add_table(b, "t", &[("a", false)]);
        let same = QualName {
            catalog: Some(b.ctx.session.database.clone()),
            schema: None,
            name: "t".to_string(),
            pos: None,
        };
        let cols = expand_star(b, Some(&same), None).expect("same-db 3-part star must succeed");
        assert_eq!(cols.len(), 1);
        assert_eq!(cols[0].0, "a");

        let other = QualName {
            catalog: Some("otherdb".to_string()),
            schema: Some("s".to_string()),
            name: "t".to_string(),
            pos: None,
        };
        let err = expand_star(b, Some(&other), None).expect_err("cross-db star must fail");
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert_eq!(err.message, "cross-database references are not implemented: otherdb.s.t.*");
    });
}

#[test]
fn shift_levels_respects_sublink_depth_and_node_kinds() {
    use crate::ir::{
        Aggref, BoundQuery, BoundSelect, GroupingExpr, QueryBody, SqlValueOp, SubLink, SubLinkKind, TargetEntry,
    };
    use pgarbor_types::catalog_data::AggKind;
    use std::sync::Arc;

    let inner_col = BoundExpr::column(0, 1, 1, TypeId::INT4);
    let outer_col = BoundExpr::column(1, 2, 3, TypeId::INT4);
    let lost_inner = BoundExpr::new(
        ExprKind::SqlValue(SqlValueOp::LostColumn {
            rt_index: 1,
            levels_up: 0,
            attnum: 2,
            has: None,
            expected: TypeId::INT4.oid,
        }),
        TypeId::INT4,
    );
    let lost_outer = BoundExpr::new(
        ExprKind::SqlValue(SqlValueOp::LostColumn {
            rt_index: 2,
            levels_up: 1,
            attnum: 2,
            has: None,
            expected: TypeId::INT4.oid,
        }),
        TypeId::INT4,
    );
    let agg_inner = BoundExpr::new(
        ExprKind::Aggref(Box::new(Aggref {
            agg: 0,
            name: "count".to_string(),
            args: Vec::new(),
            direct_args: Vec::new(),
            kind: AggKind::Normal,
            distinct: false,
            filter: None,
            order_by: Vec::new(),
            star: true,
            variadic: false,
            levels_up: 0,
        })),
        TypeId::INT8,
    );
    let agg_outer = BoundExpr::new(
        ExprKind::Aggref(Box::new(Aggref {
            agg: 0,
            name: "count".to_string(),
            args: Vec::new(),
            direct_args: Vec::new(),
            kind: AggKind::Normal,
            distinct: false,
            filter: None,
            order_by: Vec::new(),
            star: true,
            variadic: false,
            levels_up: 1,
        })),
        TypeId::INT8,
    );
    let grp_inner = BoundExpr::new(
        ExprKind::Grouping(Box::new(GroupingExpr {
            args: Vec::new(),
            exprs: Vec::new(),
            mask_slot: None,
            levels_up: 0,
        })),
        TypeId::INT4,
    );
    let grp_outer = BoundExpr::new(
        ExprKind::Grouping(Box::new(GroupingExpr {
            args: Vec::new(),
            exprs: Vec::new(),
            mask_slot: None,
            levels_up: 1,
        })),
        TypeId::INT4,
    );

    let mut sel = BoundSelect::empty();
    sel.target_list = vec![inner_col, outer_col, lost_inner, lost_outer, agg_inner, agg_outer, grp_inner, grp_outer]
        .into_iter()
        .map(|expr| TargetEntry { expr, name: "c".to_string(), junk: false, origin: None })
        .collect();
    let sub = BoundQuery {
        ctes: Vec::new(),
        body: QueryBody::Select(Box::new(sel)),
        output: Vec::new(),
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_with_ties: false,
        limit_all: false,
        locking: Vec::new(),
    };
    let expr = BoundExpr::new(
        ExprKind::SubLink(Box::new(SubLink {
            kind: SubLinkKind::Exists,
            test: Some(Box::new(BoundExpr::column(0, 9, 4, TypeId::INT4))),
            ops: Vec::new(),
            eq_ops: Vec::new(),
            subquery: Arc::new(sub),
        })),
        TypeId::BOOL,
    );

    assert_eq!(shift_levels(expr.clone(), 0).unwrap(), expr);

    let shifted = shift_levels(expr, 2).unwrap();
    let ExprKind::SubLink(link) = shifted.kind else { panic!("expected sublink") };
    let test = link.test.expect("expected test expr");
    let ExprKind::Column(tc) = test.kind else { panic!("expected column in testexpr") };
    assert_eq!(tc.levels_up, 2);

    let QueryBody::Select(sel) = &link.subquery.body else { panic!("expected select") };
    let cols: Vec<_> = sel.target_list.iter().map(|t| &t.expr.kind).collect();
    assert!(matches!(cols[0], ExprKind::Column(c) if c.levels_up == 0));
    assert!(matches!(cols[1], ExprKind::Column(c) if c.levels_up == 3));
    assert!(matches!(cols[2], ExprKind::SqlValue(SqlValueOp::LostColumn { levels_up: 0, .. })));
    assert!(matches!(cols[3], ExprKind::SqlValue(SqlValueOp::LostColumn { levels_up: 3, .. })));
    assert!(matches!(cols[4], ExprKind::Aggref(a) if a.levels_up == 0));
    assert!(matches!(cols[5], ExprKind::Aggref(a) if a.levels_up == 3));
    assert!(matches!(cols[6], ExprKind::Grouping(g) if g.levels_up == 0));
    assert!(matches!(cols[7], ExprKind::Grouping(g) if g.levels_up == 3));
}

#[test]
fn nested_updatable_view_dml_with_inner_subquery_col_shifts_levels() {
    use crate::binder::dispatch::bind_statement;
    use crate::ir::BoundStatement;
    use pgarbor_catalog::builtin;
    use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec, ViewSpec};
    use pgarbor_catalog::model::{Persistence, RelKind, StoredExpr};

    let stored = |sql: &str| StoredExpr {
        sql: sql.into(),
        depends_on: Vec::new(),
        generated_aliases: Vec::new(),
        bound: None,
        casts: Vec::new(),
        xml_names: Vec::new(),
        shapes: Vec::new(),
        null_const: false,
    };
    let table_spec = |name: &str, cols: Vec<ColumnSpec>| CreateTableSpec {
        namespace: builtin::PUBLIC_NAMESPACE,
        name: name.into(),
        owner: 10,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: cols,
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: Default::default(),
    };
    let view_spec = |name: &str, sql: &str, cols: Vec<ColumnSpec>| ViewSpec {
        namespace: builtin::PUBLIC_NAMESPACE,
        name: name.into(),
        owner: 10,
        columns: cols,
        query: stored(sql),
        or_replace: false,
        materialized: false,
        access_method: None,
        tablespace: None,
        populated: true,
        options: Vec::new(),
        check_option: None,
        if_not_exists: false,
    };

    let (mut kv, env) = testing::bootstrapped().expect("bootstrap");
    let (_, env) = testing::run(&mut kv, &env, |txn| {
        txn.create_table(&table_spec("t", vec![ColumnSpec::new("id", TypeId::INT4), ColumnSpec::new("x", TypeId::INT4)]))?;
        txn.create_table(&table_spec("u", vec![ColumnSpec::new("k", TypeId::INT4)]))?;
        txn.create_view(&view_spec(
            "v1",
            "SELECT id, (SELECT u.k FROM public.u WHERE u.k = t.x) AS s FROM public.t",
            vec![ColumnSpec::new("id", TypeId::INT4), ColumnSpec::new("s", TypeId::INT4)],
        ))?;
        txn.create_view(&view_spec(
            "v2",
            "SELECT id FROM public.v1 WHERE EXISTS (SELECT 1 FROM public.u WHERE u.k = v1.s)",
            vec![ColumnSpec::new("id", TypeId::INT4)],
        ))?;
        Ok(())
    })
    .expect("setup");

    let sql = "DELETE FROM public.v2 WHERE id = 1";
    let stmt = crate::parser::parse_one(sql).expect("parse");
    let ctx = BindContext {
        env: &env,
        session: BindSession { database: "postgres".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let bound = bind_statement(&stmt, &ctx).expect("nested view with inner subquery column must bind").statement;
    let BoundStatement::Delete(del) = bound else { panic!("expected DELETE") };
    let mut col_levels = Vec::new();
    let mut qual = del.where_.expect("view qual must be merged into DELETE WHERE");
    crate::binder::rule_walk::walk_expr(&mut qual, 0, &mut |e, d| {
        if let ExprKind::Column(c) = &e.kind {
            col_levels.push((d, c.levels_up, c.rt_index, c.attnum));
        }
        Ok(false)
    })
    .expect("walk");
    // Inside the inner scalar subquery (depth 2): u.k stays local (levels_up=0), t.x shifts to levels_up=2.
    assert!(col_levels.contains(&(2, 0, 1, 1)), "inner u.k must stay local: {col_levels:?}");
    assert!(col_levels.contains(&(2, 2, 1, 2)), "outer t.x must shift to depth 2: {col_levels:?}");
}
