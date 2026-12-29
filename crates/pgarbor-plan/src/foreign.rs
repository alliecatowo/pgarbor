//! The plan of a scan of a foreign table: what its wrapper decides before execution.
use pgarbor_catalog::ddl::foreign::Handler;

use crate::context::PlannerState;
use crate::logical::LogicalScan;
use crate::plan::{ForeignScan, NodeKind, OutCol, PlanNode, TableRef};

/// The `ForeignScan` of `scan`, if `table` is a foreign one.
pub(crate) fn scan_node(
    st: &mut PlannerState,
    scan: &LogicalScan,
    table: &TableRef,
    out: &[OutCol],
    vars: &[pgarbor_sql::ir::BoundExpr],
    base: f64,
) -> Option<PlanNode> {
    let snap = st.ctx.env.snapshot();
    let handler = pgarbor_catalog::ddl::foreign::table_handler(snap, table.oid)?;
    let foreign = snap.relation(table.oid)?.foreign.as_ref()?;
    let option = |name: &str| foreign.options.iter().find(|(n, _)| n == name).map(|(_, v)| v.clone());
    let (explain, file_size) = match handler {
        Handler::File => match option("program") {
            Some(program) => (vec![("Foreign Program", program)], None),
            None => {
                let file = option("filename").unwrap_or_default();
                let size = std::fs::metadata(&file).ok().and_then(|m| i64::try_from(m.len()).ok());
                (vec![("Foreign File", file)], size)
            }
        },
        Handler::Postgres => {
            let rel = snap.relation(table.oid)?;
            let ns_name = snap.namespace(rel.namespace).map(|n| n.name.as_str()).unwrap_or("public");
            let remote_schema = option("schema_name").unwrap_or_else(|| ns_name.to_string());
            let remote_table = option("table_name").unwrap_or_else(|| table.name.clone());
            let cols: Vec<String> = rel
                .columns
                .iter()
                .filter(|c| !c.dropped)
                .map(|c| {
                    let name = foreign
                        .columns
                        .get(&c.attnum)
                        .and_then(|opts| opts.iter().find(|(k, _)| k == "column_name").map(|(_, v)| v.as_str()))
                        .unwrap_or(&c.name);
                    pgarbor_types::text::format::quote_identifier(name).unwrap_or_else(|_| name.to_string())
                })
                .collect();
            let select_list = if cols.is_empty() { "NULL".to_string() } else { cols.join(", ") };
            let rel_sql = format!(
                "{}.{}",
                pgarbor_types::text::format::quote_identifier(&remote_schema).unwrap_or(remote_schema),
                pgarbor_types::text::format::quote_identifier(&remote_table).unwrap_or(remote_table),
            );
            (vec![("Remote SQL", format!("SELECT {select_list} FROM {rel_sql}"))], None)
        }
    };
    let node = ForeignScan {
        table: table.clone(),
        with_rowid: scan.with_rowid,
        system: scan.system.clone(),
        filter: crate::qual_order::filter(st, scan.quals.clone()),
        explain,
        file_size,
    };
    let width = crate::cost::output_width(out);
    let mut n = st.new_node(NodeKind::ForeignScan(Box::new(node)), out.to_vec());
    n.vars = vars.to_vec();
    n.est = crate::index::estimate(base, base * crate::cost::cpu_tuple_cost(), width);
    Some(n)
}
