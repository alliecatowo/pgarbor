use super::*;
use crate::deparse::{DeparseCtx, TableColumns};
use crate::ir::{
    AccessNeeded, BoundCte, FuncCallExpr, OutputColumn, RangeColumn, SortKey, TargetEntry,
};
use pgarbor_catalog::model::RelKind;
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::{Datum, TypeId};

fn rel_entry(oid: u32, name: &str, cols: &[&str]) -> RangeEntry {
    RangeEntry {
        kind: RangeKind::Relation {
            oid,
            schema: "pg_catalog".to_string(),
            name: name.to_string(),
            rel_kind: RelKind::Table,
            only: false,
            pseudo: None,
            sample: None,
        },
        alias: name.to_string(),
        columns: cols
            .iter()
            .map(|c| RangeColumn {
                name: c.to_string(),
                ty: TypeId::TEXT,
                dropped: false, mark: Default::default()
            })
            .collect(),
        lateral: false,
        visible: true,
        written_alias: false,
        access: AccessNeeded::default(),
    }
}

fn target(expr: BoundExpr, name: &str) -> TargetEntry {
    TargetEntry {
        expr,
        name: name.to_string(),
        junk: false,
        origin: None,
    }
}

fn query_of(sel: BoundSelect, output: &[&str]) -> BoundQuery {
    BoundQuery {
        ctes: Vec::new(),
        body: QueryBody::Select(Box::new(sel)),
        output: output
            .iter()
            .map(|n| OutputColumn {
                name: n.to_string(),
                ty: TypeId::TEXT,
                origin: None,
            })
            .collect(),
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_with_ties: false,
        limit_all: false,
        locking: Vec::new(),
    }
}

#[test]
fn unique_refnames() {
    let rt = vec![rel_entry(1259, "u", &[]), rel_entry(1259, "u", &[])];
    assert_eq!(
        make_names(&rt, |e| e.alias.clone(), &[]),
        vec!["u".to_string(), "u_1".to_string()]
    );
    assert_eq!(
        make_names(&rt[..1], |e| e.alias.clone(), &["u".to_string()]),
        vec!["u_1".to_string()]
    );
}

#[test]
fn direction_defaults() {
    assert_eq!(direction_text(false, false, None), "");
    assert_eq!(direction_text(true, false, None), " DESC NULLS LAST");
    assert_eq!(direction_text(false, true, None), " NULLS FIRST");
}

#[test]
fn viewdef_single_table_bare_names() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let mut sel = BoundSelect::empty();
    sel.range_table
        .push(rel_entry(1259, "pg_class", &["oid", "relname"]));
    sel.from.push(FromItem::Range(1));
    sel.target_list
        .push(target(BoundExpr::column(0, 1, 2, TypeId::TEXT), "relname"));
    let q = query_of(sel, &["relname"]);
    let text = deparse_viewdef(
        &env,
        &q,
        &["relname".to_string()],
        DeparseOptions::default(),
        &pgarbor_types::IoConfig::default(),
    )?;
    assert_eq!(text, " SELECT relname\n   FROM pg_class;");
    Ok(())
}

#[test]
fn inline_query_is_single_line_and_qualified() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let mut sel = BoundSelect::empty();
    sel.range_table
        .push(rel_entry(1259, "pg_class", &["oid", "relname"]));
    sel.from.push(FromItem::Range(1));
    sel.target_list
        .push(target(BoundExpr::column(0, 1, 2, TypeId::TEXT), "relname"));
    let q = query_of(sel, &["relname"]);
    let namer = TableColumns::default();
    let ctx = DeparseCtx {
        env: &env,
        catalog: &env,
        namer: &namer,
        opts: DeparseOptions::default(),
        io: &pgarbor_types::IoConfig::default(),
    };
    assert_eq!(
        deparse_query_inline(&ctx, &q)?,
        "SELECT pg_class.relname FROM pg_class"
    );
    Ok(())
}

#[test]
fn dependencies_relation_columns_and_function_once() -> Result<()> {
    let mut sel = BoundSelect::empty();
    sel.range_table.push(rel_entry(16390, "t", &["a", "b"]));
    sel.from.push(FromItem::Range(1));
    let arg = BoundExpr::column(0, 1, 2, TypeId::TEXT);
    let call = BoundExpr::new(
        ExprKind::FuncCall(Box::new(FuncCallExpr {
            func: 16400,
            name: "f".to_string(),
            args: vec![arg.clone(), arg],
            variadic: false,
            retset: false,
            volatility: Volatility::Immutable,
            strict: false,
            is_cast_call: false,
            sql_extract: false,
            sql_normalize: false,
            sql_at_time_zone: false,
            sql_at_local: false,
            identity_next: false,
            input_collation: 0,
            packed_arg: false, written_args: None,
        })),
        TypeId::TEXT,
    );
    sel.target_list.push(target(call, "f"));
    let q = query_of(sel, &["f"]);
    let (_, env) = pgarbor_catalog::testing::bootstrapped()?;
    let deps = query_dependencies(&env, &q)?;
    let rel = ObjAddr::new(ObjClass::Relation, 16390);
    let col = ObjAddr {
        class: ObjClass::Relation,
        oid: 16390,
        sub_id: 2,
    };
    let func = ObjAddr::new(ObjClass::Proc, 16400);
    assert_eq!(deps.iter().filter(|d| **d == func).count(), 1);
    assert!(deps.contains(&rel));
    assert!(deps.contains(&col));
    assert_eq!(deps.len(), 3);
    Ok(())
}

#[test]
fn dependencies_regclass_constant_names_relation() -> Result<()> {
    // `nextval('s')` binds the sequence as a REGCLASS constant; the view must depend on it
    // (DROP SEQUENCE under RESTRICT is refused by a view using it).
    let (env, oids) = pgarbor_catalog::testing::with_tables(&[("named", &[("a", 23)])])?;
    let oid = oids[0];
    let mut sel = BoundSelect::empty();
    sel.range_table.push(rel_entry(16390, "t", &["a"]));
    sel.from.push(FromItem::Range(1));
    sel.target_list.push(target(BoundExpr::constant(Datum::Oid(oid), TypeId::REGCLASS), "s"));
    let q = query_of(sel, &["s"]);
    let deps = query_dependencies(&env, &q)?;
    assert!(deps.contains(&ObjAddr::new(ObjClass::Relation, oid)));
    Ok(())
}

#[test]
fn viewdef_union_all_arms_are_qualified() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let mut left = BoundSelect::empty();
    left.range_table
        .push(rel_entry(1259, "pg_class", &["oid", "relname"]));
    left.from.push(FromItem::Range(1));
    left.target_list
        .push(target(BoundExpr::column(0, 1, 2, TypeId::TEXT), "relname"));
    let mut right = BoundSelect::empty();
    right
        .range_table
        .push(rel_entry(1247, "pg_type", &["oid", "typname"]));
    right.from.push(FromItem::Range(1));
    right
        .target_list
        .push(target(BoundExpr::column(0, 1, 2, TypeId::TEXT), "relname"));
    let body = QueryBody::SetOp(SetOpBody {
        op: SetOpKind::Union,
        all: true,
        left: Box::new(query_of(left, &["relname"])),
        right: Box::new(query_of(right, &["relname"])),
        types: vec![TypeId::TEXT], collations: Vec::new() });
    let q = BoundQuery {
        ctes: Vec::new(),
        body,
        output: vec![OutputColumn {
            name: "relname".to_string(),
            ty: TypeId::TEXT,
            origin: None,
        }],
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_with_ties: false,
        limit_all: false,
        locking: Vec::new(),
    };
    let text = deparse_viewdef(
        &env,
        &q,
        &["relname".to_string()],
        DeparseOptions::default(),
        &pgarbor_types::IoConfig::default(),
    )?;
    assert_eq!(
        text,
        " SELECT pg_class.relname\n   FROM pg_class\nUNION ALL\n SELECT pg_type.typname AS relname\n   FROM pg_type;"
    );
    Ok(())
}

#[test]
fn viewdef_order_offset_limit() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let mut sel = BoundSelect::empty();
    sel.range_table
        .push(rel_entry(1259, "pg_class", &["oid", "relname"]));
    sel.from.push(FromItem::Range(1));
    sel.target_list
        .push(target(BoundExpr::column(0, 1, 2, TypeId::TEXT), "relname"));
    let mut q = query_of(sel, &["relname"]);
    q.order_by.push(SortKey {
        target_idx: 0,
        descending: true,
        nulls_first: false,
        using_op: None,
    });
    q.offset = Some(BoundExpr::constant(Datum::Int4(1), TypeId::INT4));
    q.limit = Some(BoundExpr::constant(Datum::Int4(3), TypeId::INT4));
    let text = deparse_viewdef(
        &env,
        &q,
        &["relname".to_string()],
        DeparseOptions::default(),
        &pgarbor_types::IoConfig::default(),
    )?;
    assert_eq!(text, " SELECT relname\n   FROM pg_class\n  ORDER BY relname DESC NULLS LAST\n OFFSET 1\n LIMIT 3;");
    Ok(())
}

#[test]
fn viewdef_with_clause_layout() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let mut body = BoundSelect::empty();
    body.target_list.push(target(
        BoundExpr::constant(Datum::Int4(1), TypeId::INT4),
        "a",
    ));
    let cte_query = query_of(body, &["a"]);
    let cte = BoundCte {
        name: "q".to_string(),
        columns: vec![OutputColumn {
            name: "a".to_string(),
            ty: TypeId::INT4,
            origin: None,
        }],
        body: CteBody::Query(std::sync::Arc::new(cte_query)),
        search_cycle: None,
        aliases: 0,
        requires: Vec::new(),
        recursive: false,
        materialized: None,
        ref_count: 1,
    };
    let mut sel = BoundSelect::empty();
    sel.range_table.push(RangeEntry {
        kind: RangeKind::Cte {
            cte_index: 0,
            levels_up: 0,
            recursive_self: false,
            collations: Vec::new(),
            frame: 0,
        },
        alias: "q".to_string(),
        columns: vec![RangeColumn {
            name: "a".to_string(),
            ty: TypeId::INT4,
            dropped: false, mark: Default::default()
        }],
        lateral: false,
        visible: true,
        written_alias: false,
        access: AccessNeeded::default(),
    });
    sel.from.push(FromItem::Range(1));
    sel.target_list
        .push(target(BoundExpr::column(0, 1, 1, TypeId::INT4), "a"));
    let mut q = query_of(sel, &["a"]);
    q.ctes.push(cte);
    let text = deparse_viewdef(&env, &q, &["a".to_string()], DeparseOptions::default(), &pgarbor_types::IoConfig::default())?;
    assert_eq!(
        text,
        " WITH q AS (\n         SELECT 1 AS a\n        )\n SELECT a\n   FROM q;"
    );
    let quoted_cfg = IoConfig { quote_all_identifiers: true, ..IoConfig::default() };
    let quoted = deparse_viewdef(&env, &q, &["a".to_string()], DeparseOptions::default(), &quoted_cfg)?;
    assert_eq!(
        quoted,
        " WITH \"q\" AS (\n         SELECT 1 AS \"a\"\n        )\n SELECT \"a\"\n   FROM \"q\";"
    );
    Ok(())
}

/// PG `set_using_names`: the inputs of a `USING` join keep its names.
#[test]
fn using_join_names_its_inputs_and_others_keep_away() {
    let rt = vec![rel_entry(16400, "a", &["k", "x"]), rel_entry(16401, "b", &["k", "y"]), rel_entry(16402, "c", &["k"])];
    let join = JoinItem {
        kind: JoinKind::Inner,
        left: FromItem::Range(1),
        right: FromItem::Range(2),
        quals: None,
        using: vec![("k".to_string(), BoundExpr::new(ExprKind::Const(Datum::Null), TypeId::TEXT))],
        using_alias: None,
        alias: None,
    };
    let (env, _) = pgarbor_catalog::testing::with_tables(&[]).unwrap();
    let cols = level_column_names(&env, &[FromItem::Join(Box::new(join)), FromItem::Range(3)], &rt);
    // The merged value here is no input column, so a column outside the join keeps away from its name.
    assert_eq!(cols, vec![vec!["k", "x"], vec!["k", "y"], vec!["k_1"]]);
}
