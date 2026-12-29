use super::*;
use crate::testing;

fn spec(name: &str, columns: Vec<ColumnSpec>, constraints: Vec<ConstraintSpec>) -> CreateTableSpec {
    CreateTableSpec {
        namespace: crate::builtin::PUBLIC_NAMESPACE,
        name: name.to_string(),
        owner: 10,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns,
        constraints,
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: Default::default(),
    }
}

fn int_col(name: &str) -> ColumnSpec {
    ColumnSpec::new(name, TypeId::INT4)
}

fn pk(cols: &[&str]) -> ConstraintSpec {
    ConstraintSpec::new(ConstraintSpecKind::PrimaryKey {
        columns: cols.iter().map(|s| s.to_string()).collect(),
        include: Vec::new(),
    })
}

#[test]
fn constraint_list_two_primary_keys() {
    let e = validate_constraint_list("t", &[int_col("a"), int_col("b")], &[pk(&["a"]), pk(&["b"])]).unwrap_err();
    assert_eq!(e.sqlstate, SqlState::INVALID_TABLE_DEFINITION);
    assert_eq!(e.message, "multiple primary keys for table \"t\" are not allowed");
}

#[test]
fn constraint_list_unknown_and_duplicate_key_columns() {
    let e = validate_constraint_list("t", &[int_col("a")], &[pk(&["x"])]).unwrap_err();
    assert_eq!(e.sqlstate, SqlState::UNDEFINED_COLUMN);
    assert_eq!(e.message, "column \"x\" named in key does not exist");
    let e = validate_constraint_list("t", &[int_col("a")], &[pk(&["a", "a"])]).unwrap_err();
    assert_eq!(e.sqlstate, SqlState::DUPLICATE_COLUMN);
    assert_eq!(e.message, "column \"a\" appears twice in primary key constraint");
}

#[test]
fn constraint_list_duplicate_check_name() {
    let chk = |n: &str| {
        let mut c = ConstraintSpec::new(ConstraintSpecKind::Check {
            expr: StoredExpr::new("(a > 0)"),
            columns: vec!["a".to_string()],
            no_inherit: false,
        });
        c.name = Some(n.to_string());
        c
    };
    let e = validate_constraint_list("t", &[int_col("a")], &[chk("c"), chk("c")]).unwrap_err();
    assert_eq!(e.message, "check constraint \"c\" already exists");
}

#[test]
fn regclass_text() {
    assert_eq!(regclass_literal("t_id_seq", "public", true).unwrap(), "nextval('t_id_seq'::regclass)");
    assert_eq!(regclass_literal("t_id_seq", "s", false).unwrap(), "nextval('s.t_id_seq'::regclass)");
    assert_eq!(regclass_literal("T_seq", "public", true).unwrap(), "nextval('\"T_seq\"'::regclass)");
}

#[test]
fn unsupported_forms() {
    let (mut kv, env) = testing::bootstrapped().unwrap();
    let mut s = spec("t", vec![int_col("a")], vec![]);
    s.persistence = Persistence::Temp;
    let r = testing::run(&mut kv, &env, |t| t.create_table(&s).map(|_| ()));
    assert_eq!(r.err().map(|e| e.sqlstate), Some(SqlState::FEATURE_NOT_SUPPORTED));
    let mut s = spec("t", vec![int_col("a")], vec![]);
    s.kind = RelKind::PartitionedTable;
    let r = testing::run(&mut kv, &env, |t| t.create_table(&s).map(|_| ()));
    // A partitioned table needs `extra.partition_key` (the binder always supplies it).
    assert_eq!(r.err().map(|e| e.sqlstate), Some(SqlState::INTERNAL_ERROR));
}

#[test]
fn create_simple_and_serial() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let mut id = int_col("id");
    id.serial = Some(SerialKind::Int);
    let s = spec("t", vec![id, int_col("a")], vec![pk(&["id"])]);
    let mut created = None;
    let (res, env) = testing::run(&mut kv, &env, |t| {
        created = t.create_table(&s)?;
        Ok(())
    })?;
    let created = created.expect("table created");
    assert_eq!(created.sequences.len(), 1);
    assert_eq!(created.indexes.len(), 1);
    let rel = res.snapshot.data().relations.get(&created.table).expect("relation");
    assert_eq!(rel.columns.len(), 2);
    assert!(rel.columns[0].not_null);
    let d = rel.columns[0].default.as_ref().expect("serial default");
    assert_eq!(d.expr.sql, "nextval('t_id_seq'::regclass)");
    assert_eq!(d.expr.depends_on, vec![ObjectAddress::relation(created.sequences[0])]);
    let seq = res.snapshot.data().sequences.get(&created.sequences[0]).expect("sequence");
    assert_eq!(seq.name, "t_id_seq");
    assert_eq!(seq.owned_by, Some((created.table, 1)));
    assert!(res.outcome.follow_ups.contains(&FollowUp::CreateSequenceState { sequence: created.sequences[0] }));

    // existing relation
    let r = testing::run(&mut kv, &env, |t| t.create_table(&s).map(|_| ()));
    assert_eq!(r.err().map(|e| e.sqlstate), Some(SqlState::DUPLICATE_TABLE));
    // IF NOT EXISTS
    let mut s2 = s.clone();
    s2.if_not_exists = true;
    let mut out = Some(CreatedTable::default());
    let (res2, _env) = testing::run(&mut kv, &env, |t| {
        out = t.create_table(&s2)?;
        Ok(())
    })?;
    assert!(out.is_none());
    assert_eq!(res2.outcome.notices.len(), 1);
    Ok(())
}
