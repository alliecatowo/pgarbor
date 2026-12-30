//! PGArbor executor: runs physical plans and DDL/utility statements against the transactional core
//! (ARCHITECTURE §10, seed tasks EXEC-01..17).
//!
//! CONTRACT: everything marked `// CONTRACT` is frozen at `contracts-v1`; see
//! `contracts/crates/pgarbor-exec.md` for the design, formats and downstream usage. Amendments:
//! `contracts/amendments/pgarbor-exec-01-unique-null-entries.md`, `pgarbor-exec-02-upstream-requirements.md`.
//!
//! ## Flow
//! ```text
//! BoundStatement --pgarbor_plan::plan--> Plan --execute::execute / build::open_plan--> ExecResult / PlanStream
//!                                   DDL / utility statements are executed directly from the BoundStatement
//! ```
//! ## Module map
//! | area | modules |
//! |---|---|
//! | entry points | [`execute`] (`execute`, `execute_plan`), [`build`] (`open_plan`, `BuildCtx`), [`result`] ([`result::ExecResult`]) |
//! | environment | [`context`] (`ExecContext`, `SessionEnv`, `GucAccess`, `EngineServices`), [`txn`] (`ExecTxn`, adapter over core `TxnKv`), [`memtxn`] (test double), [`error`] (PG-exact error constructors) |
//! | privileges | [`perm`] |
//! | operator runtime | [`runtime`] (`RowSource`, `Runtime`, `Executor`, `PlanStream`) |
//! | operators | [`node_scan`], [`node_basic`], [`node_func`], [`node_cte`], [`node_join`], [`node_hashjoin`], [`node_mergejoin`], [`node_agg`], [`node_window`] + [`window_funcs`], [`node_sort`] + [`sortutil`], [`node_setops`], [`node_lock`], [`modify`] |
//! | expressions | [`eval`], [`eval_call`], [`eval_cast`], [`eval_srf`], [`subplan`], [`session_fns`], [`exec_session`] |
//! | storage access | [`tabledesc`], [`rowstore`], [`index_key`], [`index_maint`] |
//! | DML | [`dml_insert`], [`dml_update`], [`dml_delete`], [`dml_conflict`], [`constraints`], [`fk`] |
//! | DDL / utility | [`ddl_driver`], [`ddl_table`], [`ddl_alter`], [`ddl_objects`], [`ddl_drop`], [`ddl_followup`], [`ctas`], [`utility`], [`explain_exec`], [`copy`] |
//!
//! ## North-star slice (create .pga -> CREATE TABLE -> INSERT -> SELECT -> COMMIT -> reopen)
//! `ddl_driver` + `ddl_table` + `tabledesc` + `rowstore` + `index_key/index_maint` + `dml_insert` + `modify` +
//! `node_scan` + `node_basic` + `eval*` + `constraints`.
#![allow(clippy::too_many_arguments)]

mod analyze;
mod cursor_commands;
mod in_use;
pub mod after;
pub(crate) mod batch;
pub(crate) mod batch_hashagg;
mod stat_counts;
mod trigger_stats;
mod triggers;
mod tsvector_trigger;
pub mod build;
mod fk_probe;
pub mod outlet;
mod hash_join_space;
mod json_casts;
mod gist_order;
pub mod gist_tree;
pub mod index_build;
pub mod spgist_tree;
mod hash_memory;
mod heap_space;
mod concurrent_index;
mod index_unfinished;
mod row_order;
mod carried;
mod row_size;
mod catalog_index;
mod execute_prepared;
mod catalog_update;
pub mod constraints;
mod contrib_inspect;
mod contrib_triggers;
pub mod context;
pub mod copy;
pub mod cursors;
pub mod ctas;
pub mod ddl_alter;
pub mod ddl_driver;
pub mod ddl_order;
pub mod ddl_drop;
pub mod ddl_ext;
pub mod ddl_followup;
pub mod ddl_objects;
pub mod ddl_repl;
pub mod ddl_table;
pub mod ddl_rewrite;
pub mod restart;
pub mod rewritten;
mod detach;
pub mod dml_conflict;
pub mod dml_delete;
pub mod dml_insert;
pub mod dml_update;
pub mod error;
mod event_commands;
mod event_trigger;
pub use event_trigger::fire_login;
pub mod eval;
pub mod ext_host;
pub(crate) mod exclusion;
pub mod eval_call;
pub mod eval_cast;
pub mod eval_json;
mod eval_xml;
mod eval_srf;
pub mod exec_session;
pub mod execute;
pub mod explain_exec;
mod fdw;
pub mod fk;
pub mod index_key;
pub mod large_object;
mod stats_import;
pub mod index_maint;
mod internal_fn;
pub mod index_method;
mod memory_model;
pub mod replication_origin;
pub mod memory_contexts;
mod local_buffers;
pub mod memtxn;
pub mod modify;
pub mod partition;
pub mod dml_inherit;
pub mod native;
pub mod node_agg;
pub mod node_basic;
mod node_gather;
pub mod node_bitmap;
pub mod node_cte;
pub mod node_func;
mod node_gate;
mod part_prune;
pub mod node_hashjoin;
pub mod node_join;
pub mod node_lock;
pub mod node_memoize;
pub mod node_mergejoin;
mod node_method_scan;
pub mod node_scan;
pub mod node_setops;
pub mod node_incremental_sort;
pub mod node_merge_append;
pub mod node_sort;
mod tablefunc;
mod tablesample;
mod toast;
pub mod node_window;
pub mod perm;
pub mod plfunc;
mod recheck;
mod record_check;
mod rel_locks;
mod relsize;
mod relsize_other_db;
mod currtid;
pub mod plpgsql;
pub mod result;
pub mod role_password;
pub mod rowstore;
pub mod rowver;
pub mod runtime;
pub mod session_fns;
mod xml_map;
mod sort_space;
pub mod sortutil;
mod spill;
mod store_space;
pub mod spi;
pub mod sub_apply;
pub mod sub_sync;
pub mod temp;
pub mod subplan;
pub mod tablespace;
pub mod tabledesc;
pub mod txn;
pub mod utility;
mod validator;
pub mod vector_index;
pub mod vector_sq8;
mod visible;
pub mod window_funcs;

pub use analyze::{vacuum_relation, finish_vacuum, vacuum_work_list, VacuumWork};
pub use build::{open_plan, BuildCtx};
pub use context::{EngineServices, ExecContext, ExecOptions, GucAccess, NoGuc, NoServices, SessionEnv, StmtState};
pub use execute::{execute, execute_plan, execute_with_channel};
pub use result::ExecResult;
pub use runtime::{Executor, PlanStream, Row, RowSource, Runtime};
pub use txn::{ExecTxn, LatestRead};
