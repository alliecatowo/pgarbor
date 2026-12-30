//! Unit tests for `expr_misc`.

use super::*;
use pgarbor_types::{Datum, registry};


    #[test]
    fn collation_for_formats_names_and_untyped_literals() -> Result<()> {
        use crate::binder::context::{BindContext, BindSession};
        use crate::ir::BoundStatement;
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
        let raw = crate::parse_one(
            r#"SELECT COLLATION FOR (NULL::text), COLLATION FOR ('a' COLLATE "C"), COLLATION FOR ('a')"#,
        )?;
        let BoundStatement::Query(query) = crate::bind(&raw, &ctx)?.statement else {
            unreachable!("expected a query");
        };
        let targets = &query.as_select().expect("expected SELECT").target_list;
        // The call reads its collation when it runs, so the binder records the input collation of each call:
        // the default collation, "C", and none for an untyped literal (PostgreSQL 18.6 gives "default", "C", NULL).
        let input = |i: usize| match &targets[i].expr.kind {
            ExprKind::FuncCall(f) if f.func == PG_COLLATION_FOR => Some(f.input_collation),
            _ => None,
        };
        assert_eq!(input(0), Some(oids::DEFAULT_COLLATION));
        assert_eq!(input(1), Some(oids::C_COLLATION));
        assert_eq!(input(2), Some(0));
        Ok(())
    }

    fn int4_const(v: i32) -> BoundExpr {
        BoundExpr::constant(Datum::Int4(v), TypeId::INT4)
    }

    fn array_of(n: usize, multidims: bool) -> BoundExpr {
        let elements: Vec<BoundExpr> = (0..n).map(|i| int4_const(i as i32)).collect();
        BoundExpr::new(
            ExprKind::Array(Box::new(ArrayExpr { elements, elem_type: oids::INT4, multidims })),
            TypeId::of(1007),
        )
    }

    #[test]
    fn case_conflict_points_to_first_incompatible_result() {
        let env = registry::builtin_env();
        let results = [
            BoundArg::new(BoundExpr::null(TypeId::of(oids::UNKNOWN)), Some(41)),
            BoundArg::new(int4_const(1), Some(12)),
            BoundArg::new(int4_const(2), Some(23)),
            BoundArg::new(array_of(1, false), Some(34)),
        ];
        assert_eq!(case_mismatch_position(env, &results[..3]), None);
        assert_eq!(case_mismatch_position(env, &results), Some(34));
        let reversed = [BoundArg::new(array_of(1, false), Some(35)), BoundArg::new(int4_const(1), Some(28))];
        assert_eq!(case_mismatch_position(env, &reversed), Some(28));
    }

    #[test]
    fn the_uncast_empty_array_is_the_one_located() {
        let src = SourceMap::new("SELECT ARRAY[]::int[], CAST(ARRAY[] AS int[]), ARRAY[]");
        assert_eq!(uncast_empty_array_pos(&src), Some(48));
    }

    #[test]
    fn empty_array_is_42p18_with_cast_hint() {
        let e = empty_array_error(Some(8));
        assert_eq!(e.sqlstate.code(), "42P18");
        assert_eq!(e.message, "cannot determine type of empty array");
        assert_eq!(e.position, Some(8));
        assert_eq!(
            e.hint.as_deref(),
            Some("Explicitly cast to the desired type, for example ARRAY[]::integer[].")
        );
    }

    #[test]
    fn sibling_dims_accepts_equal_and_rejects_different_lengths() {
        let same = [array_of(2, false), array_of(2, false)];
        assert_eq!(sibling_dims(&same, None).ok().flatten(), Some(vec![2]));

        let different = [array_of(2, false), array_of(1, false)];
        match sibling_dims(&different, None) {
            Err(e) => assert_eq!(e.sqlstate.code(), "2202E"),
            Ok(_) => panic!("mismatched sub-array dimensions must be rejected"),
        }
    }

    #[test]
    fn sibling_dims_skips_unknown_siblings() {
        let mixed = [array_of(3, false), int4_const(7)];
        assert_eq!(sibling_dims(&mixed, None).ok().flatten(), Some(vec![3]));
    }

    #[test]
    fn interval_field_qualifiers_map_to_sqlparser_forms() {
        assert!(matches!(interval_fields(None, None, None), Ok(None)));
        assert!(matches!(
            interval_fields(Some(&DateTimeField::Day), None, None),
            Ok(Some(IntervalFields::Day))
        ));
        assert!(matches!(
            interval_fields(Some(&DateTimeField::Year), Some(&DateTimeField::Month), None),
            Ok(Some(IntervalFields::YearToMonth))
        ));
        assert!(matches!(
            interval_fields(Some(&DateTimeField::Hour), Some(&DateTimeField::Second), None),
            Ok(Some(IntervalFields::HourToSecond))
        ));
        // YEAR TO DAY is not a PostgreSQL interval qualifier.
        assert!(interval_fields(Some(&DateTimeField::Year), Some(&DateTimeField::Day), None).is_err());
    }

    #[test]
    fn interval_second_precision_binds_as_fractional_precision() -> Result<()> {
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
        // PG gram.y `SECOND_P '(' Iconst ')'`: `(2)` is the fractional-seconds precision, not unsupported.
        for sql in ["SELECT interval '1.234' second(2)", "SELECT interval '1 2:03:04.5678' day to second(2)"] {
            let raw = crate::parse_one(sql)?;
            crate::bind(&raw, &ctx)?;
        }
        Ok(())
    }

    #[test]
    fn row_fields_are_numbered_from_one() {
        assert_eq!(super::access::field_number(0).ok(), Some(1));
        assert_eq!(super::access::field_number(1).ok(), Some(2));
    }
