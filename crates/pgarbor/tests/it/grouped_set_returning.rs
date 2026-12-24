//! Above the grouping, a set-returning call inside a grouping expression is read from the grouped value and never
//! expanded again (rows and plan shapes of PostgreSQL 18.7).

use pgarbor::{Database, SessionOptions, StatementResult};
use pgarbor_types::Datum;

/// Query, rows (a null is empty), and the plan's lines without keys and indentation.
const CASES: &[(&str, &str, &[&str])] = &[
    (
        "select (generate_series(1,2)+0)*1 as x, count(*) from g group by generate_series(1,2)+0 order by 1",
        "1|2 2|2",
        &["Sort", "HashAggregate", "Result", "ProjectSet", "Seq Scan on g"],
    ),
    (
        "select generate_series(1,2) as x, count(*) from g group by generate_series(1,2) order by 1",
        "1|2 2|2",
        &["Sort", "HashAggregate", "ProjectSet", "Seq Scan on g"],
    ),
    (
        "select generate_series(1,2)*10 as x, count(*) from g group by generate_series(1,2) order by 1",
        "10|2 20|2",
        &["Sort", "HashAggregate", "ProjectSet", "Seq Scan on g"],
    ),
    (
        "select generate_series(1,2)+0 as x, generate_series(1,3)+0 as y, count(*) from g group by 1,2 order by 1,2",
        "1|1|2 2|2|2 |3|2",
        &["Sort", "HashAggregate", "Result", "ProjectSet", "Seq Scan on g"],
    ),
    (
        "select (generate_series(1,2)+0)*1 as x, generate_series(1,3) as y, count(*) from g group by generate_series(1,2)+0 order by 1,2",
        "1|1|2 1|2|2 1|3|2 2|1|2 2|2|2 2|3|2",
        &["Sort", "ProjectSet", "HashAggregate", "Result", "ProjectSet", "Seq Scan on g"],
    ),
    (
        "select generate_series(1,3) as y, count(*) from g group by generate_series(1,2)+0, a order by 1,2",
        "1|1 1|1 1|1 1|1 2|1 2|1 2|1 2|1 3|1 3|1 3|1 3|1",
        &["Sort", "ProjectSet", "HashAggregate", "Result", "ProjectSet", "Seq Scan on g"],
    ),
    (
        "select generate_series(1,2)+0 as x, (generate_series(1,2)+0)*10 as y, count(*) from g group by generate_series(1,2)+0 order by 1",
        "1|10|2 2|20|2",
        &["Sort", "HashAggregate", "Result", "ProjectSet", "Seq Scan on g"],
    ),
    (
        "select generate_series(1,2)+0 as x, count(*) from g group by rollup(generate_series(1,2)+0) order by 1",
        "1|2 2|2 |4",
        &["Sort", "MixedAggregate", "Result", "ProjectSet", "Seq Scan on g"],
    ),
    (
        "select (generate_series(1,2)+0)*1 as x, a, count(*) from g group by cube(generate_series(1,2)+0, a) order by 1,2,3",
        "1|1|1 1|2|1 1||2 2|1|1 2|2|1 2||2 |1|2 |2|2 ||4",
        &["Sort", "MixedAggregate", "Result", "ProjectSet", "Seq Scan on g"],
    ),
    (
        "select (generate_series(1,2)+0)*1 as x, a, count(*) from g group by grouping sets((generate_series(1,2)+0), a) order by 1,2,3",
        "1||2 2||2 |1|2 |2|2",
        &["Sort", "HashAggregate", "Result", "ProjectSet", "Seq Scan on g"],
    ),
    (
        "select distinct (generate_series(1,2)+0)*1 as x, count(*) from g group by generate_series(1,2)+0 order by 1",
        "1|2 2|2",
        &["Unique", "Sort", "HashAggregate", "Result", "ProjectSet", "Seq Scan on g"],
    ),
    (
        "select distinct on ((generate_series(1,2)+0)*1) (generate_series(1,2)+0)*1 as x, count(*) from g group by generate_series(1,2)+0 order by (generate_series(1,2)+0)*1",
        "1|2 2|2",
        &["Unique", "Sort", "HashAggregate", "Result", "ProjectSet", "Seq Scan on g"],
    ),
    (
        "select (generate_series(1,2)+0)*1 as x, count(*) from g group by generate_series(1,2)+0 order by generate_series(1,2)+0 desc limit 1",
        "2|2",
        &["Limit", "Sort", "HashAggregate", "Result", "ProjectSet", "Seq Scan on g"],
    ),
    (
        "select (generate_series(1,2)+0)*1 as x, sum(count(*)) over (order by generate_series(1,2)+0)::int8 from g group by generate_series(1,2)+0 order by 1",
        "1|2 2|4",
        &["Sort", "WindowAgg", "Window: w1 AS (ORDER BY (((generate_series(1, 2)) + 0)))", "Sort", "HashAggregate", "Result", "ProjectSet", "Seq Scan on g"],
    ),
    (
        "select * from (select (generate_series(1,2)+0)*1 as x, count(*) c from g group by generate_series(1,2)+0) s where x > 0 order by 1",
        "1|2 2|2",
        &["Sort", "Subquery Scan on s", "Filter: (s.x > 0)", "HashAggregate", "Result", "ProjectSet", "Seq Scan on g"],
    ),
    (
        "insert into sink select (generate_series(1,2)+0)*1, count(*) from g group by generate_series(1,2)+0 returning x, n",
        "1|2 2|2",
        &[],
    ),
    (
        "select (unnest(v)+0)*1 as u, count(*) from arr group by unnest(v)+0 order by 1",
        "1|1 2|2 3|1",
        &["Sort", "HashAggregate", "Result", "ProjectSet", "Seq Scan on arr"],
    ),
    (
        "select (generate_series(1,2)+0)*1 as x, count(*) from g group by 1 order by 1",
        "1|2 2|2",
        &["Sort", "HashAggregate", "Result", "ProjectSet", "Seq Scan on g"],
    ),
    (
        "select generate_series(1,2)+0 as x, count(*) over () from g order by 1",
        "1|2 1|2 2|2 2|2",
        &["Sort", "Result", "ProjectSet", "WindowAgg", "Window: w1 AS ()", "Seq Scan on g"],
    ),
    (
        "select a, generate_series(1, generate_series(2,3)) x from h group by a, generate_series(2,3) order by 1,2",
        "1|1 1|1 1|2 1|2 1|3 2|1 2|1 2|2 2|2 2|3",
        &[],
    ),
    (
        "select a*10 as z, generate_series(1, generate_series(2,3)+0) x, count(*) from h group by a*10, generate_series(2,3)+0 order by 1,2",
        "10|1|1 10|1|1 10|2|1 10|2|1 10|3|1 20|1|1 20|1|1 20|2|1 20|2|1 20|3|1",
        &[],
    ),
    (
        "select a, generate_series(1, generate_series(2,3))+100 x from h group by a, generate_series(2,3) order by 1,2",
        "1|101 1|101 1|102 1|102 1|103 2|101 2|101 2|102 2|102 2|103",
        &[],
    ),
    (
        "select unnest(b) u, unnest(b)*2 d, count(*) from h group by unnest(b) order by 1",
        "5|10|1 6|12|2 7|14|1",
        &[],
    ),
    (
        "select generate_series(1,2) s, generate_series(1,3) t, count(*) from h group by generate_series(1,2) order by 1,2",
        "1|1|2 1|2|2 1|3|2 2|1|2 2|2|2 2|3|2",
        &[],
    ),
    (
        "select (generate_series(1,2)+0)*1 s, generate_series(1,3)*10 t, count(*) from h group by generate_series(1,2)+0 order by 1,2",
        "1|10|2 1|20|2 1|30|2 2|10|2 2|20|2 2|30|2",
        &[],
    ),
    (
        "select a, generate_series(1,2) s, count(*) from h group by rollup(a, generate_series(1,2)) order by 1,2",
        "1|1|1 1|2|1 1||2 2|1|1 2|2|1 2||2 ||4",
        &[],
    ),
    (
        "select generate_series(1,2) s, row_number() over (order by generate_series(1,2)) n, generate_series(1,generate_series(1,2)) m from h group by generate_series(1,2) order by 1,2,3",
        "1|1|1 2|2|1 2|2|2",
        &[],
    ),
    (
        "select distinct (generate_series(1,2)+0)*2 s from h group by generate_series(1,2)+0, a order by 1",
        "2 4",
        &[],
    ),
    (
        "select case when a = 1 then 'x' else 'y' end, generate_series(1,2)+a from h group by a, generate_series(1,2) order by 1,2",
        "x|2 x|3 y|3 y|4",
        &[],
    ),
];

fn cell(d: &Datum) -> String {
    match d {
        Datum::Null => String::new(),
        Datum::Int4(v) => v.to_string(),
        Datum::Int8(v) => v.to_string(),
        Datum::Text(v) => v.to_string(),
        other => format!("{other:?}"),
    }
}

#[test]
fn a_grouped_set_is_not_expanded_again() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    for sql in [
        "CREATE TABLE g (a int)",
        "INSERT INTO g VALUES (1), (2)",
        "CREATE TABLE arr (v int[])",
        "INSERT INTO arr VALUES ('{1,2}'), ('{2,3}')",
        "CREATE TABLE sink (x int, n bigint)",
        "CREATE TABLE h (a int, b int[])",
        "INSERT INTO h VALUES (1, '{5,6}'), (2, '{6,7}')",
    ] {
        s.simple_query(sql).unwrap();
    }
    let mut wrong = Vec::new();
    for (sql, expected, plan) in CASES {
        let mut run = |sql: &str| -> Vec<String> {
            let out = s.simple_query(sql).unwrap();
            let StatementResult::Rows { rows, .. } = &out[0].result else { panic!("expected rows: {sql}") };
            rows.iter().map(|r| r.iter().map(cell).collect::<Vec<_>>().join("|")).collect()
        };
        let got_plan: Vec<String> = run(&format!("EXPLAIN (COSTS OFF) {sql}"))
            .iter()
            .map(|l| l.trim().trim_start_matches("->").trim().to_string())
            .filter(|l| !["Sort Key", "Group Key", "Hash Key"].iter().any(|k| l.starts_with(k)))
            .collect();
        let got = run(sql).join(" ");
        if got != *expected {
            wrong.push(format!("{sql}\n  rows {got}, not {expected}"));
        }
        // No lines: the rows alone are compared.
        if !plan.is_empty() && got_plan != *plan {
            wrong.push(format!("{sql}\n  plan {got_plan:?}\n  not  {plan:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
