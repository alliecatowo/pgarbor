# pgarbor-plan: values of merged sub-queries (PG `PlaceHolderVar`)

## The problem

`SELECT s.x FROM t LEFT JOIN (SELECT a, coalesce(b, 0) AS x FROM u) s ON t.a = s.a` must give NULL for a row of `t`
without a partner. With the sub-query merged into the query, `coalesce(u.b, 0)` above the join gives 0. The value has to be
computed below the join and be carried up. Until now such sub-queries were not merged, which cost plans, and
the places that did it anyway each had their own repair.

## The design

A value that keeps its place is a plain `Column` of the entry of its sub-query. That entry becomes `RangeKind::Computed`
(`pgarbor-sql-computed-range.md`): its expressions, and the members that took the place of the sub-query. Nothing in the
planner needs to know a new kind of expression: equality, equivalence classes, walkers, sorting and `setrefs` treat the
name like a column of a table.

| step | where | what it does |
|---|---|---|
| merge | `pull_up.rs` | at each reference, either the expression or the name. The name stays where an outer join can have made the row NULL and the expression would not follow (no column of its own, or something that is not strict), for whole rows there, in the condition of a full join for an expression without columns, and for all but own columns under grouping sets |
| no `FROM` | `one_row.rs` | a sub-query without `FROM`, a one-row `VALUES` and a constant function are one row without columns. After outer joins are reduced it is dropped where it changes nothing (PG `remove_useless_result_rtes`); its values then belong to what is left |
| register | `placeholder.rs` | the definitions, simplified once per query level, by `(level, entry)` |
| outer join reduction | `pushdown.rs` | a condition that rejects NULL looks through the name into the expression; a name with several members says nothing about any one of them |
| join removal, self-joins | `join_removal.rs`, `self_join.rs` | a removed member leaves the members of the value; a value of removed members alone is gone |
| place | `joins/computed.rs` | computed where the members that it reads meet (`ph_eval_at`), or all members if it reads none; needed where something above reads it; what it reads of other entries makes the relation lateral (`ph_lateral`) |
| join order | `joins/search.rs`, `base.rs` | a join that would need a part of the members is not legal; width and cost of the value count at the relation that computes it; a parameterized inner side reads the value from the outer rows, also when a part of it comes from a loop further out |
| plan | `joins/make.rs` | a projection over the first node that has the members, merged into a projection right above it |
| no join search | `placeholder::in_projections` | the same for a `FROM` clause that is a single entry or has no search |
| conditions of joins | `semijoin.rs` | `EXISTS` and `IN` in the condition of a join become `JoinKind::Semi` and `JoinKind::Anti` items of the `FROM` clause, on the side an outer join fills; `IN` over a grouped, sorted, combined or limited sub-query joins it as it is; the sub-queries inside are merged first |
| partitions | `partitionwise.rs` | each part of the join has values of its own, translated like its conditions; their names meet again above the `Append` |
| grouping | `agg.rs` | a constant grouping key is read from the rows of the group, so it is NULL in the group of no rows |
| `EXPLAIN` | `explain.rs` | the expression where it is computed, the expression in parentheses above |

`MERGE` computes the VIRTUAL columns of a single source table in a sub-select, which now also returns the system columns and
the whole row that the statement reads. The tables of a source that is a join are NULL only as that join makes them, as in
PostgreSQL.

## Not covered

- Partitionwise joins are not tried where the value is a whole row, or a side is not a partitioned table.
- The output columns of a join are listed in the order of its inputs in `EXPLAIN VERBOSE`, where PostgreSQL has the order of
  the first pair of inputs that it tried.
- In `MERGE`, a whole row of a table inside a source that is a join is NULL without a partner; PostgreSQL gives a row of
  NULLs with the VIRTUAL columns computed from them.
- A semijoin whose inner side is provably unique is not made a plain join before the search (`reduce_unique_semijoins`), so
  it shows as `Semi Join` where PostgreSQL may show a plain join, also with the sides exchanged.
- UPDATE, DELETE and MERGE do not merge the sub-queries of their `FROM` clause.
- A `UNION ALL` in `FROM` keeps its inputs as sub-queries where they compute something.

## Rows compared with PostgreSQL

Each under seven settings of `enable_*` and the collapse limits. `t`, `u`, `v`, `w` have NULLs and rows without partners, `e` is
empty.

```sql
select t.a, s.x from t left join (select a, 1 as x from u) s on t.a = s.a order by 1,2;
select t.a, s.x from t left join (select v.a, coalesce(v.b, u.b, 9) as x from v left join u on v.a = u.a and u.b > 3) s on t.a = s.a order by 1,2;
select t.a, s.x from t left join (select a, 1 as x from u) s on t.a = s.a where s.x = 1 order by 1,2;
select s.x, r.y from (select a, 1 as x from u) s full join (select a, 2 as y from v) r on s.a = r.a order by 1,2;
select x, y, count(*) from (select a, 1 as x, 1 as y from u) s group by rollup(x, y) order by 1,2,3;
select t.a, l.z from t left join lateral (select u.a, coalesce(t.b, u.b) as z from u where u.a = t.a) l on true order by 1,2;
select t.a, s.w from t left join (select u as w, a from u) s on t.a = s.a order by 1, s.w::text;
select t.a, (s.r).x, s.r is null from t left join (select a, row(null, null)::pair as r from u) s on t.a = s.a order by 1, 2;
select t.a from t left join (select a, coalesce(b, 4) as x from u) s on t.a = s.a where s.x in (select b from v) order by 1;
select t.a, s.b0, s.l from t left join vw s on t.a = s.a order by 1, 2, 3;
select t.a, x.q from t left join (select coalesce(s.x, 5) as q, r.a from u r left join (select a, 1 as x from v) s on r.a = s.a) x on x.a = t.a where x.q = 5 order by 1,2;
select t.a, g.d, g.tableoid::regclass from t left join gv g on t.a = g.id where t.a < 6 order by 1;
select t.a, m.x from t left join (select a, 1 as x from u union all select a, 2 from v) m on t.a = m.a order by 1, 2;
select t.a, row_number() over (partition by s.x order by t.a, s.x) from t left join (select distinct on (a) a, 1 as x from u) s on t.a = s.a order by 1;
select count(*) from e having count(*) = 0;
select x, count(*) from (select 1 as x from e) s group by x having x = 1;
select a.a, b.q, c.w from t a left join (select a, 1 as q from u) b on a.a = b.a full join (select a, 2 as w from v) c on b.q = c.w and a.a = c.a order by 1,2,3;
select t.a, r.y from t left join (select 2 as y where false) r on true where t.a < 4 order by 1;
select t.a, coalesce(s.x, 'none') from t left join (select a, case when b is null then 'nul' else 'val' end as x from u) s on t.a = s.a order by 1, 2;
select t.a, s.x from t left join ((select a, 1 as x from u) s join v on v.a = s.a) on t.a = s.a and s.x = 1 order by 1,2;
select 1 from t t1 left join (select t2.a, 1 as c from t t2 left join t t3 on t2.a = t3.a) s on true left join t t4 on true where s.a < s.c;
select * from generate_series(1,10) t1(id) left join lateral (select t1.id as t1id, t2.id from emp1 t2 join emp1 t3 on t2.id = t3.id) q on true;
select t1.a, l.z, l.k from t t1 left join lateral (select t2.b as z, coalesce(t1.b, t2.b, u.b) as k from t t2 join u on u.a = t2.a) l on l.z = t1.a;
select count(*) from t t1 left join (select u.a, coalesce(u.b, 1) as x from u) ss on ss.x = t1.b left join (select v.a, coalesce(v.b, 1) as x from v) s2 on s2.x = ss.x and s2.a = t1.a;
select t1.a, s1.x, s1.y from t t1 left join (select v.a, s0.x, coalesce(s0.x, v.a) as y from v left join (select a, 5 as x from u) s0 on v.a = s0.a) s1 on t1.a = s1.a and s1.x = 5;
select t1.a, (select count(*) from v where v.b = s.x and v.a > t1.a) from t t1 left join (select a, 3 as x from u) s on s.a = t1.a;
select s.y, t1.b, count(*), grouping(s.y) from t t1 left join (select a, coalesce(b, 100) as x, -1 as y from u) s on s.a = t1.a group by cube (s.y, t1.b) having count(*) > 1;
select t1.a, s.x from t t1 left join (select a, coalesce(b, 100) as x from u where false) s on s.a = t1.a;
select t1.a, s.x from t t1 left join (select a, 1 as x from u) s on s.a = t1.a where t1.a in (select s2.y from (select a, a + coalesce(b,0) as y from v) s2 where s2.a > s.x);
select distinct s.y, s.x from t t1 left join (select a, coalesce(b, 100) as x, -1 as y from u) s on s.a = t1.a;
select t1.a, s.b from t t1 left join (select a, b > 3 and a > 2 as b from u) s on s.a = t1.a where not s.b;
select * from t left join (select 1 as x) s on true;
select * from t left join lateral (select t.b as x where t.a > 1) s on true;
select * from t full join (select 1 as x) s on true;
select * from (values (1, 2)) v(p, q) left join (values (1, 4)) w(p, q) on v.p = w.p;
select v.p, t.a from (select 1 as p) v left join t on t.a = v.p left join u on u.a = v.p;
select s.x, t.b, count(*) from t, (select 5 as x) s group by rollup (s.x, t.b);
select x + y, x from (values (1, 2)) s(x, y) group by grouping sets ((x + y), (x), ()) having x is null;
select * from t left join (u cross join (select 7 as z) q) on t.a = u.a;
select s is null, s.x from t left join (select null::int as x, null::int as y) s on t.a > 1;
select * from (select 1 as k) a left join lateral (select a.k + 1 as m) b on true left join lateral (select b.m + a.k as n) c on c.n > 5;
select * from t left join (select x + 1 as y from (select 1 as x) d where x > 0) s on s.y = t.a;
select 1 as c, count(*) from e group by rollup(1) having 1 = 1;
select 1 as c, count(*) from t group by cube(1, a) having a = 1 or a is null;
select 1 as c, count(*), row_number() over (order by 1, count(*)) from t group by rollup(1);
select x, count(*) from (select 1 as x, a from t) s group by rollup(x) having 1 = 1;
select 7 as c, count(*), 1 + 7 from e group by rollup(1);
select 7 as c, count(*), sum(7), max(a + 7) from e group by rollup(1);
merge into hv using hp on hv.id = hp.id when not matched by source then update set c = hp.ctid::text returning hv.*, hp.b, hp.ctid;
merge into hp using (select h.*, hv2.k from hv h left join hv2 on h.id = hv2.id) h on h.id = hp.id and h.id < 4 when not matched by source then update set a = coalesce(h.k, h.b, 3) returning hp, h.b, h;
update hv set c = hv2.ctid::text || coalesce(hv2.k, 0) from hp left join hv2 on hp.id = hv2.id where hv.id = hp.id returning hv.*, hv2.k, hv2.tableoid::regclass;
select hv2.k, count(*), hv2.ctid from hv left join hv2 on hv.id = hv2.id group by rollup(hv2.ctid, hv2.k);
```
