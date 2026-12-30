use super::*;

#[test]
fn quantified_multiplication_reports_wrong_object_type() -> Result<()> {
    use crate::binder::context::{BindContext, BindSession};
    use pgarbor_types::context::IoConfig;

    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let ctx = BindContext {
        env: &env,
        session: BindSession { database: "postgres".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    for (sql, message) in [
        ("SELECT 33 * ANY ('{1,2,3}')", "op ANY/ALL (array) requires operator to yield boolean"),
        ("SELECT 33 * ALL (ARRAY[1])", "op ANY/ALL (array) requires operator to yield boolean"),
        ("SELECT 33 * ANY (44)", "op ANY/ALL (array) requires array on right side"),
    ] {
        let raw = crate::parse_one(sql)?;
        let err = crate::bind(&raw, &ctx).err().expect("quantified multiplication must fail");
        assert_eq!(err.sqlstate, SqlState::WRONG_OBJECT_TYPE, "{sql}");
        assert_eq!(err.message, message, "{sql}");
        assert_eq!(err.position, Some(11), "{sql}");
    }
    Ok(())
}

#[test]
fn pattern_escape_expressions_and_collations() -> Result<()> {
    use crate::binder::context::{BindContext, BindSession};
    use pgarbor_types::context::IoConfig;

    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let ctx = BindContext {
        env: &env,
        session: BindSession { database: "postgres".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    for sql in [
        "SELECT 'a_c'::bytea LIKE 'a$__'::bytea ESCAPE '$'::bytea",
        "SELECT 'a_c' NOT ILIKE 'A#_C' ESCAPE lower('#'::text)",
        "SELECT 'a' SIMILAR TO 'a' ESCAPE NULL::text",
        "SELECT substring('Thomas' FOR 2::bigint)",
    ] {
        crate::bind(&crate::parse_one(sql)?, &ctx)?;
    }
    for sql in [
        r#"SELECT 'a' COLLATE "C" LIKE 'a' COLLATE "POSIX""#,
        r#"SELECT 'a' COLLATE "C" LIKE 'a' ESCAPE ('#' COLLATE "POSIX")"#,
        r#"SELECT 'a' SIMILAR TO ('a' COLLATE "C") ESCAPE ('#' COLLATE "POSIX")"#,
    ] {
        let raw = crate::parse_one(sql)?;
        let err = crate::bind(&raw, &ctx).err().expect("conflicting collations");
        assert_eq!(err.sqlstate, SqlState::COLLATION_MISMATCH, "{sql}");
    }
    Ok(())
}

#[test]
fn binary_spelling_common_operators() {
    assert_eq!(binary_op_name(&BinaryOperator::Plus), Some("+"));
    assert_eq!(binary_op_name(&BinaryOperator::NotEq), Some("<>"));
    assert_eq!(binary_op_name(&BinaryOperator::PGLikeMatch), Some("~~"));
    assert_eq!(binary_op_name(&BinaryOperator::PGILikeMatch), Some("~~*"));
    assert_eq!(binary_op_name(&BinaryOperator::PGNotLikeMatch), Some("!~~"));
    assert_eq!(
        binary_op_name(&BinaryOperator::PGNotILikeMatch),
        Some("!~~*")
    );
    assert_eq!(binary_op_name(&BinaryOperator::Spaceship), None);
    assert_eq!(binary_op_name(&BinaryOperator::Xor), None);
}

#[test]
fn unary_spelling() {
    assert_eq!(unary_op_name(&UnaryOperator::Minus), Some("-"));
    assert_eq!(unary_op_name(&UnaryOperator::PGSquareRoot), Some("|/"));
    assert_eq!(unary_op_name(&UnaryOperator::PGPostfixFactorial), None);
    assert_eq!(unary_op_name(&UnaryOperator::Not), None);
}

#[test]
fn custom_operator_names() {
    assert_eq!(
        custom_operator_name(&["pg_catalog".to_string(), "+".to_string()]),
        "+"
    );
    assert_eq!(
        custom_operator_name(&["myschema".to_string(), "+".to_string()]),
        "myschema.+"
    );
}

/// The operands of the AND/OR chain `sql` parses to, as text.
fn operands(sql: &str, op: BoolOp) -> Vec<String> {
    let e = crate::parser::parse_expr_text(sql).expect("parses");
    let (_, left, right) = connective(&e).expect("a chain");
    connective_operands(left, right, op).iter().map(|e| e.to_string()).collect()
}

#[test]
fn chains_flatten_on_the_left_only() {
    assert_eq!(operands("a and b and c", BoolOp::And), ["a", "b", "c"]);
    assert_eq!(operands("((a and b)) and c", BoolOp::And), ["a", "b", "c"]);
    assert_eq!(operands("a and (b and c)", BoolOp::And), ["a", "(b AND c)"]);
    assert_eq!(operands("a and b or c and d or e", BoolOp::Or), ["a AND b", "c AND d", "e"]);
}

#[test]
fn long_chains_keep_their_operands_in_order() {
    let names: Vec<String> = (0..1000).map(|i| format!("c{i}")).collect();
    assert_eq!(operands(&names.join(" or "), BoolOp::Or), names);
    assert_eq!(operands(&format!("({}) and x", names.join(" and ")), BoolOp::And).len(), 1001);
    assert_eq!(operands(&format!("x and ({})", names.join(" and ")), BoolOp::And).len(), 2);
    // An operand in parentheses stays one, wherever regrouping puts it, unless it is the first.
    for at in [0, 1, 2, 3, 4, 31, 32, 63, 64, 98, 99] {
        let mut names = names[..100].to_vec();
        names[at] = "(x AND y)".into();
        let found = operands(&names.join(" and "), BoolOp::And);
        if at == 0 {
            assert_eq!((found.len(), found[0].as_str(), found[1].as_str()), (101, "x", "y"));
        } else {
            assert_eq!(found, names, "{at}");
        }
    }
}
