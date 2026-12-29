use super::*;

#[test]
fn wording() {
    assert_eq!(relation_does_not_exist(Some("nos"), "x").message, "relation \"nos.x\" does not exist");
    let e = dependent_objects_still_exist("table t", &["view v depends on table t".into()]);
    assert_eq!(e.sqlstate.code(), "2BP01");
    assert_eq!(e.hint.as_deref(), Some("Use DROP ... CASCADE to drop the dependent objects too."));
    let n = drop_cascades_notice(&["view v".into(), "view v2".into()]).unwrap();
    assert_eq!(n.message, "drop cascades to 2 other objects");
    assert_eq!(n.detail.as_deref(), Some("drop cascades to view v\ndrop cascades to view v2"));
    let w = wrong_object_type_for_drop("zz_i", "table", crate::model::RelKind::Index);
    assert_eq!(w.message, "\"zz_i\" is not a table");
    assert_eq!(w.hint.as_deref(), Some("Use DROP INDEX to remove an index."));
    assert_eq!(kind_does_not_exist("index", None, "x").sqlstate.code(), "42704");
}

#[test]
fn not_an_enum_has_no_quotes() {
    let e = not_an_enum("compfoo");
    assert_eq!(e.message, "compfoo is not an enum");
    assert_eq!(e.sqlstate.code(), "42809");
}
