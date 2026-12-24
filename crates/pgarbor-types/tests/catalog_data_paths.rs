//! The builtin procedure table stays importable by downstream crates as `catalog_data::procs::PROCS`,
//! next to the cost helpers.
use pgarbor_types::catalog_data::procs::PROCS;
use pgarbor_types::catalog_data::proc_costs;

#[test]
fn procs_module_is_public_beside_the_cost_helpers() {
    let _ = &PROCS;
    let _ = proc_costs::builtin_cost(0);
}
