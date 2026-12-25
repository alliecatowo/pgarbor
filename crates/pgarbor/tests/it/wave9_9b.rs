//! Targeted integration tests for Wave 9 Lane 9B:
//! aggregates.out hunks 2655 (`test_rank`), 2761 (`least_agg` / `cleast_agg` VARIADIC),
//! and 2882 (`my_avg(distinct one), my_sum(one)` presorted notice order).
use crate::support;
use pgarbor::{Database, StatementResult};
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn user_defined_hypothetical_variadic_rank() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "create aggregate my_rank(VARIADIC \"any\" ORDER BY VARIADIC \"any\") (
            stype = internal,
            sfunc = ordered_set_transition_multi,
            finalfunc = rank_final,
            finalfunc_extra = true,
            hypothetical
        );
        alter aggregate my_rank(VARIADIC \"any\" ORDER BY VARIADIC \"any\") rename to test_rank;",
    );

    assert_eq!(
        rows(
            &mut s,
            "select test_rank(3) within group (order by x) from (values (1),(1),(2),(2),(3),(3),(4)) v(x)"
        ),
        vec![vec![Datum::Int8(5)]]
    );

    assert_eq!(
        rows(
            &mut s,
            "select test_rank(3, 'b') within group (order by x, y)
             from (values (1, 'a'), (3, 'a'), (3, 'b'), (3, 'c')) v(x, y)"
        ),
        vec![vec![Datum::Int8(3)]]
    );

    assert_eq!(
        rows(
            &mut s,
            "select test_rank(3.0) within group (order by x) from (values (1),(2),(3),(4)) v(x)"
        ),
        vec![vec![Datum::Int8(3)]]
    );

    let err = s
        .simple_query("select test_rank(3, 4) within group (order by x) from (values (1),(2)) v(x)")
        .unwrap_err();
    assert_eq!(err.sqlstate.code(), "42883");
    assert!(
        err.hint.as_deref().unwrap_or("").contains("number of hypothetical direct arguments (here 2) must match the number of ordering columns (here 1)"),
        "unexpected hint: {:?}",
        err.hint
    );

    let over_err = s
        .simple_query("select test_rank(3) within group (order by x) over () from (values (1),(2)) v(x)")
        .unwrap_err();
    assert_eq!(over_err.sqlstate.code(), "0A000");
    assert_eq!(over_err.message, "OVER is not supported for ordered-set aggregate test_rank");
}

#[test]
fn variadic_polymorphic_aggregates_least_and_cleast() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "create table int8_tbl (q1 int8, q2 int8);
         insert into int8_tbl values
            (123, 456),
            (123, 4567890123456789),
            (4567890123456789, 123),
            (4567890123456789, 4567890123456789),
            (4567890123456789, -4567890123456789);
         create table int4_tbl (f1 int4);
         insert into int4_tbl values (0), (123456), (-123456), (2147483647), (-2147483647);

         create function least_accum(anyelement, variadic anyarray)
         returns anyelement language sql as
           'select least($1, min($2[i])) from generate_subscripts($2,1) g(i)';
         create aggregate least_agg(variadic items anyarray) (
           stype = anyelement, sfunc = least_accum
         );

         create function cleast_accum(anycompatible, variadic anycompatiblearray)
         returns anycompatible language sql as
           'select least($1, min($2[i])) from generate_subscripts($2,1) g(i)';
         create aggregate cleast_agg(variadic items anycompatiblearray) (
           stype = anycompatible, sfunc = cleast_accum
         );",
    );

    assert_eq!(
        rows(&mut s, "select least_agg(q1, q2) from int8_tbl"),
        vec![vec![Datum::Int8(-4567890123456789)]]
    );
    assert_eq!(
        rows(&mut s, "select least_agg(variadic array[q1, q2]) from int8_tbl"),
        vec![vec![Datum::Int8(-4567890123456789)]]
    );
    assert_eq!(
        rows(&mut s, "select cleast_agg(q1, q2) from int8_tbl"),
        vec![vec![Datum::Int8(-4567890123456789)]]
    );
    assert_eq!(
        rows(&mut s, "select cleast_agg(4.5, f1)::text from int4_tbl"),
        vec![vec![Datum::Text("-2147483647".to_string())]]
    );
    assert_eq!(
        rows(&mut s, "select cleast_agg(variadic array[4.5, f1])::text from int4_tbl"),
        vec![vec![Datum::Text("-2147483647".to_string())]]
    );
    assert_eq!(
        rows(&mut s, "select pg_typeof(cleast_agg(variadic array[4.5, f1]))::text from int4_tbl"),
        vec![vec![Datum::Text("numeric".to_string())]]
    );
    assert_eq!(
        rows(&mut s, "select pg_typeof(cleast_agg(4.5, f1))::text from int4_tbl"),
        vec![vec![Datum::Text("numeric".to_string())]]
    );
}

#[test]
fn distinct_and_plain_user_agg_notice_order_matches_pg187() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "create type avg_state as (total bigint, count bigint);
         create or replace function avg_transfn(state avg_state, n int) returns avg_state as $$
         declare new_state avg_state;
         begin
           raise notice 'avg_transfn called with %', n;
           if state is null then
             if n is not null then
               new_state.total := n;
               new_state.count := 1;
               return new_state;
             end if;
             return null;
           elsif n is not null then
             state.total := state.total + n;
             state.count := state.count + 1;
             return state;
           end if;
           return null;
         end
         $$ language plpgsql;
         create function avg_finalfn(state avg_state) returns int4 as $$
         begin
           if state is null then return null; else return state.total / state.count; end if;
         end
         $$ language plpgsql;
         create function sum_finalfn(state avg_state) returns int4 as $$
         begin
           if state is null then return null; else return state.total; end if;
         end
         $$ language plpgsql;
         create aggregate my_avg(int4) (stype = avg_state, sfunc = avg_transfn, finalfunc = avg_finalfn);
         create aggregate my_sum(int4) (stype = avg_state, sfunc = avg_transfn, finalfunc = sum_finalfn);",
    );

    let out = s
        .simple_query("select my_avg(distinct one), my_sum(one) from (values(1),(3)) t(one)")
        .unwrap();
    let notices: Vec<String> = out.iter().flat_map(|o| &o.notices).map(|n| n.message.clone()).collect();
    assert_eq!(
        notices,
        vec![
            "avg_transfn called with 1",
            "avg_transfn called with 1",
            "avg_transfn called with 3",
            "avg_transfn called with 3",
        ]
    );
    let StatementResult::Rows { rows: got, .. } = &out[0].result else {
        panic!("expected rows");
    };
    assert_eq!(got, &vec![vec![Datum::Int4(2), Datum::Int4(4)]]);

    let shared = s
        .simple_query("select my_avg(distinct one), my_sum(distinct one) from (values(1),(3),(1)) t(one)")
        .unwrap();
    let shared_notices: Vec<String> = shared.iter().flat_map(|o| &o.notices).map(|n| n.message.clone()).collect();
    assert_eq!(
        shared_notices,
        vec!["avg_transfn called with 1", "avg_transfn called with 3"]
    );
    let StatementResult::Rows { rows: shared_got, .. } = &shared[0].result else {
        panic!("expected rows");
    };
    assert_eq!(shared_got, &vec![vec![Datum::Int4(2), Datum::Int4(4)]]);
}
