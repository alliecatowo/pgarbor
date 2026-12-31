use super::*;
use crate::ddl::spec::{ColumnSpec, ConstraintSpec, ConstraintSpecKind, CreateTableSpec};
use crate::model::{FkAction, FkMatch, Persistence};
use crate::testing;
use pgarbor_common::MemKv;
use pgarbor_types::{Datum, TypeId};

const PUBLIC: Oid = 2200;
const POSTGRES: Oid = 10;

fn col(name: &str, not_null: bool) -> ColumnSpec {
    let mut c = ColumnSpec::new(name, TypeId::INT4);
    if not_null {
        c.not_null = Some(None);
    }
    c
}

fn named(name: &str, kind: ConstraintSpecKind) -> ConstraintSpec {
    let mut c = ConstraintSpec::new(kind);
    c.name = Some(name.to_string());
    c
}

fn strs(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn text_at(row: &Row, idx: usize) -> Option<&str> {
    match row.get(idx)? {
        Datum::Text(s) => Some(s.as_str()),
        _ => None,
    }
}

fn int_at(row: &Row, idx: usize) -> Option<i32> {
    match row.get(idx)? {
        Datum::Int4(v) => Some(*v),
        _ => None,
    }
}

fn col_idx(oid: Oid, name: &str) -> usize {
    builtin::system_rel(oid)
        .and_then(|r| r.columns.iter().position(|c| c.name == name))
        .expect("column exists in the system relation")
}

/// The single row whose `key` column equals `value`.
fn find<'r>(rows: &'r [Row], oid: Oid, key: &str, value: &str) -> &'r Row {
    let i = col_idx(oid, key);
    rows.iter().find(|r| text_at(r, i) == Some(value)).expect("row present")
}

/// p(id pk, b unique, x check (x > 0)); c(a not null references p(id) on delete cascade,
/// n, constraint cc check (n < 5), unique(a, n)).
fn fixture() -> Result<(MemKv, CatalogEnv)> {
    let (mut kv, env) = testing::bootstrapped()?;
    let p = CreateTableSpec {
        namespace: PUBLIC,
        name: "p".into(),
        owner: POSTGRES,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: vec![col("id", false), col("b", false), col("x", false)],
        constraints: vec![
            ConstraintSpec::new(ConstraintSpecKind::PrimaryKey { columns: strs(&["id"]), include: vec![] }),
            ConstraintSpec::new(ConstraintSpecKind::Unique {
                columns: strs(&["b"]),
                include: vec![],
                nulls_not_distinct: false,
            }),
            ConstraintSpec::new(ConstraintSpecKind::Check {
                expr: StoredExpr::new("(x > 0)"),
                columns: strs(&["x"]),
                no_inherit: false,
            }),
        ],
        options: vec![],
        if_not_exists: false,
        inherits: vec![],
        extra: Default::default(),
    };
    let mut p_oid: Oid = 0;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        if let Some(created) = t.create_table(&p)? {
            p_oid = created.table;
        }
        Ok(())
    })?;
    let c = CreateTableSpec {
        namespace: PUBLIC,
        name: "c".into(),
        owner: POSTGRES,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: vec![col("a", true), col("n", false)],
        constraints: vec![
            ConstraintSpec::new(ConstraintSpecKind::ForeignKey {
                columns: strs(&["a"]),
                ref_table: p_oid,
                ref_columns: vec![],
                on_update: FkAction::NoAction,
                on_delete: FkAction::Cascade,
                match_type: FkMatch::Simple,
                delete_set_columns: vec![],
            }),
            named("cc", ConstraintSpecKind::Check {
                expr: StoredExpr::new("(n < 5)"),
                columns: strs(&["n"]),
                no_inherit: false,
            }),
            ConstraintSpec::new(ConstraintSpecKind::Unique {
                columns: strs(&["a", "n"]),
                include: vec![],
                nulls_not_distinct: false,
            }),
        ],
        options: vec![],
        if_not_exists: false,
        inherits: vec![],
        extra: Default::default(),
    };
    let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&c).map(|_| ()))?;
    Ok((kv, env))
}

#[test]
fn table_constraints_match_oracle_rows() -> Result<()> {
    let (_kv, env) = fixture()?;
    let rows = table_constraints_rows(&env)?;
    assert_eq!(rows.len(), 8);
    let oid = relid::IS_TABLE_CONSTRAINTS;
    let expected = [
        ("c_a_fkey", "FOREIGN KEY"),
        ("c_a_n_key", "UNIQUE"),
        ("c_a_not_null", "CHECK"),
        ("cc", "CHECK"),
        ("p_b_key", "UNIQUE"),
        ("p_id_not_null", "CHECK"),
        ("p_pkey", "PRIMARY KEY"),
        ("p_x_check", "CHECK"),
    ];
    let kind = col_idx(oid, "constraint_type");
    for (name, ty) in expected {
        let row = find(&rows, oid, "constraint_name", name);
        assert_eq!(text_at(row, kind), Some(ty), "constraint_type of {name}");
    }
    let nulls = col_idx(oid, "nulls_distinct");
    assert_eq!(text_at(find(&rows, oid, "constraint_name", "p_b_key"), nulls), Some("YES"));
    assert_eq!(text_at(find(&rows, oid, "constraint_name", "p_pkey"), nulls), None);
    Ok(())
}

#[test]
fn key_column_usage_positions() -> Result<()> {
    let (_kv, env) = fixture()?;
    let rows = key_column_usage_rows(&env)?;
    let oid = relid::IS_KEY_COLUMN_USAGE;
    let fk = find(&rows, oid, "constraint_name", "c_a_fkey");
    assert_eq!(text_at(fk, col_idx(oid, "table_name")), Some("c"));
    assert_eq!(text_at(fk, col_idx(oid, "column_name")), Some("a"));
    assert_eq!(int_at(fk, col_idx(oid, "ordinal_position")), Some(1));
    assert_eq!(int_at(fk, col_idx(oid, "position_in_unique_constraint")), Some(1));
    let uniq: Vec<&Row> = rows.iter().filter(|r| text_at(r, col_idx(oid, "constraint_name")) == Some("c_a_n_key")).collect();
    assert_eq!(uniq.len(), 2);
    assert_eq!(int_at(uniq[1], col_idx(oid, "ordinal_position")), Some(2));
    assert_eq!(int_at(uniq[1], col_idx(oid, "position_in_unique_constraint")), None);
    Ok(())
}

#[test]
fn referential_constraints_rules() -> Result<()> {
    let (_kv, env) = fixture()?;
    let rows = referential_constraints_rows(&env)?;
    let oid = relid::IS_REFERENTIAL_CONSTRAINTS;
    let r = find(&rows, oid, "constraint_name", "c_a_fkey");
    assert_eq!(text_at(r, col_idx(oid, "unique_constraint_name")), Some("p_pkey"));
    assert_eq!(text_at(r, col_idx(oid, "match_option")), Some("NONE"));
    assert_eq!(text_at(r, col_idx(oid, "update_rule")), Some("NO ACTION"));
    assert_eq!(text_at(r, col_idx(oid, "delete_rule")), Some("CASCADE"));
    Ok(())
}

#[test]
fn constraint_column_usage_lists_referenced_columns() -> Result<()> {
    let (_kv, env) = fixture()?;
    let rows = constraint_column_usage_rows(&env)?;
    let oid = relid::IS_CONSTRAINT_COLUMN_USAGE;
    let t = col_idx(oid, "table_name");
    let cname = col_idx(oid, "constraint_name");
    let fk_rows: Vec<&Row> = rows.iter().filter(|r| text_at(r, cname) == Some("c_a_fkey")).collect();
    assert_eq!(fk_rows.len(), 1);
    assert_eq!(text_at(fk_rows[0], t), Some("p"));
    assert_eq!(text_at(fk_rows[0], col_idx(oid, "column_name")), Some("id"));
    Ok(())
}

#[test]
fn constraint_table_usage_points_fk_at_referenced_table() -> Result<()> {
    let (_kv, env) = fixture()?;
    let rows = constraint_table_usage_rows(&env)?;
    let oid = relid::IS_CONSTRAINT_TABLE_USAGE;
    let r = find(&rows, oid, "constraint_name", "c_a_fkey");
    assert_eq!(text_at(r, col_idx(oid, "table_name")), Some("p"));
    Ok(())
}

#[test]
fn check_constraints_clauses() -> Result<()> {
    let (_kv, env) = fixture()?;
    let rows = check_constraints_rows(&env)?;
    let oid = relid::IS_CHECK_CONSTRAINTS;
    let clause = col_idx(oid, "check_clause");
    assert_eq!(text_at(find(&rows, oid, "constraint_name", "c_a_not_null"), clause), Some("a IS NOT NULL"));
    assert_eq!(text_at(find(&rows, oid, "constraint_name", "cc"), clause), Some("(n < 5)"));
    Ok(())
}
