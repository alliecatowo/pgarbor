//! Regression test for `rules.sql` DELETE through an ON DELETE DO INSTEAD rule
//! referencing nested views with NOT EXISTS / EXISTS (ensuring `dml_input` keeps the
//! target table's `rowid` slot at `ncols` when Semi/Anti joins drop RHS vars).

use pgarbor_types::Datum;

use crate::support::{execute, open_main, rows};

#[test]
fn delete_via_rule_with_nested_exists_view_preserves_rowid_slot() {
    let (_db, mut s) = open_main();
    execute(&mut s, "CREATE TABLE shoelace_data (sl_name text, sl_avail int, sl_color text, sl_len real, sl_unit text)");
    execute(&mut s, "CREATE TABLE unit (un_name text, un_fact real)");
    execute(
        &mut s,
        "CREATE VIEW shoelace AS \
         SELECT s.sl_name, s.sl_avail, s.sl_color, s.sl_len, s.sl_unit, s.sl_len * u.un_fact AS sl_len_cm \
         FROM shoelace_data s, unit u WHERE s.sl_unit = u.un_name",
    );
    execute(
        &mut s,
        "CREATE RULE shoelace_del AS ON DELETE TO shoelace \
         DO INSTEAD DELETE FROM shoelace_data WHERE sl_name = old.sl_name",
    );
    execute(&mut s, "CREATE TABLE shoe_data (shoename text, sh_avail int, slcolor text, slminlen real, slmaxlen real, slunit text)");
    execute(
        &mut s,
        "CREATE VIEW shoe AS \
         SELECT sh.shoename, sh.sh_avail, sh.slcolor, sh.slminlen, sh.slminlen * un.un_fact AS slminlen_cm, \
                sh.slmaxlen, sh.slmaxlen * un.un_fact AS slmaxlen_cm, sh.slunit \
         FROM shoe_data sh, unit un WHERE sh.slunit = un.un_name",
    );
    execute(
        &mut s,
        "CREATE VIEW shoelace_obsolete AS \
         SELECT * FROM shoelace WHERE NOT EXISTS (SELECT shoename FROM shoe WHERE slcolor = sl_color)",
    );
    execute(&mut s, "CREATE VIEW shoelace_candelete AS SELECT * FROM shoelace_obsolete WHERE sl_avail = 0");
    execute(&mut s, "INSERT INTO unit VALUES ('cm', 1.0), ('inch', 2.54)");
    execute(&mut s, "INSERT INTO shoelace_data VALUES ('sl9', 0, 'pink', 35.0, 'inch'), ('sl10', 1000, 'magenta', 40.0, 'inch')");

    execute(
        &mut s,
        "DELETE FROM shoelace WHERE EXISTS (SELECT * FROM shoelace_candelete WHERE sl_name = shoelace.sl_name)",
    );
    assert_eq!(
        rows(&mut s, "SELECT sl_name FROM shoelace_data ORDER BY sl_name"),
        vec![vec![Datum::Text("sl10".to_string())]]
    );
}
