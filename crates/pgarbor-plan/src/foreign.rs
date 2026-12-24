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
    n.est = crate::index::estimate(base, base * crate::cost::CPU_TUPLE_COST, width);
    Some(n)
}
