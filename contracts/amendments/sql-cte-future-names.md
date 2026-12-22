# sql: CteFrame records WITH item names (forward-reference hint)

Amends the `CteFrame` CONTRACT in `crates/pgarbor-sql/src/binder/cte.rs`.

- Adds `CteFrame::names: Vec<String>`, the names of every item of the WITH clause in written order.
  Items at index `>= entries.len()` are not visible yet.
- Adds `cte::is_future_cte(b, name)`, the PostgreSQL `p_future_ctes` check.
- A FROM reference that fails catalog lookup while its name is a future WITH item gets the PostgreSQL
  detail and hint (`errorMissingRTE`). SQLSTATE and message are unchanged (42P01).
