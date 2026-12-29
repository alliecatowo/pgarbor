use super::*;

fn sets(list: &[&[usize]]) -> Vec<Vec<usize>> {
    list.iter().map(|s| s.to_vec()).collect()
}

#[test]
fn rollup_is_descending_prefixes() {
    let units = vec![vec![0], vec![1]];
    assert_eq!(rollup_alternatives(&units), sets(&[&[0, 1], &[0], &[]]));
}

#[test]
fn rollup_keeps_parenthesized_units_together() {
    let units = vec![vec![0, 1], vec![2]];
    assert_eq!(rollup_alternatives(&units), sets(&[&[0, 1, 2], &[0, 1], &[]]));
}

#[test]
fn cube_is_binary_counting_order() {
    let units = vec![vec![0], vec![1]];
    assert_eq!(cube_alternatives(&units), sets(&[&[], &[0], &[1], &[0, 1]]));
}

#[test]
fn product_later_items_vary_fastest() -> Result<()> {
    let items = vec![sets(&[&[0], &[]]), sets(&[&[1], &[1, 2]])];
    assert_eq!(product(items)?, sets(&[&[0, 1], &[0, 1, 2], &[1], &[1, 2]]));
    Ok(())
}

#[test]
fn product_dedupes_within_a_set_but_keeps_set_count() -> Result<()> {
    let items = vec![sets(&[&[0]]), sets(&[&[0], &[0]])];
    assert_eq!(product(items)?, sets(&[&[0], &[0]]));
    Ok(())
}

#[test]
fn product_over_limit_is_too_many_sets() {
    // 65 x 65 = 4225 sets, one more than the 4096 limit.
    let wide: Vec<Vec<usize>> = (0..65).map(|i| vec![i]).collect();
    assert!(product(vec![wide.clone(), wide]).is_err());
}

#[test]
fn empty_group_by_item_is_one_empty_set() -> Result<()> {
    assert_eq!(product(vec![vec![Vec::new()]])?, sets(&[&[]]));
    Ok(())
}

#[test]
fn system_column_names() {
    assert_eq!(system_attr_name(-1), "ctid");
    assert_eq!(system_attr_name(-6), "tableoid");
}

// ---- end-to-end rules: need the parser and the select binder (SQL-01, SQL-04, SQL-10, SQL-16) ----

fn bind_query_sql(sql: &str) -> Result<BoundQuery> {
    use crate::ir::BoundStatement;
    use crate::{bind, parse, BindContext, BindSession};
    use pgarbor_types::context::IoConfig;

    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let parsed = parse(sql)?;
    let stmt = match parsed.first() {
        Some(stmt) => stmt,
        None => return Err(PgError::internal("test statement missing")),
    };
    let ctx = BindContext {
        env: &env,
        session: BindSession { database: "pgarbor".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    match bind(stmt, &ctx)?.statement {
        BoundStatement::Query(q) => Ok(*q),
        _ => Err(PgError::internal("test statement is not a query")),
    }
}

#[test]
fn group_by_position_out_of_range_is_42p10() {
    match bind_query_sql("select 1 group by 5") {
        Err(e) => assert_eq!(e.message, "GROUP BY position 5 is not in select list"),
        Ok(_) => panic!("expected 42P10"),
    }
}

#[test]
fn aggregate_in_group_by_ordinal_is_42803() {
    assert!(bind_query_sql("select count(*) group by 1").is_err());
}

#[test]
fn empty_grouping_set_is_single_empty_set() -> Result<()> {
    let q = bind_query_sql("select 1 group by ()")?;
    match &q.body {
        QueryBody::Select(sel) => {
            assert!(sel.group_by.exprs.is_empty());
            assert_eq!(sel.group_by.sets, Some(vec![Vec::new()]));
        }
        _ => return Err(PgError::internal("expected a select body")),
    }
    Ok(())
}

#[test]
fn rollup_ordinals_expand_to_prefix_sets() -> Result<()> {
    let q = bind_query_sql("select 1, 2 group by rollup(1, 2)")?;
    match &q.body {
        QueryBody::Select(sel) => {
            assert_eq!(sel.group_by.exprs, vec![0, 1]);
            assert_eq!(sel.group_by.sets, Some(sets(&[&[0, 1], &[0], &[]])));
        }
        _ => return Err(PgError::internal("expected a select body")),
    }
    Ok(())
}
